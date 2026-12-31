//! Integration tests for the session manager (task 4).
//!
//! Exercises create / join / leave / op relay / snapshot sync / version
//! vectors over a real [`p2pnetwork::bus::TopicBus`] (bound to a real iroh
//! endpoint but exercised in-process, no network traffic needed).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use copeer_core::SessionManager;
use copeer_core::session::DocumentOp;
use crdt::{Attrs, Document};
use p2pnetwork::bus::TopicBus;
use p2pnetwork::{Peer, TopicMessage, VersionVector, WireMessage, generate_secret_key};
use tokio::time::timeout;

/// One bound peer provides the shared topic bus for all session managers.
static FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
async fn remote_change_event_carries_op_json() -> Result<()> {
    use copeer_core::AppEvent;

    let (bus, owner) = bus().await;
    let mgr = SessionManager::new(bus.clone(), "host");
    let mut rx = mgr.subscribe();
    let sid = mgr.create("opjson").await?;
    let topic = format!("doc/{}", sid.as_str());

    let doc = Document::new();
    let op_bytes = doc.insert(0, "x", &Attrs::new()).unwrap();
    let descriptor = r#"{"kind":"insert","pos":0,"text":"x","attrs":{}}"#;

    let wire = WireMessage {
        session_id: sid.as_str().to_string(),
        op_bytes: op_bytes.clone(),
        author: "peer-remote".to_string(),
        seq: 1,
        op_json: Some(descriptor.to_string()),
    };
    bus.publish(&topic, &TopicMessage::Op(wire.clone()).to_bytes()?).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut got: Option<AppEvent> = None;
    while got.is_none() {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            ev = rx.recv() => {
                match ev {
                    Ok(e) => {
                        if matches!(e, AppEvent::RemoteChange { session_id: ref s, .. } if *s == sid) {
                            got = Some(e);
                        }
                    }
                    Err(_) => continue, // lagged/dropped — tolerable under test load
                }
            }
        }
    }
    let ev = got.expect("RemoteChange event must reach subscribers");
    match ev {
        AppEvent::RemoteChange { op_json, text, author, .. } => {
            assert_eq!(author, "peer-remote");
            assert_eq!(op_json, Some(descriptor.to_string()), "structured descriptor must reach the UI adapter for delta-apply");
            assert_eq!(text, "x");
        }
        _ => unreachable!(),
    }

    // Fallback path: an op without a structured descriptor keeps op_json None
    // (raw-bytes / catch-up / legacy peers -> UI full-text fallback).
    let wire2 = WireMessage { seq: 2, op_json: None, ..wire.clone() };
    bus.publish(&topic, &TopicMessage::Op(wire2).to_bytes()?).await?;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut got2: Option<AppEvent> = None;
    while got2.is_none() {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline2) => break,
            ev = rx.recv() => {
                match ev {
                    Ok(e) => {
                        if matches!(e, AppEvent::RemoteChange { session_id: ref s, .. } if *s == sid) {
                            got2 = Some(e);
                        }
                    }
                    Err(_) => continue,
                }
            }
        }
    }
    if let AppEvent::RemoteChange { op_json, .. } = got2.unwrap() {
        assert!(op_json.is_none(), "ops without a descriptor must stay None, not fabricate one");
    }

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

/// Sets `COPEER_DATA_DIR` to a fresh temp dir for the caller's scope and
/// restores the previous value (or unsets it) on drop.
struct ScratchDataDir {
    tmp: tempfile::TempDir,
    prev: Option<std::ffi::OsString>,
}

impl Drop for ScratchDataDir {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            unsafe { std::env::set_var("COPEER_DATA_DIR", prev); }
        } else {
            unsafe { std::env::remove_var("COPEER_DATA_DIR"); }
        }
    }
}

fn set_scratch_data_dir(_name: &str) -> ScratchDataDir {
    let tmp = tempfile::tempdir().expect("scratch data dir");
    let prev = std::env::var_os("COPEER_DATA_DIR");
    unsafe { std::env::set_var("COPEER_DATA_DIR", tmp.path()); }
    ScratchDataDir { tmp, prev }
}

/// Task 4.1/4.2 roundtrip: snapshot bytes survive `save → write → read → load`,
/// and metadata records track create / title / last_modified / delete.
#[test]
fn persistence_snapshot_and_meta_roundtrip() {
    let _lock = FIXTURE_LOCK.lock().unwrap();
    let _tmp = set_scratch_data_dir("snapshot_roundtrip");
    let sid = copeer_core::SessionId::new();
    let id = sid.as_str();

    let doc = Document::new();
    doc.insert(0, "hi there", &Attrs::new()).unwrap();
    let bytes = doc.save().unwrap();
    copeer_core::persistence::write_snapshot(id, &bytes).unwrap();

    assert!(copeer_core::persistence::snapshot_path(id).exists());
    let loaded = Document::load(&copeer_core::persistence::load_snapshot_bytes(id).unwrap()).unwrap();
    assert_eq!(loaded.text(), "hi there");

    copeer_core::persistence::upsert_meta(id, "demo").unwrap();
    let metas = copeer_core::persistence::load_metas();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].id, id);
    assert_eq!(metas[0].title, "demo");
    assert!(metas[0].created_at.ends_with('Z'));
    assert!(metas[0].last_modified.ends_with('Z'));

    copeer_core::persistence::remove_meta(id).unwrap();
    assert!(copeer_core::persistence::load_metas().is_empty());
    copeer_core::persistence::delete_snapshot(id).unwrap();
    assert!(copeer_core::persistence::load_snapshot_bytes(id).is_none());
}

