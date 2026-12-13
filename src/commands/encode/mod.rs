//! `encode` verb.
//!
//! Source modes (in precedence order — clap enforces mutual exclusivity
//! at parse time):
//!   * `--from-file <path>` (path `-` = stdin).
//!   * `--from-stdin` (shortcut for `--from-file -`).
//!   * positional `TEXT`.
//!
//! `--wait` waits for searchability through the accepted write watermark.
//! `--wait-auto-edges-ms` observes individual auto-derived edges.

use std::io::Read;
use std::time::{Duration, Instant};

use brain_db_sdk::error::{BrainError, WaitSettledError};
use brain_db_sdk::transport::BrainStream;
use brain_db_sdk::wire::types::{
    EdgeKindWire, EncodeRequest, EncodeResponse, EventType, SpaceStatusRequest, StageAuditStatus,
    StageKind, StageOutcome, StagePayload, SubscribeRequest, SubscriptionEvent, SubscriptionFilter,
};
use brain_db_sdk::{BrainClient, CallOptions, Subscription};
use uuid::Uuid;

use crate::core::{MemoryId, RequestId};
use crate::parser::{parse_txn_id, EncodeArgs};
use crate::render::{
    AutoEdgeSummary, AutoEdgesDelta, EncodeRendered, StageKindLabel, StageOutcomeLabel,
    StageResult, StageResultsDelta,
};
use crate::session::Session;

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
        speaker: args.speaker,
        act_as: session.effective_act_as(),
        wait: Default::default(),
        allow_duplicates: false,
        text: text.clone(),
        session_id,
        txn_id: txn,
        occurred_at_unix_nanos: None,
    };

    let options = match request_id {
        Some(id) => CallOptions {
            idempotency_key: Some(id.to_bytes()),
            ..CallOptions::default()
        },
        None => CallOptions::for_retry(),
    };
    let stream_options = CallOptions::default();
    let auto_edge_window = (args.wait_auto_edges_ms > 0 && txn.is_none())
        .then(|| Duration::from_millis(u64::from(args.wait_auto_edges_ms)));
    let mut subscription = if auto_edge_window.is_some() {
        let subscribe = SubscribeRequest {
            act_as: request.act_as.clone(),
            filter: SubscriptionFilter {
                memory_ids: None,
                session_filter: Some(vec![session_id]),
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
                eprintln!("note: could not open the auto-edge stream: {error}");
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
                    eprintln!("note: could not close the auto-edge stream: {close_error}");
                }
            }
            return Err(error);
        }
    };
    session.push_recent_id(MemoryId::from_raw(resp.memory_id));

    let mut rendered = EncodeRendered::new(resp.clone()).with_source(text);
    if args.wait || args.wait_auto_edges_ms > 0 {
        match watch_plan(&resp) {
            WatchPlan::Skip(reason) => {
                if let Some(mut stream) = subscription {
                    stream.unsubscribe(&stream_options).await?;
                }
                eprintln!("note: --wait* has nothing to observe — {reason}.");
            }
            WatchPlan::Watch => {
                let status_request = SpaceStatusRequest {
                    act_as: request.act_as,
                };
                let status = async {
                    if args.wait {
                        Some(
                            client
                                .wait_settled(
                                    &status_request,
                                    &stream_options,
                                    SETTLEMENT_TIMEOUT,
                                    Some(resp.lsn),
                                )
                                .await
                                .map(|answer| answer.value),
                        )
                    } else {
                        None
                    }
                };
                let edges = async {
                    match (subscription, auto_edge_window) {
                        (Some(stream), Some(window)) => {
                            watch_auto_edges(stream, &resp, window, &stream_options)
                                .await
                                .map(Some)
                        }
                        _ => Ok(None),
                    }
                };
                let started = Instant::now();
                let ((settlement, settlement_ms), edge_progress) = tokio::join!(
                    async {
                        let result = status.await;
                        (result, elapsed_ms(started))
                    },
                    edges,
                );
                if let Some(result) = settlement {
                    let result = match result {
                        Err(WaitSettledError::Request(error)) => return Err(error),
                        result => result,
                    };
                    rendered = rendered.with_settlement(settlement_ms, result);
                }
                match edge_progress {
                    Ok(Some((stages, auto_edges))) => {
                        if !stages.results.is_empty() {
                            rendered = rendered.with_stage_results(stages);
                        }
                        rendered = rendered.with_auto_edges_delta(auto_edges);
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("note: auto-edge observation failed: {error}"),
                }
            }
        }
    }

    Ok(Box::new(rendered))
}

