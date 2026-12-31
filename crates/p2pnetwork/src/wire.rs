//! Wire format shared by the network layer and document sessions (task 2.2).
//!
//! Messages published to a topic are encoded with `bincode` into [`WireMessage`].
//!
//! [`TopicMessage`] (tasks 4.2, 4.3) is the top-level framing over a topic:
//! CRDT operations, snapshot request/response and version-vector exchange.

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Единый формат сообщения для сессий документов.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireMessage {
    /// Идентификатор сессии документа (топик `doc/<session_id>`).
    pub session_id: String,
    /// Байты операции CRDT.
    pub op_bytes: Vec<u8>,
    /// Автор операции (hex-encoded EndpointId).
    pub author: String,
    /// Порядковый номер операции автора.
    pub seq: u64,
    /// Структурный дескриптор правки (`DocumentOp` JSON) для дельта-применения
    /// на UI-адаптере удалённого узла (задача 1). `None` для сырых байтовых
    /// путей (catch-up) и старых пиров — тогда фронтенд использует
    /// full-text fallback по `text`.
    pub op_json: Option<String>,
}

impl WireMessage {
    /// Сериализовать сообщение в компактный бинарный формат.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(bincode::serialize(self)?)
    }

    /// Десериализовать сообщение из байтов.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(bincode::deserialize(bytes)?)
    }
}

/// Версионный вектор: отображение `author -> последний известный seq`.
///
/// Лёгкая структура для handshake (задача 4.3): узлы обмениваются векторами
/// версий и досылают только недостающие операции. Ключ — hex-encoded
/// EndpointId автора, значение — монотонный счётчик операций автора.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct VersionVector(pub Vec<(String, u64)>);

impl VersionVector {
    /// Пустой вектор версий.
    pub fn new() -> Self {
        Self::default()
    }

    /// Сериализовать вектор версий.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(bincode::serialize(self)?)
    }

    /// Десериализовать вектор версий.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(bincode::deserialize(bytes)?)
    }
}

/// Топовое сообщение, передаваемое по топику сессии (задачи 4.2, 4.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TopicMessage {
    /// CRDT-операция внутри сессии (задача 2.2).
    Op(WireMessage),
    /// Запрос снапшота документа у любого пира, у которого он есть.
    SnapshotRequest {
        /// Идентификатор сессии.
        session_id: String,
        /// Hex-encoded EndpointId запрашивающего узла.
        requester: String,
        /// Вектор версий запрашивающего (задача 4.3) — что у него уже есть.
        vv: VersionVector,
    },
    /// Ответ со снапшотом: `requester` — кому адресован.
    SnapshotResponse {
        session_id: String,
        requester: String,
        /// Полный Loro-снапшот документа.
        snapshot: Vec<u8>,
        /// Вектор версий отправителя.
        vv: VersionVector,
    },
    /// Обмен вектором версий для догоняющей синхронизации (задача 4.3).
    VersionVector {
        session_id: String,
        author: String,
        vv: VersionVector,
    },
}

impl TopicMessage {
    /// Сериализовать сообщение в байты.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(bincode::serialize(self)?)
    }

    /// Десериализовать сообщение из байтов.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(bincode::deserialize(bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wire_message_roundtrip() {
        let msg = WireMessage {
            session_id: "abc123".to_string(),
            op_bytes: vec![1, 2, 3, 4],
            author: "deadbeef".to_string(),
            seq: 42,
            op_json: None,
        };
        let bytes = msg.to_bytes().unwrap();
        let decoded = WireMessage::from_bytes(&bytes).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn test_topic_message_roundtrip() {
        let msg = TopicMessage::SnapshotRequest {
            session_id: "doc/1".to_string(),
            requester: "abc".to_string(),
            vv: VersionVector::new(),
        };
        let bytes = msg.to_bytes().unwrap();
        let decoded = TopicMessage::from_bytes(&bytes).unwrap();
        match decoded {
            TopicMessage::SnapshotRequest { session_id, requester, .. } => {
                assert_eq!(session_id, "doc/1");
                assert_eq!(requester, "abc");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_version_vector_roundtrip() {
        let vv = VersionVector(vec![("a".to_string(), 1), ("b".to_string(), 2)]);
        let bytes = vv.to_bytes().unwrap();
        let decoded = VersionVector::from_bytes(&bytes).unwrap();
        assert_eq!(vv, decoded);
    }
}