use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::PathBuf;

use super::*;
// Host pattern types are defined in the parent daemon module (via include!() of config_helpers.rs).
use crate::daemon::HostPattern;

#[test]
fn module_definition_default() {
    let def = ModuleDefinition::default();
    assert!(def.name.is_empty());
    assert!(def.path.as_os_str().is_empty());
    assert!(def.comment.is_none());
    assert!(def.hosts_allow.is_empty());
    assert!(def.hosts_deny.is_empty());
    assert!(def.auth_users.is_empty());
    assert!(!def.read_only);
    assert!(!def.write_only);
    assert!(!def.listable);
    assert!(def.munge_symlinks.is_none());
    assert!(def.exclude_from.is_none());
    assert!(def.include_from.is_none());
    assert_eq!(def.open_noatime, None);
}

#[test]
fn module_definition_permits_all_when_no_rules() {
    let def = ModuleDefinition::default();
    let addr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
    assert!(def.permits(addr, PeerHost::new(None, true)));
    assert!(def.permits(addr, PeerHost::new(Some("example.com"), true)));
}

#[test]
fn module_definition_permits_respects_hosts_allow() {
    let def = ModuleDefinition {
        hosts_allow: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(192, 168, 0, 0),
            prefix: 16,
        }],
        ..Default::default()
    };
    let allowed = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
    let denied = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    assert!(def.permits(allowed, PeerHost::new(None, true)));
    assert!(!def.permits(denied, PeerHost::new(None, true)));
}

#[test]
fn module_definition_permits_respects_hosts_deny() {
    let def = ModuleDefinition {
        hosts_deny: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(10, 0, 0, 0),
            prefix: 8,
        }],
        ..Default::default()
    };
    let allowed = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
    let denied = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    assert!(def.permits(allowed, PeerHost::new(None, true)));
    assert!(!def.permits(denied, PeerHost::new(None, true)));
}

#[test]
fn module_definition_allow_match_short_circuits_deny() {
    // upstream: access.c:368-371 - "If we match an allow-list item, we
    // always allow access." A peer matching any allow pattern is admitted
    // before the deny list is consulted, even when a deny pattern would
    // otherwise match.
    let def = ModuleDefinition {
        hosts_allow: vec![HostPattern::Any],
        hosts_deny: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(10, 0, 0, 0),
            prefix: 8,
        }],
        ..Default::default()
    };
    let peer = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    assert!(def.permits(peer, PeerHost::new(None, true)));
}

#[test]
fn module_definition_deny_applies_when_allow_does_not_match() {
    // upstream: access.c:372-383 - when the allow list is non-empty but
    // the peer matches none of its entries, fall through to the deny list.
    // A deny-list match here refuses the connection; a non-match admits
    // (access.c:382-383 "Allow all other access").
    let def = ModuleDefinition {
        hosts_allow: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(192, 168, 0, 0),
            prefix: 16,
        }],
        hosts_deny: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(10, 0, 0, 0),
            prefix: 8,
        }],
        ..Default::default()
    };
    let denied = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    assert!(!def.permits(denied, PeerHost::new(None, true)));

    // Peer outside both allow and deny: admitted because access.c:379-380
    // returns 0 only on a deny-list match; otherwise access.c:383 allows.
    // The allow-list non-match short-circuits to refuse only when the
    // deny list is empty (access.c:373-374).
    let outside_both = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
    assert!(def.permits(outside_both, PeerHost::new(None, true)));
}

#[test]
fn module_definition_allow_short_circuit_skips_dns_fail_closed_guard() {
    // upstream: access.c:368-374 - an allow-list match returns 1 before
    // the deny list is consulted. A hostname-pattern deny rule combined
    // with unresolvable reverse DNS must not refuse a peer that already
    // matched an IP-based allow rule, because upstream never reaches the
    // deny path in that case. Without the short-circuit the GHSA-rjfm
    // fail-closed guard would punish a perfectly-allowed peer for a
    // separate hostname-deny rule that targets a different host.
    let def = ModuleDefinition {
        hosts_allow: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(192, 168, 0, 0),
            prefix: 16,
        }],
        hosts_deny: vec![hostname_glob("*.bad.example")],
        ..Default::default()
    };
    let allowed = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
    assert!(def.permits(allowed, PeerHost::new(None, true)));
}

