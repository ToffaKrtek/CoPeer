//! Outgoing connection handling and address parsing (task 1.2).
//!
//! iroh has no global connection event bus like libp2p's `SwarmEvent`, so we
//! track connections manually: [`dial_and_track`] dials a remote peer, emits
//! [`PeerEvent::PeerConnected`] / [`PeerEvent::PeerDisconnected`], registers the
//! connection in the [`TopicBus`] and holds it until it closes.

use std::sync::Arc;

use anyhow::{Context, Result};
use iroh::{Endpoint, EndpointAddr, EndpointId, PublicKey};
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::bus::TopicBus;
use crate::peer::{ALPN, PeerEvent};

/// Dial a remote peer, emit connect/disconnect events, register the connection
/// in the topic bus and hold it until it closes.
///
/// Failures (e.g. unreachable address) are logged and do not panic; the task
/// simply returns.
pub async fn dial_and_track(
    endpoint: Endpoint,
    addr: EndpointAddr,
    events_tx: broadcast::Sender<PeerEvent>,
    bus: Arc<TopicBus>,
) {
    match endpoint.connect(addr, ALPN).await {
        Ok(conn) => {
            let peer_id = conn.remote_id();
            info!(peer_id = %peer_id, "outgoing connection established");
            bus.register_connection(conn.clone());
            let _ = events_tx.send(PeerEvent::PeerConnected { peer_id });
            // Hold the connection until it closes.
            let err = conn.closed().await;
            warn!(peer_id = %peer_id, reason = %err, "outgoing connection closed");
            let _ = events_tx.send(PeerEvent::PeerDisconnected { peer_id });
        }
        Err(e) => {
            warn!(error = %e, "failed to dial peer (address unreachable?)");
        }
    }
}

/// Parse a connection address from a user-supplied string (CLI flag / config).
///
/// Accepted formats:
/// - `<node-id>`: a bare Ed25519 node id (hex or base32). It is resolved via the
///   configured address lookup services (e.g. mDNS on the local network).
/// - `<node-id>@<host:port>`: a node id together with a direct IP address.
pub fn parse_connect_addr(s: &str) -> Result<EndpointAddr> {
    let s = s.trim();
    if let Some((id_str, host_port)) = s.split_once('@') {
        let id = parse_node_id(id_str)?;
        let socket = host_port
            .parse::<std::net::SocketAddr>()
            .with_context(|| format!("invalid host:port '{host_port}' in connect address '{s}'"))?;
        Ok(EndpointAddr::new(id).with_ip_addr(socket))
    } else {
        let id = parse_node_id(s)?;
        Ok(EndpointAddr::new(id))
    }
}

fn parse_node_id(s: &str) -> Result<EndpointId> {
    s.parse::<PublicKey>()
        .map_err(|e| anyhow::anyhow!("invalid node id '{s}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_bare_node_id() {
        let key = iroh::SecretKey::generate();
        let id = key.public();
        let addr = parse_connect_addr(&id.to_string()).unwrap();
        assert_eq!(addr.id, id);
        assert!(addr.addrs.is_empty());
    }

    #[test]
    fn test_parse_node_id_with_ip() {
        let key = iroh::SecretKey::generate();
        let id = key.public();
        let addr = parse_connect_addr(&format!("{id}@127.0.0.1:7777")).unwrap();
        assert_eq!(addr.id, id);
        assert_eq!(addr.ip_addrs().count(), 1);
    }

    #[test]
    fn test_parse_invalid() {
        assert!(parse_connect_addr("not-a-valid-id").is_err());
        assert!(parse_connect_addr("aaaa@not-a-port").is_err());
    }
}