//! CoPeer core: document sessions over the p2p topic bus (task 4).

pub mod persistence;
pub mod session;

pub use session::{
    AppEvent, SessionId, SessionInfo, SessionManager,
};