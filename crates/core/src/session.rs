//! Session manager (task 4): binds CRDT documents to topic-based message buses.
//!
//! A [`SessionManager`] owns an [`p2pnetwork::bus::TopicBus`] and the local
//! [`iroh::EndpointId`]. It tracks active document sessions, each pinned to a
//! topic `doc/<session_id>`, relays local and remote CRDT operations, and
//! synchronises snapshots when a peer joins an existing session (tasks 4.1,
//! 4.2, 4.3).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}};
use std::time::{Duration, Instant};
use tokio::sync::watch;

use anyhow::{Result, anyhow};
use crate::persistence;
use crdt::{Attrs, Document};
use p2pnetwork::{GossipMessage, TopicBus, TopicMessage, VersionVector, WireMessage};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Time a joining peer waits for a `SnapshotResponse` before starting from an
/// empty document (task 4.2).
const SNAPSHOT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Debounce window after the last local edit before an autosave flushes the
/// snapshot to disk (task 4.1). Only one flush happens per idle window: once
/// flushed, the task waits for the next edit before re-arming the timer.
const AUTOSAVE_DEBOUNCE: Duration = Duration::from_secs(1);

/// Identifier of a document session (hex-encoded random 128-bit value).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(String);

impl SessionId {
    /// Create a new random session id.
    pub fn new() -> Self {
        Self(format!("{:032x}", rand::random::<u128>()))
    }

    /// Session id as the `doc/<id>` topic name.
    pub fn topic(&self) -> String {
        format!("doc/{}", self.0)
    }

    /// Raw hex id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for SessionId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Information about a session reported by [`SessionManager::list`].
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: SessionId,
    pub title: String,
    pub created_at: Instant,
}

/// Stored, ordered wire operations for catch-up synchronisation (task 4.3).
#[derive(Debug, Clone)]
struct AppliedOp {
    author: String,
    seq: u64,
    bytes: Vec<u8>,
}

/// An active session managed by [`SessionManager`].
struct ActiveSession {
    title: String,
    created_at: Instant,
    doc: Arc<Mutex<Document>>,
    topic: String,
    reader: JoinHandle<()>,
    /// Fires on every local edit; its drop signals the autosave task to exit.
    debounce_tx: watch::Sender<Instant>,
    /// Flushes the session snapshot ~1 s after the last local edit (task 4.1).
    autosave: JoinHandle<()>,
}

/// Events emitted by the session layer (task 5.3: unified in-process bus).
#[derive(Debug, Clone)]
pub enum AppEvent {
    SessionCreated { session_id: SessionId },
    SessionLeft { session_id: SessionId },
    /// A remote peer is participating in (has been seen on) this session topic.
    PeerJoinedOnSession { session_id: SessionId, peer_id: String },
    RemoteChange {
        session_id: SessionId,
        /// Divergence-free Loro update (authoritative on the wire, task 3 ADR).
        op_bytes: Vec<u8>,
        /// Local-adapter descriptor that produced the change (JSON), if any.
        op_json: Option<String>,
        /// Visible text after the change, for cheap UI re-sync (task 6.2).
        text: String,
        author: String,
    },
    SessionListChanged { sessions: Vec<SessionId> },
}

/// A document edit descriptor the frontend adapter emits (task 6.2).
///
/// Positions are Unicode scalar indices, matching [`crdt::Document`]. These are
/// interpreted against the authoritative Rust document (same process), then
/// re-broadcast as divergence-free Loro bytes to other peers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocumentOp {
    Insert { pos: usize, text: String, attrs: std::collections::BTreeMap<String, String> },
    Delete { pos: usize, len: usize },
    Format { pos: usize, len: usize, attrs: std::collections::BTreeMap<String, String> },
    Unformat { pos: usize, len: usize, keys: Vec<String> },
    /// Full-content replace (used by the adapter when a fine delta is hard).
    SetText { text: String },
    /// Wraps the plain-text range in a list block of `list_kind` (`"bullet"` |
    /// `"ordered"`). Positions are Unicode scalar indices (task 2.5).
    WrapList { pos: usize, len: usize, list_kind: String },
    /// Removes the list attribute from the range (task 2.5).
    UnwrapList { pos: usize, len: usize, list_kind: String },
}

