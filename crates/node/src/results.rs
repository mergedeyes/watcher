//! Results as the link carries them.

use watcher_core::{Format, MetricResult, State, StateType, Termination};
use watcher_exec::Execution;
use watcher_exec::builtin::proxmox::Guest;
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
        state: Some((&record.state).into()),
        change: record.change.map(|c| proto::StateChange {
            from: c.from.map(state_and_type),
            to: Some(state_and_type(c.to)),
            hard: c.hard,
        }),
        flap: record.flap,
    }
}

/// The output of a check the hub asked for.
pub(crate) fn check_run(id: u64, ran: Execution) -> proto::CheckRun {
    use proto::check_run::Termination as Sent;
    proto::CheckRun {
        id,
        termination: Some(match ran.output.termination {
            Termination::Exited(code) => Sent::Exited(code),
            Termination::Signaled(signal) => Sent::Signaled(signal),
            Termination::TimedOut(after) => {
                Sent::TimedOutMs(u64::try_from(after.as_millis()).unwrap_or(u64::MAX))
            }
            Termination::Failed(why) => Sent::Failed(why),
        }),
        stdout: ran.output.stdout,
        stderr: ran.output.stderr,
        duration_ns: u64::try_from(ran.duration.as_nanos()).unwrap_or(u64::MAX),
    }
}

/// What discovery found, or why it couldn't look.
pub(crate) fn guests(id: u64, found: Result<Vec<Guest>, String>) -> proto::Guests {
    let (guests, problem) = match found {
        Ok(guests) => (guests, String::new()),
        Err(problem) => (Vec::new(), problem),
    };
    let guests = guests.into_iter().map(|g| proto::Guest {
        vmid: g.vmid,
        name: g.name,
        kind: g.kind,
        node: g.node,
        running: g.running,
        address: g.address,
    });
    proto::Guests {
        id,
        guests: guests.collect(),
        problem,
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

fn state_and_type((state, state_type): (State, StateType)) -> proto::StateAndType {
    proto::StateAndType {
        state: state.exit_code(),
        hard: state_type == StateType::Hard,
    }
}
