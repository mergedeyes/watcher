//! The node link on the hub: a gRPC server with mutual TLS. Nodes join
//! there with a token, then keep a session open with their certificate.

use crate::Hub;
use crate::node_config::node_config;
use crate::node_results::{Intake, NodeResults, source, store as store_results};
use crate::node_vault;
use crate::nodes::{Answer, Line, NodeLink};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status, Streaming};
use tracing::{info, warn};
use watcher_proto::link_server::{Link, LinkServer};
use watcher_proto::{
    Config, HostKey, HubMessage, JoinReply, JoinRequest, JoinToken, KnownState, NodeMessage,
    Welcome, fingerprint, hub_message, node_message,
};
use watcher_store::Store;

/// How long a node has to say Hello after connecting.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// HTTP/2 pings find connections that died without closing (NAT, power
/// loss) within about a minute.
const KEEPALIVE: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often sessions are checked against the database, so that
/// `watcher node remove` ends a connection, and `last_seen` is updated.
const SWEEP: Duration = Duration::from_secs(60);

/// Nodes send about 1 MiB of results at a time; a single one can be larger.
const MAX_MESSAGE: usize = 16 << 20;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Serves the node link on `listener`. Needs [`Hub::enable_nodes`] and a
/// database.
pub fn serve(hub: Arc<Hub>, listener: std::net::TcpListener) -> Result<JoinHandle<()>, String> {
    let link: &NodeLink = hub
        .link
        .get()
        .ok_or("the node link needs Hub::enable_nodes")?;
    let store = hub.store.clone().ok_or("nodes need a database")?;
    let (chain, key) = link.ca.server_identity()?;
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(chain, key))
        .client_ca_root(Certificate::from_pem(link.ca.cert_pem()))
        // Joining nodes have no certificate yet; sessions check for one.
        .client_auth_optional(true);
    let listener = listener
        .set_nonblocking(true)
        .and_then(|()| tokio::net::TcpListener::from_std(listener))
        .map_err(|e| format!("node link: {e}"))?;
    let server = Server::builder()
        .tls_config(tls)
        .map_err(|e| format!("node link TLS: {e}"))?
        .http2_keepalive_interval(Some(KEEPALIVE))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .add_service(
            LinkServer::new(Service {
                hub: hub.clone(),
                store: store.clone(),
            })
            .max_decoding_message_size(MAX_MESSAGE),
        );
    let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
    tokio::spawn(sweep(hub, store));
    Ok(tokio::spawn(async move {
        if let Err(err) = server.serve_with_incoming(incoming).await {
            warn!("node link stopped: {err}");
        }
    }))
}

/// Ends sessions of nodes removed outside this process, and updates
/// `last_seen` of the connected ones.
async fn sweep(hub: Arc<Hub>, store: Arc<Store>) {
    let mut every = tokio::time::interval(SWEEP);
    every.tick().await;
    loop {
        every.tick().await;
        let nodes = match store.nodes().await {
            Ok(nodes) => nodes,
            Err(err) => {
                warn!("cannot check the connected nodes: {err}");
                continue;
            }
        };
        let valid: HashMap<String, String> = nodes
            .into_iter()
            .filter_map(|n| Some((n.name, n.cert_fp?)))
            .collect();
        // The sessions log their end themselves.
        hub.nodes.close_revoked(&valid);
        let connected = hub.nodes.connected();
        let names: Vec<&str> = connected.keys().map(String::as_str).collect();
        if let Err(err) = store.nodes_seen(&names).await {
            warn!("cannot record when nodes were last seen: {err}");
        }
    }
}

struct Service {
    hub: Arc<Hub>,
    store: Arc<Store>,
}

fn internal(err: watcher_store::Error) -> Status {
    warn!("node link: {err}");
    Status::internal("the hub cannot reach its database")
}

/// `host` or `host:port` of a peer, for logs.
fn peer(addr: Option<SocketAddr>) -> String {
    addr.map_or("an unknown address".into(), |a| a.to_string())
}