#[test]
fn module_definition_matches_upstream_rsync_fns_allow_list() {
    // upstream: testsuite/rsync.fns (rsync 3.4.x and earlier) - the standard
    // daemon config carried `hosts allow = localhost 127.0.0.0/24 192.168.0.0/16
    // 10.0.0.0/8 $hostname` with no `hosts deny`; 3.5.3's
    // testsuite/harness/daemon_config.py:18 narrows it to `localhost 127.0.0.0/8`. Every IPv4 in those
    // ranges must be admitted; every IPv4 outside must be refused. This
    // pins the CIDR matcher against upstream's testsuite expectations.
    let def = ModuleDefinition {
        hosts_allow: vec![
            HostPattern::Ipv4 {
                network: Ipv4Addr::new(127, 0, 0, 0),
                prefix: 24,
            },
            HostPattern::Ipv4 {
                network: Ipv4Addr::new(192, 168, 0, 0),
                prefix: 16,
            },
            HostPattern::Ipv4 {
                network: Ipv4Addr::new(10, 0, 0, 0),
                prefix: 8,
            },
        ],
        ..Default::default()
    };
    for ip in [
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(127, 0, 0, 255),
        Ipv4Addr::new(192, 168, 1, 1),
        Ipv4Addr::new(192, 168, 255, 254),
        Ipv4Addr::new(10, 0, 0, 1),
        Ipv4Addr::new(10, 255, 255, 254),
    ] {
        assert!(
            def.permits(IpAddr::V4(ip), PeerHost::new(None, true)),
            "{ip} must be permitted by testsuite allow list",
        );
    }
    for ip in [
        Ipv4Addr::new(127, 0, 1, 1),
        Ipv4Addr::new(11, 0, 0, 1),
        Ipv4Addr::new(192, 169, 0, 1),
        Ipv4Addr::new(203, 0, 113, 5),
    ] {
        assert!(
            !def.permits(IpAddr::V4(ip), PeerHost::new(None, true)),
            "{ip} must be refused by testsuite allow list",
        );
    }
}

#[test]
fn module_definition_requires_hostname_lookup_when_hostname_pattern() {
    let def = ModuleDefinition {
        hosts_allow: vec![hostname_glob("*.example.com")],
        ..Default::default()
    };
    assert!(def.requires_hostname_lookup());
}

#[test]
fn module_definition_no_hostname_lookup_for_ip_patterns() {
    let def = ModuleDefinition {
        hosts_allow: vec![HostPattern::Ipv4 {
            network: Ipv4Addr::new(192, 168, 0, 0),
            prefix: 16,
        }],
        ..Default::default()
    };
    assert!(!def.requires_hostname_lookup());
}

#[test]
fn module_definition_requires_authentication_when_auth_users_set() {
    let def = ModuleDefinition {
        auth_users: vec![AuthUser::new("alice".to_owned())],
        ..Default::default()
    };
    assert!(def.requires_authentication());
}

#[test]
fn module_definition_no_authentication_when_no_auth_users() {
    let def = ModuleDefinition::default();
    assert!(!def.requires_authentication());
}

#[test]
fn module_definition_max_connections() {
    let def = ModuleDefinition {
        max_connections: MaxConnections::Limited(NonZeroU32::new(10).expect("non-zero")),
        ..Default::default()
    };
    assert_eq!(
        def.max_connections(),
        MaxConnections::Limited(NonZeroU32::new(10).expect("non-zero"))
    );
}

#[test]
fn module_definition_max_connections_defaults_to_unlimited() {
    // upstream: daemon-parm.txt:50 gives `max connections` a default of 0, and
    // connection.c:30-31 `claim_connection()` returns success for 0 without taking a
    // lock, so a module that never sets the directive is unlimited.
    assert_eq!(
        ModuleDefinition::default().max_connections(),
        MaxConnections::Unlimited
    );
}

#[test]
fn negative_max_connections_refuses_every_connection() {
    // upstream: connection.c:39 `for (i = 0; i < max_connections; i++)` cannot
    // run for a negative limit, so claim_connection falls through to
    // `errno = 0; return 0` and clientserver.c:837-840 refuses with the
    // configured number echoed verbatim. rsyncd.conf.5: "A negative value
    // disables the module". Clamping the sign to zero would invert this into
    // "serve the module with no limit at all", so the refusal - and the sign
    // carried into the diagnostic - is the behaviour under test.
    let def = ModuleDefinition {
        name: "disabled".to_owned(),
        max_connections: MaxConnections::Disabled(-1),
        ..Default::default()
    };
    let runtime: ModuleRuntime = def.into();

    match runtime.try_acquire_connection() {
        Err(ModuleConnectionError::Limit { configured }) => {
            assert_eq!(configured, -1);
        }
        _ => panic!("a disabled module must refuse the first connection"),
    }
}