/// Task 4.1/4.3 end-to-end: local edits autosave to disk within the debounce
/// window, and `join` after a "restart" opens the persisted document from the
/// disk base (network snapshot then merges on top without duplicating text).
#[tokio::test]
async fn autosave_flushes_snapshot_and_join_restores_from_disk() -> Result<()> {
    let _lock = FIXTURE_LOCK.lock().unwrap();
    let _tmp = set_scratch_data_dir("autosave_restore");
    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus.clone(), "peer-a");

    let sid = a.create("persist").await?;
    let _op = op_bytes("hi");
    a.apply_local_document_op(&sid, &serde_json::to_string(&copeer_core::session::DocumentOp::SetText { text: "hi".to_string() }).unwrap()).await?;

    // Debounce flushes ~1 s after the last edit.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let snap = std::fs::read(copeer_core::persistence::snapshot_path(sid.as_str()))?;
    assert!(!snap.is_empty(), "autosave must write a non-empty snapshot");

    // Second edit → new snapshot within another window.
    a.apply_local_document_op(
        &sid,
        &serde_json::to_string(&copeer_core::session::DocumentOp::SetText { text: "hi there".to_string() }).unwrap(),
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Simulate a restart: a fresh manager's `join` loads the disk base.
    let b = SessionManager::new(bus, "peer-b");
    b.join(sid.clone(), vec![]).await?;
    assert_eq!(b.session_text(&sid), Some("hi there".to_string()));

    // Leave both sides so their autosave tasks quiesce before the env guard
    // and tmp dir are dropped (the guard restores COPEER_DATA_DIR on drop).
    b.leave(&sid).await?;
    a.leave(&sid).await?;
    let metas = copeer_core::persistence::load_metas();
    assert!(metas.iter().any(|meta| meta.id == sid.as_str() && meta.title == "persist"));

    owner.abort();
    Ok(())
}

/// Task 7.1: end-to-end wire path (no UI). Two SessionManagers on the shared
/// topic bus (each owns its own document — independent-replica container ids are
/// avoided because Loro updates carry their container id and `apply_remote`
/// adopts it), descriptor ops on A (`apply_local_document_op` — the real
/// frontend path) relayed as wire op bytes, B's reader merges them, and the two
/// `session_document_export` fingerprints must match (identical visible text AND
/// marks), not just plain text.
#[tokio::test]
async fn two_node_wire_to_export_converges_with_marks() -> Result<()> {
    let _lock = FIXTURE_LOCK.lock().unwrap();
    let _tmp = set_scratch_data_dir("wire_export_converge");
    let (bus, owner) = bus().await;
    let a = SessionManager::new(bus.clone(), "peer-a");
    let b = SessionManager::new(bus.clone(), "peer-b");

    let sid = a.create("wire-export").await?;
    b.join(sid.clone(), vec![]).await?;

    // Positions are Unicode scalar indices (task 1.5): `len`, not byte len.
    let text = "Привет мир";
    let text_len = text.chars().count();
    let mut attrs: BTreeMap<String, String> = BTreeMap::new();
    attrs.insert("bold".to_string(), "true".to_string());
    a.apply_local_document_op(
        &sid,
        &serde_json::to_string(&DocumentOp::Insert {
            pos: 0,
            text: text.to_string(),
            attrs: BTreeMap::new(),
        })
        .unwrap(),
    )
    .await?;
    a.apply_local_document_op(
        &sid,
        &serde_json::to_string(&DocumentOp::Format {
            pos: 0,
            len: text_len,
            attrs,
        })
        .unwrap(),
    )
    .await?;

    // The op must reach B's document over the topic wire.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if b.session_text(&sid) == Some("Привет мир".to_string()) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("B never received the relayed insert op");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let export_a = a.session_document_export(&sid).expect("a document export");
    let export_b = b.session_document_export(&sid).expect("b document export");
    assert_eq!(export_a, export_b, "fingerprints differ after wire relay");
    assert!(!export_a.is_empty(), "converged document must produce a non-empty export");
    assert_eq!(b.session_text(&sid), a.session_text(&sid));

    a.leave(&sid).await?;
    b.leave(&sid).await?;
    owner.abort();
    Ok(())
}