/// Takes in the node's messages until it goes.
async fn receive(
    inbound: &mut Streaming<NodeMessage>,
    intake: &Intake<'_>,
    line: &Line,
    host_keys: &mpsc::UnboundedSender<HostKey>,
) {
    while let Ok(Some(message)) = inbound.message().await {
        match message.kind {
            Some(node_message::Kind::Results(results)) => {
                if intake.receive(results).await.is_err() {
                    return;
                }
            }
            Some(node_message::Kind::CheckRun(run)) => line.answered(run.id, Answer::Run(run)),
            Some(node_message::Kind::Guests(found)) => {
                line.answered(found.id, Answer::Guests(found));
            }
            Some(node_message::Kind::HostKey(key)) => {
                let _ = host_keys.send(key);
            }
            // A newer node may send more than this version knows.
            Some(node_message::Kind::Hello(_)) | None => {}
        }
    }
}

/// The command line stores secrets and host keys without telling the server,
/// so nodes that use some get changes within this time.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
/// Sooner when the database didn't answer.
const RETRY: Duration = Duration::from_secs(5);

/// Sends node `name` its checks, which of them are off, and the secrets and
/// host keys they need, now and whenever they change, until the session is
/// gone.
async fn send_updates(hub: &Hub, name: &str, tx: &mpsc::Sender<Result<HubMessage, Status>>) {
    // Subscribed before the first read, so no change is missed.
    let mut changed = hub.nodes_changed.subscribe();
    let send = async |kind| tx.send(Ok(HubMessage { kind: Some(kind) })).await.is_ok();
    let store = hub.ssh.get().and_then(|access| access.vault.as_ref());
    let mut config = hub.config();
    let mut checks = node_config(&config, name);
    let (mut paused, mut vault, mut sent) = (None, None, None);
    loop {
        // The checks come last, so that a new one that is off never runs,
        // and one that logs in to its host can.
        let pause = hub.node_pause(name);
        if paused.as_ref() != Some(&pause) {
            if !send(hub_message::Kind::Pause(pause.clone())).await {
                return;
            }
            paused = Some(pause);
        }
        let mut again = LOOK_AGAIN;
        if let Some(store) = store {
            match node_vault::vault(store, &config, name, &checks.jobs).await {
                Ok(new) if vault.as_ref() == Some(&new) => {}
                Ok(new) => {
                    if !send(hub_message::Kind::Vault(new.clone())).await {
                        return;
                    }
                    vault = Some(new);
                }
                Err(err) => {
                    warn!("cannot read the secrets for node {name}: {err}");
                    again = RETRY;
                }
            }
        }
        if sent.as_ref() != Some(&checks) {
            info!("sending node {name} its {} checks", checks.jobs.len());
            let states = hub.node_states(|node| node == name).into_iter();
            let states = states.map(|(service, state)| KnownState {
                service,
                state: Some((&state).into()),
            });
            let message = Config {
                states: states.collect(),
                ..checks.clone()
            };
            if !send(hub_message::Kind::Config(message)).await {
                return;
            }
            sent = Some(checks.clone());
        }
        if let Ok(Err(_)) = tokio::time::timeout(again, changed.changed()).await {
            return;
        }
        // Mostly only flags changed; then the checks are the same.
        let current = hub.config();
        if !Arc::ptr_eq(&current, &config) {
            checks = node_config(&current, name);
            config = current;
        }
    }
}

type HubStream = Pin<Box<dyn Stream<Item = Result<HubMessage, Status>> + Send>>;

