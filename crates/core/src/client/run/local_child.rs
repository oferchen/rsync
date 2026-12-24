//! Selection between the in-process local engine and the `--server` child.

use logging::{DebugFlag, debug_gte};

use std::ffi::OsString;

use super::super::config::ClientConfig;
use crate::niceness::PriorityOptions;

/// Reports whether a local copy runs as upstream's sender parent plus a
/// `--server` child, instead of the in-process engine.
///
/// Upstream always forks for a local copy (main.c:666-667 `local_child()`),
/// and its `-vvv` role traces come from that split. The in-process engine
/// has no sender, generator and receiver to emit them, so the split runs
/// only when one of those traces is requested; every other local copy keeps
/// the engine. Listings and batch runs stay on the engine, which owns their
/// output.
#[must_use]
pub fn local_copy_uses_server_child(config: &ClientConfig) -> bool {
    local_copy_options_use_server_child(
        config.niceness(),
        config.remote_options(),
        config.list_only(),
        config.batch_config().is_some(),
    )
}

/// [`local_copy_uses_server_child`] for options that are not a
/// [`ClientConfig`] yet.
///
/// The command line asks, because the sender of the split needs the
/// `--files-from` list and the source argument apart.
#[must_use]
pub fn local_copy_options_use_server_child(
    niceness: &PriorityOptions,
    remote_options: &[OsString],
    list_only: bool,
    batch: bool,
) -> bool {
    let remote_nice = niceness.has_remote()
        || remote_options
            .iter()
            .any(|opt| opt.to_string_lossy().starts_with("--nice"));
    (role_trace_requested() || remote_nice) && !list_only && !batch
}

/// The per-role debug traces that `-vvv` enables (options.c:248) and that
/// only the sender, generator and receiver roles emit, plus the oc-only
/// PIPELINE internals of those same roles.
fn role_trace_requested() -> bool {
    debug_gte(DebugFlag::Genr, 1)
        || debug_gte(DebugFlag::Recv, 1)
        || debug_gte(DebugFlag::Send, 1)
        || debug_gte(DebugFlag::Exit, 1)
        || debug_gte(DebugFlag::Flist, 2)
        || debug_gte(DebugFlag::Pipeline, 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use logging::{VerbosityConfig, init};

    fn with_debug(spec: &str) {
        let mut verbosity = VerbosityConfig::default();
        verbosity.apply_debug_flag(spec).expect("valid debug flag");
        init(verbosity);
    }

    fn local_config() -> ClientConfig {
        ClientConfig::builder()
            .transfer_args(["src/", "dst/"])
            .build()
    }

    #[test]
    fn a_role_trace_selects_the_server_child() {
        for spec in ["genr", "recv", "send", "exit", "flist2", "pipeline"] {
            with_debug(spec);
            assert!(
                local_copy_uses_server_child(&local_config()),
                "--debug={spec} is emitted only by the split roles"
            );
        }
    }

    #[test]
    fn an_untraced_copy_keeps_the_in_process_engine() {
        init(VerbosityConfig::default());
        assert!(!local_copy_uses_server_child(&local_config()));
        // FLIST1 is printed by the engine itself; only FLIST2 needs the roles.
        for spec in ["flist1", "deltasum2", "filter2"] {
            with_debug(spec);
            assert!(
                !local_copy_uses_server_child(&local_config()),
                "--debug={spec} must not leave the fast engine"
            );
        }
    }

    #[test]
    fn a_listing_keeps_the_engine_even_when_traced() {
        with_debug("genr");
        let config = ClientConfig::builder()
            .transfer_args(["src/"])
            .list_only(true)
            .build();
        assert!(!local_copy_uses_server_child(&config));
    }
}
