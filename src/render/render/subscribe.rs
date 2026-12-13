//! SUBSCRIBE event renderer — one event at a time.
//!
//! The streaming loop is the caller's job (brain-shell's subscribe
//! command holds the wire connection). This renderer just renders
//! one event into a single row; the caller can either append it to a
//! running table or print one row per event in tail-f style.

use std::io::{self, Write};

use brain_db_sdk::wire::types::{
    EventType, LifecycleFailureCause, LifecycleObligation, LifecycleStage, LifecycleState,
    StageAuditStatus, StageExtractorPayload, StageKind, StagePayload, SubscriptionCursor,
    SubscriptionEvent, SubscriptionJournalEvent,
};
use comfy_table::Cell;
use serde_json::{json, Value};

use crate::render::render::{fmt_id, fmt_kind, fmt_short_id};
use crate::render::table::build_table;
use crate::render::theme::Token;
use crate::render::{Render, RenderCtx};

/// Newtype around `SubscriptionEvent` for [`Render`] dispatch.
///
/// Renders a single-row table; collections live in a tiny
/// [`SubscriptionEventList`] wrapper so a batch dump (e.g. after a
/// `subscribe --collect N`) prints as one table.
pub struct SubscriptionEventRendered(pub SubscriptionEvent);

/// Optional batch wrapper. Renders a multi-row table.
pub struct SubscriptionEventList {
    pub events: Vec<SubscriptionEvent>,
    pub final_cursor: Option<SubscriptionCursor>,
}

pub fn cursor_text(cursor: SubscriptionCursor) -> String {
    format!(
        "{}:{}",
        uuid::Uuid::from_bytes(cursor.generation),
        cursor.position
    )
}

pub fn cursor_json(cursor: SubscriptionCursor) -> Value {
    json!({
        "generation": uuid::Uuid::from_bytes(cursor.generation).to_string(),
        "position": cursor.position,
    })
}

impl Render for SubscriptionEventRendered {
    fn render_table(&self, ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
        let mut table = build_table(ctx.policy);
        push_header(&mut table, ctx);
        push_event_row(&mut table, ctx, &self.0);
        writeln!(w, "{table}")
    }

    fn render_json(&self, _ctx: &RenderCtx) -> Value {
        event_to_json(&self.0)
    }
}

impl Render for SubscriptionEventList {
    fn render_table(&self, ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
        let mut table = build_table(ctx.policy);
        push_header(&mut table, ctx);
        for e in &self.events {
            push_event_row(&mut table, ctx, e);
        }
        writeln!(w, "{table}")?;
        if let Some(cursor) = self.final_cursor {
            writeln!(w, "final cursor {}", cursor_text(cursor))?;
        }
        Ok(())
    }

    fn render_json(&self, _ctx: &RenderCtx) -> Value {
        json!({
            "events": self.events.iter().map(event_to_json).collect::<Vec<_>>(),
            "final_cursor": self.final_cursor.map(cursor_json),
        })
    }
}

fn push_header(table: &mut comfy_table::Table, ctx: &RenderCtx) {
    let (theme, policy) = (&ctx.theme, ctx.policy);
    table.set_header(vec![
        Cell::new(theme.paint(Token::Label, "lsn", policy)),
        Cell::new(theme.paint(Token::Label, "type", policy)),
        Cell::new(theme.paint(Token::Label, "id", policy)),
        Cell::new(theme.paint(Token::Label, "sess", policy)),
        Cell::new(theme.paint(Token::Label, "kind", policy)),
        Cell::new(theme.paint(Token::Label, "text", policy)),
    ]);
}

fn push_event_row(table: &mut comfy_table::Table, ctx: &RenderCtx, e: &SubscriptionEvent) {
    let (theme, policy) = (&ctx.theme, ctx.policy);
    if let Some(journal) = e.journal.as_deref() {
        let (lsn, kind, detail) = match journal {
            SubscriptionJournalEvent::Lifecycle(event) => (
                event.write_lsn.to_string(),
                "Lifecycle",
                format!(
                    "cursor {} · member {} · attempt {} · {}",
                    cursor_text(event.cursor),
                    event.member,
                    event.attempt,
                    lifecycle_summary(event.state),
                ),
            ),
            SubscriptionJournalEvent::Lagged(event) => (
                String::new(),
                "Lagged",
                format!(
                    "cursor {} · missed positions {}–{}",
                    cursor_text(event.cursor),
                    event.first_missed,
                    event.last_missed,
                ),
            ),
        };
        table.add_row(vec![
            Cell::new(lsn),
            Cell::new(kind),
            Cell::new(""),
            Cell::new(""),
            Cell::new(""),
            Cell::new(detail),
        ]);
        return;
    }
    let text = if matches!(e.event_type, EventType::StageCompleted) {
        stage_completed_summary(e).unwrap_or_else(|| e.text.clone())
    } else {
        e.text.clone()
    };
    table.add_row(vec![
        Cell::new(e.lsn),
        Cell::new(format!("{:?}", e.event_type)),
        Cell::new(theme.paint(Token::MemoryId, &fmt_short_id(e.memory_id), policy)),
        Cell::new(e.session_id),
        Cell::new(fmt_kind(e.kind)),
        Cell::new(text),
    ]);
}

