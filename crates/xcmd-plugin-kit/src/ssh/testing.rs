//! An SSH server on this computer for plugins' tests: anyone may log in,
//! and it forwards to the places it knows. (`ssh-testing`, for
//! dev-dependencies only.)

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::PrivateKey;
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelOpenFailure};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
pub struct TestServer {
    pub port: u16,
    /// How many connections it forwarded.
    pub forwarded: Arc<AtomicUsize>,
    /// How many logged in.
    pub logins: Arc<AtomicUsize>,
    places: Arc<HashMap<(String, u16), u16>>,
}

impl TestServer {
    /// Starts it, forwarding each host and port of `places` to a port on
    /// this computer.
    pub async fn start(places: &[(&str, u16, u16)]) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let places = places.iter().map(|&(host, port, to)| ((host.to_owned(), port), to)).collect();
        let server = Self { port: listener.local_addr().unwrap().port(), forwarded: Default::default(), logins: Default::default(), places: Arc::new(places) };
        let config = Arc::new(russh::server::Config { keys: vec![PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))], ..Default::default() });
        let mut running = server.clone();
        tokio::spawn(async move { running.run_on_socket(config, &listener).await });
        server
    }

    /// What connections through it have as `ssh`.
    pub fn name(&self) -> String {
        format!("tester@127.0.0.1:{}", self.port)
    }

    /// The settings that trust it.
    pub fn settings(&self) -> String {
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32])).public_key().fingerprint(russh::keys::HashAlg::Sha256);
        format!("[ssh.\"{}\"]\nhost_key = \"{key}\"\n", self.name())
    }
}

impl russh::server::Server for TestServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        self.clone()
    }
}

impl russh::server::Handler for TestServer {
    type Error = russh::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        self.logins.fetch_add(1, Ordering::Relaxed);
        Ok(Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        let place = u16::try_from(port).ok().and_then(|port| self.places.get(&(host.to_owned(), port)));
        let Some(mut target) = (match place {
            Some(&port) => TcpStream::connect(("127.0.0.1", port)).await.ok(),
            None => None,
        }) else {
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        self.forwarded.fetch_add(1, Ordering::Relaxed);
        reply.accept().await;
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut target).await;
        });
        Ok(())
    }
}
