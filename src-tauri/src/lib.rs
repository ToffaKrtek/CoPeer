//! CoPeer Tauri application (task 5: Rust ↔ React bridge).
//!
//! The p2p peer and the [`copeer_core::SessionManager`] are managed application
//! state. Tauri commands (5.1) mutate sessions; a background bridge reads the
//! unified [`copeer_core::AppEvent`] bus and the [`p2pnetwork::PeerEvent`] bus and
//! re-emits them as Tauri events via [`tauri::Manager::emit_all`] (5.2, 5.3).

mod events;

use std::sync::Arc;

use copeer_core::{SessionId, SessionManager};
use p2pnetwork::{Peer, parse_peer_args};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

/// Application state: the session manager (single source of truth for documents)
/// and the bound p2p peer (kept alive for its accept loop / mDNS).
#[derive(Clone)]
struct AppState {
    manager: Arc<SessionManager>,
    peer: Arc<Peer>,
}

/// Session id as created (task 5.1).
#[derive(Serialize)]
struct SessionCreated {
    session_id: String,
}

/// Create a document session and announce it.
#[tauri::command]
async fn create_session(title: String, state: tauri::State<'_, AppState>) -> Result<SessionCreated, String> {
    let session_id = state
        .manager
        .create(&title)
        .await
        .map_err(|e| {
            error!(error = %e, "create_session failed");
            e.to_string()
        })?;
    Ok(SessionCreated {
        session_id: session_id.as_str().to_string(),
    })
}

/// Join an existing session (snapshot sync happens in the session layer).
#[tauri::command]
async fn join_session(
    session_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let id = SessionId::from(session_id);
    state
        .manager
        .join(id, vec![])
        .await
        .map_err(|e| {
            error!(error = %e, "join_session failed");
            e.to_string()
        })?;
    Ok(())
}

/// Leave a session: unsubscribe and drop the document.
#[tauri::command]
async fn leave_session(
    session_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let id = SessionId::from(session_id);
    state
        .manager
        .leave(&id)
        .await
        .map_err(|e| {
            error!(error = %e, "leave_session failed");
            e.to_string()
        })?;
    Ok(())
}

/// Apply a local CRDT operation (bytes produced by the frontend adapter or
/// `crdt::Document`) and relay it to the session topic.
#[tauri::command]
async fn apply_local_change(
    session_id: String,
    op_bytes: Vec<u8>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let id = SessionId::from(session_id);
    state
        .manager
        .apply_local_change(&id, &op_bytes)
        .await
        .map_err(|e| {
            error!(error = %e, "apply_local_change failed");
            e.to_string()
        })?;
    Ok(())
}

