//! Wire format shared by the network layer and document sessions (task 2.2).
//!
//! Messages published to a topic are encoded with `bincode` into [`WireMessage`].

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
        };
        let bytes = msg.to_bytes().unwrap();
        let decoded = WireMessage::from_bytes(&bytes).unwrap();
        assert_eq!(msg, decoded);
    }
}