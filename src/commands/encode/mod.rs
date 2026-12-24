//! `encode` verb.
//!
//! Source modes (in precedence order — clap enforces mutual exclusivity
//! at parse time):
//!   * `--from-file <path>` (path `-` = stdin).
//!   * `--from-stdin` (shortcut for `--from-file -`).
//!   * positional `TEXT`.
//!
//! `--wait` follows the write's lifecycle events on the settlement journal
//! until its attempt settles or halts. `--wait-auto-edges-ms` observes the
//! individual auto-derived edges of the new memory.

mod settlement;

use std::io::Read;
use std::time::Duration;

use brain_db_sdk::error::BrainError;
use brain_db_sdk::transport::BrainStream;
use brain_db_sdk::wire::types::{
    EdgeKindWire, EncodeRequest, EncodeResponse, EventType, SubscribeRequest, SubscriptionEvent,
    SubscriptionFilter,
};
use brain_db_sdk::wire::SourceContext;
use brain_db_sdk::{BrainClient, CallOptions, Subscription};
use tokio::time::Instant;
use uuid::Uuid;

use crate::core::{MemoryId, RequestId};
use crate::parser::{parse_txn_id, EncodeArgs};
use crate::render::{AutoEdgeSummary, AutoEdgesDelta, EncodeRendered, SettlementOutcome};
use crate::session::Session;

use self::settlement::SettlementWatch;
use super::{subscribe::subscription_space, Rendered};

const SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Send an ENCODE using the shell's active transaction and sticky session.
pub async fn run(
    client: &BrainClient,
    session: &mut Session,
    args: EncodeArgs,
) -> Result<Rendered, BrainError> {
    let text = resolve_source_text(&args)?;
    let request_id = parse_request_id(args.request_id.as_deref())?;

    let explicit_txn = match args.txn.as_deref() {
        Some(s) => Some(parse_txn_id(s).map_err(client_side)?),
        None => None,
    };
    let txn = session.effective_txn(explicit_txn);
    let session_id = session.effective_session(args.session);

    // Memory kind, salience, edges, and near-duplicate consolidation are all
    // decided server-side.
    let request = EncodeRequest {
        source_context: args.creator.clone().map(|creator| SourceContext {
            creator: Some(creator),
            ..SourceContext::default()
        }),
        act_as: session.effective_act_as(),
        wait: Default::default(),
        allow_duplicates: false,
        text: text.clone(),
        session_id,
        txn_id: txn,
    };

    let options = match request_id {
        Some(id) => CallOptions {
            idempotency_key: Some(id.to_bytes()),
            ..CallOptions::default()
        },
        None => CallOptions::for_retry(),
    };
    let stream_options = CallOptions::default();
    let plan = WaitPlan {
        settlement: args.wait.then_some(SETTLEMENT_TIMEOUT),
        auto_edges: (args.wait_auto_edges_ms > 0)
            .then(|| Duration::from_millis(u64::from(args.wait_auto_edges_ms))),
    };
    // The feed opens before the write so the write's lifecycle events are
    // delivered from the journal tail that precedes them.
    let mut subscription = if plan.any() && txn.is_none() {
        let subscribe = SubscribeRequest {
            act_as: request.act_as.clone(),
            filter: SubscriptionFilter {
                memory_ids: None,
                session_filter: None,
                kinds: None,
                similar_to: None,
                spaces: Some(vec![subscription_space(
                    request.act_as.as_ref(),
                    client.space_id(),
                )]),
            },
            include_history: false,
            from_cursor: None,
            max_inflight: 64,
        };
        match client.subscribe(&subscribe, &stream_options).await {
            Ok(answer) => Some(answer.value),
            Err(error) => {
                eprintln!("note: could not open the change feed: {error}");
                None
            }
        }
    } else {
        None
    };

    let resp = match client.encode(&request, &options).await {
        Ok(answer) => answer.value,
        Err(error) => {
            if let Some(stream) = subscription.as_mut() {
                if let Err(close_error) = stream.unsubscribe(&stream_options).await {
                    eprintln!("note: could not close the change feed: {close_error}");
                }
            }
            return Err(error);
        }
    };
    session.push_recent_id(MemoryId::from_raw(resp.memory_id));

    let mut rendered = EncodeRendered::new(resp.clone()).with_source(text);
    if plan.any() {
        match (watch_plan(&resp), subscription) {
            (WatchPlan::Skip(reason), stream) => {
                if let Some(mut stream) = stream {
                    stream.unsubscribe(&stream_options).await?;
                }
                eprintln!("note: --wait* has nothing to observe — {reason}.");
            }
            (WatchPlan::Watch, Some(stream)) => {
                let observed = watch_write(stream, &resp, plan, &stream_options).await?;
                if let Some((elapsed_ms, outcome)) = observed.settlement {
                    rendered = rendered.with_settlement(elapsed_ms, outcome);
                }
                if let Some(edges) = observed.auto_edges {
                    rendered = rendered.with_auto_edges_delta(edges);
                }
            }
            (WatchPlan::Watch, None) => {}
        }
    }

    Ok(Box::new(rendered))
}

