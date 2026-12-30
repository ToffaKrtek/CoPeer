// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
use std::sync::Arc;

use p2pnetwork::{Peer, parse_peer_args};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

/// Application state holding the running p2p peer.
struct PeerState(Arc<Peer>);

/// Return this node's identity and listen addresses as a human-readable string.
#[tauri::command]
fn get_peer_info(state: tauri::State<'_, PeerState>) -> String {
    let peer = &state.0;
    let addrs: Vec<String> = peer.addr().addrs.iter().map(|a| a.to_string()).collect();
    format!("{} [{}]", peer.id(), addrs.join(", "))
}

// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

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

    // Bind and start the p2p peer before the UI comes up.
    let peer = tauri::async_runtime::block_on(async {
        let mut peer = Peer::bind().await?;
        peer.start(config).await?;
        Ok::<_, anyhow::Error>(peer)
    });
    let peer = match peer {
        Ok(peer) => Arc::new(peer),
        Err(e) => {
            error!(error = %e, "failed to start p2p peer");
            std::process::exit(1);
        }
    };
    info!(peer_id = %peer.id(), "p2p peer started");

    let shutdown_peer = peer.clone();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(PeerState(peer))
        .invoke_handler(tauri::generate_handler![greet, get_peer_info])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(move |_app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            // Graceful shutdown: close all connections and stop background tasks.
            tauri::async_runtime::block_on(shutdown_peer.stop());
        }
    });
}