#[test]
fn negative_max_connections_still_opens_the_lock_file_first() {
    // upstream: connection.c:35 opens the lock file for every non-zero limit
    // and only reaches the "max connections (%d) reached" fall-through at
    // connection.c:44-48 afterwards. The two failures are distinguishable on
    // the wire - an unopenable lock file reports "failed to open lock file" -
    // so a disabled module must not short-circuit ahead of the open.
    //
    // ⚠ The unopenable condition is a DIRECTORY at the lock path, not a
    // missing file. Upstream opens `O_RDWR|O_CREAT` on every claim
    // (connection.c:35), so a merely absent lock file is recreated rather than
    // reported - deleting it would silently stop detecting the short-circuit
    // this test exists to catch. A directory fails `EISDIR` even with
    // `O_CREAT`, so the detector survives the create. Do not "simplify" this
    // back to `remove_file`.
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("module.lock");
    let limiter = std::sync::Arc::new(ConnectionLimiter::open(lock_path.clone()));
    std::fs::create_dir(&lock_path).expect("obstruct the lock path with a directory");

    let def = ModuleDefinition {
        name: "disabled".to_owned(),
        max_connections: MaxConnections::Disabled(-1),
        ..Default::default()
    };
    let runtime = ModuleRuntime::new(def, Some(limiter));

    match runtime.try_acquire_connection() {
        Err(ModuleConnectionError::Io(_)) => (),
        _ => panic!("a missing lock file must be reported as an I/O failure"),
    }
}

#[test]
fn module_runtime_from_definition() {
    let def = ModuleDefinition {
        name: "test".to_owned(),
        path: PathBuf::from("/test"),
        ..Default::default()
    };
    let runtime: ModuleRuntime = def.into();
    assert_eq!(runtime.definition.name, "test");
}

#[test]
fn module_runtime_deref_to_definition() {
    let def = ModuleDefinition {
        name: "deref_test".to_owned(),
        ..Default::default()
    };
    let runtime: ModuleRuntime = def.into();
    assert_eq!(runtime.name, "deref_test");
}

#[test]
fn module_runtime_requires_authentication() {
    let def = ModuleDefinition {
        auth_users: vec![AuthUser::new("user".to_owned())],
        ..Default::default()
    };
    let runtime: ModuleRuntime = def.into();
    assert!(runtime.requires_authentication());
}

#[test]
fn module_connection_error_io() {
    let io_err = io::Error::new(io::ErrorKind::NotFound, "test");
    let err = ModuleConnectionError::io(io_err);
    match err {
        ModuleConnectionError::Io(_) => (),
        ModuleConnectionError::Limit { .. } => panic!("Expected Io variant"),
    }
}

#[test]
fn module_connection_error_from_io() {
    let io_err = io::Error::new(io::ErrorKind::PermissionDenied, "test");
    let err: ModuleConnectionError = io_err.into();
    match err {
        ModuleConnectionError::Io(_) => (),
        ModuleConnectionError::Limit { .. } => panic!("Expected Io variant"),
    }
}

#[test]
fn module_connection_error_debug() {
    let err = ModuleConnectionError::Limit { configured: 5 };
    let debug = format!("{err:?}");
    assert!(debug.contains("Limit"));
}

