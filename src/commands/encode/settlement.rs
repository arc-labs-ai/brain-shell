//! One write's settlement, read from its lifecycle events.
//!
//! A write's lifecycle events come from the durable settlement journal and
//! carry the write's LSN. Each attempt ends with exactly one `Settled` or
//! `Halted` event; a `Failed` event alone does not end it, because
//! independent stages may still drain before the attempt halts.

use brain_db_sdk::wire::types::{LifecycleState, SubscriptionEvent, SubscriptionJournalEvent};

use crate::render::SettlementOutcome;

/// Follows one write's lifecycle until its attempt ends.
#[derive(Debug)]
pub struct SettlementWatch {
    write_lsn: u64,
    outcome: Option<SettlementOutcome>,
}

impl SettlementWatch {
    /// Watch the write acknowledged at `write_lsn`.
    #[must_use]
    pub fn new(write_lsn: u64) -> Self {
        Self {
            write_lsn,
            outcome: None,
        }
    }

    /// How the attempt ended, once a terminal event or a journal gap was seen.
    #[must_use]
    pub fn outcome(&self) -> Option<SettlementOutcome> {
        self.outcome
    }

    /// Feed one subscription event. Events of other writes, business events
    /// and `live_lagged` notices are ignored: a `live_lagged` notice reports
    /// lost live business events, and the journal that carries this write's
    /// lifecycle lost nothing. The first terminal outcome is kept.
    pub fn observe(&mut self, event: &SubscriptionEvent) {
        if self.outcome.is_some() {
            return;
        }
        self.outcome = match event.journal.as_deref() {
            Some(SubscriptionJournalEvent::Lifecycle(lifecycle))
                if lifecycle.write_lsn == self.write_lsn =>
            {
                match lifecycle.state {
                    LifecycleState::Settled => Some(SettlementOutcome::Settled),
                    LifecycleState::Halted { stage, cause } => {
                        Some(SettlementOutcome::Halted { stage, cause })
                    }
                    _ => None,
                }
            }
            Some(SubscriptionJournalEvent::Lagged(lagged)) => Some(SettlementOutcome::Lagged {
                first_missed: lagged.first_missed,
                last_missed: lagged.last_missed,
            }),
            Some(
                SubscriptionJournalEvent::Lifecycle(_)
                | SubscriptionJournalEvent::LiveLagged(_)
                | SubscriptionJournalEvent::Superseded(_)
                | SubscriptionJournalEvent::Forgotten(_)
                | SubscriptionJournalEvent::Restored(_),
            )
            | None => None,
        };
    }
}
