//! The node: joins a hub once, then keeps a session with it open over
//! mutual TLS, and connects again whenever the link drops. It runs the
//! checks the hub sends it, also while the link is down.
//!
//! Its key and certificates live in `data_dir/node/`. They are read again
//! for every connection, so joining again takes effect without a restart.
//! The last checks from the hub are kept there too, so that a node that
//! starts while the hub is unreachable still runs them, and so are the
//! states of the services. Results wait in `spool/` until the hub has
//! stored them.

mod jobs;
mod outbox;
mod results;
mod states;
mod tls;
mod vault;

pub use jobs::jobs;
pub use results::to_proto;

use anyhow::{Context, Result, anyhow, bail};
use hyper_util::rt::TokioIo;
use outbox::Outbox;
use prost::Message;
use rcgen::{CertificateParams, KeyPair};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use states::States;
use std::convert::Infallible;
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Code, Status, Streaming};
use tracing::{info, warn};
use vault::Vault;
use watcher_exec::run_with;
use watcher_exec::scheduler::{Control, Event, schedule};
use watcher_exec::ssh::{self, Pool};
use watcher_proto::link_client::LinkClient;
use watcher_proto::{
    Config, FindGuests, HUB_NAME, Hello, HubMessage, JoinRequest, JoinToken, NodeMessage, Pause,
    RunCheck, fingerprint, hub_address, hub_message, hub_url, node_message,
};
use watcher_store::Record;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The node's files, below `data_dir`.
const DIR: &str = "node";
const KEY: &str = "key.pem";
const CERT: &str = "cert.pem";
const CA: &str = "ca.pem";
/// The last [`Config`] from the hub, encoded.
const CONFIG: &str = "config.pb";
/// The last state of every service.
const STATES: &str = "states.pb";
/// The last [`Pause`] from the hub, encoded.
const PAUSE: &str = "pause.pb";
/// The last [`Vault`](watcher_proto::Vault) from the hub, encrypted.
const VAULT: &str = "vault.pb";
/// Results the hub doesn't have yet.
const SPOOL: &str = "spool";
/// Disk space for them, the same as a sink's default. Beyond it, the oldest
/// are dropped.
const MAX_SPOOL: u64 = 1 << 30;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// HTTP/2 pings find connections that died without closing (NAT, power
/// loss) within about a minute.
const KEEPALIVE: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);
/// Waits between connection attempts: doubling from the first to the last.
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// How long each request of a discovery may take, as on the hub.
const API_WAIT: Duration = Duration::from_secs(15);

/// How a node runs.
pub struct Settings {
    pub data_dir: PathBuf,
    /// Shown on the hub.
    pub hostname: String,
    /// `PATH` for checks: this machine's check directories and PATH.
    pub path: Arc<OsStr>,
    /// Checks running at the same time.
    pub max_concurrent: usize,
}

/// Where the node keeps its key and certificates.
pub fn files_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR)
}

/// Whether this machine has joined a hub (has a certificate).
pub fn joined(data_dir: &Path) -> bool {
    files_dir(data_dir).join(CERT).exists()
}

/// A connection to the hub at `host:port`, with TLS from `tls`.
async fn channel(host: &str, port: u16, tls: Arc<rustls::ClientConfig>) -> Result<Channel> {
    // `http`, since the connector below does TLS itself; tonic refuses
    // `https` without its own TLS settings.
    let uri = format!("http://{}", &hub_url(host, port)["https://".len()..]);
    let endpoint = Endpoint::from_shared(uri)?
        .connect_timeout(CONNECT_TIMEOUT)
        .http2_keep_alive_interval(KEEPALIVE)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true);
    let host = host.to_string();
    let connector = tower::service_fn(move |_: Uri| {
        let (host, tls) = (host.clone(), tls.clone());
        async move {
            let tcp = TcpStream::connect((host.as_str(), port)).await?;
            tcp.set_nodelay(true)?;
            // The hub's certificate is for HUB_NAME, whatever address
            // reaches it.
            let name = ServerName::try_from(HUB_NAME).expect("a valid name");
            let stream = TlsConnector::from(tls).connect(name, tcp).await?;
            Ok::<_, std::io::Error>(TokioIo::new(stream))
        }
    });
    endpoint
        .connect_with_connector(connector)
        .await
        .map_err(|err| {
            // tonic and hyper wrap the cause and repeat it; say it once.
            let mut cause: &dyn std::error::Error = &err;
            while let Some(source) = cause.source() {
                cause = source;
            }
            anyhow!("{cause}")
        })
}

/// What the hub's refusal means for this node.
fn refused(status: Status) -> anyhow::Error {
    match status.code() {
        Code::PermissionDenied | Code::Unauthenticated => {
            anyhow!("the hub refused this node: {}", status.message())
        }
        _ => anyhow!("{}", status.message()),
    }
}

