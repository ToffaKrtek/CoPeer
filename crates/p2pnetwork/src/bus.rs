//! Topic-based message bus on top of iroh connections (task 2).
//!
//! iroh has no gossipsub, so this module implements a minimal pub/sub layer:
//! each peer tracks its connections, the topics remote peers are subscribed to
//! and its own local subscribers. Messages are length-prefixed bincode frames
//! sent over fresh bidirectional QUIC streams.
//!
//! `MessageId` is the SHA-256 hash of the payload and is used to deduplicate
//! repeated messages.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Максимальный размер одного сообщения (256 КБ).
pub const MAX_MESSAGE_SIZE: usize = 256 * 1024;

/// Ёмкость bounded-канала на подписчика (backpressure, задача 2.3).
pub const SUBSCRIBER_CHANNEL_CAPACITY: usize = 1024;

/// Максимальное количество запоминаемых MessageId для дедупликации.
const MAX_SEEN_IDS: usize = 4096;

/// SHA-256 хеш payload, используемый как идентификатор сообщения.
pub type MessageId = [u8; 32];

/// Сообщение, доставленное локальному подписчику топика.
#[derive(Debug, Clone)]
pub struct GossipMessage {
    /// Имя топика, в который было опубликовано сообщение.
    pub topic: String,
    /// SHA-256 хеш payload.
    pub message_id: MessageId,
    /// Автор сообщения (локальный узел или id удалённого пира).
    pub author: EndpointId,
    /// Полезная нагрузка сообщения.
    pub payload: Vec<u8>,
}

/// Внутренние сообщения протокола обмена по топикам.
#[derive(Debug, Serialize, Deserialize)]
enum ProtoMessage {
    Subscribe(String),
    Unsubscribe(String),
    Publish { topic: String, payload: Vec<u8> },
}

struct BusState {
    conns: HashMap<EndpointId, Connection>,
    peer_subs: HashMap<EndpointId, HashSet<String>>,
    local_subs: HashMap<String, Vec<mpsc::Sender<GossipMessage>>>,
    seen: HashSet<MessageId>,
    seen_order: VecDeque<MessageId>,
}

impl BusState {
    fn new() -> Self {
        Self {
            conns: HashMap::new(),
            peer_subs: HashMap::new(),
            local_subs: HashMap::new(),
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
        }
    }
}

/// Шина сообщений по именованным топикам.
pub struct TopicBus {
    endpoint: Endpoint,
    state: Mutex<BusState>,
}

impl TopicBus {
    /// Создать шину для данного эндпоинта.
    pub fn new(endpoint: Endpoint) -> Arc<Self> {
        Arc::new(Self {
            endpoint,
            state: Mutex::new(BusState::new()),
        })
    }

    /// Зарегистрировать установленное соединение и запустить чтение входящих
    /// сообщений. Вызывается из accept-цикла и исходящего dial.
    pub fn register_connection(self: &Arc<Self>, conn: Connection) {
        let peer_id = conn.remote_id();
        {
            let mut st = self.state.lock().unwrap();
            st.conns.insert(peer_id, conn.clone());
        }
        debug!(peer_id = %peer_id, "connection registered in topic bus");

        // Сообщаем новому пиру, на какие топики мы подписаны.
        let topics: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.local_subs.keys().cloned().collect()
        };
        if !topics.is_empty() {
            let conn = conn.clone();
            tokio::spawn(async move {
                for topic in topics {
                    let _ = send_proto(&conn, &ProtoMessage::Subscribe(topic)).await;
                }
            });
        }