/// Full self-contained snapshot of a session's document (task 3.4 / 5.1).
#[tauri::command]
async fn get_snapshot(
    session_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<u8>, String> {
    let id = SessionId::from(session_id);
    state.manager.session_snapshot(&id).map_err(|e| e.to_string())
}

/// Current visible text of a session document (task 6.2 adapter sync).
#[tauri::command]
fn get_document_text(session_id: String, state: tauri::State<'_, AppState>) -> Result<String, String> {
    let id = SessionId::from(session_id);
    Ok(state.manager.session_text(&id).unwrap_or_default())
}

/// User-facing document export (task 3.2): `"html"` rich markup or plain text.
#[tauri::command]
fn export_document(
    session_id: String,
    format: String,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    let id = SessionId::from(session_id);
    state
        .manager
        .session_export(&id, &format)
        .map_err(|e| e.to_string())
}

/// Write `content` to `path` on the local disk (task 3.2 save step).
#[tauri::command]
fn save_file(path: String, content: String) -> Result<(), String> {
    std::fs::write(&path, content).map_err(|e| e.to_string())
}

/// Persisted sessions (task 4.2): active sessions overlaid on the metadata
/// records from `sessions.json` — sidebar titles before a session is joined.
#[tauri::command]
fn list_sessions(state: tauri::State<'_, AppState>) -> Result<Vec<(String, String)>, String> {
    use std::collections::BTreeMap;

    let mut entries: BTreeMap<String, String> = copeer_core::persistence::load_metas()
        .into_iter()
        .map(|meta| (meta.id, meta.title))
        .collect();
    for info in state.manager.list() {
        entries.insert(info.id.as_str().to_string(), info.title);
    }
    Ok(entries.into_iter().collect())
}

/// Delete a session permanently: leave, drop the snapshot file and the
/// metadata record (task 4.2).
#[tauri::command]
async fn delete_session(
    session_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let id = SessionId::from(session_id);
    let _ = state.manager.leave(&id).await.map_err(|e| e.to_string());
    let _ = copeer_core::persistence::delete_snapshot(id.as_str());
    let _ = copeer_core::persistence::remove_meta(id.as_str());
    Ok(())
}

/// Apply a frontend document edit descriptor (task 6.2).
///
/// `op_json` is a [`cohere_core::DocumentOp`] JSON (`kind`-tagged): insert /
/// delete / format / unformat / set_text. The descriptor is applied to the
/// authoritative Rust document and re-broadcast as divergence-free Loro bytes.
#[tauri::command]
async fn apply_local_document_op(
    session_id: String,
    op_json: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let id = SessionId::from(session_id);
    state
        .manager
        .apply_local_document_op(&id, &op_json)
        .await
        .map_err(|e| {
            error!(error = %e, "apply_local_document_op failed");
            e.to_string()
        })?;
    Ok(())
}

/// This node's identity and listen addresses, human-readable (task 1.1).
#[tauri::command]
fn get_peer_info(state: tauri::State<'_, AppState>) -> String {
    let peer = &state.peer;
    let addrs: Vec<String> = peer.addr().addrs.iter().map(|a| a.to_string()).collect();
    format!("{} [{}]", peer.id(), addrs.join(", "))
}

/// Read the unified session bus and the peer bus, re-emit as Tauri events (5.2).
async fn event_bridge(app: AppHandle, manager: Arc<SessionManager>, peer: Arc<Peer>) {
    let mut app_rx = manager.subscribe();
    let mut peer_rx = peer.subscribe();
    loop {
        tokio::select! {
            ev = app_rx.recv() => {
                let Ok(ev) = ev else { continue };
                if let Some((name, payload)) = events::app_event_to_tauri(&ev) {
                    let _ = app.emit(name, payload);
                }
            }
            ev = peer_rx.recv() => {
                let Ok(ev) = ev else { continue };
                if let Some((name, payload)) = events::peer_event_to_tauri(&ev) {
                    let _ = app.emit(name, payload);
                }
            }
        }
    }
}

// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Structured logging to stderr; RUST_LOG overrides the default `info` level.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    // Parse p2p-related CLI flags (--connect, --no-mdns). Unknown args are ignored.
    let config = match parse_peer_args(std::env::args()) {
        Ok(cfg) => cfg,
        Err(e) => {
            error!(error = %e, "failed to parse CLI arguments");
            std::process::exit(2);
        }
    };

    // Bind and start the p2p peer, then create the session manager on its bus.
    let (manager, peer) = match tauri::async_runtime::block_on(async {
        let mut peer = Peer::bind().await?;
        peer.start(config).await?;
        info!(peer_id = %peer.id(), "p2p peer started");

        let manager = SessionManager::new(peer.bus(), peer.id().to_string());
        Ok::<_, anyhow::Error>((Arc::new(manager), Arc::new(peer)))
    }) {
        Ok((m, p)) => (m, p),
        Err(e) => {
            error!(error = %e, "failed to start p2p peer");
            std::process::exit(1);
        }
    };

    let state = AppState { manager: manager.clone(), peer: peer.clone() };

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            create_session,
            join_session,
            leave_session,
            apply_local_change,
            apply_local_document_op,
            list_sessions,
            get_snapshot,
            get_document_text,
            export_document,
            save_file,
            delete_session,
            get_peer_info,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // Bridge the in-process buses to the UI event loop (5.2, 5.3).
    let handle = app.handle().clone();
    tauri::async_runtime::spawn(event_bridge(handle, manager, peer));

    app.run(move |app_handle, event| match event {
        tauri::RunEvent::Exit => {
            // Forced snapshot of every active session on clean shutdown (task 4.1).
            let _ = app_handle.state::<AppState>().manager.persist_all();
            info!("shutting down");
        }
        _ => {}
    });
}