/// Why a session that was under way ended.
fn ended(status: Status, url: &str) -> anyhow::Error {
    match status.code() {
        Code::Aborted => anyhow!("the hub ended the connection: {}", status.message()),
        Code::PermissionDenied | Code::Unauthenticated => refused(status),
        _ => anyhow!(
            "lost the connection to the hub at {url} ({})",
            status.message()
        ),
    }
}

/// The node's name on the hub, once it has joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    pub name: String,
    /// The machine had joined before; that certificate was replaced.
    pub replaced: bool,
}

/// Joins the hub at `url` with `token`: makes a key, has the hub sign a
/// certificate for it, and keeps both and the hub's CA in `data_dir/node/`.
pub async fn join(url: &str, token: &JoinToken, data_dir: &Path) -> Result<Joined> {
    let (host, port) = hub_address(url).map_err(|e| anyhow!(e))?;
    let key = KeyPair::generate()?;
    let csr = CertificateParams::default().serialize_request(&key)?;
    let channel = channel(&host, port, tls::join(&token.ca)?)
        .await
        .with_context(|| format!("cannot connect to the hub at {}", hub_url(&host, port)))?;
    let reply = LinkClient::new(channel)
        .join(JoinRequest {
            token: token.secret.clone(),
            csr: csr.der().to_vec(),
            version: VERSION.into(),
        })
        .await
        .map_err(refused)?
        .into_inner();
    let ca = CertificateDer::from_pem_slice(reply.ca.as_bytes()).context("the hub's CA")?;
    if fingerprint(&ca) != token.ca {
        bail!("the hub sent a CA other than the one the join token names");
    }
    CertificateDer::from_pem_slice(reply.certificate.as_bytes())
        .context("the node certificate from the hub")?;

    let dir = files_dir(data_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let replaced = joined(data_dir);
    // Checks and states from an earlier hub or name are not this node's.
    for name in [CONFIG, STATES, PAUSE, VAULT] {
        match std::fs::remove_file(dir.join(name)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                return Err(err)
                    .with_context(|| format!("cannot remove {}", dir.join(name).display()));
            }
            _ => {}
        }
    }
    // The certificate goes last: it is what marks the node as joined.
    write(&dir.join(KEY), key.serialize_pem().as_bytes(), true)?;
    write(&dir.join(CA), reply.ca.as_bytes(), false)?;
    write(&dir.join(CERT), reply.certificate.as_bytes(), false)?;
    Ok(Joined {
        name: reply.name,
        replaced,
    })
}

/// Writes `data` to `path` through a temporary file; with `private`,
/// readable by the owner only.
fn write(path: &Path, data: &[u8], private: bool) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    if private {
        options.mode(0o600);
    }
    options
        .open(&tmp)
        .and_then(|mut f| f.write_all(data))
        .and_then(|()| std::fs::rename(&tmp, path))
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The contents of `path`; `None` if there is no such file.
fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// A message from the hub kept in file `name`; empty if there is none.
fn stored<M: Message + Default>(data_dir: &Path, name: &str) -> M {
    let path = files_dir(data_dir).join(name);
    let message = read(&path).and_then(|data| match data {
        Some(data) => M::decode(data.as_slice()).map_err(|e| e.to_string()),
        None => Ok(M::default()),
    });
    // The hub sends it again, so this only matters while it is away.
    message.unwrap_or_else(|err| {
        warn!("cannot read {}: {err}", path.display());
        M::default()
    })
}

/// Keeps a message from the hub in file `name` for the next start.
fn keep_message(data_dir: &Path, name: &str, message: &impl Message) {
    let path = files_dir(data_dir).join(name);
    // Commands may hold passwords, so only the owner reads it.
    if let Err(err) = write(&path, &message.encode_to_vec(), true) {
        warn!("{err:#}; a restart needs the hub");
    }
}

fn pause(p: Pause) -> Control {
    Control::Pause {
        all: p.all,
        ids: p.services.into_iter().collect(),
    }
}

/// A running node.
struct Node<'a> {
    settings: &'a Settings,
    control: mpsc::Sender<Control>,
    outbox: Outbox,
    states: States,
    vault: Arc<Vault>,
    pool: Arc<Pool>,
}

