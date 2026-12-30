//! A node joining a hub, keeping its session and running its checks,
//! against a real database; those tests run when `WATCHER_TEST_POSTGRES_URL` is set (see compose.yaml).

#[path = "../../exec/tests/server/mod.rs"]
mod ssh_server;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use prost::Message;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tower::ServiceExt;
use watcher_config::{CheckDirs, Config, load_dir};
use watcher_core::{Format, RawOutput, ServiceState, State, StateType, Termination, evaluate};
use watcher_exec::scheduler::Event;
use watcher_exec::ssh::{self, Credential, Pool};
use watcher_hub::ca::Ca;
use watcher_hub::{
    AuthSettings, Hub, NodeLink, NodeResults, ResultSinks, StoreVault, new_join_token,
    serve_node_link,
};
use watcher_node::Settings;
use watcher_proto::{JoinToken, fingerprint};
use watcher_store::{Record, Store};

async fn database(test: &str) -> Option<String> {
    let admin = std::env::var("WATCHER_TEST_POSTGRES_URL").ok()?;
    let name = format!("watcher_node_{test}_{}", std::process::id());
    let mut conn = PgConnection::connect(&admin).await.unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
    )))
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut conn)
        .await
        .unwrap();
    let base = &admin[..admin.rfind('/').unwrap()];
    Some(format!("{base}/{name}"))
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("watcher-node-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn settings(data_dir: &Path) -> Settings {
    Settings {
        data_dir: data_dir.to_path_buf(),
        hostname: "test-host".into(),
        path: std::env::var_os("PATH").unwrap().into(),
        max_concurrent: 4,
    }
}

