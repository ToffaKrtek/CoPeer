//! Core p2p peer built on top of `iroh`.
//!
//! The [`Peer`] owns an [`iroh::Endpoint`], runs an accept loop for incoming
//! connections and can be started/stopped gracefully.

use anyhow::{Context, Result};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use n0_future::StreamExt;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::bus::TopicBus;
use crate::secret::load_or_generate_secret_key;

/// ALPN protocol identifier for our p2p protocol.
///
/// iroh only accepts incoming connections whose ALPN is registered on the
/// endpoint, so this must be passed to both [`Endpoint::connect`] and the
/// endpoint builder.
pub const ALPN: &[u8] = b"copeer/p2p/1";

/// Events emitted by the [`Peer`] for higher layers (session manager, Tauri bridge).
#[derive(Debug, Clone)]
pub enum PeerEvent {
    /// A new incoming connection was established.
    PeerConnected { peer_id: EndpointId },
    /// An established connection was closed.
    PeerDisconnected { peer_id: EndpointId },
    /// The endpoint shut down.
    Stopped,
}

/// Configuration for [`Peer::start`].
#[derive(Debug, Clone, Default)]
pub struct PeerConfig {
    /// Addresses to dial right after start (see task 1.2).
    pub connect_addrs: Vec<EndpointAddr>,
    /// Whether to enable mDNS LAN discovery (see task 1.3).
    pub mdns: bool,
}

/// Format an [`EndpointAddr`] for logging: `id@ip1,ip2;relay:...`.
fn format_addr(addr: &EndpointAddr) -> String {
    let mut out = String::new();
    for transport in &addr.addrs {
        if !out.is_empty() {
            out.push(';');
        }
        out.push_str(&transport.to_string());
    }
    format!("{}@{}", addr.id.fmt_short(), out)
}

/// A running p2p peer.
///
/// Holds the bound [`Endpoint`] and drives background tasks (accept loop,
/// optional mDNS). Calling [`Peer::stop`] shuts everything down gracefully.
pub struct Peer {
    endpoint: Endpoint,
    shutdown: CancellationToken,
    events_tx: broadcast::Sender<PeerEvent>,
    bus: Arc<TopicBus>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Peer {
    /// Bind a new endpoint using a persisted or freshly generated identity key.
    ///
    /// The [`EndpointId`] is derived from the Ed25519 secret key and is stable
    /// across restarts as long as the key file is kept.
    pub async fn bind() -> Result<Self> {
        let secret_key = load_or_generate_secret_key()?;
        Self::bind_with_key(secret_key).await
    }

    /// Bind an endpoint with an explicit secret key (useful for tests).
    pub async fn bind_with_key(secret_key: iroh::SecretKey) -> Result<Self> {
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(secret_key)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .context("failed to bind iroh endpoint")?;
        Ok(Self::from_endpoint(endpoint))
    }

    fn from_endpoint(endpoint: Endpoint) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let bus = TopicBus::new(endpoint.clone());
        Self {
            endpoint,
            shutdown: CancellationToken::new(),
            events_tx,
            bus,
            tasks: Vec::new(),
        }
    }

    /// The stable identity of this peer.
    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// The addresses other peers can use to reach this peer.
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// A handle to the underlying iroh endpoint (used by connect/mdns modules).
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Subscribe to peer lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<PeerEvent> {
        self.events_tx.subscribe()
    }

    /// The topic message bus (task 2).
    pub fn bus(&self) -> Arc<TopicBus> {
        self.bus.clone()
    }

    /// Start background tasks: the accept loop, initial outgoing dials and
    /// optional mDNS discovery.
    ///
    /// This does not block on connections; use [`Peer::wait`] to block until
    /// shutdown.
    pub async fn start(&mut self, config: PeerConfig) -> Result<()> {
        info!(
            peer_id = %self.id(),
            addrs = %format_addr(&self.addr()),
            "starting p2p peer"
        );

        self.tasks.push(tokio::spawn(Self::accept_loop(
            self.endpoint.clone(),
            self.events_tx.clone(),
            self.shutdown.clone(),
            self.bus.clone(),
        )));

        // Task 1.2: dial any addresses provided at start-up.
        for addr in config.connect_addrs {
            self.tasks.push(tokio::spawn(crate::connect::dial_and_track(
                self.endpoint.clone(),
                addr,
                self.events_tx.clone(),
                self.bus.clone(),
            )));
        }

        if config.mdns {
            self.tasks.push(self.spawn_mdns()?);
        }

        Ok(())
    }

    /// Block until the peer is shut down (either via [`Peer::stop`] or endpoint close).
    pub async fn wait(&self) {
        self.shutdown.cancelled().await;
    }

    /// Gracefully shut down: cancel background tasks, close the endpoint.
    pub async fn stop(&self) {
        self.shutdown.cancel();
        let _ = self.events_tx.send(PeerEvent::Stopped);
        self.endpoint.close().await;
        for task in &self.tasks {
            task.abort();
        }
        info!(peer_id = %self.id(), "p2p peer stopped");
    }

