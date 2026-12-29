//! Results from the nodes: checked, handed to the hub's live state and
//! notifications, then stored and acknowledged.

use crate::Hub;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tonic::Status;
use tracing::warn;
use watcher_config::Config;
use watcher_core::{
    CheckResult, FLAP_WINDOW, FlapHistory, Format, Metric, MetricResult, ServiceState, State,
    StateChange, StateType, Threshold, Unit,
};
use watcher_proto as proto;
use watcher_store::{Record, SeriesCache, Store};

/// Results written in one transaction.
const MAX_BATCH: usize = 5_000;
/// Results of a session waiting to be stored. Nodes stop at 20,000 on their
/// own; this protects the hub's memory from one that doesn't.
const MAX_WAITING: usize = 40_000;
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// New results of a node, for live state, notifications and sinks. They are
/// stored separately.
#[derive(Debug)]
pub struct NodeResults {
    pub node: String,
    /// Oldest first; may be empty.
    pub records: Vec<Record>,
    /// More results from before the node connected follow.
    pub more: bool,
}

/// Where the results of nodes go.
pub struct ResultSinks {
    /// Live state, notifications and sinks.
    pub live: mpsc::Sender<NodeResults>,
    /// Database ids by `host/service`, replaced on reload.
    pub ids: watch::Receiver<Arc<HashMap<String, i32>>>,
}

/// The last result of each node that went to live state. A node sends
/// results again that were not stored when its connection dropped; those
/// must not notify twice.
#[derive(Default)]
pub(crate) struct Seen(Mutex<HashMap<String, u64>>);

impl Seen {
    /// Counts results up to `last` as seen, and returns up to where they
    /// were before.
    fn advance(&self, node: &str, last: u64) -> u64 {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = seen.entry(node.to_string()).or_default();
        let before = *entry;
        *entry = before.max(last);
        before
    }
}

/// How `sink_progress` names node `name`.
pub(crate) fn source(name: &str) -> String {
    format!("node/{name}")
}

/// Results to store.
struct Waiting {
    /// Also counts records that were left out.
    last: u64,
    records: Vec<(u64, Record)>,
    _room: OwnedSemaphorePermit,
}

/// The results of one session: [`Intake::receive`] takes them in,
/// [`Intake::store`] writes and acknowledges them. Two parts, so that a slow
/// or unreachable database doesn't hold up live state.
pub(crate) struct Intake<'a> {
    hub: &'a Hub,
    sinks: &'a ResultSinks,
    name: &'a str,
    room: Arc<Semaphore>,
    queue: mpsc::UnboundedSender<Waiting>,
}

/// The other end of [`Intake`], for [`store`].
pub(crate) struct Stored(mpsc::UnboundedReceiver<Waiting>);

impl<'a> Intake<'a> {
    /// `acked` is what the database has of this node.
    pub(crate) fn new(
        hub: &'a Hub,
        sinks: &'a ResultSinks,
        name: &'a str,
        acked: u64,
    ) -> (Self, Stored) {
        hub.seen.advance(name, acked);
        let (queue, waiting) = mpsc::unbounded_channel();
        let intake = Intake {
            hub,
            sinks,
            name,
            room: Arc::new(Semaphore::new(MAX_WAITING)),
            queue,
        };
        (intake, Stored(waiting))
    }

    /// Takes in one message. Fails when the hub is stopping.
    pub(crate) async fn receive(&self, results: proto::Results) -> Result<(), ()> {
        let Some(last) = results.records.iter().map(|r| r.seq).max() else {
            return Ok(());
        };
        let wanted = results.records.len().min(MAX_WAITING) as u32;
        let room = self.room.clone().acquire_many_owned(wanted);
        let room = room.await.map_err(|_| ())?;
        let live = self.sinks.live.reserve().await.map_err(|_| ())?;

        // From here on without waiting: a session that is replaced now must
        // not leave results marked as seen that never went out.
        let config = self.hub.config();
        let mut records = Vec::with_capacity(results.records.len());
        for r in results.records {
            let (seq, service) = (r.seq, r.service.clone());
            match record(&config, self.name, r) {
                Ok(Some(record)) => records.push((seq, record)),
                // Moved to another node or removed.
                Ok(None) => {}
                Err(why) => warn!("node {}: skipped a result of {service}: {why}", self.name),
            }
        }
        let seen = self.hub.seen.advance(self.name, last);
        live.send(NodeResults {
            node: self.name.to_string(),
            records: records
                .iter()
                .filter(|(seq, _)| *seq > seen)
                .map(|(_, r)| r.clone())
                .collect(),
            more: results.more,
        });
        let _ = self.queue.send(Waiting {
            last,
            records,
            _room: room,
        });
        Ok(())
    }
}

