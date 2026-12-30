//! What a node needs to log in to its hosts: the secrets its checks use, and
//! the host keys pinned for it. A node gets no others.

use crate::Hub;
use crate::node_config::node_of;
use crate::ssh::{StoreVault, remote};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};
use watcher_config::Config;
use watcher_exec::ssh;
use watcher_proto as proto;
use watcher_proto::job::Command;

/// Before a host key that couldn't be stored is tried again.
const RETRY: Duration = Duration::from_secs(5);

/// The secrets that `jobs` name, and those of discoveries on `node`.
fn secrets<'a>(config: &'a Config, node: &str, jobs: &'a [proto::Job]) -> BTreeSet<&'a str> {
    let discoveries = config.discoveries.iter();
    let mut names: BTreeSet<&str> = discoveries
        .filter(|d| d.node.as_deref() == Some(node))
        .map(|d| d.connection.secret.as_str())
        .collect();
    for job in jobs {
        if let Some(remote) = &job.remote {
            names.insert(remote.secret.as_str());
        }
        if let Some(Command::Builtin(b)) = &job.command
            && let Some(proxmox) = &b.proxmox
        {
            names.insert(proxmox.secret.as_str());
        }
    }
    names
}

/// The vault for `node`, which runs `jobs`; fails when the database does.
/// A secret that is missing or can't be read goes along with the reason, so
/// that the check says the same as it would on the hub.
pub(crate) async fn vault(
    vault: &StoreVault,
    config: &Config,
    node: &str,
    jobs: &[proto::Job],
) -> watcher_store::Result<proto::Vault> {
    let mut found = Vec::new();
    for name in secrets(config, node, jobs) {
        let row = vault.store().secret(name).await?;
        let credential = vault.unseal(name, row);
        let read = credential.and_then(|c| Ok((c.kind(), c.to_bytes()?)));
        let secret = proto::Secret {
            name: name.into(),
            ..Default::default()
        };
        found.push(match read {
            Ok((kind, value)) => proto::Secret {
                kind: kind.as_str().into(),
                value,
                ..secret
            },
            Err(problem) => proto::Secret { problem, ..secret },
        });
    }
    let keys = vault.store().host_keys().await?;
    let keys = keys.into_iter().filter(|k| k.node.as_deref() == Some(node));
    Ok(proto::Vault {
        secrets: found,
        host_keys: keys
            .map(|k| proto::HostKey {
                address: k.address,
                port: k.port.into(),
                key: k.key,
            })
            .collect(),
    })
}

/// Whether a check on `node` logs in at `address:port`.
fn connects(config: &Config, node: &str, address: &str, port: u16) -> bool {
    config
        .services
        .iter()
        .filter(|s| node_of(config, s) == Some(node))
        .filter_map(|s| remote(config, s))
        .any(|r| r.target.port == port && r.target.address == address)
}

/// Stores the host keys that `node` saw, until its session is gone: a first
/// one is pinned, another one waits to be accepted.
pub(crate) async fn store_host_keys(
    hub: &Hub,
    node: &str,
    mut seen: mpsc::UnboundedReceiver<proto::HostKey>,
) {
    while let Some(key) = seen.recv().await {
        let Some(vault) = hub.ssh.get().and_then(|a| a.vault.as_ref()) else {
            continue;
        };
        let port = u16::try_from(key.port).unwrap_or_default();
        let known = connects(&hub.config(), node, &key.address, port);
        // As the hub would write it: a node could send anything.
        let Some(line) = ssh::parse_key_line(&key.key).filter(|_| known) else {
            continue;
        };
        let store = vault.store();
        while let Err(err) = store
            .check_host_key(Some(node), &key.address, port, &line)
            .await
        {
            warn!("cannot store a host key from node {node}: {err}");
            tokio::time::sleep(RETRY).await;
        }
        info!("node {node} sent the host key of {}", key.address);
        // The node gets the pinned keys back.
        hub.nodes_changed.send_replace(());
    }
    // The session lasts as long as its other parts.
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_nodes_checks_use() {
        let dir = std::env::temp_dir().join(format!("watcher-node-vault-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = r#"
[service.load]
command = "check_load"
run_on = "host"

[service.local]
command = "true"

[[host]]
name = "a"
address = "192.0.2.1"
node = "site-a"
ssh = { user = "monitor", secret = "key-a", port = 2222 }
host_check = false
services = ["load"]

[[host]]
name = "unused"
address = "192.0.2.2"
node = "site-a"
ssh = { user = "monitor", secret = "key-unused" }
host_check = false
services = ["local"]

[[host]]
name = "pve"
address = "192.0.2.3"
node = "site-a"
proxmox = { secret = "token-a" }
host_check = false
services = ["proxmox-node"]

[[host]]
name = "pve-discovery"
address = "192.0.2.6"
node = "site-a"
proxmox = { secret = "token-discovery", discover = true }
host_check = false

[[host]]
name = "central"
address = "192.0.2.4"
ssh = { user = "monitor", secret = "key-hub" }
host_check = false
services = ["load"]

[[host]]
name = "b"
address = "192.0.2.5"
node = "site-b"
ssh = { user = "monitor", secret = "key-b" }
host_check = false
services = ["load"]
"#;
        std::fs::write(dir.join("a.toml"), text).unwrap();
        let loaded = watcher_config::load_dir(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        let config = loaded.unwrap_or_else(|e| panic!("{e:?}")).config;

        let jobs = crate::node_config::node_config(&config, "site-a").jobs;
        assert_eq!(
            secrets(&config, "site-a", &jobs),
            BTreeSet::from(["key-a", "token-a", "token-discovery"])
        );

        // Host keys count only for where the node logs in.
        assert!(connects(&config, "site-a", "192.0.2.1", 2222));
        assert!(!connects(&config, "site-a", "192.0.2.1", 22));
        assert!(!connects(&config, "site-a", "192.0.2.4", 22));
        assert!(!connects(&config, "site-a", "192.0.2.5", 22));
    }
}
