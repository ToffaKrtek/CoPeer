//! Tauri-event projection of the in-process event buses (task 5.2, 5.3).
//!
//! Pure functions mapping [`copeer_core::AppEvent`] (the unified session bus) and
//! [`p2pnetwork::PeerEvent`] (peer lifecycle bus) to `(event_name, JSON payload)`
//! tuples that the Tauri layer emits with [`tauri::Manager::emit_all`]. Keeping the
//! mapping here means adding a new event type touches only [`AppEvent`]/the enum
//! plus this file — not every consumer (task 5.3 criterion).

use copeer_core::AppEvent;
use p2pnetwork::PeerEvent;
use serde_json::json;

/// Map a unified-session bus event to a Tauri event name + payload.
pub fn app_event_to_tauri(ev: &AppEvent) -> Option<(&'static str, serde_json::Value)> {
    match ev {
        AppEvent::SessionCreated { session_id } => Some((
            "session-list-changed",
            json!({ "sessions": vec![session_id.as_str()] }),
        )),
        AppEvent::SessionLeft { session_id } => Some((
            "session-list-changed",
            json!({ "sessions": vec![session_id.as_str()] }),
        )),
        AppEvent::PeerJoinedOnSession { session_id, peer_id } => Some((
            "peer-joined",
            json!({ "session_id": session_id.as_str(), "peer_id": peer_id }),
        )),
        AppEvent::RemoteChange {
            session_id,
            op_bytes,
            op_json,
            text,
            author,
        } => Some((
            "remote-change",
            json!({
                "session_id": session_id.as_str(),
                "op_bytes": op_bytes,
                "op_json": op_json,
                "text": text,
                "author": author,
            }),
        )),
        AppEvent::SessionListChanged { sessions } => Some((
            "session-list-changed",
            json!({ "sessions": sessions.iter().map(|s| s.as_str()).collect::<Vec<_>>() }),
        )),
    }
}

/// Map a peer-lifecycle bus event to a Tauri event name + payload.
pub fn peer_event_to_tauri(ev: &PeerEvent) -> Option<(&'static str, serde_json::Value)> {
    match ev {
        PeerEvent::PeerConnected { peer_id } => Some((
            "peer-joined",
            json!({ "session_id": "", "peer_id": peer_id.to_string() }),
        )),
        PeerEvent::PeerDisconnected { peer_id } => Some((
            "peer-left",
            json!({ "session_id": "", "peer_id": peer_id.to_string() }),
        )),
        PeerEvent::Stopped => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2pnetwork::EndpointId;

    fn pid() -> EndpointId {
        p2pnetwork::generate_secret_key().public()
    }

    #[test]
    fn remote_change_maps_to_remote_change_event() {
        let ev = AppEvent::RemoteChange {
            session_id: copeer_core::SessionId::from("abc".to_string()),
            op_bytes: vec![1, 2, 3],
            op_json: None,
            text: String::new(),
            author: "peer-x".to_string(),
        };
        let (name, payload) = app_event_to_tauri(&ev).expect("mapped");
        assert_eq!(name, "remote-change");
        assert_eq!(payload["session_id"], "abc");
        assert_eq!(payload["author"], "peer-x");
        assert_eq!(payload["op_bytes"], json!([1, 2, 3]));
    }

    #[test]
    fn peer_lifecycle_maps_to_joined_left_events() {
        let id = pid();
        let (n1, p1) = peer_event_to_tauri(&PeerEvent::PeerConnected { peer_id: id.clone() }).unwrap();
        assert_eq!(n1, "peer-joined");
        let (n2, p2) = peer_event_to_tauri(&PeerEvent::PeerDisconnected { peer_id: id }).unwrap();
        assert_eq!(n2, "peer-left");
        assert_eq!(p2["session_id"], "");
        assert!(peer_event_to_tauri(&PeerEvent::Stopped).is_none());
        let _ = p1;
    }

    #[test]
    fn session_list_changed_emits_session_ids() {
        let ev = AppEvent::SessionListChanged {
            sessions: vec![
                copeer_core::SessionId::from("a".to_string()),
                copeer_core::SessionId::from("b".to_string()),
            ],
        };
        let (name, payload) = app_event_to_tauri(&ev).expect("mapped");
        assert_eq!(name, "session-list-changed");
        assert_eq!(payload["sessions"], json!(["a", "b"]));
    }
}