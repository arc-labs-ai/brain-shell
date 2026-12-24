use super::*;
use brain_db_sdk::wire::types::{
    EdgeEventPayload, LaggedEvent, LifecycleEvent, LifecycleFailureCause, LifecycleStage,
    LifecycleState, LiveLaggedEvent, MemoryKindWire, SubscriptionCursor, SubscriptionJournalEvent,
};

const WRITE_LSN: u64 = 11;

fn base_event(event_type: EventType, memory_id: u128) -> SubscriptionEvent {
    SubscriptionEvent {
        event_type,
        memory_id: Some(memory_id),
        session_id: 0,
        text: String::new(),
        kind: MemoryKindWire::Episodic,
        salience: 0.0,
        timestamp_unix_nanos: 0,
        lsn: 1,
        graph_payload: None,
        edge_payload: None,
        journal: None,
    }
}

fn cursor(position: u64) -> SubscriptionCursor {
    SubscriptionCursor {
        generation: [1; 16],
        position,
    }
}

fn lifecycle(write_lsn: u64, state: LifecycleState) -> SubscriptionEvent {
    SubscriptionEvent {
        journal: Some(Box::new(SubscriptionJournalEvent::Lifecycle(
            LifecycleEvent {
                cursor: cursor(write_lsn),
                memory_id: None,
                write_lsn,
                member: 0,
                attempt: 0,
                state,
            },
        ))),
        ..base_event(EventType::Lifecycle, 7)
    }
}

#[test]
fn the_wait_ends_when_the_writes_attempt_settles() {
    let mut watch = SettlementWatch::new(WRITE_LSN);
    watch.observe(&lifecycle(WRITE_LSN, LifecycleState::Accepted));
    watch.observe(&base_event(EventType::Encoded, 7));
    assert_eq!(watch.outcome(), None);
    watch.observe(&lifecycle(WRITE_LSN, LifecycleState::Settled));
    assert_eq!(watch.outcome(), Some(SettlementOutcome::Settled));
}

#[test]
fn another_writes_terminal_event_does_not_end_the_wait() {
    let mut watch = SettlementWatch::new(WRITE_LSN);
    watch.observe(&lifecycle(WRITE_LSN + 1, LifecycleState::Settled));
    assert_eq!(watch.outcome(), None);
}

#[test]
fn a_stage_failure_waits_for_the_attempt_to_halt() {
    let failure = (
        LifecycleStage::Extraction,
        LifecycleFailureCause::RetryExhausted,
    );
    let mut watch = SettlementWatch::new(WRITE_LSN);
    watch.observe(&lifecycle(
        WRITE_LSN,
        LifecycleState::Failed {
            stage: failure.0,
            cause: failure.1,
        },
    ));
    assert_eq!(
        watch.outcome(),
        None,
        "independent stages may still drain after a failure"
    );
    watch.observe(&lifecycle(
        WRITE_LSN,
        LifecycleState::Halted {
            stage: failure.0,
            cause: failure.1,
        },
    ));
    assert_eq!(
        watch.outcome(),
        Some(SettlementOutcome::Halted {
            stage: failure.0,
            cause: failure.1,
        })
    );
}

#[test]
fn a_journal_gap_before_the_terminal_event_is_reported() {
    let mut watch = SettlementWatch::new(WRITE_LSN);
    watch.observe(&SubscriptionEvent {
        journal: Some(Box::new(SubscriptionJournalEvent::Lagged(LaggedEvent {
            cursor: cursor(9),
            first_missed: 4,
            last_missed: 9,
        }))),
        ..base_event(EventType::Lagged, 7)
    });
    assert_eq!(
        watch.outcome(),
        Some(SettlementOutcome::Lagged {
            first_missed: 4,
            last_missed: 9,
        })
    );
}

#[test]
fn a_live_feed_loss_notice_neither_ends_the_wait_nor_reports_a_journal_gap() {
    let mut watch = SettlementWatch::new(WRITE_LSN);
    watch.observe(&SubscriptionEvent {
        memory_id: None,
        journal: Some(Box::new(SubscriptionJournalEvent::LiveLagged(
            LiveLaggedEvent {
                cursor: cursor(9),
                missed: 3,
            },
        ))),
        ..base_event(EventType::Lagged, 7)
    });
    assert_eq!(watch.outcome(), None);
    watch.observe(&lifecycle(WRITE_LSN, LifecycleState::Settled));
    assert_eq!(watch.outcome(), Some(SettlementOutcome::Settled));
}

#[test]
fn the_first_terminal_outcome_is_kept() {
    let mut watch = SettlementWatch::new(WRITE_LSN);
    watch.observe(&lifecycle(WRITE_LSN, LifecycleState::Settled));
    watch.observe(&lifecycle(
        WRITE_LSN,
        LifecycleState::Halted {
            stage: LifecycleStage::Embedding,
            cause: LifecycleFailureCause::InvalidData,
        },
    ));
    assert_eq!(watch.outcome(), Some(SettlementOutcome::Settled));
}

#[test]
fn auto_derived_edge_is_collected_explicit_is_not() {
    let mut ev = base_event(EventType::EdgeAdded, 7);
    // 42 as a 16-byte big-endian id → u128 42 after conversion.
    let mut to_id = [0u8; 16];
    to_id[15] = 42;
    ev.edge_payload = Some(EdgeEventPayload {
        from_kind: 0,
        from_id: [0u8; 16],
        to_kind: 0,
        to_id,
        edge_kind_tag: 0,
        edge_kind_byte: 3, // SimilarTo
        relation_type_id: None,
        weight: 0.87,
        relation_id: None,
        superseded_relation_id: None,
        origin: 1, // AUTO_DERIVED
    });
    let edge = auto_edge_from_event(&ev).expect("auto edge");
    assert_eq!(edge.target, 42);
    assert_eq!(edge.kind, "SimilarTo");
    assert!((edge.weight - 0.87).abs() < 1e-6);

    // Same event, but explicit origin → not collected.
    if let Some(p) = ev.edge_payload.as_mut() {
        p.origin = 0;
    }
    assert!(auto_edge_from_event(&ev).is_none());
}

#[test]
fn unknown_edge_kind_byte_falls_back_to_raw() {
    assert_eq!(edge_kind_name(3), "SimilarTo");
    assert_eq!(edge_kind_name(99), "kind#99");
}
