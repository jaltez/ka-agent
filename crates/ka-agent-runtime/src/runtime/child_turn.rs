//! One child, one prompt: a scout, a dream, a trigger fire and a preflight
//! gate each open a worker of their own, submit once and wait for the
//! answer.

use ka_agent_port::PortEvent;

/// When the wait for a child's single turn may end.
///
/// The engine reports `idle` whenever it has nothing running. That is also
/// the case between a maintenance update handled ahead of the queued prompt
/// (its `kagent` bridge verified after a slow start) and the prompt's own
/// turn; the events then read `… inventory, idle, turn_started, delta,
/// turn_finished, idle`. The first `idle` is the engine settling: the wait
/// ends on the one that follows a turn event. Breaking on the first one
/// read a child that answered as `scout turn ended done`, with no text.
#[derive(Debug, Default)]
pub(super) struct ChildTurn {
    /// A turn event was seen since the last closing `idle`.
    open: bool,
}

impl ChildTurn {
    /// Feed every event as it arrives. `true` on the `idle` that closes the
    /// turn — never on one that precedes every turn event.
    pub(super) fn idle_closes(&mut self, ev: &PortEvent) -> bool {
        if matches!(ev, PortEvent::Idle) {
            return std::mem::take(&mut self.open);
        }
        self.open |= matches!(
            ev,
            PortEvent::TurnStarted
                | PortEvent::DeltaText(_)
                | PortEvent::Ask { .. }
                | PortEvent::TurnFinished { .. }
                | PortEvent::EngineError { .. }
        );
        false
    }
}

#[cfg(test)]
mod tests {
    use super::ChildTurn;
    use ka_agent_port::PortEvent;

    fn closes(gate: &mut ChildTurn, events: &[PortEvent]) -> Vec<bool> {
        events.iter().map(|ev| gate.idle_closes(ev)).collect()
    }

    /// The order a scout child produced under load: the engine settled
    /// between its inventory and the turn it had been given.
    #[test]
    fn an_idle_ahead_of_the_turn_does_not_close_it() {
        let mut gate = ChildTurn::default();
        let events = [
            PortEvent::Idle,
            PortEvent::TurnStarted,
            PortEvent::DeltaText("found it".into()),
            PortEvent::Idle,
        ];
        assert_eq!(closes(&mut gate, &events), [false, false, false, true]);
    }

    /// A turn the engine refuses to run still closes: its error is the
    /// turn event, and the wait ends on the `idle` that follows.
    #[test]
    fn an_engine_error_opens_the_turn() {
        let mut gate = ChildTurn::default();
        let error = PortEvent::EngineError {
            class: "protocol".into(),
            retryable: false,
            message: "mcp kagent: connect timed out".into(),
        };
        assert!(!gate.idle_closes(&error));
        assert!(gate.idle_closes(&PortEvent::Idle));
    }

    #[test]
    fn an_idle_after_an_idle_closes_nothing() {
        let mut gate = ChildTurn::default();
        assert!(!gate.idle_closes(&PortEvent::Idle));
        assert!(!gate.idle_closes(&PortEvent::Idle));
    }
}
