//! A QUIC session goes on when its daemon is killed, as a TCP session does.
//!
//! rsync forks a child for each connection, and the child holds the socket. So
//! `kill -9` of the daemon ends no running transfer. Over QUIC the socket is in
//! the front process, which must therefore outlive the daemon as well: until
//! its last connection has ended, and for nobody else.
//!
//! upstream: socket.c `start_accept_loop()`
#![cfg(all(target_os = "linux", feature = "quic"))]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use rsync_io::quic::{QuicConnector, QuicStream, QuicTrust, load_private_ca};
use rustix::process::{Pid, Signal, kill_process};
use test_support::LogLines;
use test_support::oc_daemon::OcDaemon;

/// Only ends a failing run: a client of a dead front process gets no answer.
const NO_ANSWER: Duration = Duration::from_secs(60);

fn read_line(stream: &mut QuicStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\n") {
        stream.read_exact(&mut byte).expect("a whole line");
        line.push(byte[0]);
    }
    String::from_utf8(line).expect("text")
}

#[test]
fn a_session_outlives_its_killed_daemon() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let root = scratch.path();
    let pem = test_support::quic_cert::localhost_self_signed();
    let (cert, key) = (root.join("cert.pem"), root.join("key.pem"));
    fs::write(&cert, pem.cert_pem).expect("cert");
    fs::write(&key, pem.key_pem).expect("key");
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "pid file = {root}/d.pid\nlock file = {root}/d.lock\nlog file = /dev/stderr\n\
             use chroot = false\nquic cert file = {cert}\nquic key file = {key}\n\n\
             [m]\npath = {root}\ncomment = still served\n",
            root = root.display(),
            cert = cert.display(),
            key = key.display(),
        ),
    )
    .expect("config");

    let (daemon, stderr) = OcDaemon::builder(&config)
        .quic()
        .spawn_capturing_stderr()
        .expect("start the daemon");
    let mut log = LogLines::spawn(stderr);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, daemon.quic_port()));
    let trust = QuicTrust::Roots(load_private_ca(&cert).expect("certificate"));
    let connector = QuicConnector::with_trust(trust).expect("connector");

    let mut client = connector
        .connect_server_first(addr, "localhost")
        .expect("connect");
    client.set_io_timeout(Some(NO_ANSWER));
    let greeting = read_line(&mut client);
    assert!(greeting.starts_with("@RSYNCD: "), "{greeting}");

    let pid = i32::try_from(daemon.pid()).ok().and_then(Pid::from_raw);
    kill_process(pid.expect("daemon pid"), Signal::KILL).expect("kill the daemon");

    // Nobody new is served. The refusal also proves that the front process
    // has noticed the loss and still runs: a dead one would not answer.
    let refused = connector
        .connect_server_first(addr, "localhost")
        .and_then(|mut late| {
            late.set_io_timeout(Some(NO_ANSWER));
            late.read_exact(&mut [0u8; 1])
        })
        .expect_err("a killed daemon must not greet a new client");
    assert_ne!(refused.kind(), ErrorKind::TimedOut, "{refused}");

    // The session that ran before still answers, to its end.
    client
        .write_all(format!("{greeting}#list\n").as_bytes())
        .expect("ask for the modules");
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("the answer");
    assert!(answer.contains("still served"), "{answer}");
    assert!(answer.ends_with("@RSYNCD: EXIT\n"), "{answer}");
    drop(client);

    // The log ends when its last writer has: the front process does not stay.
    let ended = log
        .wait_for("no daemon writes this line")
        .expect_err("end of log");
    assert_eq!(ended.kind(), ErrorKind::UnexpectedEof);
}