/// A configuration from one object file.
fn config(text: &str) -> Arc<Config> {
    // Tests load several, also at the same time.
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let dir = temp_dir(&format!("conf-{}", COUNT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.toml"), text).unwrap();
    let loaded = load_dir(&dir).unwrap_or_else(|errors| panic!("{errors:?}"));
    std::fs::remove_dir_all(&dir).unwrap();
    Arc::new(loaded.config)
}

/// A hub with its node link.
struct Running {
    hub: Arc<Hub>,
    hub_url: String,
    server: tokio::task::JoinHandle<()>,
    /// What goes to live state and notifications.
    live: mpsc::Receiver<NodeResults>,
}

/// Starts a hub on `port` (0: any), as after a restart: everything it knows
/// about nodes is in `store`.
async fn start_hub(config: Arc<Config>, store: &Arc<Store>, ca: &Arc<Ca>, port: u16) -> Running {
    let (hosts, services) = watcher_hub::specs(&config);
    let ids = store.sync(&hosts, &services).await.unwrap();
    // Nothing schedules here, so requests to a scheduler go nowhere.
    let (control, _) = mpsc::channel(1);
    let hub = Hub::new(
        config,
        HashMap::new(),
        control,
        Some(store.clone()),
        AuthSettings::OFF,
    );
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let hub_url = format!("https://127.0.0.1:{port}");
    let (live_tx, live) = mpsc::channel(1000);
    hub.enable_nodes(NodeLink {
        ca: ca.clone(),
        url: hub_url.clone(),
        results: ResultSinks {
            live: live_tx,
            ids: watch::Sender::new(Arc::new(ids)).subscribe(),
        },
    });
    let server = serve_node_link(hub.clone(), listener).unwrap();
    Running {
        hub,
        hub_url,
        server,
        live,
    }
}

async fn call(hub: &Arc<Hub>, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    let request = match body {
        Some(json) => request.body(Body::from(json.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = hub.clone().router().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// The node `name` from `GET /nodes`.
async fn node(hub: &Arc<Hub>, name: &str) -> Option<Value> {
    let (status, list) = call(hub, "GET", "/api/v1/nodes", None).await;
    assert_eq!(status, StatusCode::OK);
    list.as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == name)
        .cloned()
}

/// Waits until node `name` is in `state` (or gone, for `None`).
async fn wait_for(hub: &Arc<Hub>, name: &str, state: Option<&str>) -> Option<Value> {
    for _ in 0..100 {
        let node = node(hub, name).await;
        if node.as_ref().map(|n| n["state"].as_str().unwrap()) == state {
            return node;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "node {name} never got to {state:?}: {:?}",
        node(hub, name).await
    );
}

#[tokio::test]
async fn join_connect_rejoin_remove() {
    let Some(url) = database("link").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let store = Arc::new(Store::connect(&url).await.unwrap());
    let hub_dir = temp_dir("hub");
    let node_dir = temp_dir("node");
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    let Running { hub, hub_url, .. } = start_hub(Arc::default(), &store, &ca, 0).await;

    // Added on the hub: a join token and the command for the node.
    let (status, added) = call(
        &hub,
        "POST",
        "/api/v1/nodes",
        Some(json!({ "name": "site-a" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let token: JoinToken = added["token"].as_str().unwrap().parse().unwrap();
    assert_eq!(token.ca, ca.fingerprint());
    assert_eq!(
        added["command"],
        format!("watcher node join {hub_url} --token {token}")
    );
    assert_eq!(
        wait_for(&hub, "site-a", Some("new")).await.unwrap()["hosts"],
        json!([])
    );
    let (status, _) = call(
        &hub,
        "POST",
        "/api/v1/nodes",
        Some(json!({ "name": "a b" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A token that names another CA: the node doesn't trust the hub.
    let wrong = JoinToken {
        ca: fingerprint(b"another CA"),
        ..token.clone()
    };
    let err = watcher_node::join(&hub_url, &wrong, &node_dir)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("not from the CA the join token names"));
    assert!(!watcher_node::joined(&node_dir));

    let joined = watcher_node::join(&hub_url, &token, &node_dir)
        .await
        .unwrap();
    assert_eq!(joined.name, "site-a");
    assert!(!joined.replaced);
    let key = node_dir.join("node/key.pem");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&key).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
    // A token works once.
    let err = watcher_node::join(&hub_url, &token, &temp_dir("other"))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("unknown, used or expired"),
        "{err:#}"
    );

    let (stop, stopped) = oneshot::channel::<()>();
    let running = tokio::spawn({
        let (hub_url, node_dir) = (hub_url.clone(), node_dir.clone());
        async move {
            let shutdown = async {
                let _ = stopped.await;
            };
            watcher_node::run(&hub_url, &settings(&node_dir), |_| {}, shutdown).await
        }
    });
    let connected = wait_for(&hub, "site-a", Some("connected")).await.unwrap();
    assert_eq!(connected["hostname"], "test-host");
    assert_eq!(connected["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(connected["address"], "127.0.0.1");
    assert!(connected["token_expires"].is_null());

    // Joining again (a reinstalled machine): the old certificate stops
    // working, and the running node picks up the new one.
    let old_cert = std::fs::read(node_dir.join("node/cert.pem")).unwrap();
    let (status, _) = call(
        &hub,
        "POST",
        "/api/v1/nodes",
        Some(json!({ "name": "site-a" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "joined nodes get a token only to join again"
    );
    let (again, _) = new_join_token(&store, &ca, "site-a", true).await.unwrap();
    let joined = watcher_node::join(&hub_url, &again, &node_dir)
        .await
        .unwrap();
    assert!(joined.replaced);
    assert_ne!(
        std::fs::read(node_dir.join("node/cert.pem")).unwrap(),
        old_cert
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    wait_for(&hub, "site-a", Some("connected")).await;

    // Removed: the connection ends and the node is refused from then on.
    let (status, _) = call(&hub, "DELETE", "/api/v1/nodes/site-a", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    wait_for(&hub, "site-a", None).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(node(&hub, "site-a").await.is_none());
    let (status, _) = call(&hub, "DELETE", "/api/v1/nodes/site-a", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let _ = stop.send(());
    running.await.unwrap().unwrap();
    for dir in [hub_dir, node_dir, temp_dir("other")] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn a_node_that_has_not_joined_does_not_run() {
    let dir = temp_dir("unjoined");
    let err = watcher_node::run("https://hub.example.com", &settings(&dir), |_| {}, async {})
        .await
        .unwrap_err();
    assert!(err.to_string().contains("watcher node join"), "{err}");
}

/// Starts the node in `dir`; its results arrive as `(id, message)`.
fn start(
    hub_url: &str,
    dir: &Path,
) -> (
    mpsc::UnboundedReceiver<(String, String)>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (hub_url, settings) = (hub_url.to_string(), settings(dir));
    let task = tokio::spawn(async move {
        let on_event = |e: &Event| {
            let _ = tx.send((e.id.clone(), e.result.message.clone()));
        };
        watcher_node::run(&hub_url, &settings, on_event, std::future::pending())
            .await
            .unwrap();
    });
    (rx, task)
}

/// Waits for a result with this id and message.
async fn result(events: &mut mpsc::UnboundedReceiver<(String, String)>, id: &str, message: &str) {
    let found = async {
        while let Some((i, m)) = events.recv().await {
            if i == id && m == message {
                return;
            }
        }
        panic!("the node stopped");
    };
    tokio::time::timeout(Duration::from_secs(10), found)
        .await
        .unwrap_or_else(|_| panic!("no result {message:?} for {id}"));
}

fn site_a(message: &str) -> Arc<Config> {
    config(&format!(
        r#"
[service.app]
command = "echo '{message}'"
interval = "1s"

[[host]]
name = "remote"
address = "192.0.2.1"
node = "site-a"
host_check = false
services = ["app"]

[[host]]
name = "central"
address = "192.0.2.2"
host_check = false
services = ["app"]
"#
    ))
}

#[tokio::test]
async fn a_node_runs_the_checks_of_its_hosts() {
    let Some(url) = database("checks").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let store = Arc::new(Store::connect(&url).await.unwrap());
    let (hub_dir, node_dir) = (temp_dir("checks-hub"), temp_dir("checks-node"));
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    let Running {
        hub,
        hub_url,
        server,
        // Kept: the hub ends sessions once nobody takes in the results.
        live: _live,
    } = start_hub(site_a("first"), &store, &ca, 0).await;
    let (token, _) = new_join_token(&store, &ca, "site-a", false).await.unwrap();
    watcher_node::join(&hub_url, &token, &node_dir)
        .await
        .unwrap();

    let (mut events, node) = start(&hub_url, &node_dir);
    result(&mut events, "remote/app", "first").await;
    let stored = node_dir.join("node/config.pb");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&stored).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600, "commands may hold passwords");

    // A reload on the hub reaches the connected node.
    hub.set_config(site_a("second"));
    result(&mut events, "remote/app", "second").await;

    // The hub is gone and the node restarts: it goes on with the last checks.
    node.abort();
    server.abort();
    let _ = server.await;
    let (mut events, node) = start(&hub_url, &node_dir);
    let (id, message) = tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((id.as_str(), message.as_str()), ("remote/app", "second"));
    node.abort();

    for dir in [hub_dir, node_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn commands_reach_the_node() {
    let Some(url) = database("commands").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let store = Arc::new(Store::connect(&url).await.unwrap());
    let (hub_dir, node_dir) = (temp_dir("commands-hub"), temp_dir("commands-node"));
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    // `rare` only runs when asked: its first run is up to 30 days away.
    let config = config(
        r#"
[service.often]
command = "echo often"
interval = "1s"

[service.rare]
command = "echo rare; echo detail >&2; exit 1"
shell = true
interval = "30d"

[service.backup]
passive = true

[[host]]
name = "remote"
address = "192.0.2.1"
node = "site-a"
host_check = false
services = ["often", "rare", "backup"]
"#,
    );
    let Running {
        hub,
        hub_url,
        server,
        // Kept: the hub ends sessions once nobody takes in the results.
        live: _live,
    } = start_hub(config, &store, &ca, 0).await;
    let action = async |action: &str, services: Value| {
        let uri = format!("/api/v1/actions/{action}");
        let (status, body) = call(&hub, "POST", &uri, Some(json!({ "services": services }))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let run = async || call(&hub, "POST", "/api/v1/services/remote/rare/run", None).await;

    // Without its node, nothing runs, and the answer says why.
    let recheck = action("recheck", json!(["remote/rare"])).await;
    assert_eq!(recheck["done"], json!([]));
    assert_eq!(
        recheck["skipped"][0]["reason"],
        "node site-a is not connected"
    );
    assert_eq!(run().await.0, StatusCode::SERVICE_UNAVAILABLE);

    let (token, _) = new_join_token(&store, &ca, "site-a", false).await.unwrap();
    watcher_node::join(&hub_url, &token, &node_dir)
        .await
        .unwrap();
    let (mut events, node) = start(&hub_url, &node_dir);
    result(&mut events, "remote/often", "often").await;

    let recheck = action("recheck", json!(["remote/rare", "remote/backup"])).await;
    assert_eq!(recheck["done"], json!(["remote/rare"]));
    assert_eq!(recheck["skipped"][0]["reason"], "passive");
    result(&mut events, "remote/rare", "rare").await;

    // A test run comes back to whoever asked and is no result.
    let (status, ran) = run().await;
    assert_eq!(status, StatusCode::OK, "{ran}");
    assert_eq!(ran["stdout"], "rare\n");
    assert_eq!(ran["stderr"], "detail\n");
    assert!(
        ran["command"]
            .as_str()
            .unwrap()
            .ends_with("(on node site-a)"),
        "{ran}"
    );

    // The node says itself whether an active service is OK.
    let submitted = json!({ "exit_code": 0, "output": "fine" });
    let uri = "/api/v1/services/remote/rare/result";
    let (status, _) = call(&hub, "POST", uri, Some(submitted)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Disabled: no more runs, except when asked for.
    action("disable-checks", json!(["remote/often"])).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    while let Ok((id, _)) = events.try_recv() {
        assert_eq!(id, "remote/often", "the test run is not a result");
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(events.try_recv().is_err(), "the check is off");
    action("recheck", json!(["remote/often"])).await;
    result(&mut events, "remote/often", "often").await;

    // Still off after a restart of the node without its hub.
    node.abort();
    server.abort();
    let _ = server.await;
    let (mut events, node) = start(&hub_url, &node_dir);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(events.try_recv().is_err(), "the check is still off");
    node.abort();

    for dir in [hub_dir, node_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn nodes_log_in_with_the_hubs_secrets() {
    let Some(url) = database("secrets").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let key = |name| match Credential::generate(name).unwrap() {
        Credential::Key(key) => *key,
        _ => unreachable!(),
    };
    let home = temp_dir("secrets-home");
    std::fs::create_dir_all(&home).unwrap();
    let client = key("client").public_key().clone();
    let (port, _) = ssh_server::start(&home, key("host"), client, "hunter2").await;

    let store = Arc::new(Store::connect(&url).await.unwrap());
    let (hub_dir, node_dir) = (temp_dir("secrets-hub"), temp_dir("secrets-node"));
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    let config = config(&format!(
        r#"
[service.app]
command = "echo via ssh"
run_on = "host"
interval = "1s"

[[host]]
name = "remote"
address = "127.0.0.1"
node = "site-a"
ssh = {{ user = "monitor", secret = "monitor", port = {port} }}
host_check = false
services = ["app"]
"#
    ));
    let Running {
        hub,
        hub_url,
        server,
        live: _live,
    } = start_hub(config, &store, &ca, 0).await;
    let vault = Arc::new(StoreVault::new(store.clone(), hub_dir.clone()));
    hub.enable_ssh(Arc::new(Pool::new(vault.clone())), Some(vault));
    let (token, _) = new_join_token(&store, &ca, "site-a", false).await.unwrap();
    watcher_node::join(&hub_url, &token, &node_dir)
        .await
        .unwrap();

    // The node says the same as the hub would.
    let (mut events, node) = start(&hub_url, &node_dir);
    let missing = "check could not be run: secret \"monitor\": no such secret (watcher secret, or Configuration → Secrets)";
    result(&mut events, "remote/app", missing).await;

    // Stored on the hub: the node gets it at once.
    let secret = json!({ "name": "monitor", "kind": "password", "password": "hunter2" });
    let (status, body) = call(&hub, "POST", "/api/v1/ssh/secrets", Some(secret)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    result(&mut events, "remote/app", "via ssh").await;

    // The host key the node pinned is on the hub.
    let host_key = async |offered: bool| {
        for _ in 0..100 {
            let (_, keys) = call(&hub, "GET", "/api/v1/ssh/hostkeys", None).await;
            if let Some(key) = keys.get(0)
                && key["offered"].is_null() != offered
            {
                return key.clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no host key with offered = {offered}");
    };
    let pinned = host_key(false).await;
    assert_eq!(pinned["node"], "site-a");
    assert_eq!(pinned["hosts"], json!(["remote"]));

    // Another key is pinned now: the node refuses the host's, until it is
    // accepted on the hub.
    node.abort();
    store
        .forget_host_key(Some("site-a"), "127.0.0.1", port)
        .await
        .unwrap();
    let other = ssh::key_line(key("other").public_key());
    store
        .check_host_key(Some("site-a"), "127.0.0.1", port, &other)
        .await
        .unwrap();
    // Started without its own copy, so that it can't log in before the hub
    // has said which key counts.
    std::fs::remove_file(node_dir.join("node/vault.pb")).unwrap();
    let (mut events, node) = start(&hub_url, &node_dir);
    let offered = host_key(true).await;
    assert_eq!(offered["offered"], pinned["key"]);
    let uri = format!("/api/v1/ssh/hostkeys/127.0.0.1/{port}/accept");
    let (status, _) = call(&hub, "POST", &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the hub's own keys");
    while events.try_recv().is_ok() {}
    let (status, body) = call(&hub, "POST", &format!("{uri}?node=site-a"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    result(&mut events, "remote/app", "via ssh").await;

    // The hub is gone and the node restarts: it still logs in.
    node.abort();
    server.abort();
    let _ = server.await;
    let (mut events, node) = start(&hub_url, &node_dir);
    result(&mut events, "remote/app", "via ssh").await;
    node.abort();
    let data = std::fs::read(node_dir.join("node/vault.pb")).unwrap();
    assert!(!data.windows(7).any(|w| w == b"hunter2"));

    for dir in [hub_dir, node_dir, home] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A Proxmox VE API with one running and one stopped guest, for the token
/// `watcher@pve!mon=token-secret`. Returns its port.
async fn proxmox_api() -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["pve.test".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls_pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                loop {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        match tls.read_u8().await {
                            Ok(byte) => head.push(byte),
                            Err(_) => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let (code, data) = if !head.contains("PVEAPIToken=watcher@pve!mon=token-secret")
                    {
                        (401, json!(null))
                    } else if head.contains("/cluster/resources") {
                        let guests = json!([
                            { "vmid": 100, "type": "lxc", "node": "pve", "name": "web", "status": "running" },
                            { "vmid": 101, "type": "qemu", "node": "pve", "name": "db", "status": "stopped" },
                        ]);
                        (200, guests)
                    } else {
                        (
                            200,
                            json!([{ "name": "eth0", "ip-addresses": [{ "ip-address": "192.0.2.71" }] }]),
                        )
                    };
                    let body = json!({ "data": data }).to_string();
                    let answer = format!(
                        "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if tls.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

#[tokio::test]
async fn discovery_goes_through_the_node() {
    let Some(url) = database("discovery").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let port = proxmox_api().await;
    let store = Arc::new(Store::connect(&url).await.unwrap());
    let (hub_dir, node_dir) = (temp_dir("discovery-hub"), temp_dir("discovery-node"));
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    // No check uses the token: the node gets it for discovery alone.
    let config = config(&format!(
        r#"
[[host]]
name = "pve1"
address = "127.0.0.1"
node = "site-a"
proxmox = {{ secret = "pve", port = {port}, verify = false, discover = true }}
host_check = false
"#
    ));
    let Running {
        hub,
        hub_url,
        live: _live,
        ..
    } = start_hub(config, &store, &ca, 0).await;
    let vault = Arc::new(StoreVault::new(store.clone(), hub_dir.clone()));
    // The hub could reach the API itself here, but must not.
    let pool = Pool::unavailable("only the node may ask");
    hub.enable_ssh(Arc::new(pool), Some(vault));
    let secret = json!({
        "name": "pve", "kind": "token", "token_id": "watcher@pve!mon", "token": "token-secret",
    });
    let (status, body) = call(&hub, "POST", "/api/v1/ssh/secrets", Some(secret)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (token, _) = new_join_token(&store, &ca, "site-a", false).await.unwrap();
    watcher_node::join(&hub_url, &token, &node_dir)
        .await
        .unwrap();

    // Waits for a run that leads to `found`.
    let discovery = async |found: fn(&Value) -> bool| {
        let mut last = Value::Null;
        for _ in 0..600 {
            let (_, list) = call(&hub, "GET", "/api/v1/discovery", None).await;
            if found(&list[0]) {
                return list[0].clone();
            }
            last = list;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("discovery never got there: {last}");
    };
    tokio::spawn(watcher_hub::discovery::run(hub.clone()));
    let away = discovery(|d| !d["error"].is_null()).await;
    assert_eq!(away["error"], "node site-a is not connected");
    assert_eq!(away["node"], "site-a");
    assert!(away["last_run"].is_null());

    // It doesn't wait for the next interval once the node is there.
    let (_events, node) = start(&hub_url, &node_dir);
    let found = discovery(|d| d["guests"].as_array().is_some_and(|g| !g.is_empty())).await;
    let guests = found["guests"].as_array().unwrap();
    assert_eq!(guests.len(), 2, "{found}");
    assert_eq!(
        (&guests[0]["name"], &guests[0]["address"]),
        (&json!("web"), &json!("192.0.2.71"))
    );
    assert_eq!(
        (&guests[1]["running"], &guests[1]["address"]),
        (&json!(false), &Value::Null)
    );
    node.abort();
    for dir in [hub_dir, node_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// What a node makes of its jobs is what the hub would run itself: any
/// setting lost on the way shows up here.
#[test]
fn jobs_survive_the_link() {
    let config = config(
        r#"
[check.disk]
command = "check_disk -w '20%' -p $host.address$"
interval = "2m"
retry_interval = "20s"
max_attempts = 5
timeout = "7s"
format = "nagios"
thresholds = { "/" = { warn = "> 10_000", crit = "> 20GB" }, time = { warn = "500ms" } }

[check.pipeline]
command = "echo 'a b' | wc -c"
shell = true
format = "json"
flap_detection = false

[check.load]
command = "check_load"
run_on = "host"
copy = true

[check.backup]
passive = true
freshness = "26h"

[check.web]
builtin = "http"
vars = { path = "/health", headers = { Accept = "text/plain" }, warn = "1", crit = "5" }

[[host]]
name = "pve1"
address = "192.0.2.10"
node = "site-a"
ssh = { user = "monitor", secret = "key", port = 2222 }
proxmox = { secret = "pve", port = 8007, verify = false }
services = ["disk", "pipeline", "load", "backup", "web", "proxmox-node"]

[[host]]
name = "guest"
address = "192.0.2.71"
node = "site-a"
proxmox = { host = "pve1", vmid = 100 }
services = ["proxmox-guest", "ping"]

[[host]]
name = "central"
address = "192.0.2.2"
services = ["disk"]

[[host]]
name = "elsewhere"
address = "192.0.2.3"
node = "site-b"
services = ["disk"]
"#,
    );
    let dirs = CheckDirs::default();
    let path = dirs.search_path().into();
    let sent = watcher_hub::node_config(&config, "site-a");
    let received = watcher_proto::Config::decode(sent.encode_to_vec().as_slice()).unwrap();
    let on_node = watcher_node::jobs(received, &path);

    let mut expected = watcher_hub::jobs(&config, &dirs, false);
    expected.retain(|j| !j.id.starts_with("central/") && !j.id.starts_with("elsewhere/"));
    // Results of passive services are submitted to the hub.
    expected.retain(|j| j.id != "pve1/backup");
    assert!(expected.len() >= 8, "{expected:#?}");
    assert_eq!(on_node, expected);

    // The hub itself keeps the rest.
    let central = watcher_hub::jobs(&config, &dirs, true);
    assert!(!central.is_empty());
    assert!(central.iter().any(|j| j.id == "pve1/backup"));
    assert!(
        central
            .iter()
            .all(|j| j.id.starts_with("central/") || j.id == "pve1/backup")
    );
}

/// Records a node's results from its own point of view.
fn recording(hub_url: &str, dir: &Path, seen: &Arc<Mutex<Vec<Record>>>) -> oneshot::Sender<()> {
    let (stop, stopped) = oneshot::channel::<()>();
    let (hub_url, settings, seen) = (hub_url.to_string(), settings(dir), seen.clone());
    tokio::spawn(async move {
        let on_event = |e: &Event| {
            seen.lock().unwrap().push(Record {
                service: e.id.clone(),
                result: e.result.clone(),
                state: e.state.clone(),
                change: e.change,
                duration: e.duration,
                flap: e.flap,
                host_check: e.id.ends_with("/alive"),
            });
        };
        let shutdown = async {
            let _ = stopped.await;
        };
        watcher_node::run(&hub_url, &settings, on_event, shutdown)
            .await
            .unwrap();
    });
    stop
}

/// Collects live results until there are `count`, and whether each message
/// said that more follow.
async fn collect(live: &mut mpsc::Receiver<NodeResults>, count: usize) -> (Vec<Record>, Vec<bool>) {
    let (mut records, mut more) = (Vec::new(), Vec::new());
    let all = async {
        while records.len() < count {
            let results = live.recv().await.expect("the hub runs");
            assert_eq!(results.node, "site-a");
            if !results.records.is_empty() {
                records.extend(results.records);
                more.push(results.more);
            }
        }
    };
    let done = tokio::time::timeout(Duration::from_secs(20), all).await;
    assert!(done.is_ok(), "{} of {count} results", records.len());
    (records, more)
}

async fn samples(store: &Store) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM samples")
        .fetch_one(store.pool())
        .await
        .unwrap()
}

/// Every result arrives as the node saw it, once, also across an outage of
/// the hub.
#[tokio::test]
async fn results_reach_the_hub_once() {
    let Some(url) = database("results").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let store = Arc::new(Store::connect(&url).await.unwrap());
    let (hub_dir, node_dir) = (temp_dir("results-hub"), temp_dir("results-node"));
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    // Two metrics with all that a metric can have, one sample each, and a
    // service that keeps changing its state.
    let script = hub_dir.join("alive.sh");
    std::fs::write(&script, "s=$(date +%s)\necho seconds=$s\nexit $((s % 3))\n").unwrap();
    let config = config(
        &r#"
[check.app]
command = "printf 'WARNING - slow | time=250ms;100;~:500;0;1000 used=5GB;@1GB:9GB\\nmore text\\n'; exit 1"
shell = true
interval = "1s"
retry_interval = "1s"
max_attempts = 2
thresholds = { time = { crit = "> 2s" } }

[check.alive]
command = "sh SCRIPT"
shell = true
interval = "1s"
retry_interval = "1s"

[service.app]
check = "app"
[service.alive]
check = "alive"

[[host]]
name = "remote"
address = "192.0.2.1"
node = "site-a"
host_check = "alive"
services = ["app"]
"#
        .replace("SCRIPT", script.to_str().unwrap()),
    );
    // The first hub runs apart, so that it can go away like a killed process.
    let process = tokio::runtime::Runtime::new().unwrap();
    let start = {
        let (url, config, ca) = (url.clone(), config.clone(), ca.clone());
        async move {
            let store = Arc::new(Store::connect(&url).await.unwrap());
            start_hub(config, &store, &ca, 0).await
        }
    };
    let mut first = process.spawn(start).await.unwrap();
    let port = first.hub_url.rsplit(':').next().unwrap().parse().unwrap();
    let (token, _) = new_join_token(&store, &ca, "site-a", false).await.unwrap();
    watcher_node::join(&first.hub_url, &token, &node_dir)
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = recording(&first.hub_url, &node_dir, &seen);
    let (mut arrived, _) = collect(&mut first.live, 6).await;
    let live = arrived
        .iter()
        .find(|r| r.service == "remote/app")
        .expect("a result of each service");
    assert_eq!(live.result.metrics.len(), 2);

    // The hub goes away; the node goes on, and is itself restarted.
    process.shutdown_background();
    while let Ok(results) = first.live.try_recv() {
        arrived.extend(results.records);
    }
    let before = arrived.len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = stop.send(());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let waiting = seen.lock().unwrap().len();
    assert!(waiting >= before + 4, "{waiting} results, {before} arrived");
    let mut second = start_hub(config, &store, &ca, port).await;
    let stop = recording(&second.hub_url, &node_dir, &seen);
    let (late, more) = collect(&mut second.live, waiting - before + 2).await;
    assert_eq!(more.last(), Some(&false), "the backlog ends: {more:?}");

    let seen_now = || seen.lock().unwrap().clone();
    let all = seen_now();
    assert_eq!(arrived[..], all[..before]);
    // What the first hub had shown but not stored yet comes again; nothing
    // is missing.
    let start = all.iter().position(|r| *r == late[0]).unwrap();
    assert!(start <= before, "results {before} to {start} are missing");
    let arrived = &all[..start + late.len()];
    assert_eq!(late[..], arrived[start..]);

    // Stored once each: two samples per result of app, one of alive.
    let expected =
        |records: &[Record]| -> i64 { records.iter().map(|r| r.result.metrics.len() as i64).sum() };
    let mut stored = samples(&store).await;
    for _ in 0..100 {
        if stored >= expected(arrived) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        stored = samples(&store).await;
    }
    // The node goes on meanwhile, so there may be more by now.
    let (least, most) = (expected(arrived), expected(&seen_now()));
    assert!(
        (least..=most).contains(&stored),
        "{stored} samples for {least} to {most}"
    );
    let _ = stop.send(());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let distinct: i64 =
        sqlx::query_scalar("SELECT count(*) FROM (SELECT DISTINCT series_id, ts FROM samples) s")
            .fetch_one(store.pool())
            .await
            .unwrap();
    let stored = samples(&store).await;
    assert_eq!(distinct, stored, "a sample was stored twice");
    for dir in [hub_dir, node_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// An open problem stays one when a node starts without having seen it: the
/// hub tells a new machine, and a restarted one remembers it.
#[tokio::test]
async fn known_problems_are_not_found_again() {
    let Some(url) = database("states").await else {
        eprintln!("skipped: set WATCHER_TEST_POSTGRES_URL");
        return;
    };
    let store = Arc::new(Store::connect(&url).await.unwrap());
    let (hub_dir, node_dir) = (temp_dir("states-hub"), temp_dir("states-node"));
    let ca = Arc::new(Ca::open_or_create(&hub_dir).unwrap());
    let config = config(
        r#"
[service.app]
command = "sh -c 'echo broken; exit 2'"
interval = "1s"
max_attempts = 3

[[host]]
name = "remote"
address = "192.0.2.1"
node = "site-a"
host_check = false
services = ["app"]
"#,
    );
    let mut running = start_hub(config, &store, &ca, 0).await;
    // Broken for an hour, as the hub knows from an earlier machine.
    let since = std::time::SystemTime::now() - Duration::from_secs(3600);
    let (mut state, _) = ServiceState::first(State::Critical, 1, false, since);
    state.attempt = 3;
    let output = RawOutput {
        termination: Termination::Exited(2),
        stdout: "broken".into(),
        stderr: String::new(),
    };
    running.hub.record(&Event {
        id: "remote/app".into(),
        result: evaluate(&output, Format::Nagios, &Default::default()),
        duration: Duration::ZERO,
        state,
        change: None,
        flap: None,
    });
    assert!(running.hub.node_states(|n| n == "site-b").is_empty());

    let (token, _) = new_join_token(&store, &ca, "site-a", false).await.unwrap();
    watcher_node::join(&running.hub_url, &token, &node_dir)
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = recording(&running.hub_url, &node_dir, &seen);
    let (records, _) = collect(&mut running.live, 2).await;
    let still_broken = |r: &Record| {
        assert_eq!(r.change, None, "{r:?}");
        assert_eq!(r.state.state_type, StateType::Hard);
        assert_eq!(r.state.last_hard_change, since);
    };
    records.iter().for_each(still_broken);

    // The machine restarts while the hub is away.
    let _ = stop.send(());
    tokio::time::sleep(Duration::from_millis(500)).await;
    running.server.abort();
    let _ = running.server.await;
    let before = seen.lock().unwrap().len();
    let stop = recording(&running.hub_url, &node_dir, &seen);
    for _ in 0..100 {
        if seen.lock().unwrap().len() >= before + 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = stop.send(());
    let seen = seen.lock().unwrap();
    assert!(seen.len() >= before + 2);
    seen.iter().for_each(still_broken);
    for dir in [hub_dir, node_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