// A daemon transfer holds its connection slot via the RAII
// `ModuleConnectionGuard` acquired in `process_approved_module`. When a
// transfer fails or aborts, the guard drops on unwind and must release the
// slot so the module keeps accepting new connections. The slot is the lock
// file's range lock (connection.c:39-42), the only state upstream keeps.
//
// Needs locks owned by the open file so acquisitions in one process contend:
// Linux open file description locks and Windows `LockFileEx` ranges.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn aborted_transfer_releases_connection_slot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let limiter = std::sync::Arc::new(ConnectionLimiter::open(dir.path().join("lock")));
    let limit = NonZeroU32::new(4).unwrap();
    let def = ModuleDefinition {
        name: "abort_release".to_owned(),
        max_connections: MaxConnections::Limited(limit),
        ..Default::default()
    };
    let runtime = ModuleRuntime::new(def, Some(limiter));

    // Five sequential aborted transfers on a 4-slot module: each acquisition
    // succeeds only because the previous guard's drop released its slot.
    for _ in 0..5 {
        let guard = runtime
            .try_acquire_connection()
            .expect("slot must be free after the prior aborted transfer released it");
        drop(guard);
    }

    // Fill every slot, confirm the limit is enforced, then release one and
    // confirm a new connection is admitted - the module never stays wedged.
    let mut guards = Vec::new();
    for _ in 0..limit.get() {
        guards.push(
            runtime
                .try_acquire_connection()
                .expect("slots below the limit must be acquirable"),
        );
    }
    assert!(matches!(
        runtime.try_acquire_connection(),
        Err(ModuleConnectionError::Limit { configured: 4 })
    ));
    drop(guards.pop().expect("every slot is held"));
    runtime
        .try_acquire_connection()
        .expect("a released slot must admit a new connection");
}

// WHY: rsync 3.5.2 uses the name getnameinfo() returns unchanged
// (clientname.c:149-155) and forward-confirms that same string
// (clientname.c:426). Measured with a hosts-file line `127.0.0.1
// dotted.example.`: the daemon logs `connect from dotted.example.`. Dropping
// the root dot would log, export and match a name the resolver never gave.
#[test]
fn a_reverse_name_keeps_its_root_dot() {
    clear_test_hostname_overrides();
    let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9));
    set_test_hostname_override(peer, Some("dotted.example."));

    set_test_forward_override("dotted.example", &[peer]);
    assert_eq!(
        resolve_peer_hostname(SocketAddr::new(peer, 0))
            .unwrap_err()
            .log_line()
            .as_deref(),
        Some("forward name lookup for dotted.example. failed: Name or service not known"),
        "the forward confirmation must ask for the rooted name, not a trimmed one"
    );

    set_test_forward_override("dotted.example.", &[peer]);
    assert_eq!(
        resolve_peer_hostname(SocketAddr::new(peer, 0)).as_deref(),
        Ok("dotted.example.")
    );
}

// WHY: a `hosts allow`/`hosts deny` hostname token goes to getaddrinfo() as
// written (access.c:77). `gw.example.` is a rooted name and `gw.example` is
// subject to the resolver's search list, so they are different questions.
#[test]
fn a_token_forward_lookup_keeps_its_root_dot() {
    clear_test_hostname_overrides();
    let gateway = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    set_test_forward_override("gw.example.", &[gateway]);

    assert_eq!(
        hostname::forward_resolve("GW.Example."),
        Some(vec![std::net::SocketAddr::new(gateway, 0)])
    );
    assert_eq!(hostname::forward_resolve("gw.example"), None);
}

#[test]
fn module_peer_hostname_returns_none_when_lookup_disabled() {
    let def = ModuleDefinition {
        hosts_allow: vec![hostname_glob("*.example.com")],
        ..Default::default()
    };
    let mut cache = None;
    let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let result = module_peer_hostname(&def, &mut cache, SocketAddr::new(addr, 0), false);
    assert!(result.is_none());
}

#[test]
fn module_peer_hostname_returns_none_when_no_hostname_patterns() {
    let def = ModuleDefinition {
        hosts_allow: vec![HostPattern::Any],
        ..Default::default()
    };
    let mut cache = None;
    let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let result = module_peer_hostname(&def, &mut cache, SocketAddr::new(addr, 0), true);
    assert!(result.is_none());
}

#[test]
fn module_peer_hostname_uses_cache() {
    let def = ModuleDefinition {
        hosts_allow: vec![hostname_glob("*.example.com")],
        ..Default::default()
    };
    let mut cache = Some(Ok("cached.example.com".to_owned()));
    let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let result = module_peer_hostname(&def, &mut cache, SocketAddr::new(addr, 0), true);
    assert_eq!(result, Some("cached.example.com"));
}

