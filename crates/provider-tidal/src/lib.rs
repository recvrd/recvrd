//! TIDAL provider for `recvrd`.
//!
//! The provider uses the unofficial TIDAL v1 API through the
//! `tidalrs` crate. The user supplies the client credentials in
//! the daemon config. Recvrd ships no default pair. TIDAL audio
//! streams only. It never enters the download cache.

mod provider;

pub use provider::TidalProvider;