#[tonic::async_trait]
impl Link for Service {
    async fn join(&self, request: Request<JoinRequest>) -> Result<Response<JoinReply>, Status> {
        let from = peer(request.remote_addr());
        let request = request.into_inner();
        let hash = JoinToken::hash(&request.token);
        let refused = || {
            warn!("refused a node joining from {from}: unknown, used or expired join token");
            Status::permission_denied(
                "the join token is unknown, used or expired; get a new one on the hub",
            )
        };
        let Some(name) = self.store.node_for_token(&hash).await.map_err(internal)? else {
            return Err(refused());
        };
        let ca = &self.hub.link.get().expect("serve checked it").ca;
        let cert = ca
            .sign_node(&name, &request.csr)
            .map_err(Status::invalid_argument)?;
        // The token is used up here; a second join with it fails.
        if !self
            .store
            .join_node(&name, &hash, &cert.fingerprint)
            .await
            .map_err(internal)?
        {
            return Err(refused());
        }
        // A node that joins again: its old certificate no longer works.
        self.hub.nodes.close(&name, "the node joined again");
        info!(
            "node {name} joined from {from} (version {})",
            request.version
        );
        Ok(Response::new(JoinReply {
            name,
            certificate: cert.pem,
            ca: ca.cert_pem().to_string(),
        }))
    }

    type SessionStream = HubStream;

    async fn session(
        &self,
        request: Request<Streaming<NodeMessage>>,
    ) -> Result<Response<HubStream>, Status> {
        let address = request.remote_addr();
        let cert_fp = request
            .peer_certs()
            .and_then(|certs| certs.first().map(|c| fingerprint(c)))
            .ok_or_else(|| Status::unauthenticated("no node certificate; join the hub first"))?;
        let Some(name) = self.store.node_by_cert(&cert_fp).await.map_err(internal)? else {
            warn!(
                "refused a node from {}: its certificate is no longer valid",
                peer(address)
            );
            return Err(Status::permission_denied(
                "this node's certificate is no longer valid: it was removed on the hub, \
                 or joined again elsewhere; join it again",
            ));
        };
        let mut inbound = request.into_inner();
        let hello = match tokio::time::timeout(HELLO_TIMEOUT, inbound.message()).await {
            Ok(Ok(Some(NodeMessage {
                kind: Some(node_message::Kind::Hello(hello)),
            }))) => hello,
            _ => return Err(Status::invalid_argument("expected Hello first")),
        };
        let ip = address.map(|a| a.ip().to_string());
        self.store
            .node_connected(&name, &hello.version, &hello.hostname, ip.as_deref())
            .await
            .map_err(internal)?;
        let acked = self
            .store
            .progress(&source(&name))
            .await
            .map_err(internal)?;

        let (tx, rx) = mpsc::channel(16);
        let welcome = HubMessage {
            kind: Some(hub_message::Kind::Welcome(Welcome {
                name: name.clone(),
                version: VERSION.into(),
                acked,
            })),
        };
        let _ = tx.send(Ok(welcome)).await;
        let line = Line::new(tx.clone());
        let (id, closed) = self.hub.nodes.open(&name, &cert_fp, line.clone());
        info!(
            "node {name} connected from {} (version {}, host {})",
            peer(address),
            hello.version,
            hello.hostname
        );
        let (hub, store) = (self.hub.clone(), self.store.clone());
        tokio::spawn(async move {
            let results = &hub.link.get().expect("serve checked it").results;
            let (intake, waiting) = Intake::new(&hub, results, &name, acked);
            let (keys_tx, keys) = mpsc::unbounded_channel();
            // The session lasts until the node goes or the hub ends it.
            let why = tokio::select! {
                why = closed => why.ok(),
                () = receive(&mut inbound, &intake, &line, &keys_tx) => None,
                () = store_results(&store, results, &name, waiting, &tx) => None,
                () = send_updates(&hub, &name, &tx) => None,
                () = node_vault::store_host_keys(&hub, &name, keys) => None,
            };
            // Whatever it still had to send comes later: notify what is
            // known now.
            let end = NodeResults {
                node: name.clone(),
                records: Vec::new(),
                more: false,
            };
            let _ = results.live.send(end).await;
            match why {
                Some(why) => {
                    info!("closed the connection of node {name}: {why}");
                    let _ = tx.send(Err(Status::aborted(why))).await;
                }
                None => info!("node {name} disconnected"),
            }
            hub.nodes.ended(&name, id);
            if let Err(err) = store.nodes_seen(&[&name]).await {
                warn!("cannot record when node {name} was last seen: {err}");
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}
