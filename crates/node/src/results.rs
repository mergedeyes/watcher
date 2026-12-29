//! Results as the link carries them.

use std::time::{SystemTime, UNIX_EPOCH};
use watcher_core::{Format, MetricResult, ServiceState, State, StateType};
use watcher_proto as proto;
use watcher_store::Record;

/// `record` with its sequence number. Whether the service is a host check
/// is left out: the hub knows that from its configuration.
pub fn to_proto(seq: u64, record: &Record) -> proto::Record {
    let r = &record.result;
    proto::Record {
        seq,
        service: record.service.clone(),
        duration_ns: u64::try_from(record.duration.as_nanos()).unwrap_or(u64::MAX),
        result: r.state.exit_code(),
        plugin_state: r.plugin_state.exit_code(),
        message: r.message.clone(),
        long_output: r.long_output.clone(),
        format: r.format.map(|f| {
            match f {
                Format::Auto => proto::Format::Auto,
                Format::Nagios => proto::Format::Nagios,
                Format::KeyValue => proto::Format::KeyValue,
                Format::Json => proto::Format::Json,
            }
            .into()
        }),
        metrics: r.metrics.iter().map(metric).collect(),
        state: Some(state(&record.state)),
        change: record.change.map(|c| proto::StateChange {
            from: c.from.map(state_and_type),
            to: Some(state_and_type(c.to)),
            hard: c.hard,
        }),
        flap: record.flap,
    }
}

fn metric(m: &MetricResult) -> proto::Metric {
    let text = |t: &Option<watcher_core::Threshold>| t.as_ref().map(ToString::to_string);
    proto::Metric {
        name: m.metric.name.clone(),
        value: m.metric.value,
        unit: m.metric.unit.symbol().into(),
        labels: m.metric.labels.clone(),
        warn: text(&m.metric.warn),
        crit: text(&m.metric.crit),
        min: m.metric.min,
        max: m.metric.max,
        state: m.state.map(State::exit_code),
        perf_warn: text(&m.perf_warn),
        perf_crit: text(&m.perf_crit),
    }
}

fn state(s: &ServiceState) -> proto::ServiceState {
    proto::ServiceState {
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

fn state_and_type((state, state_type): (State, StateType)) -> proto::StateAndType {
    proto::StateAndType {
        state: state.exit_code(),
        hard: state_type == StateType::Hard,
    }
}

/// Times before 1970 (a machine without a clock) count as 1970.
fn nanos(t: SystemTime) -> i64 {
    let since = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
}
