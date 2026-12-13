//! Community Cloud integration owned natively by the Rust backend:
//! Ed25519 QR pairing, unified automatic Espresso + Pour Over brew uploads,
//! bidirectional Espresso + Pour Over brew profile push/sync, and an
//! awake-only real-time WebSocket wake doorbell.

pub mod crypto;
pub mod doorbell;
pub mod live_relay;
pub mod service;
pub mod state;
#[cfg(test)]
mod tests;

pub use service::{CommunityService, run_worker};
