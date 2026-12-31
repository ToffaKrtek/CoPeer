//! Integration tests for the topic bus (task 2): publish/subscribe across three
//! peers, deduplication, unsubscribe and message-size limits.

use std::time::Duration;

use anyhow::Result;
use p2pnetwork::{MAX_MESSAGE_SIZE, Peer, PeerConfig, WireMessage};
use tokio::time::timeout;

/// Build a fully connected triangle of three peers: a -> b, b -> c, c -> a.
async fn triangle() -> Result<(Peer, Peer, Peer)> {
    let mut a = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
    let mut b = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
    let mut c = Peer::bind_with_key(iroh::SecretKey::generate()).await?;

    let a_addr = a.addr();
    let b_addr = b.addr();
    let c_addr = c.addr();

    a.start(PeerConfig {
        connect_addrs: vec![b_addr],
        mdns: false,
    })
    .await?;
    b.start(PeerConfig {
        connect_addrs: vec![c_addr],
        mdns: false,
    })
    .await?;
    c.start(PeerConfig {
        connect_addrs: vec![a_addr],
        mdns: false,
    })
    .await?;

    // Give connections time to establish (all local, usually < 100ms).
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok((a, b, c))
}

async fn stop_all(a: Peer, b: Peer, c: Peer) {
    a.stop().await;
    b.stop().await;
    c.stop().await;
}

#[tokio::test]
async fn test_publish_reaches_all_subscribers() -> Result<()> {
    let (a, b, c) = triangle().await?;

    let mut rx_a = a.bus().subscribe("test-topic").await?;
    let mut rx_b = b.bus().subscribe("test-topic").await?;
    let mut rx_c = c.bus().subscribe("test-topic").await?;

    // Let subscription announcements reach the peers.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let payload = b"hello from a";
    let id = a.bus().publish("test-topic", payload).await?;

    // All three nodes receive the message (a locally, b and c over the network).
    let msg_b = timeout(Duration::from_secs(2), rx_b.recv())
        .await?
        .expect("b should receive the message");
    let msg_c = timeout(Duration::from_secs(2), rx_c.recv())
        .await?
        .expect("c should receive the message");
    let msg_a = timeout(Duration::from_secs(2), rx_a.recv())
        .await?
        .expect("a should receive its own message locally");

    assert_eq!(msg_b.payload, payload);
    assert_eq!(msg_c.payload, payload);
    assert_eq!(msg_a.payload, payload);
    assert_eq!(msg_b.message_id, id);
    assert_eq!(msg_c.message_id, id);
    assert_eq!(msg_b.author, a.id());
    assert_eq!(msg_c.author, a.id());

    stop_all(a, b, c).await;
    Ok(())
}

#[tokio::test]
async fn test_dedup_and_unsubscribe() -> Result<()> {
    let (a, b, c) = triangle().await?;

    let _rx_a = a.bus().subscribe("t").await?;
    let mut rx_b = b.bus().subscribe("t").await?;
    let mut rx_c = c.bus().subscribe("t").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // First publish: everyone gets it.
    let id1 = a.bus().publish("t", b"same-payload").await?;
    let msg_b = timeout(Duration::from_secs(2), rx_b.recv()).await?.unwrap();
    assert_eq!(msg_b.message_id, id1);
    let _ = timeout(Duration::from_secs(2), rx_c.recv()).await?.unwrap();

    // Same payload again: MessageId deduplicates, b must not receive it again.
    let id2 = a.bus().publish("t", b"same-payload").await?;
    assert_eq!(id1, id2);
    let dup = timeout(Duration::from_millis(400), rx_b.recv()).await;
    assert!(dup.is_err(), "duplicate message must be dropped");

    // Unsubscribe c, publish a new payload: only b gets it.
    c.bus().unsubscribe("t").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    a.bus().publish("t", b"after-unsubscribe").await?;

    let msg_b = timeout(Duration::from_secs(2), rx_b.recv())
        .await?
        .expect("b still receives messages");
    assert_eq!(msg_b.payload, b"after-unsubscribe");

    let msg_c = timeout(Duration::from_millis(400), rx_c.recv()).await;
    match msg_c {
        // Either the channel was closed by `unsubscribe` (None) or nothing
        // arrived within the timeout (Err). Both mean no message was delivered.
        Err(_) | Ok(None) => {}
        Ok(Some(m)) => panic!("unsubscribed c received a message: {:?}", m.payload),
    }

    stop_all(a, b, c).await;
    Ok(())
}

#[tokio::test]
async fn test_message_size_limit() -> Result<()> {
    let mut a = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
    a.start(PeerConfig::default()).await?;
    let _rx = a.bus().subscribe("t").await?;

    // Oversized message is rejected and does not crash the node.
    let big = vec![0u8; MAX_MESSAGE_SIZE + 1];
    assert!(a.bus().publish("t", &big).await.is_err());

    // The node is still alive and accepts normal messages.
    let id = a.bus().publish("t", b"small").await?;
    assert_eq!(id.len(), 32);

    a.stop().await;
    Ok(())
}

#[tokio::test]
async fn test_backpressure_does_not_grow_or_panic() -> Result<()> {
    let mut a = Peer::bind_with_key(iroh::SecretKey::generate()).await?;
    a.start(PeerConfig::default()).await?;

    // Subscribe but never read from the receiver.
    let _rx = a.bus().subscribe("slow").await?;

    // Publish more messages than the channel capacity.
    for i in 0..(p2pnetwork::SUBSCRIBER_CHANNEL_CAPACITY + 100) {
        let payload = i.to_be_bytes();
        // Publishing must not fail or block forever when the channel is full.
        a.bus().publish("slow", &payload).await?;
    }

    // Node is still alive.
    assert_eq!(a.bus().publish("slow", b"ok").await?.len(), 32);

    a.stop().await;
    Ok(())
}

#[tokio::test]
async fn test_wire_message_over_topic() -> Result<()> {
    let (a, b, c) = triangle().await?;

    let mut rx_b = b.bus().subscribe("doc/session-1").await?;
    let _rx_c = c.bus().subscribe("doc/session-1").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let wire = WireMessage {
        session_id: "session-1".to_string(),
        op_bytes: vec![1, 2, 3],
        author: a.id().to_string(),
        seq: 1,
        op_json: None,
    };
    a.bus()
        .publish("doc/session-1", &wire.to_bytes()?)
        .await?;

    let msg = timeout(Duration::from_secs(2), rx_b.recv()).await?.unwrap();
    let decoded = WireMessage::from_bytes(&msg.payload)?;
    assert_eq!(decoded, wire);

    stop_all(a, b, c).await;
    Ok(())
}