fn event_to_json(e: &SubscriptionEvent) -> Value {
    if let Some(journal) = e.journal.as_deref() {
        return match journal {
            SubscriptionJournalEvent::Lifecycle(event) => json!({
                "event_type": "Lifecycle",
                "cursor": cursor_json(event.cursor),
                "write_lsn": event.write_lsn,
                "member": event.member,
                "attempt": event.attempt,
                "lifecycle": event.state,
            }),
            SubscriptionJournalEvent::Lagged(event) => json!({
                "event_type": "Lagged",
                "cursor": cursor_json(event.cursor),
                "first_missed": event.first_missed,
                "last_missed": event.last_missed,
            }),
        };
    }
    let mut out = json!({
        "lsn": e.lsn,
        "event_type": format!("{:?}", e.event_type),
        "memory_id": fmt_id(e.memory_id),
        "session_id": e.session_id,
        "kind": fmt_kind(e.kind),
        "salience": e.salience,
        "timestamp_unix_nanos": e.timestamp_unix_nanos,
        "text": e.text,
    });
    if let Some(map) = out.as_object_mut() {
        if let Some(kind) = e.stage_kind {
            map.insert("stage_kind".into(), json!(stage_kind_str(kind)));
        }
        if let Some(payload) = stage_extractor_payload(e) {
            map.insert("entity_count".into(), json!(payload.entity_count));
            map.insert("statement_count".into(), json!(payload.statement_count));
            map.insert("relation_count".into(), json!(payload.relation_count));
            map.insert(
                "audit_status".into(),
                json!(audit_status_str(payload.audit_status)),
            );
        }
    }
    // EdgeAdded / EdgeRemoved / EdgeSuperseded events carry an
    // edge_payload side-channel — surface it in the JSON so spaces
    // driving on the change feed can filter on origin (AUTO_DERIVED
    // vs EXPLICIT) and inspect the (from, to, kind, weight) tuple
    // without a second RPC.
    if let Some(ep) = e.edge_payload.as_ref() {
        if let Some(map) = out.as_object_mut() {
            map.insert(
                "edge_payload".into(),
                json!({
                    "from_kind": ep.from_kind,
                    "from_id": fmt_id_from_bytes(&ep.from_id),
                    "to_kind": ep.to_kind,
                    "to_id": fmt_id_from_bytes(&ep.to_id),
                    "edge_kind_tag": ep.edge_kind_tag,
                    "edge_kind_byte": ep.edge_kind_byte,
                    "relation_type_id": ep.relation_type_id,
                    "weight": ep.weight,
                    "relation_id": ep.relation_id.map(|b| fmt_id_from_bytes(&b)),
                    "superseded_relation_id": ep
                        .superseded_relation_id
                        .map(|b| fmt_id_from_bytes(&b)),
                    "origin": ep.origin,
                }),
            );
        }
    }
    out
}

fn lifecycle_summary(state: LifecycleState) -> String {
    match state {
        LifecycleState::Accepted => "accepted".into(),
        LifecycleState::RepairStarted => "repair started".into(),
        LifecycleState::Queued { obligation } => format!("queued {}", obligation_text(obligation)),
        LifecycleState::Started { obligation } => {
            format!("started {}", obligation_text(obligation))
        }
        LifecycleState::Retrying { obligation } => {
            format!("retrying {}", obligation_text(obligation))
        }
        LifecycleState::Completed { obligation, count } => {
            format!("completed {} · count {count}", obligation_text(obligation))
        }
        LifecycleState::Replaced {
            obligation,
            replacement,
        } => {
            format!(
                "replaced {} with {}",
                obligation_text(obligation),
                obligation_text(replacement)
            )
        }
        LifecycleState::Failed { stage, cause } => {
            format!("failed at {} ({})", stage_label(stage), cause_label(cause))
        }
        LifecycleState::Settled => "settled".into(),
    }
}

fn obligation_text(obligation: LifecycleObligation) -> String {
    format!(
        "{} · item {} · token {}",
        stage_label(obligation.stage),
        uuid::Uuid::from_bytes(obligation.item),
        obligation.token,
    )
}

