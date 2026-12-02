//! The LSP client side of the bridge.
//!
//! Hand-written, because readiness and lifecycle handling are the part of this
//! project that has to be right, and `tower-lsp` and similar crates only cover the
//! server side.
//!
//! - [`transport`] frames JSON-RPC messages over a byte stream.
//! - [`client`] correlates requests with responses and routes notifications.
//! - [`documents`] keeps the server's copy of each queried file up to date.
//! - [`lifecycle`] runs `initialize` and waits until the server is ready.
//! - [`session`] runs startup in the background and hands out the client once
//!   it is ready.
//! - [`uri`] converts between local paths and `file://` URIs.

pub mod client;
pub mod documents;
pub mod lifecycle;
pub mod session;
#[cfg(test)]
pub(crate) mod testing;
pub mod transport;
pub mod uri;