impl Node<'_> {
    async fn control(&self, control: Control) -> Result<()> {
        let sent = self.control.send(control).await;
        sent.map_err(|_| anyhow!("the scheduler is not running"))
    }

    /// Runs a check once for the hub, beside the schedule. The answer goes
    /// nowhere if the session has ended by then.
    fn run_check(&self, run: RunCheck, tx: &mpsc::Sender<NodeMessage>) {
        let Some(job) = run.job else { return };
        let job = jobs::job(job, &self.settings.path);
        info!("running {} once for the hub", job.id);
        let (pool, tx) = (self.pool.clone(), tx.clone());
        tokio::spawn(async move {
            let Some(command) = &job.command else { return };
            let ran = match &job.remote {
                Some(remote) => ssh::run(&pool, remote, command, &job.options).await,
                None => run_with(command, &job.options, Some(&pool)).await,
            };
            let run = results::check_run(run.id, ran);
            let kind = Some(node_message::Kind::CheckRun(run));
            let _ = tx.send(NodeMessage { kind }).await;
        });
    }

    /// Asks a Proxmox VE API for its guests, for the hub's discovery.
    fn find_guests(&self, find: FindGuests, tx: &mpsc::Sender<NodeMessage>) {
        let (pool, tx) = (self.pool.clone(), tx.clone());
        tokio::spawn(async move {
            let id = find.id;
            let found = match jobs::connection(find) {
                Ok(api) => api.guests(&pool, API_WAIT).await,
                Err(why) => Err(why),
            };
            let kind = Some(node_message::Kind::Guests(results::guests(id, found)));
            let _ = tx.send(NodeMessage { kind }).await;
        });
    }
}

/// The TLS settings for a session, from the files of `join`.
fn session_tls(data_dir: &Path) -> Result<Arc<rustls::ClientConfig>> {
    let dir = files_dir(data_dir);
    if !joined(data_dir) {
        bail!(
            "this machine has not joined a hub yet (no {}); run: watcher node join <hub> --token <token>",
            dir.join(CERT).display()
        );
    }
    let path = |name: &str| dir.join(name);
    let ca = CertificateDer::from_pem_file(path(CA))
        .with_context(|| format!("cannot read {}", path(CA).display()))?;
    let cert = CertificateDer::from_pem_file(path(CERT))
        .with_context(|| format!("cannot read {}", path(CERT).display()))?;
    let key = PrivateKeyDer::from_pem_file(path(KEY))
        .with_context(|| format!("cannot read {}", path(KEY).display()))?;
    Ok(tls::session(ca, cert, key)?)
}

/// One session with the hub, until either side ends it. Sets `connected`
/// once the hub has welcomed the node.
async fn session(host: &str, port: u16, node: &Node<'_>, connected: &mut bool) -> Result<()> {
    let tls = session_tls(&node.settings.data_dir)?;
    let url = hub_url(host, port);
    let channel = channel(host, port, tls)
        .await
        .with_context(|| format!("cannot connect to the hub at {url}"))?;
    let (tx, rx) = mpsc::channel(16);
    let hello = NodeMessage {
        kind: Some(node_message::Kind::Hello(Hello {
            version: VERSION.into(),
            hostname: node.settings.hostname.clone(),
        })),
    };
    tx.send(hello).await.expect("the receiver is still here");
    let mut inbound = LinkClient::new(channel)
        // The checks come in one message, which for thousands of them is
        // larger than tonic's default of 4 MiB. The hub is trusted.
        .max_decoding_message_size(usize::MAX)
        .session(ReceiverStream::new(rx))
        .await
        .map_err(refused)?
        .into_inner();
    let acked = match inbound.message().await.map_err(refused)? {
        Some(message) => match message.kind {
            Some(hub_message::Kind::Welcome(welcome)) => {
                *connected = true;
                info!(
                    "connected to the hub at {url} as node {} (hub version {})",
                    welcome.name, welcome.version
                );
                welcome.acked
            }
            _ => bail!("the hub answered with a message this version doesn't know"),
        },
        None => bail!("the hub closed the connection right away"),
    };
    tokio::select! {
        result = receive(&mut inbound, node, &tx) => {
            result?.map_err(|status| ended(status, &url))
        }
        result = node.outbox.send(acked, &tx) => result,
        () = node.vault.report(&tx) => bail!("the connection to the hub is gone"),
    }
}