    /// The accept loop: accepts incoming connections and tracks their lifecycle.
    async fn accept_loop(
        endpoint: Endpoint,
        events_tx: broadcast::Sender<PeerEvent>,
        shutdown: CancellationToken,
        bus: Arc<TopicBus>,
    ) {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::debug!("accept loop cancelled");
                    return;
                }
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        // Endpoint closed.
                        return;
                    };
                    match incoming.accept() {
                        Ok(accepting) => {
                            let tx = events_tx.clone();
                            let bus = bus.clone();
                            tokio::spawn(async move {
                                match accepting.await {
                                    Ok(conn) => {
                                        let peer_id = conn.remote_id();
                                        info!(peer_id = %peer_id, "incoming connection established");
                                        bus.register_connection(conn.clone());
                                        let _ = tx.send(PeerEvent::PeerConnected { peer_id });
                                        // Keep the connection alive until it closes.
                                        let err = conn.closed().await;
                                        warn!(peer_id = %peer_id, reason = %err, "connection closed");
                                        let _ = tx.send(PeerEvent::PeerDisconnected { peer_id });
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "failed to accept incoming connection");
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "failed to start accepting incoming connection");
                        }
                    }
                }
            }
        }
    }

    /// Spawn the mDNS discovery task (task 1.3).
    fn spawn_mdns(&self) -> Result<tokio::task::JoinHandle<()>> {
        use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};

        let mdns = MdnsAddressLookup::builder()
            .build(self.endpoint.id())
            .context("failed to build mDNS address lookup")?;
        self.endpoint
            .address_lookup()
            .context("failed to access address lookup services")?
            .add(mdns.clone());

        let shutdown = self.shutdown.clone();
        let endpoint = self.endpoint.clone();
        let events_tx = self.events_tx.clone();
        let bus = self.bus.clone();

        Ok(tokio::spawn(async move {
            let mut events = mdns.subscribe().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    event = events.next() => {
                        let Some(event) = event else { return };
                        match event {
                            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                                let addr = endpoint_info.to_endpoint_addr();
                                info!(peer_id = %addr.id, "mDNS discovered peer");
                                // Auto-dial discovered peers (task 1.3).
                                match endpoint.connect(addr, ALPN).await {
                                    Ok(conn) => {
                                        let peer_id = conn.remote_id();
                                        info!(peer_id = %peer_id, "mDNS peer connected");
                                        bus.register_connection(conn.clone());
                                        let _ = events_tx.send(PeerEvent::PeerConnected { peer_id });
                                        let err = conn.closed().await;
                                        warn!(peer_id = %peer_id, reason = %err, "mDNS connection closed");
                                        let _ = events_tx.send(PeerEvent::PeerDisconnected { peer_id });
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "failed to connect to mDNS-discovered peer");
                                    }
                                }
                            }
                            DiscoveryEvent::Expired { endpoint_id } => {
                                info!(peer_id = %endpoint_id, "mDNS peer expired");
                            }
                            _ => {}
                        }
                    }
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_peer_bind_and_id_stability() {
        let key = iroh::SecretKey::generate();
        let peer1 = Peer::bind_with_key(key.clone()).await.unwrap();
        let peer2 = Peer::bind_with_key(key).await.unwrap();
        assert_eq!(peer1.id(), peer2.id());
        peer1.stop().await;
        peer2.stop().await;
    }

    #[tokio::test]
    async fn test_peer_start_stop() {
        let mut peer = Peer::bind_with_key(iroh::SecretKey::generate()).await.unwrap();
        peer.start(PeerConfig::default()).await.unwrap();
        // Give background tasks a moment to spin up.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        peer.stop().await;
    }

    #[tokio::test]
    async fn test_two_peers_connect() -> Result<()> {
        // Use distinct keys so the peers do not share an identity (and thus do
        // not read the same persisted key file).
        let mut a = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
        let mut b = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
        a.start(PeerConfig::default()).await?;
        b.start(PeerConfig::default()).await?;

        // Connect a -> b using b's address.
        let conn = a.endpoint().connect(b.addr(), ALPN).await?;
        assert_eq!(conn.remote_id(), b.id());
        conn.close(0u32.into(), b"done");

        a.stop().await;
        b.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_start_dials_connect_addrs() -> Result<()> {
        let mut a = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
        let mut b = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
        b.start(PeerConfig::default()).await?; // b runs the accept loop

        // Subscribe to a's events before it dials b via connect_addrs.
        let mut a_events = a.subscribe();
        a.start(PeerConfig {
            connect_addrs: vec![b.addr()],
            mdns: false,
        })
        .await?;

        // Wait for the connection event on a's side.
        let mut connected = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(PeerEvent::PeerConnected { .. }) = a_events.try_recv() {
                connected = true;
                break;
            }
        }
        assert!(connected, "expected a PeerConnected event after dialing");

        a.stop().await;
        b.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_mdns_discovery() -> Result<()> {
        // Two peers with distinct identities, both advertising via mDNS.
        let mut a = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
        let mut b = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
        let mut a_events = a.subscribe();
        let mut b_events = b.subscribe();

        // Start both with mDNS enabled; they should discover each other.
        a.start(PeerConfig {
            connect_addrs: vec![],
            mdns: true,
        })
        .await?;
        b.start(PeerConfig {
            connect_addrs: vec![],
            mdns: true,
        })
        .await?;

        // Wait up to ~10s for a PeerConnected event on either side.
        let mut connected = false;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Ok(PeerEvent::PeerConnected { .. }) = a_events.try_recv() {
                connected = true;
                break;
            }
            if let Ok(PeerEvent::PeerConnected { .. }) = b_events.try_recv() {
                connected = true;
                break;
            }
        }
        assert!(connected, "expected mDNS discovery to connect the peers");

        a.stop().await;
        b.stop().await;
        Ok(())
    }
}