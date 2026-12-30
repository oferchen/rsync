//! Per-module configuration, runtime state, and connection management.
//!
//! This module defines the core types for rsync daemon module handling:
//! - [`ModuleDefinition`] - static configuration for a single module
//! - [`MaxConnections`] - tri-state `max connections` setting
//! - [`ModuleRuntime`] - live state pairing configuration with connection tracking
//! - [`ConnectionLimiter`] - cross-process connection limit enforcement via lock files
//! - Hostname resolution utilities for host-based access control
//!
//! upstream: loadparm.c - module parameters are loaded via `lp_load()` from
//! `rsyncd.conf`. clientserver.c:777 `rsync_module()` reads per-module settings
//! via `lp_*()` accessor functions at connection time.

mod auth;
mod connection_limiter;
mod definition;
mod hostname;
mod max_connections;
mod runtime;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub(crate) use auth::{
    AuthMatch, AuthUser, SystemGroupMembership, UserAccessLevel, authorize_auth_user,
};
pub(crate) use connection_limiter::{ConnectionLimiter, ConnectionLockGuard};
pub(crate) use definition::{
    DeferredParam, DeferredTemplates, GidSetting, ModuleDefinition, UnresolvedId,
};
pub(crate) use hostname::PeerHost;
pub(crate) use hostname::module_peer_hostname;
pub(in crate::daemon) use hostname::{
    NameLookupFailure, UNDETERMINED_HOSTNAME, forward_resolve, malformed_peer_address,
    netgroup_contains, peer_host_display, resolve_peer_hostname,
};
pub(crate) use max_connections::MaxConnections;
pub(crate) use runtime::{ModuleConnectionError, ModuleRuntime};
pub(in crate::daemon) use runtime::{build_module_runtimes, build_module_runtimes_with_lock_file};

#[cfg(test)]
pub(in crate::daemon) use hostname::UNKNOWN_HOSTNAME;
#[cfg(test)]
pub(crate) use hostname::{
    clear_test_hostname_overrides, set_test_any_family_answer, set_test_forward_override,
    set_test_forward_records, set_test_hostname_override, set_test_netgroup_members,
};
#[cfg(test)]
pub(in crate::daemon) use test_support::TEST_CONFIG_CANDIDATES;
#[cfg(test)]
pub(crate) use test_support::{TEST_SECRETS_CANDIDATES, TEST_SECRETS_ENV, TestSecretsEnvOverride};