/// Follows the hub's messages until the session ends; the inner error is
/// the connection's.
async fn receive(
    inbound: &mut Streaming<HubMessage>,
    node: &Node<'_>,
    tx: &mpsc::Sender<NodeMessage>,
) -> Result<Result<(), Status>> {
    loop {
        let message = match inbound.message().await {
            Ok(Some(message)) => message,
            Ok(None) => return Ok(Ok(())),
            Err(status) => return Ok(Err(status)),
        };
        match message.kind {
            Some(hub_message::Kind::Ack(ack)) => node.outbox.ack(ack.seq),
            Some(hub_message::Kind::Config(mut config)) => {
                info!("the hub sent {} checks", config.jobs.len());
                let states = node.states.reload(&mut config);
                keep_message(&node.settings.data_dir, CONFIG, &config);
                let jobs = jobs(config, &node.settings.path);
                node.control(Control::Reload { jobs, states }).await?;
            }
            Some(hub_message::Kind::Vault(vault)) => {
                node.vault.reload(vault);
                node.pool.reset_failed();
            }
            Some(hub_message::Kind::Pause(off)) => {
                keep_message(&node.settings.data_dir, PAUSE, &off);
                node.control(pause(off)).await?;
            }
            Some(hub_message::Kind::RunNow(now)) => {
                node.control(Control::RunNow(now.services)).await?;
            }
            Some(hub_message::Kind::RunCheck(run)) => node.run_check(run, tx),
            Some(hub_message::Kind::FindGuests(find)) => node.find_guests(find, tx),
            // A newer hub may send more than this version knows.
            Some(hub_message::Kind::Welcome(_)) | None => {}
        }
    }
}

/// Runs the node of the hub at `url` until `shutdown` completes: its checks,
/// with each result passed to `on_event`, and the link to the hub. Fails
/// only at the start: if this machine hasn't joined a hub, or can't keep
/// results on disk.
pub async fn run(
    url: &str,
    settings: &Settings,
    mut on_event: impl FnMut(&Event),
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let (host, port) = hub_address(url).map_err(|e| anyhow!(e))?;
    session_tls(&settings.data_dir)?;

    let last: Config = stored(&settings.data_dir, CONFIG);
    if !last.jobs.is_empty() {
        info!("starting with the hub's last {} checks", last.jobs.len());
    }
    let outbox = Outbox::open(&files_dir(&settings.data_dir).join(SPOOL), MAX_SPOOL)?;
    if outbox.pending() > 0 {
        info!("{} results from before wait for the hub", outbox.pending());
    }
    let states = States::load(files_dir(&settings.data_dir).join(STATES));
    let dir = files_dir(&settings.data_dir);
    let vault = Arc::new(Vault::open(&dir, dir.join(VAULT))?);
    let pool = Arc::new(Pool::new(vault.clone()));
    let (control, control_rx) = mpsc::channel(64);
    let (events_tx, mut events) = mpsc::channel(256);
    // Waits in the channel, so checks that are off don't run at the start.
    let off = pause(stored(&settings.data_dir, PAUSE));
    let _ = control.send(off).await;
    let scheduler = tokio::spawn(schedule(
        jobs(last, &settings.path),
        states.all(),
        settings.max_concurrent,
        pool.clone(),
        control_rx,
        events_tx,
    ));

    let node = Node {
        settings,
        control,
        outbox,
        states,
        vault,
        pool,
    };
    let link = keep_link(&host, port, &node);
    tokio::pin!(link, shutdown);
    let mut save = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            never = &mut link => match never {},
            Some(event) = events.recv() => {
                let mut batch = vec![event];
                while batch.len() < 1_000
                    && let Ok(event) = events.try_recv()
                {
                    batch.push(event);
                }
                keep(batch, &node, &mut on_event);
            }
            _ = save.tick() => node.states.save_if_due(),
            () = &mut shutdown => break,
        }
    }
    scheduler.abort();
    let mut rest = Vec::new();
    while let Ok(event) = events.try_recv() {
        rest.push(event);
    }
    keep(rest, &node, &mut on_event);
    node.states.save();
    Ok(())
}

/// Passes on results, puts them in line for the hub and remembers the
/// states they led to.
fn keep(events: Vec<Event>, node: &Node<'_>, on_event: &mut impl FnMut(&Event)) {
    let records: Vec<Record> = events
        .into_iter()
        .map(|event| {
            on_event(&event);
            Record {
                service: event.id,
                result: event.result,
                state: event.state,
                change: event.change,
                duration: event.duration,
                flap: event.flap,
                // The hub fills it in from its configuration.
                host_check: false,
            }
        })
        .collect();
    node.outbox.append(&records);
    node.states.update(&records);
    node.states.save_if_due();
}

/// Keeps a session with the hub open, connecting again after each drop.
/// Never returns.
async fn keep_link(host: &str, port: u16, node: &Node<'_>) -> Infallible {
    let mut wait = FIRST_RETRY;
    loop {
        let mut connected = false;
        match session(host, port, node, &mut connected).await {
            Ok(()) => info!("the hub closed the connection"),
            Err(err) => warn!("{err:#}"),
        }
        // After a session, the first retry comes soon again.
        if connected {
            wait = FIRST_RETRY;
        }
        info!("connecting again in {}s", wait.as_secs());
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LAST_RETRY);
    }
}
