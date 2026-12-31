//! Local persistence for sessions (task 4): snapshots + session metadata.
//!
//! Layout under [`data_dir`] (`COPEER_DATA_DIR` env override, else
//! `dirs::data_dir()/copeer`):
//!   - `sessions/<session_id>.bin` — [`Document::save`] snapshots (task 4.1)
//!   - `sessions.json` — metadata array `{id, title, created_at, last_modified}`
//!     (ISO-8601 UTC, task 4.2)

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

use chrono::Utc;
use serde::{Deserialize, Serialize};

const DATA_DIR_NAME: &str = "copeer";
const SESSIONS_DIR_NAME: &str = "sessions";
const META_FILE_NAME: &str = "sessions.json";

/// Metadata record for a known session (task 4.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    /// ISO-8601 UTC, e.g. `2026-12-31T12:34:56Z`.
    pub created_at: String,
    /// ISO-8601 UTC; updated on create/join/leave/autosave.
    pub last_modified: String,
}

/// Root data directory (`COPEER_DATA_DIR` or `XDG data dir/copeer`).
///
/// The env override exists so tests (and a second app instance) can point at a
/// scratch directory instead of the user-wide `~/.local/share/copeer`. Under
/// `#[cfg(test)]` the default is a per-process scratch dir under the system
/// temp: autosave tasks spawned inside unit/integration tests outlive the test
/// body and would otherwise race on the real user-wide directory across
/// parallel test binaries.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = env::var_os("COPEER_DATA_DIR").map(PathBuf::from) {
        return dir;
    }
    if cfg!(test) {
        return std::env::temp_dir()
            .join("copeer-test")
            .join(format!("{}", std::process::id()));
    }
    dirs::data_dir()
        .map(|dir| dir.join(DATA_DIR_NAME))
        .unwrap_or_else(|| PathBuf::from(".copeer-data"))
}

fn sessions_dir() -> PathBuf {
    data_dir().join(SESSIONS_DIR_NAME)
}

fn meta_path() -> PathBuf {
    data_dir().join(META_FILE_NAME)
}

/// Path of the snapshot file for a session id.
pub fn snapshot_path(session_id: &str) -> PathBuf {
    sessions_dir().join(format!("{session_id}.bin"))
}

fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn ensure_dirs() -> io::Result<()> {
    fs::create_dir_all(sessions_dir())
}

/// Serialize all `sessions.json` read-modify-write sequences (load → mutate →
/// save). Background autosave tasks from different tests flush concurrently
/// and previously clobbered each other's records (lost update on a shared
/// file); the lock makes every upsert/touch/remove atomic w.r.t. the file.
static METAS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Current metadata records, empty when the file is missing or malformed.
pub fn load_metas() -> Vec<SessionMeta> {
    let Ok(bytes) = fs::read(meta_path()) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_metas(metas: &[SessionMeta]) -> io::Result<()> {
    let json = serde_json::to_string(metas).map_err(io::Error::other)?;
    fs::create_dir_all(data_dir())?;
    fs::write(meta_path(), json)
}

/// Insert or update a session's metadata record (title only replaced when
/// non-empty; `created_at` is kept on updates).
pub fn upsert_meta(session_id: &str, title: &str) -> io::Result<()> {
    let _guard = METAS_LOCK.lock().unwrap();
    let mut metas = load_metas();
    let now = now_iso();
    if let Some(meta) = metas.iter_mut().find(|meta| meta.id == session_id) {
        if !title.is_empty() {
            meta.title = title.to_owned();
        }
        meta.last_modified = now;
    } else {
        metas.push(SessionMeta {
            id: session_id.to_owned(),
            title: title.to_owned(),
            created_at: now.clone(),
            last_modified: now,
        });
    }
    metas.sort_by(|a, b| a.id.cmp(&b.id));
    save_metas(&metas)
}

/// Bump `last_modified` for an existing session (leave / autosave heartbeat).
/// Never creates a record: a foreign session's heartbeat must not resurrect a
/// deleted session or invent a title-less record.
pub fn touch_meta(session_id: &str) {
    let _guard = METAS_LOCK.lock().unwrap();
    let mut metas = load_metas();
    if let Some(meta) = metas.iter_mut().find(|meta| meta.id == session_id) {
        meta.last_modified = now_iso();
        let _ = save_metas(&metas);
    }
}

/// Remove a session's metadata record.
pub fn remove_meta(session_id: &str) -> io::Result<()> {
    let _guard = METAS_LOCK.lock().unwrap();
    let mut metas = load_metas();
    metas.retain(|meta| meta.id != session_id);
    save_metas(&metas)
}

/// Persist a session snapshot (`Document::save` bytes).
pub fn write_snapshot(session_id: &str, bytes: &[u8]) -> io::Result<()> {
    ensure_dirs()?;
    fs::write(snapshot_path(session_id), bytes)
}

/// Read a session snapshot from disk, if present (task 4.3 disk base).
pub fn load_snapshot_bytes(session_id: &str) -> Option<Vec<u8>> {
    fs::read(snapshot_path(session_id)).ok()
}

/// Delete a session's snapshot file.
pub fn delete_snapshot(session_id: &str) -> io::Result<()> {
    let path = snapshot_path(session_id);
    if path.exists() {
        fs::remove_file(path)
    } else {
        Ok(())
    }
}