/// What the caller asked to wait for after the write.
#[derive(Debug, Clone, Copy)]
struct WaitPlan {
    /// The longest wait for the write's attempt to settle or halt.
    settlement: Option<Duration>,
    /// The window in which auto-derived edges are collected.
    auto_edges: Option<Duration>,
}

impl WaitPlan {
    fn any(self) -> bool {
        self.settlement.is_some() || self.auto_edges.is_some()
    }
}

/// What the post-write watch observed.
struct Observed {
    settlement: Option<(u64, SettlementOutcome)>,
    auto_edges: Option<AutoEdgesDelta>,
}

/// Whether watching the post-encode stream can produce anything.
enum WatchPlan {
    Watch,
    Skip(&'static str),
}

/// A dedup hit did no write (no lifecycle, no edges); a txn-buffered write
/// has an LSN of 0 and won't broadcast until commit — waiting on either
/// would only burn the deadline and return nothing.
fn watch_plan(resp: &EncodeResponse) -> WatchPlan {
    if resp.was_deduplicated {
        WatchPlan::Skip("the write was a dedup hit, so no background work runs")
    } else if resp.lsn == 0 {
        WatchPlan::Skip("the write is buffered in a txn until commit")
    } else {
        WatchPlan::Watch
    }
}

/// Read the feed until the write's attempt ends (when `--wait` was given)
/// and the auto-edge window closes (when it was asked for), whichever is
/// later. A settlement wait that reaches its deadline reports `TimedOut`.
async fn watch_write(
    mut subscription: Subscription<BrainStream>,
    resp: &EncodeResponse,
    plan: WaitPlan,
    options: &CallOptions,
) -> Result<Observed, BrainError> {
    let started = Instant::now();
    let settle_by = plan.settlement.map(|limit| started + limit);
    let edges_until = plan.auto_edges.map(|window| started + window);
    let mut watch = SettlementWatch::new(resp.lsn);
    let mut settled_ms = None;
    let mut edges = Vec::new();
    loop {
        let now = Instant::now();
        let settle_open = settle_by.filter(|by| watch.outcome().is_none() && now < *by);
        let edges_open = edges_until.filter(|until| now < *until);
        let Some(deadline) = settle_open.into_iter().chain(edges_open).min() else {
            break;
        };
        match tokio::time::timeout_at(deadline, subscription.next()).await {
            Ok(Some(Ok(event))) => {
                watch.observe(&event);
                if settled_ms.is_none() && watch.outcome().is_some() {
                    settled_ms = Some(elapsed_ms(started));
                }
                if event.memory_id == Some(resp.memory_id) {
                    if let Some(edge) = auto_edge_from_event(&event) {
                        edges.push(edge);
                    }
                }
            }
            Ok(Some(Err(error))) => return Err(error),
            Ok(None) => return Err(BrainError::Protocol("change feed closed early".into())),
            Err(_) => {}
        }
    }
    subscription.unsubscribe(options).await?;
    let settlement = plan.settlement.map(|limit| match watch.outcome() {
        Some(outcome) => (settled_ms.unwrap_or_else(|| elapsed_ms(started)), outcome),
        None => (duration_ms(limit), SettlementOutcome::TimedOut),
    });
    let auto_edges = plan.auto_edges.map(|window| AutoEdgesDelta {
        elapsed_ms: duration_ms(window),
        edges,
    });
    Ok(Observed {
        settlement,
        auto_edges,
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    duration_ms(started.elapsed())
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Pull an auto-derived edge out of an `EdgeAdded` event. Returns `None`
/// for non-edge events and for explicit (non-auto) edges — the watcher
/// only reports the ones the AutoEdgeWorker derived.
fn auto_edge_from_event(event: &SubscriptionEvent) -> Option<AutoEdgeSummary> {
    if event.event_type != EventType::EdgeAdded {
        return None;
    }
    let payload = event.edge_payload.as_ref()?;
    // origin: 0 = EXPLICIT, 1 = AUTO_DERIVED.
    if payload.origin != 1 {
        return None;
    }
    Some(AutoEdgeSummary {
        // Wire ids are 16 big-endian bytes; the render layer wants the
        // u128 form (matches `fmt_id`'s `0x{raw:032x}`).
        target: u128::from_be_bytes(payload.to_id),
        kind: edge_kind_name(payload.edge_kind_byte),
        weight: payload.weight,
    })
}

/// Name an edge kind from its wire byte, falling back to the raw byte
/// for any kind this client doesn't recognise (forward-compat).
fn edge_kind_name(byte: u8) -> String {
    let kind = match byte {
        0 => EdgeKindWire::Caused,
        1 => EdgeKindWire::FollowedBy,
        2 => EdgeKindWire::DerivedFrom,
        3 => EdgeKindWire::SimilarTo,
        4 => EdgeKindWire::Contradicts,
        5 => EdgeKindWire::Supports,
        6 => EdgeKindWire::References,
        7 => EdgeKindWire::PartOf,
        8 => EdgeKindWire::Supersedes,
        other => return format!("kind#{other}"),
    };
    crate::render::render::fmt_edge_kind(kind).to_string()
}

/// Pull text from whichever source the user picked. Errors when no
/// source resolves to a non-empty payload.
fn resolve_source_text(args: &EncodeArgs) -> Result<String, BrainError> {
    if args.from_stdin {
        return read_stdin();
    }
    if let Some(path) = &args.from_file {
        if path == "-" {
            return read_stdin();
        }
        if path.ends_with(".jsonl") {
            return Err(client_side(
                ".jsonl batching is not supported. Encode files line-by-line via the shell \
                 or use --from-stdin with a single payload."
                    .to_string(),
            ));
        }
        return std::fs::read_to_string(path).map_err(|e| client_side(format!("read {path}: {e}")));
    }
    match &args.text {
        Some(t) if !t.is_empty() => Ok(t.clone()),
        _ => Err(client_side(
            "encode requires a TEXT positional or one of --from-file / --from-stdin".to_string(),
        )),
    }
}

fn read_stdin() -> Result<String, BrainError> {
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .map_err(|e| client_side(format!("read stdin: {e}")))?;
    Ok(s)
}

fn parse_request_id(arg: Option<&str>) -> Result<Option<RequestId>, BrainError> {
    let Some(s) = arg else { return Ok(None) };
    let uuid = Uuid::parse_str(s.trim())
        .map_err(|e| client_side(format!("bad --request-id `{s}`: {e}")))?;
    Ok(Some(RequestId(uuid)))
}

/// Wrap a shell-side validation failure as a `BrainError` the dispatch
/// loop renders as a client-side error card. `Protocol` is the closest
/// non-server variant for "the shell rejected your input before the wire".
fn client_side(message: String) -> BrainError {
    BrainError::Protocol(message)
}

#[cfg(test)]
mod tests;
