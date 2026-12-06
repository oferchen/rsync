use std::ffi::OsString;
use std::io::Write;

use core::client::{
    AddressMode, BindAddress, ModuleListOptions, ModuleListRequest, TcpFastOpenMode,
    TransferTimeout, run_module_list_with_password_and_options,
};
use logging_sink::MessageSink;
use protocol::ProtocolVersion;
use rsync_io::ssh;

use crate::frontend::{execution::render_module_list, write_message};

/// Inputs for attempting a daemon module listing request.
pub(super) struct ModuleListingInputs<'a> {
    pub file_list_operands: &'a [OsString],
    pub remainder: &'a [OsString],
    pub daemon_port: Option<u16>,
    /// `--quic` - upgrade the daemon listing target to the QUIC transport.
    #[cfg(feature = "quic")]
    pub quic: bool,
    /// `--quic-ca <PATH>` - private CA bundle for verifying the QUIC daemon
    /// certificate; `None` refuses the QUIC dial (no default trust).
    #[cfg(feature = "quic")]
    pub quic_ca: Option<&'a std::path::Path>,
    /// `--quic-cert <PATH>` - client certificate chain (PEM) presented to the
    /// QUIC daemon for mutual TLS during the listing; `None` presents nothing.
    #[cfg(feature = "quic")]
    pub quic_cert: Option<&'a std::path::Path>,
    /// `--quic-key <PATH>` - private key (PEM) for the `--quic-cert` certificate.
    #[cfg(feature = "quic")]
    pub quic_key: Option<&'a std::path::Path>,
    /// `--quic-cc` - client endpoint congestion controller for the listing.
    #[cfg(feature = "quic")]
    pub quic_cc: Option<rsync_io::quic::CongestionAlgorithm>,
    /// `--quic-window` - client endpoint flow-control window (bytes) for the
    /// listing.
    #[cfg(feature = "quic")]
    pub quic_window: Option<u64>,
    /// `--quic-cipher` - client cipher-suite family override for the listing.
    #[cfg(feature = "quic")]
    pub quic_cipher: Option<rsync_io::quic::QuicCipher>,
    pub desired_protocol: Option<ProtocolVersion>,
    pub password_override: Option<Vec<u8>>,
    pub no_motd: bool,
    pub address_mode: AddressMode,
    pub bind_address: Option<&'a BindAddress>,
    pub connect_program: Option<&'a OsString>,
    pub remote_shell: Option<&'a OsString>,
    pub rsync_path: Option<&'a OsString>,
    pub timeout_setting: TransferTimeout,
    pub connect_timeout_setting: TransferTimeout,
    pub sockopts: Option<&'a OsString>,
    pub tcp_fastopen: TcpFastOpenMode,
    pub blocking_io: Option<bool>,
}

/// Checks whether the operands request a daemon module listing, and if so, performs it.
///
/// Returns `Some(exit_code)` if a listing was attempted, `None` if transfer should proceed.
pub(super) fn maybe_handle_module_listing<Out, Err>(
    stdout: &mut Out,
    stderr: &mut MessageSink<Err>,
    inputs: ModuleListingInputs<'_>,
) -> Option<i32>
where
    Out: Write,
    Err: Write,
{
    let ModuleListingInputs {
        file_list_operands,
        remainder,
        daemon_port,
        #[cfg(feature = "quic")]
        quic,
        #[cfg(feature = "quic")]
        quic_ca,
        #[cfg(feature = "quic")]
        quic_cert,
        #[cfg(feature = "quic")]
        quic_key,
        #[cfg(feature = "quic")]
        quic_cc,
        #[cfg(feature = "quic")]
        quic_window,
        #[cfg(feature = "quic")]
        quic_cipher,
        desired_protocol,
        password_override,
        no_motd,
        address_mode,
        bind_address,
        connect_program,
        remote_shell,
        rsync_path,
        timeout_setting,
        connect_timeout_setting,
        sockopts,
        tcp_fastopen,
        blocking_io,
    } = inputs;

    if !file_list_operands.is_empty() {
        return None;
    }

    // upstream: main.c - an explicit `-e`/`--rsh` makes `host::` listings reach
    // the daemon over the remote shell (daemon-over-rsh) rather than TCP. Parse
    // the shell spec the same way the transfer path does (config.rs). A
    // malformed spec is ignored, matching the transfer path's lenient handling.
    let remote_shell_args = remote_shell.and_then(|spec| ssh::parse_remote_shell(spec).ok());
    let module_list_port =
        ModuleListRequest::default_port(daemon_port, remote_shell_args.is_some());
    let request = match ModuleListRequest::from_operands_with_port(remainder, module_list_port) {
        Ok(Some(request)) => request,
        Ok(None) => return None,
        Err(error) => {
            if write_message(error.message(), stderr).is_err() {
                let _ = writeln!(stderr.writer_mut(), "{error}");
            }
            return Some(error.exit_code());
        }
    };

    let request = if let Some(protocol) = desired_protocol {
        request.with_protocol(protocol)
    } else {
        request
    };

    // `--quic` upgrades an `rsync://` / `host::` listing target to QUIC; a
    // `quic://` target already carries the transport (QUIC-8c). The QUIC dial
    // hard-fails with no TCP fallback at the connect-selection point.
    #[cfg(feature = "quic")]
    let request = if quic {
        request.with_transport(core::client::Transport::Quic)
    } else {
        request
    };

    #[cfg_attr(not(feature = "quic"), allow(unused_mut))]
    let mut list_options = ModuleListOptions::default()
        .suppress_motd(no_motd)
        .with_address_mode(address_mode)
        .with_bind_address(bind_address.map(core::client::BindAddress::socket))
        .with_connect_program(connect_program.cloned())
        .with_remote_shell(remote_shell_args)
        .with_rsync_path(rsync_path.cloned())
        .with_sockopts(sockopts.cloned())
        .with_tcp_fastopen(tcp_fastopen)
        .with_blocking_io(blocking_io);
    #[cfg(feature = "quic")]
    {
        list_options = list_options.with_quic_ca(quic_ca.map(std::path::Path::to_path_buf));
        list_options = list_options.with_quic_client_cert(
            quic_cert.map(std::path::Path::to_path_buf),
            quic_key.map(std::path::Path::to_path_buf),
        );
        list_options = list_options.with_quic_cc(quic_cc);
        list_options = list_options.with_quic_window(quic_window);
        list_options = list_options.with_quic_cipher(quic_cipher);
    }

    match run_module_list_with_password_and_options(
        request,
        list_options,
        password_override,
        timeout_setting,
        connect_timeout_setting,
    ) {
        Ok(list) => {
            if render_module_list(stdout, stderr.writer_mut(), &list, no_motd).is_err() {
                Some(1)
            } else {
                Some(0)
            }
        }
        Err(error) => {
            // upstream: the lines a failed connect prints before its trailer
            // (socket.c:464-475), as for a transfer.
            let program = stderr.brand().client_program_name();
            for line in error.program_lines() {
                let _ = stderr.write_escaped_line(&format!("{program}: {line}"));
            }
            // upstream: clientserver.c:428-429 and 438-439 - each line a
            // refusing daemon sent is its own rprintf(), escaped on its own.
            for line in error.cause_lines() {
                let _ = stderr.write_escaped_line(line);
            }
            if write_message(error.message(), stderr).is_err() {
                let code = error.exit_code();
                let _ = writeln!(
                    stderr.writer_mut(),
                    "rsync error: daemon functionality is unavailable in this build (code {code})"
                );
            }
            Some(error.exit_code())
        }
    }
}
