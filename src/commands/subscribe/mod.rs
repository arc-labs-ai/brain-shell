//! `subscribe` verb — two modes.
//!
//! - `subscribe --collect <N>` — batch wait. Returns after N events
//!   have arrived (or the stream ends first), unsubscribes cleanly,
//!   and renders the collected list via [`SubscriptionEventList`].
//!   Useful in tests + scripts.
//! - `subscribe` (no `--collect`) — real-time stream. Events render
//!   one at a time as they arrive; the loop exits on Ctrl-C or when
//!   the server closes the stream, sending `UNSUBSCRIBE` first so the
//!   server's registry entry doesn't leak.
//!
//! `--from-cursor GENERATION:POSITION` resumes after a journal position.

use std::io::{self, Write};

use brain_db_sdk::error::BrainError;
use brain_db_sdk::wire::types::{
    ActAs, SubscribeRequest, SubscriptionCursor, SubscriptionEvent, SubscriptionFilter,
};
use brain_db_sdk::{derive_space_id, BrainClient, CallOptions};
use serde_json::Value;

use crate::commands::render_ctx;
use crate::parser::{OutputFormatArg, SubscribeArgs};
use crate::render::{
    cursor_json, cursor_text, dispatch, Render, RenderCtx, SubscriptionEventList,
    SubscriptionEventRendered,
};
use crate::session::Session;

use super::Rendered;

/// Treat anything that isn't a JSON / yaml / jsonpath family as
/// human-table output for the purposes of streaming banners.
#[must_use]
fn is_human_output(o: &OutputFormatArg) -> bool {
    matches!(
        o,
        OutputFormatArg::Auto | OutputFormatArg::Table | OutputFormatArg::Wide
    )
}

fn build_request(
    args: &SubscribeArgs,
    act_as: Option<ActAs>,
    bound_space: [u8; 16],
) -> Result<SubscribeRequest, BrainError> {
    let from_cursor = args.from_cursor.as_deref().map(parse_cursor).transpose()?;
    let sessions = if args.session.is_empty() {
        None
    } else {
        Some(args.session.clone())
    };
    let kinds = if args.kind.is_empty() {
        None
    } else {
        Some(args.kind.iter().map(|k| k.into_wire()).collect())
    };
    let space = subscription_space(act_as.as_ref(), bound_space);
    Ok(SubscribeRequest {
        act_as,
        filter: SubscriptionFilter {
            memory_ids: None,
            session_filter: sessions,
            kinds,
            similar_to: None,
            spaces: Some(vec![space]),
        },
        include_history: args.history,
        from_cursor,
        max_inflight: 64,
    })
}

pub fn subscription_space(act_as: Option<&ActAs>, bound_space: [u8; 16]) -> [u8; 16] {
    match act_as {
        Some(selector) if !selector.space.is_empty() => {
            derive_space_id(&selector.namespace, &selector.space)
        }
        _ => bound_space,
    }
}

fn parse_cursor(raw: &str) -> Result<SubscriptionCursor, BrainError> {
    let invalid = || BrainError::Protocol("expected cursor GENERATION:POSITION".into());
    let (generation, position) = raw.split_once(':').ok_or_else(invalid)?;
    let generation = uuid::Uuid::parse_str(generation).map_err(|_| invalid())?;
    let position = position.parse().map_err(|_| invalid())?;
    Ok(SubscriptionCursor {
        generation: *generation.as_bytes(),
        position,
    })
}

pub async fn run(
    client: &BrainClient,
    session: &mut Session,
    args: SubscribeArgs,
) -> Result<Rendered, BrainError> {
    let request = build_request(&args, session.effective_act_as(), client.space_id())?;

    match args.collect {
        Some(n) => collect_n(client, &request, n).await,
        None => stream_until_signal(client, &request, session).await,
    }
}

/// Batch path: drain up to `n` events (or until the stream ends),
/// then unsubscribe cleanly and render the collected list.
async fn collect_n(
    client: &BrainClient,
    request: &SubscribeRequest,
    n: usize,
) -> Result<Rendered, BrainError> {
    let options = CallOptions::default();
    let mut subscription = client.subscribe(request, &options).await?.value;
    let mut events: Vec<SubscriptionEvent> = Vec::with_capacity(n);
    let mut server_closed = false;
    while events.len() < n {
        match subscription.next().await {
            Some(Ok(event)) => events.push(event),
            Some(Err(e)) => return Err(e),
            None => {
                server_closed = true;
                break;
            }
        }
    }
    let final_cursor = if server_closed {
        subscription.last_cursor()
    } else {
        subscription.unsubscribe(&options).await?.value.final_cursor
    };
    Ok(Box::new(SubscriptionEventList {
        events,
        final_cursor,
    }))
}