// WHY: a daemon log names why a peer shows up as UNKNOWN in the same words
// rsync 3.5.2's client_name() and check_name() use (clientname.c:115-158,
// :417-458), so log readers and scripts see the same text from either daemon.
#[test]
fn peer_name_lookup_failures_log_upstream_lines() {
    clear_test_hostname_overrides();
    let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
    let other = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
    let line = |ip| {
        resolve_peer_hostname(SocketAddr::new(ip, 0))
            .unwrap_err()
            .log_line()
    };

    set_test_hostname_override(peer, None);
    assert_eq!(
        line(peer).as_deref(),
        Some("name lookup failed for 192.0.2.7: Name or service not known")
    );

    set_test_hostname_override(peer, Some("ptr.example"));
    assert_eq!(
        line(peer).as_deref(),
        Some("forward name lookup for ptr.example failed: Name or service not known")
    );

    set_test_forward_override("ptr.example", &[]);
    assert_eq!(
        line(peer).as_deref(),
        Some("no known address for \"ptr.example\": spoofed address?")
    );

    set_test_forward_override("ptr.example", &[other]);
    assert_eq!(
        line(peer).as_deref(),
        Some("192.0.2.7 is not a known address for \"ptr.example\": spoofed address?")
    );

    set_test_forward_override("ptr.example", &[other, peer]);
    assert_eq!(
        resolve_peer_hostname(SocketAddr::new(peer, 0)).as_deref(),
        Ok("ptr.example")
    );
}

// WHY: rsync 3.5.3 asks for the name's addresses of the peer's family
// (clientname.c check_name()). A resolver that knows the name from multicast DNS
// can answer a question for any family with the IPv6 address alone. The peer was
// called spoofed then, and `hosts allow = NAME` refused the host it names.
#[test]
fn a_peer_name_is_confirmed_in_the_family_of_the_peer() {
    clear_test_hostname_overrides();
    let v4: SocketAddr = "192.0.2.7:0".parse().expect("address");
    let v6: SocketAddr = "[2001:db8::7]:0".parse().expect("address");
    set_test_forward_records("both.example", &[v4, v6]);
    for (peer, other) in [(v4, v6), (v6, v4)] {
        set_test_hostname_override(peer.ip(), Some("both.example"));
        set_test_any_family_answer("both.example", &[other]);
        assert_eq!(
            resolve_peer_hostname(peer).as_deref(),
            Ok("both.example"),
            "{peer}"
        );
    }

    // The control: no address of the peer's family confirms nothing.
    set_test_forward_records("both.example", &[v6]);
    assert_eq!(
        resolve_peer_hostname(v4).unwrap_err().log_line().as_deref(),
        Some("forward name lookup for both.example failed: Name or service not known")
    );
}

// WHY: a token of `hosts allow` is looked up in any family (access.c
// match_hostname()), so a host is matched by whichever address it uses. The
// answer for one family is not enough for it.
#[test]
fn a_config_token_is_resolved_in_any_family() {
    clear_test_hostname_overrides();
    let v4: SocketAddr = "192.0.2.7:0".parse().expect("address");
    let v6: SocketAddr = "[2001:db8::7]:0".parse().expect("address");
    set_test_any_family_answer("lan.example", &[v4, v6]);

    for peer in [v4, v6] {
        assert!(
            module_naming_lan_host(false).permits_peer(
                &crate::daemon::peer_address::PeerAddress::from_socket(peer),
                PeerHost::new(None, false)
            ),
            "{peer}"
        );
    }
}

// WHY: fe80::1 on another interface is another host. rsync 3.5.3 compares the
// scope id too (clientname.c compare_addrinfo_sockaddr()), and here a record
// without one does not match either, unlike for a token of the configuration.
#[test]
fn a_peer_name_is_confirmed_on_the_interface_of_the_peer() {
    clear_test_hostname_overrides();
    let peer = link_local_record(2);
    set_test_hostname_override(peer.ip(), Some("lan.example"));

    for (scope, confirmed) in [(2, true), (3, false), (0, false)] {
        set_test_forward_records("lan.example", &[link_local_record(scope)]);
        assert_eq!(resolve_peer_hostname(peer).is_ok(), confirmed, "{scope}");
    }
}

// WHY: client_name() parses the peer string with AI_NUMERICHOST before any
// lookup and logs a string that is not numeric as malformed
// (clientname.c:118-125); a numeric one goes on to the reverse lookup.
#[test]
fn a_non_numeric_peer_string_is_a_malformed_address() {
    let line = malformed_peer_address("localhost")
        .and_then(|failure| failure.log_line())
        .expect("localhost is not a numeric address");
    assert!(line.starts_with("malformed address localhost: "), "{line}");
    assert_eq!(malformed_peer_address("192.0.2.7"), None);
}

