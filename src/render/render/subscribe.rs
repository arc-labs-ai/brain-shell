//! SUBSCRIBE event renderer — one event at a time.
//!
//! The streaming loop is the caller's job (brain-shell's subscribe
//! command holds the wire connection). This renderer just renders
//! one event into a single row; the caller can either append it to a
//! running table or print one row per event in tail-f style.

use std::io::{self, Write};

use brain_db_sdk::wire::types::{
    ForgetMode, LifecycleFailureCause, LifecycleObligation, LifecycleStage, LifecycleState,
    SubscriptionCursor, SubscriptionEvent, SubscriptionJournalEvent,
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
            SubscriptionJournalEvent::LiveLagged(event) => (
                String::new(),
                "LiveLagged",
                format!(
                    "cursor {} · missed live events {}",
                    cursor_text(event.cursor),
                    event.missed,
                ),
            ),
            SubscriptionJournalEvent::Superseded(event) => (
                String::new(),
                "Superseded",
                format!(
                    "cursor {} · {} superseded by {}",
                    cursor_text(event.cursor),
                    fmt_short_id(event.memory_id),
                    fmt_short_id(event.superseded_by),
                ),
            ),
            SubscriptionJournalEvent::Forgotten(event) => (
                String::new(),
                "Forgotten",
                format!(
                    "cursor {} · {} forgotten ({})",
                    cursor_text(event.cursor),
                    fmt_short_id(event.memory_id),
                    forget_mode_str(event.mode),
                ),
            ),
            SubscriptionJournalEvent::Restored(event) => (
                String::new(),
                "Restored",
                format!(
                    "cursor {} · {} restored",
                    cursor_text(event.cursor),
                    fmt_short_id(event.memory_id),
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
    let memory = e.memory_id.map(fmt_short_id).unwrap_or_default();
    table.add_row(vec![
        Cell::new(e.lsn),
        Cell::new(format!("{:?}", e.event_type)),
        Cell::new(theme.paint(Token::MemoryId, &memory, policy)),
        Cell::new(e.session_id),
        Cell::new(fmt_kind(e.kind)),
        Cell::new(e.text.clone()),
    ]);
}

fn event_to_json(e: &SubscriptionEvent) -> Value {
    if let Some(journal) = e.journal.as_deref() {
        return match journal {
            SubscriptionJournalEvent::Lifecycle(event) => json!({
                "event_type": "Lifecycle",
                "cursor": cursor_json(event.cursor),
                "memory_id": event.memory_id.map(fmt_id),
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
            SubscriptionJournalEvent::LiveLagged(event) => json!({
                "event_type": "LiveLagged",
                "cursor": cursor_json(event.cursor),
                "missed": event.missed,
            }),
            SubscriptionJournalEvent::Superseded(event) => json!({
                "event_type": "Superseded",
                "cursor": cursor_json(event.cursor),
                "memory_id": fmt_id(event.memory_id),
                "superseded_by": fmt_id(event.superseded_by),
            }),
            SubscriptionJournalEvent::Forgotten(event) => json!({
                "event_type": "Forgotten",
                "cursor": cursor_json(event.cursor),
                "memory_id": fmt_id(event.memory_id),
                "mode": forget_mode_str(event.mode),
            }),
            SubscriptionJournalEvent::Restored(event) => json!({
                "event_type": "Restored",
                "cursor": cursor_json(event.cursor),
                "memory_id": fmt_id(event.memory_id),
            }),
        };
    }
    let mut out = json!({
        "lsn": e.lsn,
        "event_type": format!("{:?}", e.event_type),
        "memory_id": e.memory_id.map(fmt_id),
        "session_id": e.session_id,
        "kind": fmt_kind(e.kind),
        "salience": e.salience,
        "timestamp_unix_nanos": e.timestamp_unix_nanos,
        "text": e.text,
    });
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
        LifecycleState::Completed {
            obligation, count, ..
        } => {
            format!("completed {} · count {count}", obligation_text(obligation))
        }
        LifecycleState::Skipped { obligation } => {
            format!("skipped {}", obligation_text(obligation))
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
        LifecycleState::Halted { stage, cause } => {
            format!("halted at {} ({})", stage_label(stage), cause_label(cause))
        }
        LifecycleState::HistoryChanged { ordinal } => {
            format!("history changed · ordinal {ordinal}")
        }
    }
}

fn forget_mode_str(mode: ForgetMode) -> &'static str {
    match mode {
        ForgetMode::Soft => "soft",
        ForgetMode::Hard => "hard",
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
        LifecycleStage::Embedding => "embedding",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::format::OutputFormat;
    use crate::render::theme::Theme;
    use crate::render::TermPolicy;
    use brain_db_sdk::wire::types::{
        EventType, LaggedEvent, LifecycleEvent, LiveLaggedEvent, MemoryKindWire, WireMemoryId,
    };

    const MEMORY: WireMemoryId = 1;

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
            memory_id: Some(MEMORY),
            session_id: 7,
            text: text.into(),
            kind: MemoryKindWire::Episodic,
            salience: 0.5,
            timestamp_unix_nanos: 0,
            lsn: 42,
            graph_payload: None,
            edge_payload: None,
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
    fn a_live_feed_loss_notice_renders_its_cursor_and_missed_count() {
        let notice = SubscriptionEventRendered(SubscriptionEvent {
            event_type: EventType::Lagged,
            memory_id: None,
            journal: Some(Box::new(SubscriptionJournalEvent::LiveLagged(
                LiveLaggedEvent {
                    cursor: SubscriptionCursor {
                        generation: [0xAB; 16],
                        position: 9_007_199_254_740_993,
                    },
                    missed: 7,
                },
            ))),
            ..event("")
        });
        assert_eq!(
            notice.render_json(&ctx()),
            json!({
                "event_type": "LiveLagged",
                "cursor": {
                    "generation": "abababab-abab-abab-abab-abababababab",
                    "position": 9_007_199_254_740_993_u64,
                },
                "missed": 7,
            })
        );
        let mut ctx = ctx();
        ctx.policy.width = 200;
        let mut buf = Vec::new();
        notice.render_table(&ctx, &mut buf).expect("render");
        let table = String::from_utf8(buf).expect("utf8");
        assert!(table.contains("LiveLagged"));
        assert!(table.contains(
            "cursor abababab-abab-abab-abab-abababababab:9007199254740993 · missed live events 7"
        ));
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
                            memory_id: Some(MEMORY),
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