        // Цикл чтения входящих стримов.
        let this = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                match conn.accept_bi().await {
                    Ok((send, recv)) => {
                        this.handle_stream(peer_id, send, recv).await;
                    }
                    Err(_) => break,
                }
            }
            let mut st = this.state.lock().unwrap();
            st.conns.remove(&peer_id);
            st.peer_subs.remove(&peer_id);
            debug!(peer_id = %peer_id, "connection removed from topic bus");
        });
    }

    /// Опубликовать сообщение в топик (задачи 2.2, 2.3).
    ///
    /// Сообщения больше [`MAX_MESSAGE_SIZE`] отклоняются с предупреждением.
    /// Возвращает [`MessageId`] (SHA-256 payload).
    pub async fn publish(&self, topic: &str, payload: &[u8]) -> Result<MessageId> {
        if payload.len() > MAX_MESSAGE_SIZE {
            warn!(
                size = payload.len(),
                limit = MAX_MESSAGE_SIZE,
                topic = topic,
                "message too large, dropped"
            );
            return Err(anyhow!(
                "message too large: {} bytes (limit {})",
                payload.len(),
                MAX_MESSAGE_SIZE
            ));
        }

        // Локальная доставка.
        self.deliver(self.endpoint.id(), topic.to_string(), payload.to_vec());

        // Рассылка только тем пирам, которые подписаны на топик.
        let targets: Vec<Connection> = {
            let st = self.state.lock().unwrap();
            st.conns
                .iter()
                .filter(|(peer_id, _)| {
                    st.peer_subs
                        .get(*peer_id)
                        .is_some_and(|topics| topics.contains(topic))
                })
                .map(|(_, conn)| conn.clone())
                .collect()
        };

        let proto = ProtoMessage::Publish {
            topic: topic.to_string(),
            payload: payload.to_vec(),
        };
        for conn in targets {
            if let Err(e) = send_proto(&conn, &proto).await {
                warn!(error = %e, "failed to send message to peer");
            }
        }

        Ok(message_id(payload))
    }

    /// Подписаться на топик; возвращает receiver для входящих сообщений.
    pub async fn subscribe(&self, topic: &str) -> Result<mpsc::Receiver<GossipMessage>> {
        let (tx, rx) = mpsc::channel(SUBSCRIBER_CHANNEL_CAPACITY);
        {
            let mut st = self.state.lock().unwrap();
            st.local_subs.entry(topic.to_string()).or_default().push(tx);
        }

        let conns: Vec<Connection> = {
            let st = self.state.lock().unwrap();
            st.conns.values().cloned().collect()
        };
        let proto = ProtoMessage::Subscribe(topic.to_string());
        for conn in conns {
            let _ = send_proto(&conn, &proto).await;
        }

        debug!(topic = topic, "subscribed to topic");
        Ok(rx)
    }

    /// Отписаться от топика: локальные получатели удаляются, пиры получают
    /// уведомление.
    pub async fn unsubscribe(&self, topic: &str) -> Result<()> {
        {
            let mut st = self.state.lock().unwrap();
            st.local_subs.remove(topic);
        }

        let conns: Vec<Connection> = {
            let st = self.state.lock().unwrap();
            st.conns.values().cloned().collect()
        };
        let proto = ProtoMessage::Unsubscribe(topic.to_string());
        for conn in conns {
            let _ = send_proto(&conn, &proto).await;
        }

        debug!(topic = topic, "unsubscribed from topic");
        Ok(())
    }

    /// Обработать входящий стрим от пира.
    async fn handle_stream(
        self: &Arc<Self>,
        peer_id: EndpointId,
        _send: SendStream,
        mut recv: RecvStream,
    ) {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            return;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > MAX_MESSAGE_SIZE {
            warn!(peer_id = %peer_id, size = len, limit = MAX_MESSAGE_SIZE, "incoming message too large, dropped");
            return;
        }
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
            return;
        }
        match bincode::deserialize::<ProtoMessage>(&buf) {
            Ok(msg) => self.handle_proto(peer_id, msg),
            Err(e) => warn!(peer_id = %peer_id, error = %e, "failed to deserialize message"),
        }
    }

    /// Обработать сообщение протокола от пира.
    fn handle_proto(&self, peer_id: EndpointId, msg: ProtoMessage) {
        match msg {
            ProtoMessage::Subscribe(topic) => {
                self.state
                    .lock()
                    .unwrap()
                    .peer_subs
                    .entry(peer_id)
                    .or_default()
                    .insert(topic);
            }
            ProtoMessage::Unsubscribe(topic) => {
                let mut st = self.state.lock().unwrap();
                if let Some(topics) = st.peer_subs.get_mut(&peer_id) {
                    topics.remove(&topic);
                }
            }
            ProtoMessage::Publish { topic, payload } => {
                self.deliver(peer_id, topic, payload);
            }
        }
    }

    /// Доставить сообщение локальным подписчикам с дедупликацией по MessageId.
    fn deliver(&self, author: EndpointId, topic: String, payload: Vec<u8>) {
        let id = message_id(&payload);
        let mut st = self.state.lock().unwrap();
        if !st.seen.insert(id) {
            debug!("duplicate message ignored");
            return;
        }
        st.seen_order.push_back(id);
        if st.seen_order.len() > MAX_SEEN_IDS {
            if let Some(old) = st.seen_order.pop_front() {
                st.seen.remove(&old);
            }
        }

        let Some(subs) = st.local_subs.get_mut(&topic) else {
            return;
        };
        subs.retain(|tx| {
            let msg = GossipMessage {
                topic: topic.clone(),
                message_id: id,
                author,
                payload: payload.clone(),
            };
            match tx.try_send(msg) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    warn!(topic = %topic, "subscriber channel is full, message dropped");
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
    }
}

/// Вычислить MessageId как SHA-256 от payload.
pub fn message_id(payload: &[u8]) -> MessageId {
    let mut hasher = Sha256::new();
    hasher.update(payload);
    hasher.finalize().into()
}

/// Отправить одно сообщение протокола по новому двунаправленному стриму.
async fn send_proto(conn: &Connection, msg: &ProtoMessage) -> Result<()> {
    let bytes = bincode::serialize(msg)?;
    let (mut send, _recv) = conn.open_bi().await?;
    send.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    send.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_message_id_is_sha256() {
        let id1 = message_id(b"hello");
        let id2 = message_id(b"hello");
        let id3 = message_id(b"world");
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);
        assert_eq!(id1.len(), 32);
    }

    #[test]
    fn test_proto_message_roundtrip() {
        let msg = ProtoMessage::Publish {
            topic: "doc/1".to_string(),
            payload: vec![9, 8, 7],
        };
        let bytes = bincode::serialize(&msg).unwrap();
        let decoded: ProtoMessage = bincode::deserialize(&bytes).unwrap();
        match decoded {
            ProtoMessage::Publish { topic, payload } => {
                assert_eq!(topic, "doc/1");
                assert_eq!(payload, vec![9, 8, 7]);
            }
            _ => panic!("wrong variant"),
        }
    }
}