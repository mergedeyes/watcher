//! The last state of every service, kept on disk, so that a node that starts
//! again continues where it stopped: an open problem stays one, instead of
//! being found and notified once more.

use crate::write;
use anyhow::Result;
use prost::Message;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing::warn;
use watcher_core::ServiceState;
use watcher_proto as proto;
use watcher_store::Record;

/// A confirmed change is on disk within this time. If the node is killed
/// before, it finds and notifies the change again.
const CONFIRMED: Duration = Duration::from_secs(1);
/// Otherwise only attempts, times and flap history move on. The file holds
/// all services, so writing it rarely spares SD cards.
const OTHERWISE: Duration = Duration::from_secs(60);

pub struct States {
    path: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    states: HashMap<String, ServiceState>,
    /// `None` when nothing is new since the last write; else whether that
    /// includes a confirmed change.
    dirty: Option<bool>,
    /// The last write.
    saved: Option<Instant>,
}

impl States {
    pub fn load(path: PathBuf) -> Self {
        let read = match std::fs::read(&path) {
            Ok(data) => proto::States::decode(data.as_slice()).map_err(|e| e.to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(proto::States::default()),
            Err(err) => Err(err.to_string()),
        };
        // The hub's states fill in once it is connected.
        let stored = read.unwrap_or_else(|err| {
            warn!("cannot read the states in {}: {err}", path.display());
            proto::States::default()
        });
        States {
            path,
            inner: Mutex::new(Inner {
                states: known(stored.states).collect(),
                dirty: None,
                saved: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn all(&self) -> HashMap<String, ServiceState> {
        self.lock().states.clone()
    }

    /// Takes over the state after each result.
    pub fn update(&self, records: &[Record]) {
        let mut inner = self.lock();
        for r in records {
            inner.states.insert(r.service.clone(), r.state.clone());
            let confirmed = r.change.is_some_and(|c| c.hard) || r.flap.is_some();
            inner.dirty = Some(inner.dirty.unwrap_or(false) || confirmed);
        }
    }

    /// New checks from the hub, with the states it knows: forgets services
    /// that are gone, and returns the hub's states for the scheduler. Of a
    /// state that both have, the newer one counts.
    pub fn reload(&self, config: &mut proto::Config) -> HashMap<String, ServiceState> {
        let ids: HashSet<&str> = config.jobs.iter().map(|j| j.id.as_str()).collect();
        let mut inner = self.lock();
        inner.states.retain(|id, _| ids.contains(id.as_str()));
        let hub: HashMap<String, ServiceState> =
            known(std::mem::take(&mut config.states)).collect();
        for (id, state) in &hub {
            let own = inner.states.get(id);
            if own.is_none_or(|own| own.last_check < state.last_check) {
                inner.states.insert(id.clone(), state.clone());
            }
        }
        inner.dirty = Some(true);
        hub
    }

    /// Writes the file if it is time to.
    pub fn save_if_due(&self) {
        let due = {
            let inner = self.lock();
            let every = match inner.dirty {
                None => return,
                Some(true) => CONFIRMED,
                Some(false) => OTHERWISE,
            };
            inner.saved.is_none_or(|at| at.elapsed() >= every)
        };
        if due {
            self.save();
        }
    }

    pub fn save(&self) {
        let mut inner = self.lock();
        if inner.dirty.is_none() {
            return;
        }
        let states = inner
            .states
            .iter()
            .map(|(service, state)| proto::KnownState {
                service: service.clone(),
                state: Some(state.into()),
            });
        let data = proto::States {
            states: states.collect(),
        }
        .encode_to_vec();
        // Also after a failure, so that a full disk isn't tried all the time.
        inner.saved = Some(Instant::now());
        let written: Result<()> = write(&self.path, &data, true);
        match written {
            Ok(()) => inner.dirty = None,
            Err(err) => warn!("{err:#}; a restart may notify open problems again"),
        }
    }
}

fn known(states: Vec<proto::KnownState>) -> impl Iterator<Item = (String, ServiceState)> {
    states
        .into_iter()
        .filter_map(|s| Some((s.service, s.state?.into())))
}