// WHY: a daemon over a remote shell with no client variable in its
// environment uses 0.0.0.0, and upstream returns UNKNOWN for it without a
// lookup or a log line (clientname.c:115-116). A lookup here would put a
// failure line in every such session's log.
#[test]
fn unaddressed_peer_is_unknown_without_a_lookup_or_log_line() {
    clear_test_hostname_overrides();
    let unaddressed = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    set_test_hostname_override(unaddressed, Some("resolved.example"));
    set_test_forward_override("resolved.example", &[unaddressed]);

    let failure = resolve_peer_hostname(SocketAddr::new(unaddressed, 0)).unwrap_err();
    assert_eq!(failure, NameLookupFailure::Unaddressed);
    assert_eq!(failure.log_line(), None);
}

// WHY: every daemon entry point - the accept loop, the async listener, the
// `--server` stdio session and the inetd session - builds its module table
// through this one helper. Opening the daemon-wide lock file inside the helper
// means no entry point can hand-roll a `None` limiter and silently disable
// `max connections` on its transport.
//
// The second assertion is the one that discriminates: an implementation that
// ignores `lock_file` and returns `None` still satisfies the first arm.
//
// upstream: clientserver.c:831 - `rsync_module()` calls `claim_connection()`
// for every daemon connection regardless of how it arrived.
#[test]
fn build_module_runtimes_with_lock_file_shares_the_daemon_wide_limiter() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lock = dir.path().join("daemon.lock");

    let def = ModuleDefinition {
        name: "shared".to_owned(),
        ..Default::default()
    };

    // No `lock file` configured: nothing is opened, matching upstream's
    // `if (max_connections == 0) return 1` short-circuit ahead of the open.
    let (runtimes, limiter) =
        build_module_runtimes_with_lock_file(vec![def.clone()], None).expect("build without lock");
    assert!(limiter.is_none(), "no lock file must open no limiter");
    assert!(runtimes[0].connection_limiter.is_none());

    // A daemon-wide `lock file` reaches a module that has no override.
    let (runtimes, limiter) = build_module_runtimes_with_lock_file(vec![def], Some(lock.clone()))
        .expect("build with lock");
    let limiter = limiter.expect("daemon-wide limiter opened");
    assert!(
        std::sync::Arc::ptr_eq(
            runtimes[0]
                .connection_limiter
                .as_ref()
                .expect("module limiter"),
            &limiter,
        ),
        "a module without its own `lock file` must share the daemon-wide limiter",
    );
    // upstream opens the file only inside claim_connection() (connection.c:35).
    assert!(
        !lock.exists(),
        "building the runtimes must not create the lock file"
    );
}

// upstream: clientserver.c:831 `claim_connection(lp_lock_file(i), ...)` - the
// lock file is P_LOCAL, so a module that sets its own `lock file` claims slots
// in that file while modules without an override share the daemon-wide file.
#[test]
fn build_module_runtimes_honours_per_module_lock_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let global = std::sync::Arc::new(ConnectionLimiter::open(dir.path().join("global.lock")));
    let own = dir.path().join("own.lock");

    let shared_def = ModuleDefinition {
        name: "shared".to_owned(),
        ..Default::default()
    };
    let own_def = ModuleDefinition {
        name: "own".to_owned(),
        lock_file: Some(own.clone()),
        ..Default::default()
    };
    let own_twin = ModuleDefinition {
        name: "twin".to_owned(),
        lock_file: Some(own),
        ..Default::default()
    };

    let runtimes = build_module_runtimes(vec![shared_def, own_def, own_twin], Some(&global))
        .expect("build runtimes");

    // A module without an override shares the daemon-wide limiter.
    assert!(std::sync::Arc::ptr_eq(
        runtimes[0]
            .connection_limiter
            .as_ref()
            .expect("shared limiter"),
        &global,
    ));
    // A module with its own lock file gets a distinct limiter.
    assert!(!std::sync::Arc::ptr_eq(
        runtimes[1]
            .connection_limiter
            .as_ref()
            .expect("own limiter"),
        &global,
    ));
    // Two modules naming the same lock file share one handle.
    assert!(std::sync::Arc::ptr_eq(
        runtimes[1]
            .connection_limiter
            .as_ref()
            .expect("own limiter"),
        runtimes[2]
            .connection_limiter
            .as_ref()
            .expect("twin limiter"),
    ));
}

