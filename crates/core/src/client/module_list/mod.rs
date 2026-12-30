//! Rsync daemon module listing functionality.
//!
//! This module provides support for querying rsync daemons to retrieve their
//! advertised module list, mirroring the behavior of `rsync rsync://host/` or
//! `rsync host::`. The implementation handles legacy `@RSYNCD:` protocol
//! negotiation, MOTD and capability parsing, and optional authentication.
//!
//! # Examples
//!
//! Requesting a module list from a daemon:
//!
//! ```ignore
//! use core::client::{ModuleListRequest, run_module_list};
//! use std::ffi::OsString;
//!
//! let operands = vec![OsString::from("rsync://example.com/")];
//! let request = ModuleListRequest::from_operands(&operands)?
//!     .expect("valid module list request");
//!
//! let list = run_module_list(request)?;
//! for entry in list.entries() {
//!     println!("{} - {}", entry.name(), entry.comment().unwrap_or(""));
//! }
//! ```

mod auth;
#[cfg(test)]
mod client_tests;
mod connect;
mod errors;
mod listing;
mod parsing;
mod request;
mod socket_options;
pub(crate) mod tcp_perf;
mod types;

pub use listing::{
    ModuleList, ModuleListEntry, run_module_list, run_module_list_with_options,
    run_module_list_with_password, run_module_list_with_password_and_options,
};
pub use request::{ModuleListOptions, ModuleListRequest};
pub use types::{DaemonAddress, Transport};

#[allow(unused_imports)] // REASON: convenience re-export for sibling modules
pub(super) use crate::auth::{DaemonAuthDigest, compute_daemon_auth_response};
#[allow(unused_imports)] // REASON: convenience re-export for sibling modules
pub(super) use auth::{
    DaemonAuthContext, SensitiveBytes, load_daemon_password, send_daemon_auth_credentials,
};
#[allow(unused_imports)] // REASON: convenience re-export for sibling modules
pub(super) use connect::{
    ConnectDeadlineReader, ConnectProgramConfig, DaemonConnectTimeouts, DaemonStream,
    DaemonStreamGuard, DaemonStreamReader, DaemonStreamWriter, ProxyConfig, ProxyCredentials,
    QuicDialParams, RshDaemonSpawn, build_io_timeout_reapply, connect_direct, connect_via_proxy,
    establish_proxy_tunnel, open_daemon_stream, parse_proxy_spec, register_shutdown_wake,
    resolve_connect_timeout, resolve_daemon_addresses, spawn_rsh_daemon_stream, transfer_transport,
};
#[allow(unused_imports)] // REASON: convenience re-export for sibling modules
pub(super) use errors::map_daemon_handshake_error;
#[allow(unused_imports)] // REASON: convenience re-export for sibling modules
pub(super) use parsing::parse_host_port;
#[allow(unused_imports)] // REASON: convenience re-export for sibling modules
pub(super) use socket_options::apply_socket_options;
pub use socket_options::apply_socket_options_reporting;
