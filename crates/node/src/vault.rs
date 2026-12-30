//! The secrets and SSH host keys of this node's checks. The hub sends them;
//! a sealed copy on disk lets the checks run while the hub is away.

use crate::{read, write};
use anyhow::{Result, anyhow};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use tokio::sync::{Notify, mpsc};
use tracing::warn;
use watcher_exec::ssh::{self, BoxFuture, Credential, Kind, PublicKey, Sealer};
use watcher_proto::{self as proto, HostKey, NodeMessage, node_message};

/// Binds the sealed file to its purpose. The `/` keeps it apart from
/// secrets, whose names have none.
const LABEL: &str = "node/vault";

/// Address and port.
type Address = (String, u16);

pub struct Vault {
    path: PathBuf,
    sealer: Sealer,
    inner: Mutex<Inner>,
    /// There is a host key to report.
    news: Notify,
}

#[derive(Default)]
struct Inner {
    secrets: HashMap<String, proto::Secret>,
    /// Host keys pinned on the hub.
    pinned: BTreeMap<Address, String>,
    /// Pinned here on the first connection; the hub doesn't have them yet.
    new: BTreeMap<Address, String>,
    /// Refused, since another key is pinned: for the hub to show. Not kept
    /// on disk, as the next attempt finds them again.
    offered: BTreeMap<Address, String>,
}

