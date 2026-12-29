//! Embedded SSH transport using the russh library.
//!
//! Provides a pure-Rust SSH client as an alternative to spawning the system
//! `ssh` binary. Feature-gated behind `embedded-ssh`. Cipher selection is
//! hardware-aware, preferring AES-GCM on CPUs with AES acceleration.

pub mod cipher;

#[cfg(feature = "embedded-ssh")]
mod algorithms;
#[cfg(feature = "embedded-ssh")]
mod auth;
#[cfg(feature = "embedded-ssh")]
mod config;
#[cfg(feature = "embedded-ssh")]
mod connect;
/// Oracle cells: each connect failure's stderr against real `ssh`'s.
#[cfg(all(test, unix, feature = "embedded-ssh"))]
mod connect_failure_oracle;
#[cfg(feature = "embedded-ssh")]
mod error;
#[cfg(feature = "embedded-ssh")]
mod handler;
#[cfg(feature = "embedded-ssh")]
mod link;
#[cfg(feature = "embedded-ssh")]
mod proxy;
#[cfg(feature = "embedded-ssh")]
mod resolve;
#[cfg(feature = "embedded-ssh")]
mod ssh_config;
/// Differential gate: oc's ssh_config resolution against real `ssh -G`.
#[cfg(all(test, feature = "embedded-ssh"))]
mod ssh_config_differential;
/// Sync/async bridge primitives for embedded SSH streams.
#[cfg(feature = "embedded-ssh")]
pub mod sync_bridge;
#[cfg(feature = "embedded-ssh")]
mod token_expand;
#[cfg(feature = "embedded-ssh")]
mod transport;
#[cfg(feature = "embedded-ssh")]
mod types;

#[cfg(feature = "embedded-ssh")]
pub use auth::authenticate;
#[cfg(feature = "embedded-ssh")]
pub use config::SshConfig;
#[cfg(feature = "embedded-ssh")]
pub use connect::{
    ChannelReader, ChannelWriter, RemoteExit, SSH_GOODBYE_TIMEOUT, connect_and_exec,
};
#[cfg(feature = "embedded-ssh")]
pub use error::SshError;
#[cfg(feature = "embedded-ssh")]
pub use handler::SshClientHandler;
#[cfg(feature = "embedded-ssh")]
pub use link::{LinkWaker, PUSH_UNREAD_LIMIT, UnreadInput};
#[cfg(feature = "embedded-ssh")]
pub use resolve::resolve_host;
#[cfg(feature = "embedded-ssh")]
pub use sync_bridge::{DEFAULT_CHANNEL_CAPACITY, SyncAsyncBridge};
#[cfg(feature = "embedded-ssh")]
pub use transport::ChannelTransport;
#[cfg(feature = "embedded-ssh")]
pub use types::{IpPreference, StrictHostKeyChecking};