pub fn stage_label(stage: LifecycleStage) -> &'static str {
    match stage {
        LifecycleStage::Extraction => "extraction",
        LifecycleStage::EntityResolution => "entity resolution",
        LifecycleStage::StatementIndexing => "statement indexing",
        LifecycleStage::LexicalPublication => "lexical publication",
        LifecycleStage::StatementVectors => "statement vectors",
        LifecycleStage::AutoEdges => "auto edges",
        LifecycleStage::TemporalEdges => "temporal edges",
    }
}

pub fn cause_label(cause: LifecycleFailureCause) -> &'static str {
    match cause {
        LifecycleFailureCause::PermanentProviderFailure => "permanent provider failure",
        LifecycleFailureCause::RetryExhausted => "retries exhausted",
        LifecycleFailureCause::PublicationFailed => "publication failed",
        LifecycleFailureCause::InvalidData => "invalid data",
    }
}

/// Format a 16-byte id (memory id, entity id, relation id) as the
/// canonical `0x` + 32-hex form used everywhere else in the JSON
/// envelope. Mirrors `fmt_id` but takes raw bytes rather than the
/// `u128`-packed memory_id type.
fn fmt_id_from_bytes(b: &[u8; 16]) -> String {
    let mut s = String::with_capacity(34);
    s.push_str("0x");
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

/// Format a `StageCompleted` event's stage_payload as a short text
/// summary for table rendering. Returns `None` if the event isn't
/// a `StageCompleted` carrying a recognised stage payload.
fn stage_completed_summary(e: &SubscriptionEvent) -> Option<String> {
    let kind = e.stage_kind?;
    match e.stage_payload.as_ref()? {
        StagePayload::Extractor(p) => Some(format!(
            "extractor: {} entities, {} statements, {} relations ({})",
            p.entity_count,
            p.statement_count,
            p.relation_count,
            audit_status_str(p.audit_status),
        )),
        StagePayload::AutoEdge(p) => Some(format!("auto_edge: {} edges written", p.edges_written)),
        StagePayload::TemporalEdge(p) => {
            Some(format!("temporal_edge: {} edges written", p.edges_written))
        }
        // Unknown stage kind: fall back to the kind name only.
        #[allow(unreachable_patterns)]
        _ => Some(format!("{kind:?}: (no payload)")),
    }
}

fn stage_extractor_payload(e: &SubscriptionEvent) -> Option<&StageExtractorPayload> {
    match e.stage_payload.as_ref()? {
        StagePayload::Extractor(p) => Some(p),
        _ => None,
    }
}

fn stage_kind_str(k: StageKind) -> &'static str {
    match k {
        StageKind::AutoEdge => "auto_edge",
        StageKind::TemporalEdge => "temporal_edge",
        StageKind::Extractor => "extractor",
    }
}