impl Default for DocumentOp {
    fn default() -> Self {
        DocumentOp::SetText { text: String::new() }
    }
}

impl DocumentOp {
    /// Human-readable JSON form (sent from the frontend over Tauri invoke).
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Convert UI string-attrs into CRDT attrs (all values stored as strings; the
/// frontend adapter sends `"true"`/`"false"` for booleans).
fn attrs_from_map(map: &std::collections::BTreeMap<String, String>) -> Attrs {
    let mut attrs = Attrs::new();
    for (k, v) in map {
        attrs = attrs.with_str(k, v);
    }
    attrs
}

impl From<String> for DocumentOp {
    fn from(value: String) -> Self {
        serde_json::from_str(&value).unwrap_or(DocumentOp::SetText { text: value })
    }
}

/// A wrapper so the manager can parse JSON without serde_json in the public
/// signature (deserialize errors become anyhow below).
impl TryFrom<&str> for DocumentOp {
    type Error = anyhow::Error;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Ok(serde_json::from_str(value)?)
    }
}

/// Session manager tying CRDT documents to the topic bus.
pub struct SessionManager {
    bus: Arc<TopicBus>,
    peer_id: String,
    sessions: Mutex<HashMap<SessionId, ActiveSession>>,
    /// Local sequence counter for ops authored by this node (task 4.3).
    local_seq: Arc<AtomicU64>,
    /// Per-session ordered op log for catch-up (task 4.3).
    op_log: Arc<Mutex<HashMap<SessionId, VecDeque<AppliedOp>>>>,
    events: broadcast::Sender<AppEvent>,
}

impl SessionManager {
    /// Create a manager on top of `bus` for the local peer.
    pub fn new(bus: Arc<TopicBus>, peer_id: impl Into<String>) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            bus,
            peer_id: peer_id.into(),
            sessions: Mutex::new(HashMap::new()),
            local_seq: Arc::new(AtomicU64::new(0)),
            op_log: Arc::new(Mutex::new(HashMap::new())),
            events,
        }
    }

    /// Subscribe to the unified event bus.
    pub fn subscribe(&self) -> broadcast::Receiver<AppEvent> {
        self.events.subscribe()
    }

    /// Current plain text of a session's document (for tests / UI).
    pub fn session_text(&self, session_id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .unwrap()
            .get(session_id)
            .map(|s| s.doc.lock().unwrap().text())
    }

    /// Snapshot bytes of a session's document (task 3.4 / task 7).
    pub fn session_snapshot(&self, session_id: &SessionId) -> Result<Vec<u8>> {
        let sessions = self.sessions.lock().unwrap();
        let s = sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("unknown session {}", session_id))?;
        s.doc.lock().unwrap().save()
    }

    /// User-facing export of a session's document (task 3.1/3.2).
    ///
    /// `format` selects `"html"` (rich markup) or anything else (plain text).
    pub fn session_export(&self, session_id: &SessionId, format: &str) -> Result<String> {
        let sessions = self.sessions.lock().unwrap();
        let s = sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("unknown session {}", session_id))?;
        let doc = s.doc.lock().unwrap();
        Ok(match format {
            "html" => doc.export_html(),
            _ => doc.export_text(),
        })
    }

    /// Deterministic `export()` fingerprint of a session's document (task 7.1
    /// convergence checks: identical visible text + marks ⇒ identical bytes).
    pub fn session_document_export(&self, session_id: &SessionId) -> Option<Vec<u8>> {
        let sessions = self.sessions.lock().unwrap();
        let s = sessions.get(session_id)?;
        Some(s.doc.lock().unwrap().export())
    }

    /// Create a new session with a fresh empty document, subscribed to
    /// `doc/<session_id>`.
    pub async fn create(&self, title: &str) -> Result<SessionId> {
        let session_id = SessionId::new();
        let topic = session_id.topic();
        // If a snapshot survived from a previous run, fork from it instead of
        // an empty document (task 4.3). Disk base is "ours", so container ids
        // match the persisted lineage (the shared-base pitfall, task 2 note).
        let doc = Arc::new(Mutex::new(Self::load_doc_from_disk_or_empty(&session_id)));
        let rx = self.bus.subscribe(&topic).await?;

        let (debounce_tx, autosave) = Self::spawn_autosave(session_id.clone(), doc.clone());
        let reader = self.spawn_reader(session_id.clone(), topic.clone(), doc.clone(), rx, None);

        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.insert(
                session_id.clone(),
                ActiveSession {
                    title: title.to_owned(),
                    created_at: Instant::now(),
                    doc,
                    topic,
                    reader,
                    debounce_tx,
                    autosave,
                },
            );
        }
        // Metadata record for the sidebar before the first autosave (task 4.2).
        let _ = persistence::upsert_meta(&session_id.0, title);
        info!(session_id = %session_id, title = title, "session created");
        self.emit_session_created(&session_id);
        Ok(session_id)
    }

    /// Join an existing session.
    ///
    /// Subscribe to its topic, broadcast a `SnapshotRequest`, and start from an
    /// empty document if nobody replies within [`SNAPSHOT_WAIT`] (task 4.2).
    /// `_bootstrap_peers` are dialled at the peer layer (task 1.2/mDNS); the
    /// session layer only requests the snapshot over the topic.
    ///
    /// A persisted snapshot for this session id is loaded first (task 4.3);
    /// the network snapshot sync then merges any fresher peer state on top of
    /// the disk base (idempotent Loro import, no duplicate text).
    pub async fn join(&self, session_id: SessionId, _bootstrap_peers: Vec<String>) -> Result<()> {
        let topic = session_id.topic();
        let doc = Arc::new(Mutex::new(Self::load_doc_from_disk_or_empty(&session_id)));
        let rx = self.bus.subscribe(&topic).await?;

        self.publish(
            &topic,
            &TopicMessage::SnapshotRequest {
                session_id: session_id.as_str().to_string(),
                requester: self.peer_id.clone(),
                vv: VersionVector::new(),
            },
        )
        .await?;

        let (ready_tx, ready_rx) = oneshot::channel::<()>();
        let reader = self.spawn_reader(session_id.clone(), topic.clone(), doc.clone(), rx, Some(ready_tx));
        let (debounce_tx, autosave) = Self::spawn_autosave(session_id.clone(), doc.clone());

        let title = persistence::load_metas()
            .into_iter()
            .find(|meta| meta.id == session_id.as_str())
            .map(|meta| meta.title)
            .unwrap_or_default();
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.insert(
                session_id.clone(),
                ActiveSession {
                    title,
                    created_at: Instant::now(),
                    doc,
                    topic,
                    reader,
                    debounce_tx,
                    autosave,
                },
            );
        }
        let _ = persistence::upsert_meta(&session_id.0, "");

        // Wait for a snapshot from a peer that has the document; fall back to
        // the disk base (or an empty document) on timeout (task 4.2 criterion).
        let _ = tokio::time::timeout(SNAPSHOT_WAIT, ready_rx).await;
        info!(session_id = %session_id, "joined session");
        Ok(())
    }

    /// Leave a session: flush a forced snapshot, unsubscribe, abort tasks.
    pub async fn leave(&self, session_id: &SessionId) -> Result<()> {
        let (topic, reader, doc, autosave) = {
            let mut sessions = self.sessions.lock().unwrap();
            match sessions.remove(session_id) {
                Some(session) => (Some(session.topic), Some(session.reader), Some(session.doc), Some(session.autosave)),
                None => (None, None, None, None),
            }
        };
        // Forced save on leave (task 4.1); outside the sessions lock.
        if let Some(doc) = doc {
            let _ = doc.lock().unwrap().save().map(|bytes| persistence::write_snapshot(&session_id.0, &bytes));
        }
        persistence::touch_meta(&session_id.0);
        if let Some(topic) = topic {
            let _ = self.bus.unsubscribe(&topic).await;
        }
        if let Some(reader) = reader {
            reader.abort();
        }
        if let Some(autosave) = autosave {
            autosave.abort();
        }
        self.op_log.lock().unwrap().remove(session_id);
        info!(session_id = %session_id, "left session");
        self.emit(AppEvent::SessionLeft {
            session_id: session_id.clone(),
        });
        Ok(())
    }

    /// Write every active session's snapshot + metadata to disk (clean
    /// shutdown, task 4.1).
    pub fn persist_all(&self) {
        let entries: Vec<(String, String, Arc<Mutex<Document>>)> = {
            let sessions = self.sessions.lock().unwrap();
            sessions
                .iter()
                .map(|(id, session)| (id.0.clone(), session.title.clone(), session.doc.clone()))
                .collect()
        };
        for (id, title, doc) in entries {
            if let Ok(bytes) = doc.lock().unwrap().save() {
                let _ = persistence::write_snapshot(&id, &bytes);
            }
            let _ = persistence::upsert_meta(&id, &title);
        }
    }

    /// Load a session's document from its disk snapshot, falling back to an
    /// empty document on a missing or corrupt file (task 4.3).
    fn load_doc_from_disk_or_empty(session_id: &SessionId) -> Document {
        if let Some(bytes) = persistence::load_snapshot_bytes(&session_id.0) {
            match Document::load(&bytes) {
                Ok(doc) => return doc,
                Err(error) => warn!(session_id = %session_id, %error, "disk snapshot corrupt, starting empty"),
            }
        }
        Document::new()
    }

    /// Background task: flush the session's snapshot ~1 s after its last
    /// local edit (task 4.1). The sender is held by the active session; its
    /// drop (leave) closes the channel and ends the task.
    fn spawn_autosave(session_id: SessionId, doc: Arc<Mutex<Document>>) -> (watch::Sender<Instant>, JoinHandle<()>) {
        let (tx, mut rx) = watch::channel(Instant::now());
        let handle = tokio::spawn(async move {
            let mut flushed = true; // nothing dirty yet: the first edit arms the timer
            loop {
                if !flushed {
                    if tokio::time::timeout(AUTOSAVE_DEBOUNCE, rx.changed()).await.is_err() {
                        // idle for a full debounce window: flush once
                        let _ = doc.lock().unwrap().save().map(|bytes| persistence::write_snapshot(&session_id.0, &bytes));
                        persistence::touch_meta(&session_id.0);
                        flushed = true;
                    } else if rx.has_changed().unwrap_or(false) {
                        // another edit arrived; keep the window open
                    } else {
                        break; // sender dropped: session gone
                    }
                } else if rx.changed().await.is_err() {
                    break; // session dropped
                } else {
                    flushed = false;
                }
            }
        });
        (tx, handle)
    }

    /// Bump the autosave debounce timer for a session after a local edit.
    fn bump_autosave(&self, session_id: &SessionId) {
        let Some(tx) = self.sessions.lock().unwrap().get(session_id).map(|session| session.debounce_tx.clone()) else {
            return;
        };
        let _ = tx.send(Instant::now());
    }

    /// List active sessions.
    pub fn list(&self) -> Vec<SessionInfo> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| SessionInfo {
                id: id.clone(),
                title: s.title.clone(),
                created_at: s.created_at,
            })
            .collect()
    }

    /// Apply a local operation to a session's document and publish it.
    pub async fn apply_local_change(&self, session_id: &SessionId, op_bytes: &[u8]) -> Result<()> {
        let (doc, topic) = {
            let sessions = self.sessions.lock().unwrap();
            let s = sessions
                .get(session_id)
                .ok_or_else(|| anyhow!("unknown session {}", session_id))?;
            (s.doc.clone(), s.topic.clone())
        };

        let seq = self.local_seq.fetch_add(1, Ordering::Relaxed) + 1;
        // The CRDT wrapper already applied the change locally; re-apply is an
        // idempotent no-op and keeps the session doc consistent if only the
        // bytes were handed in (task 5.1 contract).
        doc.lock().unwrap().apply_remote(op_bytes)?;
        self.push_op(session_id, &self.peer_id, seq, op_bytes);

        let wire = WireMessage {
            session_id: session_id.as_str().to_string(),
            op_bytes: op_bytes.to_vec(),
            author: self.peer_id.clone(),
            seq,
            op_json: None,
        };
        self.publish(&topic, &TopicMessage::Op(wire)).await?;
        self.bump_autosave(session_id);
        Ok(())
    }

    /// Apply a document edit descriptor (task 6.2 frontend adapter) produced by
    /// the TipTap adapter, then broadcast the divergence-free Loro update.
    ///
    /// The descriptor is interpreted against this node's authoritative document
    /// (same process) and the resulting Loro bytes are published on the session
    /// topic so remote peers converge. A [`AppEvent::RemoteChange`] carrying
    /// both the descriptor JSON (for this node's UI adapter) and the post-edit
    /// text (`text`) is emitted on the unified bus.
    pub async fn apply_local_document_op(
        &self,
        session_id: &SessionId,
        op_json: &str,
    ) -> Result<()> {
        let (op, doc, topic) = {
            let op: DocumentOp = op_json
                .try_into()
                .map_err(|e| anyhow!("invalid document op descriptor: {e}"))?;
            let sessions = self.sessions.lock().unwrap();
            let s = sessions
                .get(session_id)
                .ok_or_else(|| anyhow!("unknown session {}", session_id))?;
            (op, s.doc.clone(), s.topic.clone())
        };
        let op_seq = self.next_seq()?;

        let op_bytes = match op.clone() {
            DocumentOp::Insert { pos, text, attrs } => {
                doc.lock().unwrap().insert(pos, &text, &attrs_from_map(&attrs))?
            }
            DocumentOp::Delete { pos, len } => doc.lock().unwrap().delete(pos, len)?,
            DocumentOp::Format { pos, len, attrs } => {
                doc.lock().unwrap().format(pos, len, &attrs_from_map(&attrs))?
            }
            DocumentOp::Unformat { pos, len, keys } => {
                let ks: Vec<&str> = keys.iter().map(|s| s.as_str()).collect();
                doc.lock().unwrap().unformat(pos, len, &ks)?
            }
            DocumentOp::SetText { text } => doc.lock().unwrap().set_text(&text, &Attrs::new())?,
            DocumentOp::WrapList { pos, len, list_kind } => {
                doc.lock().unwrap().wrap_list(pos, len, &list_kind)?
            }
            DocumentOp::UnwrapList { pos, len, .. } => {
                doc.lock().unwrap().unwrap_list(pos, len)?
            }
        };

        self.push_op(session_id, &self.peer_id, op_seq, &op_bytes);
        let text_after = doc.lock().unwrap().text();

        let wire = WireMessage {
            session_id: session_id.as_str().to_string(),
            op_bytes: op_bytes.clone(),
            author: self.peer_id.clone(),
            seq: op_seq,
            op_json: Some(op_json.to_owned()),
        };
        self.publish(&topic, &TopicMessage::Op(wire)).await?;

        self.emit(AppEvent::RemoteChange {
            session_id: session_id.clone(),
            op_bytes,
            op_json: Some(op_json.to_owned()),
            text: text_after,
            author: self.peer_id.clone(),
        });
        self.bump_autosave(session_id);
        Ok(())
    }

    /// Version vector of a session (task 4.3 handshake).
    pub fn session_version_vector(&self, session_id: &SessionId) -> VersionVector {
        Self::session_version_vector_shared(&self.op_log, session_id)
    }

    /// Next monotonically increasing local sequence number (task 4.3).
    fn next_seq(&self) -> Result<u64> {
        Ok(self.local_seq.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn session_version_vector_shared(
        op_log: &Arc<Mutex<HashMap<SessionId, VecDeque<AppliedOp>>>>,
        session_id: &SessionId,
    ) -> VersionVector {
        let mut vv = VersionVector::new();
        if let Some(entries) = op_log.lock().unwrap().get(session_id) {
            for op in entries.iter() {
                let pos = vv.0.iter_mut().find(|(k, _)| k == &op.author);
                match pos {
                    Some((_, s)) => *s = (*s).max(op.seq),
                    None => vv.0.push((op.author.clone(), op.seq)),
                }
            }
        }
        vv
    }

    fn emit(&self, event: AppEvent) {
        let _ = self.events.send(event);
        let _ = self.events.send(AppEvent::SessionListChanged {
            sessions: self.list_ids(),
        });
    }

    fn emit_session_created(&self, session_id: &SessionId) {
        self.emit(AppEvent::SessionCreated {
            session_id: session_id.clone(),
        });
    }

    fn push_op(&self, session_id: &SessionId, author: &str, seq: u64, bytes: &[u8]) {
        Self::push_op_shared(&self.op_log, session_id, author, seq, bytes);
    }

    fn push_op_shared(
        op_log: &Arc<Mutex<HashMap<SessionId, VecDeque<AppliedOp>>>>,
        session_id: &SessionId,
        author: &str,
        seq: u64,
        bytes: &[u8],
    ) {
        let mut guard = op_log.lock().unwrap();
        let entry = guard.entry(session_id.clone()).or_default();
        if entry.iter().any(|o| o.author == author && o.seq == seq) {
            return;
        }
        entry.push_back(AppliedOp {
            author: author.to_owned(),
            seq,
            bytes: bytes.to_owned(),
        });
        const MAX_LOG: usize = 4096;
        if entry.len() > MAX_LOG {
            entry.drain(0..entry.len() - MAX_LOG);
        }
    }

    /// Ops the holder of `their_vv` is missing (task 4.3).
    fn missing_ops(
        op_log: &Arc<Mutex<HashMap<SessionId, VecDeque<AppliedOp>>>>,
        session_id: &SessionId,
        their_vv: &VersionVector,
    ) -> Vec<AppliedOp> {
        let guard = op_log.lock().unwrap();
        let Some(entries) = guard.get(session_id) else {
            return Vec::new();
        };
        entries
            .iter()
            .filter(|op| {
                their_vv
                    .0
                    .iter()
                    .find(|(k, _)| k == &op.author)
                    .map(|(_, s)| op.seq > *s)
                    .unwrap_or(true)
            })
            .cloned()
            .collect()
    }

    /// Ours ops that a requester needs. (public for tests)
    pub fn ops_needed_for(
        &self,
        session_id: &SessionId,
        their_vv: &VersionVector,
    ) -> Vec<(String, u64, Vec<u8>)> {
        Self::missing_ops(&self.op_log, session_id, their_vv)
            .into_iter()
            .map(|o| (o.author, o.seq, o.bytes))
            .collect()
    }

    fn spawn_reader(
        &self,
        session_id: SessionId,
        topic: String,
        doc: Arc<Mutex<Document>>,
        mut rx: mpsc::Receiver<GossipMessage>,
        mut ready: Option<oneshot::Sender<()>>,
    ) -> JoinHandle<()> {
        let bus = self.bus.clone();
        let peer_id = self.peer_id.clone();
        let op_log = Arc::clone(&self.op_log);
        let events = self.events.clone();

        tokio::spawn(async move {
            let mut seen_peers: HashSet<String> = HashSet::new();
            loop {
                let Some(msg) = rx.recv().await else {
                    break;
                };
                if msg.topic != topic {
                    continue;
                }
                let Ok(tmsg) = TopicMessage::from_bytes(&msg.payload) else {
                    warn!(session_id = %session_id, "unparseable topic message");
                    continue;
                };
                match tmsg {
                    TopicMessage::Op(wire)
                        if wire.session_id == session_id.as_str() && wire.author != peer_id =>
                    {
                        if seen_peers.insert(wire.author.clone()) {
                            let _ = events.send(AppEvent::PeerJoinedOnSession {
                                session_id: session_id.clone(),
                                peer_id: wire.author.clone(),
                            });
                        }
                        if doc.lock().unwrap().apply_remote(&wire.op_bytes).is_ok() {
                            Self::push_op_shared(&op_log, &session_id, &wire.author, wire.seq, &wire.op_bytes);
                        }
                        let _ = events.send(AppEvent::RemoteChange {
                            session_id: session_id.clone(),
                            op_bytes: wire.op_bytes.clone(),
                            op_json: wire.op_json.clone(),
                            text: doc.lock().unwrap().text(),
                            author: wire.author.clone(),
                        });
                    }
                    TopicMessage::SnapshotRequest {
                        session_id: sid,
                        requester,
                        vv: _,
                    } if sid == session_id.as_str() && requester != peer_id => {
                        if seen_peers.insert(requester.clone()) {
                            let _ = events.send(AppEvent::PeerJoinedOnSession {
                                session_id: session_id.clone(),
                                peer_id: requester.clone(),
                            });
                        }
                        // Respond with our snapshot unless the document is empty.
                        let snapshot_opt = {
                            let g = doc.lock().unwrap();
                            if g.is_empty() {
                                None
                            } else {
                                g.save().ok()
                            }
                        };
                        if let Some(snap) = snapshot_opt {
                            let vv = Self::session_version_vector_shared(&op_log, &session_id);
                            let resp = TopicMessage::SnapshotResponse {
                                session_id: session_id.as_str().to_string(),
                                requester: requester.clone(),
                                snapshot: snap,
                                vv,
                            };
                            let bytes = resp.to_bytes().unwrap_or_default();
                            let _ = bus.publish(&topic, &bytes).await;
                        }
                    }
                    TopicMessage::SnapshotResponse {
                        session_id: sid,
                        requester,
                        snapshot,
                        vv: _,
                    } if sid == session_id.as_str() && requester == peer_id => {
                        // Merge the peer's snapshot into whatever we already
                        // have (task 4.3: a disk-loaded document is "our" base
                        // and must not be replaced wholesale). Loro's import is
                        // idempotent, so a stale or equal snapshot is a no-op
                        // and a fresher one converges without duplicating text.
                        if !snapshot.is_empty() {
                            if let Ok(d) = doc.lock() {
                                if d.apply_remote(&snapshot).is_ok() {
                                    debug!(session_id = %session_id, "merged peer snapshot into session document");
                                }
                            }
                        }
                        if let Some(tx) = ready.take() {
                            let _ = tx.send(());
                        }
                    }
                    TopicMessage::VersionVector {
                        session_id: sid,
                        vv: their_vv,
                        ..
                    } if sid == session_id.as_str() => {
                        for op in Self::missing_ops(&op_log, &session_id, &their_vv) {
                            let wire = WireMessage {
                                session_id: session_id.as_str().to_string(),
                                op_bytes: op.bytes.clone(),
                                author: op.author.clone(),
                                seq: op.seq,
                                op_json: None,
                            };
                            let bytes = TopicMessage::Op(wire).to_bytes().unwrap_or_default();
                            let _ = bus.publish(&topic, &bytes).await;
                        }
                    }
                    _ => {}
                }
            }
        })
    }

    async fn publish(&self, topic: &str, msg: &TopicMessage) -> Result<()> {
        let bytes = msg.to_bytes()?;
        self.bus.publish(topic, &bytes).await?;
        Ok(())
    }

    fn list_ids(&self) -> Vec<SessionId> {
        self.sessions.lock().unwrap().keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_roundtrip() {
        let id = SessionId::new();
        assert_eq!(id.as_str().len(), 32);
        assert!(id.topic().starts_with("doc/"));
    }
}