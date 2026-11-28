use super::*;
use core::branding::rust_version;

pub(super) const RSYNC: &str = branding::client_program_name();
pub(super) const OC_RSYNC: &str = branding::oc_client_program_name();
#[cfg(unix)]
pub(super) const RSYNCD: &str = branding::daemon_program_name();
#[cfg(unix)]
pub(super) const OC_RSYNC_D: &str = branding::oc_daemon_program_name();

pub(super) const LEGACY_DAEMON_GREETING: &str = "@RSYNCD: 33.0 sha512 sha256 sha1 md5 md4\n";

pub(super) fn spawn_stub_daemon(
    responses: Vec<&'static str>,
) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    spawn_stub_daemon_with_protocol(responses, "33.0")
}

pub(super) fn spawn_stub_daemon_with_protocol(
    responses: Vec<&'static str>,
    expected_protocol: &'static str,
) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub daemon");
    serve_stub_daemon(listener, responses, expected_protocol)
}

/// [`spawn_stub_daemon`] on the IPv6 loopback address.
///
/// Panics when `::1` cannot be bound, so a host without IPv6 loopback fails
/// the test instead of skipping it.
pub(super) fn spawn_ipv6_stub_daemon(
    responses: Vec<&'static str>,
) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("[::1]:0")
        .unwrap_or_else(|error| panic!("IPv6 loopback ::1 is unavailable: {error}"));
    serve_stub_daemon(listener, responses, "33.0")
}

fn serve_stub_daemon(
    listener: TcpListener,
    responses: Vec<&'static str>,
    expected_protocol: &'static str,
) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let addr = listener.local_addr().expect("local addr");

    let handle = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            handle_connection(stream, responses, expected_protocol);
        }
    });

    (addr, handle)
}

pub(super) fn spawn_auth_stub_daemon(
    challenge: &'static str,
    expected_credentials: String,
    responses: Vec<&'static str>,
) -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth daemon");
    let addr = listener.local_addr().expect("local addr");

    let handle = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            handle_auth_connection(stream, challenge, &expected_credentials, &responses, "33.0");
        }
    });

    (addr, handle)
}

fn handle_connection(mut stream: TcpStream, responses: Vec<&'static str>, expected_protocol: &str) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    stream
        .write_all(LEGACY_DAEMON_GREETING.as_bytes())
        .expect("write greeting");
    stream.flush().expect("flush greeting");

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read client greeting");
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let expected_prefix = ["@RSYNCD: ", expected_protocol].concat();
    assert!(
        trimmed.starts_with(&expected_prefix),
        "client greeting {trimmed:?} did not begin with {expected_prefix:?}"
    );

    line.clear();
    reader.read_line(&mut line).expect("read request");
    assert_eq!(line, "#list\n");

    for response in responses {
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .expect("write response");
    }
    reader.get_mut().flush().expect("flush response");
}

fn handle_auth_connection(
    mut stream: TcpStream,
    challenge: &'static str,
    expected_credentials: &str,
    responses: &[&'static str],
    expected_protocol: &str,
) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    stream
        .write_all(LEGACY_DAEMON_GREETING.as_bytes())
        .expect("write greeting");
    stream.flush().expect("flush greeting");

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read client greeting");
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let expected_prefix = ["@RSYNCD: ", expected_protocol].concat();
    assert!(
        trimmed.starts_with(&expected_prefix),
        "client greeting {trimmed:?} did not begin with {expected_prefix:?}"
    );

    line.clear();
    reader.read_line(&mut line).expect("read request");
    assert_eq!(line, "#list\n");

    reader
        .get_mut()
        .write_all(format!("@RSYNCD: AUTHREQD {challenge}\n").as_bytes())
        .expect("write challenge");
    reader.get_mut().flush().expect("flush challenge");

    line.clear();
    reader.read_line(&mut line).expect("read credentials");
    let received = line.trim_end_matches(['\n', '\r']);
    assert_eq!(received, expected_credentials);

    for response in responses {
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .expect("write response");
    }
    reader.get_mut().flush().expect("flush response");
}

#[cfg(unix)]
pub(super) fn mkfifo_for_tests(path: &Path, mode: u32) -> io::Result<()> {
    fast_io::mkfifo(path, mode & 0o177_777)
}

pub(super) fn assert_contains_client_trailer(rendered: &str) {
    let expected = format!("[client={}]", rust_version());
    assert!(
        rendered.contains(&expected),
        "expected message to contain {expected:?}, got {rendered:?}"
    );
}

#[allow(dead_code)]
pub(super) fn assert_contains_server_trailer(rendered: &str) {
    let expected = format!("[server={}]", rust_version());
    assert!(
        rendered.contains(&expected),
        "expected message to contain {expected:?}, got {rendered:?}"
    );
}

pub(super) static ENV_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn run_with_args<I, S>(args: I) -> (i32, Vec<u8>, Vec<u8>)
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run(args, &mut stdout, &mut stderr);
    (code, stdout, stderr)
}

/// Runs the built `oc-rsync` binary with `args`, returning its exit code,
/// stdout and stderr. A role trace (`-vvv`, `ALL`, `FLIST2`) runs a local copy
/// over a `--server` child of the current executable, which only the real
/// binary can serve.
pub(super) fn run_binary<I, S>(args: I) -> (i32, String, String)
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let output = std::process::Command::new(test_support::oc_rsync_bin())
        .args(args)
        .output()
        .expect("run oc-rsync");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

pub(super) use platform::env::EnvGuard;

pub(super) fn clear_rsync_rsh() -> EnvGuard {
    EnvGuard::set("RSYNC_RSH", OsStr::new(""))
}

#[cfg(unix)]
pub(super) fn write_executable_script(path: &Path, contents: &str) {
    std::fs::write(path, contents).expect("write script");
    let mut permissions = std::fs::metadata(path)
        .expect("script metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("set script permissions");
}