// upstream: clientserver.c:806-809 - when the global default disables reverse
// lookup (host stays undetermined), a module that enables it resolves the peer
// via `lp_reverse_lookup(i)`. The call site computes the effective value as
// `global || module.reverse_lookup`; this proves the module override reaches
// the resolver while an unset/disabled module inherits the disabled global.
#[test]
fn per_module_reverse_lookup_gates_resolution_when_global_disabled() {
    let addr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
    set_test_hostname_override(addr, Some("host.example.com"));
    set_test_forward_override("host.example.com", &[addr]);

    let hosts_allow = vec![hostname_glob("*.example.com")];
    let global_reverse_lookup = false;

    let enabled = ModuleDefinition {
        hosts_allow: hosts_allow.clone(),
        reverse_lookup: true,
        forward_lookup: true,
        ..Default::default()
    };
    let mut cache = None;
    let effective = global_reverse_lookup || enabled.reverse_lookup;
    assert_eq!(
        module_peer_hostname(&enabled, &mut cache, SocketAddr::new(addr, 0), effective),
        Some("host.example.com"),
    );

    let disabled = ModuleDefinition {
        hosts_allow,
        reverse_lookup: false,
        forward_lookup: true,
        ..Default::default()
    };
    let mut cache = None;
    let effective = global_reverse_lookup || disabled.reverse_lookup;
    assert_eq!(
        module_peer_hostname(&disabled, &mut cache, SocketAddr::new(addr, 0), effective),
        None
    );

    clear_test_hostname_overrides();
}

// WHY: only a module that carries a resolved syslog tag/facility should reopen
// the process-wide syslog handle for its connection; a module inheriting the
// daemon-global logger must leave it untouched (returns None) so the startup
// tag/facility keep serving. upstream: log.c:285-304 log_init(1) reopens per module.
#[cfg(unix)]
#[test]
fn reconfigure_syslog_only_when_module_sets_a_value() {
    let inherit = ModuleDefinition::default();
    assert!(
        inherit.reconfigure_syslog().is_none(),
        "a module with no syslog override must not reconfigure the shared handle"
    );

    let with_facility = ModuleDefinition {
        syslog_facility: Some("local4".to_owned()),
        ..ModuleDefinition::default()
    };
    let guard = with_facility.reconfigure_syslog();
    assert!(
        guard.is_some(),
        "a module with a syslog facility must reconfigure syslog"
    );
    drop(guard);

    let with_tag = ModuleDefinition {
        syslog_tag: Some("mytag".to_owned()),
        ..ModuleDefinition::default()
    };
    assert!(with_tag.reconfigure_syslog().is_some());
}

/// A module guarded by the given `hosts allow` and `hosts deny` token lists.
fn module_with_rules(allow: &[&str], deny: &[&str]) -> ModuleDefinition {
    let parse = |tokens: &[&str]| -> Vec<HostPattern> {
        tokens
            .iter()
            .map(|token| HostPattern::parse(token).expect("host token"))
            .collect()
    };
    ModuleDefinition {
        hosts_allow: parse(allow),
        hosts_deny: parse(deny),
        forward_lookup: false,
        ..Default::default()
    }
}

/// A peer string `valid_ipaddr` accepts that no platform rule reads: a sign
/// inside an octet.
fn unreadable_peer() -> crate::daemon::peer_address::PeerAddress {
    let peer = crate::daemon::peer_address::PeerAddress::from_remote_shell("1.+2.3.4");
    assert_eq!(peer.ip(), None);
    peer
}

/// Task 754, oc-only rows: a peer string this platform cannot read as an
/// address (`08.1.2.3` on glibc) fails closed. rsync 3.5.2 admits it past
/// `hosts deny = 8.1.2.3`, because access.c:219 `match_address()` returns 0
/// when `getaddrinfo` cannot parse the peer; oc refuses it instead.
#[test]
fn an_unreadable_peer_is_refused_by_any_deny_address_token() {
    let host = PeerHost::new(None, false);
    for deny in [
        "8.1.2.3",
        "10.0.0.0/8",
        "fe80::/10",
        "8.1.2.3/255.255.255.0",
    ] {
        assert!(
            !module_with_rules(&[], &[deny]).permits_peer(&unreadable_peer(), host),
            "`hosts deny = {deny}` must refuse a peer with no readable address"
        );
    }
}