fn audit_status_str(s: StageAuditStatus) -> &'static str {
    match s {
        StageAuditStatus::Succeeded => "succeeded",
        StageAuditStatus::PartiallyApplied => "partially_applied",
        StageAuditStatus::Failed => "failed",
        StageAuditStatus::Skipped => "skipped",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::format::OutputFormat;
    use crate::render::theme::Theme;
    use crate::render::TermPolicy;
    use brain_db_sdk::wire::types::{EventType, LaggedEvent, LifecycleEvent, MemoryKindWire};

    fn ctx() -> RenderCtx {
        RenderCtx {
            policy: TermPolicy::plain(),
            theme: Theme::default(),
            format: OutputFormat::Table,
        }
    }

    fn event(text: &str) -> SubscriptionEvent {
        SubscriptionEvent {
            event_type: EventType::Encoded,
            memory_id: 1,
            session_id: 7,
            text: text.into(),
            kind: MemoryKindWire::Episodic,
            salience: 0.5,
            timestamp_unix_nanos: 0,
            lsn: 42,
            graph_payload: None,
            edge_payload: None,
            stage_kind: None,
            stage_outcome: None,
            stage_payload: None,
            journal: None,
        }
    }

    #[test]
    fn single_event_renders_table() {
        let r = SubscriptionEventRendered(event("hello"));
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).expect("render");
        let s = String::from_utf8(buf).expect("utf8");
        assert!(s.contains("42"));
        assert!(s.contains("Encoded"));
        assert!(s.contains("hello"));
    }

    #[test]
    fn stage_completed_extractor_renders_counts_and_status() {
        use brain_db_sdk::wire::types::{
            StageAuditStatus, StageExtractorPayload, StageKind, StageOutcome, StagePayload,
        };

        let ev = SubscriptionEvent {
            event_type: EventType::StageCompleted,
            memory_id: 17,
            session_id: 0,
            text: String::new(),
            kind: MemoryKindWire::Episodic,
            salience: 0.0,
            timestamp_unix_nanos: 0,
            lsn: 99,
            graph_payload: None,
            edge_payload: None,
            stage_kind: Some(StageKind::Extractor),
            stage_outcome: Some(StageOutcome::Ok),
            stage_payload: Some(StagePayload::Extractor(StageExtractorPayload {
                entity_count: 3,
                statement_count: 5,
                relation_count: 2,
                dropped_count: 0,
                contradiction_count: 0,
                undeclared_entity_count: 0,
                has_active_schema: false,
                audit_status: StageAuditStatus::Succeeded,
                error_message: String::new(),
            })),
            journal: None,
        };

        let r = SubscriptionEventRendered(ev);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).expect("render");
        let s = String::from_utf8(buf).expect("utf8");
        assert!(s.contains("StageCompleted"), "rendered: {s}");
        assert!(s.contains("extractor"), "rendered: {s}");
        assert!(s.contains("entities") && s.contains('3'), "rendered: {s}");
        assert!(s.contains("statements") && s.contains('5'), "rendered: {s}");
        assert!(s.contains("relations") && s.contains('2'), "rendered: {s}");
        assert!(s.contains("succeeded"), "rendered: {s}");

        let json = r.render_json(&ctx());
        assert_eq!(json["stage_kind"], "extractor");
        assert_eq!(json["entity_count"], 3);
        assert_eq!(json["statement_count"], 5);
        assert_eq!(json["relation_count"], 2);
        assert_eq!(json["audit_status"], "succeeded");
    }

    #[test]
    fn settlement_subscription_renders_lag_cursor_and_terminal_failure() {
        let generation = [0xAB; 16];
        let cursor = SubscriptionCursor {
            generation,
            position: 9_007_199_254_740_993,
        };
        let final_cursor = SubscriptionCursor {
            position: cursor.position + 2,
            ..cursor
        };
        let output = SubscriptionEventList {
            events: vec![
                SubscriptionEvent {
                    event_type: EventType::Lagged,
                    journal: Some(Box::new(SubscriptionJournalEvent::Lagged(LaggedEvent {
                        cursor,
                        first_missed: cursor.position - 1,
                        last_missed: cursor.position,
                    }))),
                    ..event("")
                },
                SubscriptionEvent {
                    event_type: EventType::Lifecycle,
                    journal: Some(Box::new(SubscriptionJournalEvent::Lifecycle(
                        LifecycleEvent {
                            cursor: final_cursor,
                            write_lsn: 42,
                            member: 2,
                            attempt: 1,
                            state: LifecycleState::Failed {
                                stage: LifecycleStage::LexicalPublication,
                                cause: LifecycleFailureCause::PublicationFailed,
                            },
                        },
                    ))),
                    ..event("")
                },
            ],
            final_cursor: Some(final_cursor),
        };
        let mut ctx = ctx();
        ctx.policy.width = 200;
        let json = output.render_json(&ctx);
        assert_eq!(
            json["events"][0],
            json!({
                "event_type": "Lagged",
                "cursor": {
                    "generation": "abababab-abab-abab-abab-abababababab",
                    "position": 9_007_199_254_740_993_u64,
                },
                "first_missed": 9_007_199_254_740_992_u64,
                "last_missed": 9_007_199_254_740_993_u64,
            })
        );
        assert_eq!(json["events"][1]["event_type"], "Lifecycle");
        assert_eq!(
            json["events"][1]["lifecycle"],
            json!({ "state": "failed", "stage": 3, "cause": 2 })
        );
        assert_eq!(json["events"][1]["cursor"], json["final_cursor"]);
        assert_eq!(
            json["final_cursor"],
            json!({
                "generation": "abababab-abab-abab-abab-abababababab",
                "position": 9_007_199_254_740_995_u64,
            })
        );

        let mut buf = Vec::new();
        output.render_table(&ctx, &mut buf).expect("render");
        let table = String::from_utf8(buf).expect("utf8");
        assert!(table.contains("missed positions 9007199254740992–9007199254740993"));
        assert!(table.contains("failed at lexical publication (publication failed)"));
        assert!(
            table.ends_with("final cursor abababab-abab-abab-abab-abababababab:9007199254740995\n")
        );
    }

    #[test]
    fn batch_renders_one_row_per_event() {
        let r = SubscriptionEventList {
            events: vec![event("a"), event("b")],
            final_cursor: None,
        };
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).expect("render");
        let s = String::from_utf8(buf).expect("utf8");
        assert!(s.contains("a") && s.contains("b"));
    }
}
