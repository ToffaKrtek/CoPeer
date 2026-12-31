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

/// Headless CLI mode (task 7.2): `COPEER_HEADLESS=1 copeer --no-mdns [--connect <addr>]`.
///
/// Runs the real iroh endpoint + session manager without a window and serves a
/// tiny line protocol on stdin: `create|join|leave|text|html|insert|peer-info|quit`.
/// Two such processes (`--no-mdns --connect` between them) exercise the full QUIC
/// TopicBus path end-to-end without UI, closing the "network only works by hand
/// in the window" risk. Output lines are prefixed `headless:` for script parsing.
async fn headless_cli(manager: Arc<SessionManager>, peer: Arc<Peer>) -> anyhow::Result<()> {
    // `copeer --connect <this>` accepts `<id>@<host:port>` (see parse_connect_addr):
    // print a dialable address for each bound listen addr so the second process
    // can dial directly with mDNS off.
    let dial_addrs: Vec<String> = peer
        .addr()
        .addrs
        .iter()
        .map(|a| format!("{}@{}", peer.id(), a.to_string().trim_start_matches("ip:")))
        .collect();
    for da in &dial_addrs {
        println!("headless: endpoint {da}");
    }
    println!("headless: peer_id {}", peer.id());
    // `COPEER_COMMANDS=<path>`: script-friendly mode — read the line protocol from a
    // file (append-friendly: the process polls the file for new lines so a script
    // can sequence commands over time; it never EOF-exits on a live command file).
    // Default: stdin (line protocol until EOF).
    use std::io::{BufRead, Write};
    let commands_path = std::env::var("COPEER_COMMANDS").ok();
    let mut line = String::new();
    let mut file_reader: Option<std::io::BufReader<std::fs::File>> =
        commands_path.as_ref().map(|p| std::io::BufReader::new(std::fs::File::open(p).unwrap_or_else(|_| {
            // If the path doesn't exist yet, wait for the script to create it.
            loop {
                match std::fs::File::open(p) {
                    Ok(f) => break f,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
                }
            }
        })));
    let mut stdin_reader = std::io::BufReader::new(std::io::stdin());
    loop {
        line.clear();
        let read = match &mut file_reader {
            Some(f) => {
                // Poll: block on process exit only when the file is gone/ended.
                loop {
                    match f.read_line(&mut line) {
                        Ok(n) if n > 0 => break Ok(n),
                        _ => {
                            if commands_path.as_ref().map_or(false, |p| !std::path::Path::new(p).exists()) {
                                break Ok(0usize);
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                }
            }
            None => stdin_reader.read_line(&mut line),
        };
        let Ok(n) = read else { break };
        if n == 0 {
            // stdin EOF ends; command-file mode keeps the process until killed.
            if commands_path.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(4, ' ');
        let cmd = parts.next().unwrap_or("");
        let arg1 = parts.next().unwrap_or("");
        let arg2 = parts.next().unwrap_or("");
        let arg3 = parts.next().unwrap_or("");
        match cmd {
            "quit" | "exit" => {
                println!("headless: ok quit");
                let _ = manager.persist_all();
                break;
            }
            "create" => {
                let id = match manager.create(arg1).await {
                    Ok(id) => id,
                    Err(e) => {
                        println!("headless: err {}", e);
                        continue;
                    }
                };
                println!("headless: ok created {}", id.as_str());
            }
            "join" => {
                let id = copeer_core::SessionId::from(arg1.to_string());
                if let Err(e) = manager.join(id, vec![]).await {
                    println!("headless: err {}", e);
                } else {
                    println!("headless: ok joined");
                }
            }
            "leave" => {
                let id = copeer_core::SessionId::from(arg1.to_string());
                if let Err(e) = manager.leave(&id).await {
                    println!("headless: err {}", e);
                } else {
                    println!("headless: ok left");
                }
            }
            "text" => {
                let id = copeer_core::SessionId::from(arg1.to_string());
                let text = manager.session_text(&id).unwrap_or_default();
                println!("headless: ok text {}", text);
            }
            "html" => {
                let id = copeer_core::SessionId::from(arg1.to_string());
                let html = manager.session_export(&id, "html").unwrap_or_default();
                println!("headless: ok html {}", html);
            }
            "insert" => {
                // Real frontend path: a structured DocumentOp descriptor (task 6.2)
                // applied to the authoritative document and re-broadcast as Loro bytes.
                let id = copeer_core::SessionId::from(arg1.to_string());
                let pos: usize = arg2.parse().unwrap_or(0);
                let op_json =
                    serde_json::json!({"kind":"insert","pos":pos,"text":arg3,"attrs":{}}).to_string();
                if let Err(e) = manager.apply_local_document_op(&id, &op_json).await {
                    println!("headless: err {}", e);
                } else {
                    println!("headless: ok inserted");
                }
            }
            "peer-info" => {
                let addrs: Vec<String> = peer.addr().addrs.iter().map(|a| a.to_string()).collect();
                println!("headless: ok peer {} [{}]", peer.id(), addrs.join(", "));
            }
            _ => println!("headless: err unknown command {cmd}"),
        }
        let _ = std::io::stdout().flush();
    }
    Ok(())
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

    // Task 7.2 headless CLI mode: no window, line protocol on stdin; the real
    // iroh endpoint + session manager keep running (`--no-mdns --connect` from a
    // second process gives a full QUIC TopicBus round-trip without UI).
    if std::env::var("COPEER_HEADLESS").is_ok() {
        if let Err(e) = tauri::async_runtime::block_on(headless_cli(manager, peer)) {
            error!(error = %e, "headless cli failed");
            std::process::exit(3);
        }
        return;
    }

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