/// Real-time loop: render events as they arrive; clean up on Ctrl-C.
/// Returns a summary renderer once the stream ends or is interrupted.
async fn stream_until_signal(
    client: &BrainClient,
    request: &SubscribeRequest,
    session: &Session,
) -> Result<Rendered, BrainError> {
    let options = CallOptions::default();
    let mut subscription = client.subscribe(request, &options).await?.value;

    let output = session.output.clone();
    if is_human_output(&output) {
        let _ = writeln!(io::stderr(), "subscribed — Ctrl-C to stop");
        let _ = io::stderr().flush();
    }

    // Build the render session once and reuse it for every event so
    // color / OSC 8 / width handling stays consistent. Pretty JSON
    // and YAML buffer poorly across event boundaries, so force ndjson
    // for any structured stream.
    let stream_format = match output.clone() {
        OutputFormatArg::Json
        | OutputFormatArg::Ndjson
        | OutputFormatArg::Yaml
        | OutputFormatArg::JsonPath(_) => OutputFormatArg::Ndjson,
        other => other,
    };
    let ctx = render_ctx(
        stream_format,
        crate::parser::ColorMode::Auto,
        crate::parser::HyperlinkMode::Auto,
    );

    let mut count: u64 = 0;
    let mut stream_err: Option<BrainError> = None;
    let mut server_closed = false;
    let mut signalled = false;

    loop {
        tokio::select! {
            biased;
            sig = tokio::signal::ctrl_c() => {
                // A handler-install failure is unusual; treat it as a
                // signal so we don't spin without a way to break out.
                let _ = sig;
                signalled = true;
                break;
            }
            ev = subscription.next() => match ev {
                Some(Ok(event)) => {
                    if let Err(e) = render_stream_event(&event, &ctx) {
                        // stdout closed (broken pipe): exit quietly.
                        if e.kind() == io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(BrainError::Protocol(format!("render: {e}")));
                    }
                    count += 1;
                }
                Some(Err(e)) => {
                    stream_err = Some(e);
                    break;
                }
                None => {
                    server_closed = true;
                    break;
                }
            },
        }
    }

    if signalled && is_human_output(&output) {
        let _ = writeln!(io::stderr(), "\nclosing stream…");
        let _ = io::stderr().flush();
    }

    if let Some(e) = stream_err {
        return Err(e);
    }

    let final_cursor = if server_closed {
        subscription.last_cursor()
    } else {
        subscription.unsubscribe(&options).await?.value.final_cursor
    };

    let footer = if server_closed {
        format!("(stream closed by server; {count} events)")
    } else {
        format!("(unsubscribed; {count} events)")
    };
    Ok(Box::new(StreamSummary {
        footer,
        final_cursor,
    }))
}

/// One event → one line on stdout, flushed.
///
/// Goes through the render layer's `dispatch` so streamed events get
/// the same color / OSC 8 / format matrix as one-shot output. The
/// caller has already normalised JSON / YAML into NDJSON before this
/// point, which is the right shape across event boundaries.
fn render_stream_event(ev: &SubscriptionEvent, ctx: &RenderCtx) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let item = SubscriptionEventRendered(ev.clone());
    dispatch(&item, ctx, &mut out)?;
    out.flush()
}

/// Final summary of a streaming subscription. The events were printed
/// live; this renders the one-line footer the dispatch loop emits.
struct StreamSummary {
    footer: String,
    final_cursor: Option<SubscriptionCursor>,
}

impl Render for StreamSummary {
    fn render_table(&self, _ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "{}", self.footer)?;
        if let Some(cursor) = self.final_cursor {
            writeln!(w, "final cursor {}", cursor_text(cursor))?;
        }
        Ok(())
    }

    fn render_json(&self, _ctx: &RenderCtx) -> Value {
        serde_json::json!({ "final_cursor": self.final_cursor.map(cursor_json) })
    }
}