impl Vault {
    /// Reads what `path` holds. The key that opens it is in `dir`, created
    /// if there is none.
    pub fn open(dir: &Path, path: PathBuf) -> Result<Self> {
        let sealer = Sealer::open_or_create(dir).map_err(|e| anyhow!(e))?;
        let read = read(&path).and_then(|data| match data {
            Some(data) => {
                let plain = sealer.open_bytes(LABEL, &data)?;
                proto::StoredVault::decode(plain.as_slice()).map_err(|e| e.to_string())
            }
            None => Ok(proto::StoredVault::default()),
        });
        // The hub sends it again, so this only matters while it is away.
        let stored = read.unwrap_or_else(|err| {
            warn!("cannot read the secrets in {}: {err}", path.display());
            proto::StoredVault::default()
        });
        let mut inner = Inner {
            new: by_address(stored.new_host_keys),
            ..Default::default()
        };
        inner.replace(stored.vault.unwrap_or_default());
        Ok(Vault {
            path,
            sealer,
            inner: Mutex::new(inner),
            news: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes over what the hub sent, in place of what it sent before.
    pub fn reload(&self, vault: proto::Vault) {
        let mut inner = self.lock();
        inner.replace(vault);
        self.save(&inner);
    }

    fn save(&self, inner: &Inner) {
        let stored = proto::StoredVault {
            vault: Some(proto::Vault {
                secrets: inner.secrets.values().cloned().collect(),
                host_keys: host_keys(&inner.pinned).collect(),
            }),
            new_host_keys: host_keys(&inner.new).collect(),
        };
        let saved = self
            .sealer
            .seal_bytes(LABEL, &stored.encode_to_vec())
            .map_err(|e| anyhow!(e))
            .and_then(|sealed| write(&self.path, &sealed, true));
        if let Err(err) = saved {
            warn!("{err:#}; after a restart, secrets wait for the hub");
        }
    }

    /// Tells the hub about new and changed host keys, until the session is
    /// gone. Those pinned here are sent once per session; they are done when
    /// the hub sends them back with its own.
    pub async fn report(&self, tx: &mpsc::Sender<NodeMessage>) {
        let mut sent = BTreeSet::new();
        loop {
            let keys: Vec<HostKey> = {
                let mut inner = self.lock();
                let offered = std::mem::take(&mut inner.offered);
                let new = host_keys(&inner.new)
                    .filter(|k| sent.insert((k.address.clone(), k.port, k.key.clone())));
                new.chain(host_keys(&offered)).collect()
            };
            for key in keys {
                let kind = Some(node_message::Kind::HostKey(key));
                if tx.send(NodeMessage { kind }).await.is_err() {
                    return;
                }
            }
            self.news.notified().await;
        }
    }
}

impl Inner {
    fn replace(&mut self, vault: proto::Vault) {
        let secrets = vault.secrets.into_iter();
        self.secrets = secrets.map(|s| (s.name.clone(), s)).collect();
        self.pinned = by_address(vault.host_keys);
        // What the hub says counts, also where this node saw another key.
        self.new.retain(|at, _| !self.pinned.contains_key(at));
    }
}

fn by_address(keys: Vec<HostKey>) -> BTreeMap<Address, String> {
    keys.into_iter()
        .filter_map(|k| Some(((k.address, u16::try_from(k.port).ok()?), k.key)))
        .collect()
}

fn host_keys(keys: &BTreeMap<Address, String>) -> impl Iterator<Item = HostKey> {
    keys.iter().map(|((address, port), key)| HostKey {
        address: address.clone(),
        port: (*port).into(),
        key: key.clone(),
    })
}

impl ssh::Vault for Vault {
    fn credential<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Credential, String>> {
        Box::pin(async move {
            let inner = self.lock();
            let secret = inner
                .secrets
                .get(name)
                .ok_or("the hub hasn't sent it to this node yet")?;
            if !secret.problem.is_empty() {
                return Err(secret.problem.clone());
            }
            let kind = Kind::parse(&secret.kind)
                .ok_or_else(|| format!("this node's Watcher doesn't know {:?}", secret.kind))?;
            Credential::from_bytes(kind, &secret.value)
        })
    }

    fn check_host_key<'a>(
        &'a self,
        address: &'a str,
        port: u16,
        key: &'a PublicKey,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let line = ssh::key_line(key);
            let at = (address.to_string(), port);
            let mut inner = self.lock();
            match inner.pinned.get(&at).or_else(|| inner.new.get(&at)) {
                Some(pinned) if *pinned == line => Ok(()),
                Some(_) => {
                    let fingerprint = ssh::fingerprint(&line).unwrap_or_default();
                    inner.offered.insert(at, line);
                    self.news.notify_one();
                    Err(format!(
                        "host key changed ({fingerprint}); accept on the hub: Configuration → Secrets"
                    ))
                }
                None => {
                    inner.new.insert(at, line);
                    self.save(&inner);
                    self.news.notify_one();
                    Ok(())
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use watcher_exec::ssh::Vault as _;

    fn public(name: &str) -> PublicKey {
        match Credential::generate(name).unwrap() {
            Credential::Key(key) => key.public_key().clone(),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn keeps_secrets_and_host_keys_sealed() {
        let dir = std::env::temp_dir().join(format!("watcher-vault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("vault.pb");
        let open = || Vault::open(&dir, path.clone()).unwrap();

        let vault = open();
        assert!(vault.credential("pw").await.is_err());
        let secret = |name: &str, value: &[u8], problem: &str| proto::Secret {
            name: name.into(),
            kind: "password".into(),
            value: value.into(),
            problem: problem.into(),
        };
        let sent = proto::Vault {
            secrets: vec![
                secret("pw", b"hunter2", ""),
                secret("gone", b"", "no such secret"),
            ],
            host_keys: vec![],
        };
        vault.reload(sent.clone());
        let (a, b) = (public("a"), public("b"));
        vault.check_host_key("db1", 22, &a).await.unwrap();
        let data = std::fs::read(&path).unwrap();
        assert!(!data.windows(7).any(|w| w == b"hunter2"));
        assert!(!format!("{sent:?}").contains("hunter2"));
        assert!(!format!("{sent:?}").contains("104, 117"), "{sent:?}");

        // Everything is there after a restart.
        let vault = open();
        assert!(matches!(
            vault.credential("pw").await,
            Ok(Credential::Password(p)) if p == "hunter2"
        ));
        assert_eq!(
            vault.credential("gone").await.unwrap_err(),
            "no such secret"
        );
        let err = vault.check_host_key("db1", 22, &b).await.unwrap_err();
        assert!(err.contains("host key changed"), "{err}");

        // Both keys are reported: the pinned one and the refused one.
        let (tx, mut rx) = mpsc::channel(8);
        let mut reported = Vec::new();
        tokio::select! {
            () = vault.report(&tx) => unreachable!(),
            () = async {
                for _ in 0..2 {
                    let Some(node_message::Kind::HostKey(k)) = rx.recv().await.unwrap().kind else {
                        panic!("expected a host key");
                    };
                    reported.push(k.key);
                }
            } => {}
        }
        assert_eq!(reported, [ssh::key_line(&a), ssh::key_line(&b)]);

        // Accepted on the hub, then forgotten there.
        let accepted = HostKey {
            address: "db1".into(),
            port: 22,
            key: ssh::key_line(&b),
        };
        vault.reload(proto::Vault {
            host_keys: vec![accepted],
            ..sent.clone()
        });
        vault.check_host_key("db1", 22, &b).await.unwrap();
        assert!(vault.check_host_key("db1", 22, &a).await.is_err());
        vault.reload(sent);
        vault.check_host_key("db1", 22, &a).await.unwrap();

        // Without the key, the file is useless.
        std::fs::remove_file(Sealer::path(&dir)).unwrap();
        assert!(open().credential("pw").await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
