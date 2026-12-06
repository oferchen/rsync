// WHY: rsync 3.5.2 matches a host token with one glob match (access.c:61), so
// `hosts allow = .example.com` names no real host and admits nobody, while
// `*.example.com` admits hosts under the domain but not the domain itself.
#[test]
fn module_definition_leading_dot_token_admits_no_host() {
    let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let dotted = module_with_host_patterns(&[".example.com"], &[]);
    assert!(!dotted.permits(peer, PeerHost::new(Some("node.example.com"), true)));
    assert!(!dotted.permits(peer, PeerHost::new(Some("example.com"), true)));

    let glob = module_with_host_patterns(&["*.example.com"], &[]);
    assert!(glob.permits(peer, PeerHost::new(Some("node.example.com"), true)));
    assert!(!glob.permits(peer, PeerHost::new(Some("example.com"), true)));
    assert!(!glob.permits(peer, PeerHost::new(Some("example.net"), true)));
}
