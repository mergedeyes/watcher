//! Service states, which go both ways: with results to the hub, and with the
//! checks to a node.

use crate::link;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use watcher_core::{FLAP_WINDOW, FlapHistory, ServiceState, State, StateType};

impl From<&ServiceState> for link::ServiceState {
    fn from(s: &ServiceState) -> Self {
        link::ServiceState {
            state: s.state.exit_code(),
            hard: s.state_type == StateType::Hard,
            attempt: s.attempt,
            last_check_ns: nanos(s.last_check),
            last_change_ns: nanos(s.last_change),
            last_hard_change_ns: nanos(s.last_hard_change),
            history: s.history.bits,
            history_len: s.history.len.into(),
            flapping: s.flapping,
        }
    }
}

impl From<link::ServiceState> for ServiceState {
    fn from(s: link::ServiceState) -> Self {
        ServiceState {
            // Numbers this version doesn't know become UNKNOWN.
            state: State::from_exit_code(s.state),
            state_type: state_type(s.hard),
            attempt: s.attempt.max(1),
            last_check: time(s.last_check_ns),
            last_change: time(s.last_change_ns),
            last_hard_change: time(s.last_hard_change_ns),
            history: FlapHistory {
                // Two bits per state; more don't fit the database's column.
                bits: s.history & ((1 << (2 * FLAP_WINDOW)) - 1),
                len: s.history_len.min(FLAP_WINDOW.into()) as u8,
            },
            flapping: s.flapping,
        }
    }
}

/// The state type `hard` stands for.
pub fn state_type(hard: bool) -> StateType {
    match hard {
        true => StateType::Hard,
        false => StateType::Soft,
    }
}

/// Times before 1970 (a machine without a clock) count as 1970.
fn nanos(t: SystemTime) -> i64 {
    let since = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
}

fn time(ns: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_round_trip() {
        let at = |s| UNIX_EPOCH + Duration::new(s, 123_456_789);
        let state = ServiceState {
            state: State::Critical,
            state_type: StateType::Soft,
            attempt: 2,
            last_check: at(1_800_000_000),
            last_change: at(1_700_000_000),
            last_hard_change: at(1_600_000_000),
            history: FlapHistory {
                bits: 0b10_00_10,
                len: 3,
            },
            flapping: true,
        };
        assert_eq!(ServiceState::from(link::ServiceState::from(&state)), state);
    }
}
