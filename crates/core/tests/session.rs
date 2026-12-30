//! Integration tests for the session manager (task 4).
//!
//! Exercises create / join / leave / op relay / snapshot sync / version
//! vectors over a real [`p2pnetwork::bus::TopicBus`] (bound to a real iroh
//! endpoint but exercised in-process, no network traffic needed).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use copeer_core::SessionManager;
use crdt::{Attrs, Document};
use p2pnetwork::bus::TopicBus;
use p2pnetwork::{Peer, VersionVector, generate_secret_key};
use tokio::time::timeout;

/// One bound peer provides the shared topic bus for all session managers.
async fn bus() -> (Arc<TopicBus>, tokio::task::JoinHandle<()>) {
    let peer = Peer::bind_with_key(generate_secret_key())
        .await
        .expect("bind peer");
    let bus = peer.bus();
    let handle = tokio::spawn(async move {
        // Keep the bound endpoint alive (its accept loop if started).
        let _peer = peer;
        loop {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    (bus, handle)
}

fn op_bytes(text: &str) -> Vec<u8> {
    let doc = Document::new();
    doc.insert(0, text, &Attrs::new()).unwrap()
}

#[tokio::test]
async fn create_list_and_leave() -> Result<()> {
    let (bus, owner) = bus().await;
    let mgr = SessionManager::new(bus.clone(), "peer-a");
    let sid = mgr.create("demo").await?;

    let list = mgr.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, sid);
    assert_eq!(list[0].title, "demo");
    assert_eq!(mgr.session_text(&sid), Some(String::new()));

    mgr.leave(&sid).await?;
    assert!(mgr.list().is_empty());
    assert_eq!(mgr.session_text(&sid), None);

    owner.abort();
    Ok(())
}

#[tokio::test]
async fn remote_op_relay_over_topic() -> Result<()> {
    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus.clone(), "peer-a");
    let b = SessionManager::new(bus.clone(), "peer-b");

    let sid = a.create("relay").await?;
    // B joins the same topic (A's doc is empty yet -> no snapshot answered).
    b.join(sid.clone(), vec![]).await?;

    let op = op_bytes("hi");
    a.apply_local_change(&sid, &op).await?;

    // B's reader must relay the op into B's document.
    let text = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(t) = b.session_text(&sid) {
                if !t.is_empty() {
                    return t;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("B should receive the relayed op");

    assert_eq!(text, "hi");
    assert_eq!(a.session_text(&sid), Some("hi".to_string()));

    // Second application is idempotent (no duplicate text).
    a.apply_local_change(&sid, &op).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(a.session_text(&sid), Some("hi".to_string()));

    owner.abort();
    Ok(())
}

#[tokio::test]
async fn snapshot_sync_on_join() -> Result<()> {
    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus.clone(), "peer-a");
    let b = SessionManager::new(bus.clone(), "peer-b");

    let sid = a.create("sync").await?;
    // Give A a non-empty document so it will answer snapshot requests.
    let op = op_bytes("hello");
    a.apply_local_change(&sid, &op).await?;
    assert_eq!(a.session_text(&sid), Some("hello".to_string()));

    // B joins and should receive A's snapshot within the snapshot wait window.
    b.join(sid.clone(), vec![]).await?;
    let got = b.session_text(&sid);
    assert_eq!(got, Some("hello".to_string()), "B must load A's snapshot");

    // A's own doc is untouched by the join handshake.
    assert_eq!(a.session_text(&sid), Some("hello".to_string()));

    owner.abort();
    Ok(())
}

#[tokio::test]
async fn join_empty_network_starts_empty() -> Result<()> {
    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus.clone(), "peer-a");
    let b = SessionManager::new(bus.clone(), "peer-b");

    let sid = a.create("empty").await?;
    // A keeps an empty document -> no snapshot answer for B.
    b.join(sid.clone(), vec![]).await?;
    // B starts from an empty document without errors.
    assert_eq!(b.session_text(&sid), Some(String::new()));

    owner.abort();
    Ok(())
}

#[tokio::test]
async fn version_vector_and_ops_needed_for() -> Result<()> {
    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus.clone(), "peer-a");

    let sid = a.create("vv").await?;
    let op1 = op_bytes("a");
    let op2 = op_bytes("b");
    let op3 = op_bytes("c");
    a.apply_local_change(&sid, &op1).await?;
    a.apply_local_change(&sid, &op2).await?;
    a.apply_local_change(&sid, &op3).await?;

    // A peer with nothing needs everything.
    let empty_vv = VersionVector::new();
    let needed = a.ops_needed_for(&sid, &empty_vv);
    assert_eq!(needed.len(), 3, "expected 3 ops, got {needed:?}");

    // A peer that already has seq 1 (author peer-a) only needs ops 2 and 3.
    let partial_vv = VersionVector(vec![("peer-a".to_string(), 1)]);
    let needed_partial = a.ops_needed_for(&sid, &partial_vv);
    assert_eq!(needed_partial.len(), 2);
    assert_eq!(needed_partial[0].0, "peer-a");
    assert_eq!(needed_partial[0].1, 2);

    owner.abort();
    Ok(())
}

#[tokio::test]
async fn session_manager_bus_publish_subscribe() -> Result<()> {
    use copeer_core::AppEvent;

    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus, "peer-a");
    let mut rx = a.subscribe();

    let sid = a.create("bus").await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let (mut got_created, mut got_list_changed) = (false, false);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            ev = rx.recv() => {
                match ev {
                    Ok(AppEvent::SessionCreated { session_id }) if session_id == sid => got_created = true,
                    Ok(AppEvent::SessionListChanged { sessions }) if sessions.contains(&sid) => got_list_changed = true,
                    Ok(_) => {}
                    Err(_) => continue, // lagged/dropped — tolerable under test load
                }
            }
        }
    }
    assert!(got_created, "SessionCreated event must reach subscribers");
    assert!(got_list_changed, "SessionListChanged event must reach subscribers");

    owner.abort();
    Ok(())
}