/// Stores the results of node `name` and acknowledges them, until the
/// session is gone. What isn't stored then, the node sends again.
pub(crate) async fn store(
    store: &Store,
    sinks: &ResultSinks,
    name: &str,
    mut waiting: Stored,
    tx: &mpsc::Sender<Result<proto::HubMessage, Status>>,
) {
    let source = source(name);
    let mut series = SeriesCache::default();
    while let Some(mut batch) = waiting.0.recv().await {
        let mut rooms = Vec::new();
        while batch.records.len() < MAX_BATCH
            && let Ok(more) = waiting.0.try_recv()
        {
            batch.last = batch.last.max(more.last);
            batch.records.extend(more.records);
            rooms.push(more._room);
        }
        let mut retry = FIRST_RETRY;
        loop {
            let ids = sinks.ids.borrow().clone();
            let written = store
                .write_up_to(&source, batch.last, &batch.records, &ids, &mut series)
                .await;
            let Err(err) = written else { break };
            warn!(
                "storing {} results of node {name} failed, retrying in {retry:?}: {err}",
                batch.records.len()
            );
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(LAST_RETRY);
        }
        let ack = proto::HubMessage {
            kind: Some(proto::hub_message::Kind::Ack(proto::Ack {
                seq: batch.last,
            })),
        };
        if tx.send(Ok(ack)).await.is_err() {
            return;
        }
    }
}

/// A result from node `node`; `None` if the service is not one of the
/// node's. A node reports on its own hosts only, whatever it sends.
fn record(config: &Config, node: &str, r: proto::Record) -> Result<Option<Record>, String> {
    let Some(service) = config.service(&r.service) else {
        return Ok(None);
    };
    if config.host(service).node.as_deref() != Some(node) {
        return Ok(None);
    }
    let format = match r.format {
        // An unknown one is only missing in the display.
        Some(f) => proto::Format::try_from(f).ok().map(|f| match f {
            proto::Format::Auto => Format::Auto,
            proto::Format::Nagios => Format::Nagios,
            proto::Format::KeyValue => Format::KeyValue,
            proto::Format::Json => Format::Json,
        }),
        None => None,
    };
    Ok(Some(Record {
        host_check: config.is_host_check(service),
        service: r.service,
        result: CheckResult {
            // Numbers this version doesn't know become UNKNOWN.
            state: State::from_exit_code(r.result),
            plugin_state: State::from_exit_code(r.plugin_state),
            message: r.message,
            long_output: r.long_output,
            format,
            metrics: r
                .metrics
                .into_iter()
                .map(metric)
                .collect::<Result<_, _>>()?,
        },
        state: state(r.state.ok_or("no state")?),
        change: match r.change {
            Some(c) => Some(StateChange {
                from: c.from.map(state_and_type),
                to: state_and_type(c.to.ok_or("a change without a state")?),
                hard: c.hard,
            }),
            None => None,
        },
        duration: Duration::from_nanos(r.duration_ns),
        flap: r.flap,
    }))
}

fn metric(m: proto::Metric) -> Result<MetricResult, String> {
    let threshold = |t: Option<String>| {
        t.map(|t| Threshold::parse(&t).map_err(|e| format!("metric {}: {e}", m.name)))
            .transpose()
    };
    Ok(MetricResult {
        state: m.state.map(State::from_exit_code),
        perf_warn: threshold(m.perf_warn)?,
        perf_crit: threshold(m.perf_crit)?,
        metric: Metric {
            warn: threshold(m.warn)?,
            crit: threshold(m.crit)?,
            name: m.name,
            value: m.value,
            unit: Unit::parse(&m.unit).0,
            labels: m.labels,
            min: m.min,
            max: m.max,
        },
    })
}

fn state(s: proto::ServiceState) -> ServiceState {
    ServiceState {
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

fn state_and_type(s: proto::StateAndType) -> (State, StateType) {
    (State::from_exit_code(s.state), state_type(s.hard))
}

fn state_type(hard: bool) -> StateType {
    match hard {
        true => StateType::Hard,
        false => StateType::Soft,
    }
}

fn time(ns: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(service: &str) -> proto::Record {
        proto::Record {
            seq: 1,
            service: service.into(),
            result: 99,
            state: Some(proto::ServiceState::default()),
            ..Default::default()
        }
    }

    /// A node at one customer must not be able to report on another's hosts.
    #[test]
    fn nodes_report_on_their_own_hosts_only() {
        let dir = std::env::temp_dir().join(format!("watcher-own-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = r#"
[service.app]
command = "true"

[[host]]
name = "a"
node = "site-a"
services = ["app"]

[[host]]
name = "b"
node = "site-b"
services = ["app"]

[[host]]
name = "central"
services = ["app"]
"#;
        std::fs::write(dir.join("a.toml"), text).unwrap();
        let config = watcher_config::load_dir(&dir).unwrap().config;
        std::fs::remove_dir_all(&dir).unwrap();

        let own = record(&config, "site-a", result("a/app")).unwrap().unwrap();
        // A state from a newer version.
        assert_eq!(own.result.state, State::Unknown);
        for other in ["b/app", "central/app", "a/gone", "nowhere/app"] {
            assert_eq!(
                record(&config, "site-a", result(other)),
                Ok(None),
                "{other}"
            );
        }
        let broken = proto::Record {
            state: None,
            ..result("a/app")
        };
        assert!(record(&config, "site-a", broken).is_err());
    }

    #[test]
    fn results_sent_again_are_seen() {
        let seen = Seen::default();
        assert_eq!(seen.advance("a", 10), 0);
        // A new session starts from what is stored.
        assert_eq!(seen.advance("a", 7), 10);
        assert_eq!(seen.advance("a", 12), 10);
        assert_eq!(seen.advance("b", 1), 0);
    }
}