/// The allow side: a peer with no readable address matches no allow address
/// token, so an allow-only module refuses it, and a non-matching allow list
/// falls through to the deny list, which refuses it too.
#[test]
fn an_unreadable_peer_is_admitted_by_no_allow_address_token() {
    let host = PeerHost::new(None, false);
    assert!(!module_with_rules(&["8.1.2.3"], &[]).permits_peer(&unreadable_peer(), host));
    assert!(!module_with_rules(&["8.1.2.3"], &["9.9.9.9"]).permits_peer(&unreadable_peer(), host));
}

/// Controls: the fail-closed rule is about address tokens only. With no rules,
/// with `*`, or with a deny list of names, the peer is decided exactly as any
/// peer is - so the refusals above are the address rule, not a blanket refusal.
#[test]
fn an_unreadable_peer_is_decided_normally_by_non_address_tokens() {
    let host = PeerHost::new(None, false);
    assert!(module_with_rules(&[], &[]).permits_peer(&unreadable_peer(), host));
    assert!(module_with_rules(&["*"], &["8.1.2.3"]).permits_peer(&unreadable_peer(), host));
    // A failed reverse lookup leaves the `UNKNOWN` sentinel (clientname.c:95-97).
    assert!(
        module_with_rules(&["unknown"], &[])
            .permits_peer(&unreadable_peer(), PeerHost::new(None, true))
    );
    assert!(module_with_rules(&[], &["other.example"]).permits_peer(
        &unreadable_peer(),
        PeerHost::new(Some("peer.example"), true)
    ));
}

/// The link-local peer `fe80::1` connecting on interface `scope_id`.
fn link_local_peer(scope_id: u32) -> crate::daemon::peer_address::PeerAddress {
    crate::daemon::peer_address::PeerAddress::from_socket(link_local_record(scope_id))
}

/// A forward-DNS record for `fe80::1` carrying `scope_id`.
fn link_local_record(scope_id: u32) -> std::net::SocketAddr {
    std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
        "fe80::1".parse().expect("fe80::1"),
        0,
        0,
        scope_id,
    ))
}

/// A module whose only rule names `lan.example` in `hosts allow` or
/// `hosts deny`, with forward lookup on so the name is resolved.
fn module_naming_lan_host(deny: bool) -> ModuleDefinition {
    let rule = vec![HostPattern::parse("lan.example").expect("host token")];
    let (hosts_allow, hosts_deny) = if deny {
        (Vec::new(), rule)
    } else {
        (rule, Vec::new())
    };
    ModuleDefinition {
        hosts_allow,
        hosts_deny,
        forward_lookup: true,
        ..Default::default()
    }
}

/// Task 663. upstream: access.c:124-126 skips a resolved IPv6 record whose
/// non-zero scope id differs from the peer's, so the same link-local address
/// on another interface is a different host. Without the rule a peer on
/// interface 2 would match a record for interface 3.
#[test]
fn a_scoped_record_on_another_interface_does_not_name_the_peer() {
    let host = PeerHost::new(Some("peer.example"), true);
    set_test_forward_records("lan.example", &[link_local_record(3)]);
    assert!(
        !module_naming_lan_host(false).permits_peer(&link_local_peer(2), host),
        "`hosts allow = lan.example` (fe80::1%3) must not admit fe80::1%2"
    );
    assert!(
        module_naming_lan_host(true).permits_peer(&link_local_peer(2), host),
        "`hosts deny = lan.example` (fe80::1%3) must not refuse fe80::1%2"
    );
}

/// The controls: a record with no scope matches the address on any
/// interface, and a record on the peer's own interface matches it - so the
/// refusal above is the scope rule, not a link-local address never matching.
#[test]
fn a_record_with_no_scope_or_the_peers_scope_names_the_peer() {
    let host = PeerHost::new(Some("peer.example"), true);
    for record_scope in [0, 2] {
        set_test_forward_records("lan.example", &[link_local_record(record_scope)]);
        assert!(
            module_naming_lan_host(false).permits_peer(&link_local_peer(2), host),
            "a record on scope {record_scope} must admit fe80::1%2"
        );
        assert!(
            !module_naming_lan_host(true).permits_peer(&link_local_peer(2), host),
            "a record on scope {record_scope} must refuse fe80::1%2"
        );
    }
}

fn hostname_glob(token: &str) -> HostPattern {
    let pattern = HostPattern::parse(token).expect("valid host token");
    assert!(matches!(pattern, HostPattern::Hostname(_)), "{token}");
    pattern
}
