//! Results on their way to the hub: kept on disk until the hub has them.

use crate::results::to_proto;
use anyhow::{Context, Result};
use prost::Message;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tracing::warn;
use watcher_proto as proto;
use watcher_store::{Record, Spool};

/// Results without a state change wait this long for others, so the hub
/// writes them to its database together.
const WINDOW: Duration = Duration::from_secs(1);
/// Results per message.
const BATCH: usize = 500;
/// A message ends early beyond this size (results can be large); the hub
/// takes up to 16 MiB.
const BATCH_BYTES: usize = 1 << 20;
/// Results sent without waiting for the hub to have stored them. The hub
/// shows and notifies them before it stores them, so while its database is
/// down, monitoring goes on until this many are open.
const MAX_OPEN: u64 = 20_000;

pub struct Outbox {
    spool: Mutex<Spool>,
    /// Something was added or acknowledged.
    changed: Notify,
    /// A state change was added.
    urgent: Notify,
}

impl Outbox {
    pub fn open(dir: &Path, max_bytes: u64) -> Result<Self> {
        let spool = Spool::open(dir, max_bytes)
            .with_context(|| format!("cannot open the buffer for results in {}", dir.display()))?;
        Ok(Outbox {
            spool: Mutex::new(spool),
            changed: Notify::new(),
            urgent: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Spool> {
        self.spool.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Results the hub hasn't stored yet.
    pub fn pending(&self) -> u64 {
        self.lock().pending()
    }

    /// Adds results, with one write to disk.
    pub fn append(&self, records: &[Record]) {
        match self.lock().append(records) {
            Ok(0) => {}
            Ok(dropped) => {
                warn!("the buffer for the hub is full; dropped the {dropped} oldest results")
            }
            Err(err) => warn!("cannot buffer {} results: {err}", records.len()),
        }
        if records
            .iter()
            .any(|r| r.change.is_some() || r.flap.is_some())
        {
            self.urgent.notify_one();
        }
        self.changed.notify_one();
    }

    /// The hub has stored everything up to `seq`.
    pub fn ack(&self, seq: u64) {
        if let Err(err) = self.lock().ack(seq) {
            // They stay buffered, and the hub skips what it has.
            warn!("cannot clean up the buffer for the hub: {err}");
        }
        self.changed.notify_one();
    }

    /// Sends results to the hub until the session ends. `acked` is what the
    /// hub has at its start.
    pub async fn send(&self, acked: u64, tx: &mpsc::Sender<proto::NodeMessage>) -> Result<()> {
        let backlog = {
            let mut spool = self.lock();
            let lost = spool.resume(acked).context("buffer for the hub")?;
            if lost > 0 {
                warn!("the hub is ahead of this node's buffer; {lost} buffered results are lost");
            }
            spool.last()
        };
        let mut sent = acked;
        loop {
            while let Some(results) = self.next(&mut sent, backlog)? {
                let message = proto::NodeMessage {
                    kind: Some(proto::node_message::Kind::Results(results)),
                };
                if tx.send(message).await.is_err() {
                    return Ok(());
                }
            }
            self.changed.notified().await;
            tokio::select! {
                () = tokio::time::sleep(WINDOW) => {}
                () = self.urgent.notified() => {}
            }
        }
    }

    /// The next message after `sent`, which moves on; `None` when there is
    /// nothing to send now.
    fn next(&self, sent: &mut u64, backlog: u64) -> Result<Option<proto::Results>> {
        let spool = self.lock();
        // Full buffers drop old results, also ones not sent yet.
        *sent = (*sent).max(spool.acked());
        if *sent >= spool.last() || *sent - spool.acked() >= MAX_OPEN {
            return Ok(None);
        }
        let batch: Vec<(u64, Record)> = spool
            .read_after(*sent, BATCH)
            .context("buffer for the hub")?;
        let mut records = Vec::with_capacity(batch.len());
        let mut bytes = 0;
        for (seq, record) in &batch {
            let record = to_proto(*seq, record);
            bytes += record.encoded_len();
            *sent = *seq;
            records.push(record);
            if bytes >= BATCH_BYTES {
                break;
            }
        }
        if records.is_empty() {
            // Nothing readable is left.
            *sent = spool.last();
            return Ok(None);
        }
        Ok(Some(proto::Results {
            more: *sent < backlog,
            records,
        }))
    }
}
