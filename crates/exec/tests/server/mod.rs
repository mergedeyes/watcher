//! An SSH server for tests that runs commands with `sh -c` in a home
//! directory. The tests of nodes use it too.

use russh::keys::{PrivateKey, PublicKey};
use russh::server::{self, Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Starts a server on a free port of 127.0.0.1 that accepts `key` and
/// `password`. Returns the port and the number of connections so far.
pub async fn start(
    home: &Path,
    host_key: PrivateKey,
    key: PublicKey,
    password: &str,
) -> (u16, Arc<AtomicUsize>) {
    let config = Arc::new(server::Config {
        keys: vec![host_key],
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::ZERO),
        ..Default::default()
    });
    let connections = Arc::new(AtomicUsize::new(0));
    let mut server = TestServer {
        home: home.to_path_buf(),
        key,
        password: password.into(),
        connections: connections.clone(),
        inputs: HashMap::new(),
    };
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = server.run_on_socket(config, &socket).await;
    });
    (port, connections)
}

#[derive(Clone)]
struct TestServer {
    home: PathBuf,
    /// The key or password it accepts.
    key: PublicKey,
    password: String,
    connections: Arc<AtomicUsize>,
    /// Input for the commands of this connection, by channel.
    inputs: HashMap<ChannelId, mpsc::UnboundedSender<Vec<u8>>>,
}

impl server::Server for TestServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        self.connections.fetch_add(1, Ordering::SeqCst);
        self.clone()
    }
}

impl server::Handler for TestServer {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(match key.public_key.key_data() == self.key.key_data() {
            true => Auth::Accept,
            false => Auth::reject(),
        })
    }

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(match password == self.password {
            true => Auth::Accept,
            false => Auth::reject(),
        })
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        self.inputs.insert(channel, tx);
        session.channel_success(channel)?;
        let handle = session.handle();
        let home = self.home.clone();
        tokio::spawn(async move {
            let mut child = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&command)
                .current_dir(&home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let feed = async move {
                while let Some(data) = rx.recv().await {
                    if stdin.write_all(&data).await.is_err() {
                        break;
                    }
                }
            };
            let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
            let (mut o, mut e) = (Vec::new(), Vec::new());
            let _ = tokio::join!(feed, out.read_to_end(&mut o), err.read_to_end(&mut e));
            let status = child.wait().await.unwrap();
            let _ = handle.data(channel, o).await;
            if !e.is_empty() {
                let _ = handle.extended_data(channel, 1, e).await;
            }
            let code = status.code().unwrap_or(255) as u32;
            let _ = handle.exit_status_request(channel, code).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.inputs.get(&channel) {
            let _ = tx.send(data.to_vec());
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.inputs.remove(&channel);
        Ok(())
    }
}