/// Whether watching the post-encode stream can produce anything.
enum WatchPlan {
    Watch,
    Skip(&'static str),
}

/// A dedup hit did no write (no stages, no edges); a txn-buffered write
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

/// Observe live diagnostics for the acknowledged memory during the edge window.
async fn watch_auto_edges(
    mut subscription: Subscription<BrainStream>,
    resp: &EncodeResponse,
    window: Duration,
    options: &CallOptions,
) -> Result<(StageResultsDelta, AutoEdgesDelta), BrainError> {
    let started = Instant::now();
    let mut results = Vec::new();
    let mut seen_stages = Vec::new();
    let mut edges = Vec::new();
    loop {
        let remaining = window.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, subscription.next()).await {
            Ok(Some(Ok(event))) if event.memory_id == resp.memory_id => {
                if let Some(kind) = stage_kind_of(&event) {
                    if !seen_stages.contains(&kind) {
                        if let Some(result) = stage_result_from_event(&event) {
                            results.push(result);
                            seen_stages.push(kind);
                        }
                    }
                }
                if let Some(edge) = auto_edge_from_event(&event) {
                    edges.push(edge);
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(error))) => return Err(error),
            Ok(None) => return Err(BrainError::Protocol("auto-edge stream closed early".into())),
            Err(_) => break,
        }
    }
    subscription.unsubscribe(options).await?;
    let elapsed_ms = elapsed_ms(started);
    Ok((
        StageResultsDelta {
            elapsed_ms,
            results,
            timed_out: Vec::new(),
        },
        AutoEdgesDelta { elapsed_ms, edges },
    ))
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The `StageKind` a `StageCompleted` event carries, or `None` if the
/// event isn't a stage completion.
fn stage_kind_of(event: &SubscriptionEvent) -> Option<StageKind> {
    if event.event_type != EventType::StageCompleted {
        return None;
    }
    event.stage_kind
}

/// Map a `StageCompleted` event into the render layer's stage result.
/// Returns `None` for non-stage events.
fn stage_result_from_event(event: &SubscriptionEvent) -> Option<StageResult> {
    let kind = stage_kind_of(event)?;
    let outcome = outcome_label(event.stage_outcome.unwrap_or(StageOutcome::Empty));
    let summary = stage_summary(event, outcome);
    Some(StageResult {
        kind: label_for_kind(kind),
        outcome,
        summary,
    })
}

/// One-line human summary of a stage, derived from its typed payload.
/// The extractor wording mirrors the count phrasing the render layer's
/// `augment_extractor_summary` keys off ("N statements, N relations").
fn stage_summary(event: &SubscriptionEvent, outcome: StageOutcomeLabel) -> String {
    match &event.stage_payload {
        Some(StagePayload::AutoEdge(p)) => edge_summary(p.edges_written, "SimilarTo"),
        Some(StagePayload::TemporalEdge(p)) => edge_summary(p.edges_written, "FollowedBy"),
        Some(StagePayload::Extractor(p)) => {
            let base = format!(
                "{} {}, {} {}, {} {} · {}",
                p.entity_count,
                plural(p.entity_count, "entity", "entities"),
                p.statement_count,
                plural(p.statement_count, "statement", "statements"),
                p.relation_count,
                plural(p.relation_count, "relation", "relations"),
                audit_word(p.audit_status),
            );
            if p.audit_status == StageAuditStatus::Failed && !p.error_message.is_empty() {
                format!("{base} — {}", p.error_message)
            } else {
                base
            }
        }
        // No typed payload: fall back to the outcome word so the row
        // still says something truthful.
        None => match outcome {
            StageOutcomeLabel::Ok => "completed".into(),
            StageOutcomeLabel::Empty => "nothing to add".into(),
            StageOutcomeLabel::Failed => "failed".into(),
        },
    }
}

/// `"N <kind> edges written"` / `"no <kind> edges"` for the two edge
/// stages, matching the phrasing the render tests assert on.
fn edge_summary(count: u32, kind: &str) -> String {
    if count == 0 {
        format!("no {kind} edges (below threshold or zero-vector)")
    } else {
        format!("{count} {kind} {} written", plural(count, "edge", "edges"))
    }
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

/// Render-side label for a wire `StageKind`.
fn label_for_kind(kind: StageKind) -> StageKindLabel {
    match kind {
        StageKind::AutoEdge => StageKindLabel::AutoEdge,
        StageKind::TemporalEdge => StageKindLabel::TemporalEdge,
        StageKind::Extractor => StageKindLabel::Extractor,
    }
}

/// Render-side label for a wire `StageOutcome`.
fn outcome_label(outcome: StageOutcome) -> StageOutcomeLabel {
    match outcome {
        StageOutcome::Ok => StageOutcomeLabel::Ok,
        StageOutcome::Empty => StageOutcomeLabel::Empty,
        StageOutcome::Failed => StageOutcomeLabel::Failed,
    }
}

/// Human word for an extractor audit verdict.
fn audit_word(status: StageAuditStatus) -> &'static str {
    match status {
        StageAuditStatus::Succeeded => "succeeded",
        StageAuditStatus::PartiallyApplied => "partially applied",
        StageAuditStatus::Failed => "failed",
        StageAuditStatus::Skipped => "skipped",
    }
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
        other => return format!("kind#{other}"),
    };
    crate::render::render::fmt_edge_kind(kind).to_string()
}

fn plural(n: u32, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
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
