//! Helper for serializing a local `--files-from` source into the wire-format
//! byte stream consumed by [`protocol::read_files_from_stream`].
//!
//! Used by both daemon-transfer pull and SSH-transfer pull paths when the
//! client (receiver) must forward a local file list to the remote sender.
//!
//! # Upstream Reference
//!
//! - `io.c:forward_filesfrom_data()` - reads from local fd, writes to socket
//! - `main.c:1340-1348,1550-1553` - `start_filesfrom_forwarding(filesfrom_fd)`

use crate::client::config::{ClientConfig, FilesFromSource};
use crate::client::error::{ClientError, invalid_argument_error};
use crate::server::ServerConfig;
use protocol::FilesFromFile;

/// A local `--files-from` list staged for a pull.
#[derive(Debug)]
pub(crate) struct StagedFilesFrom {
    /// The bytes forwarded to the sender: NUL-separated names ending in the
    /// double-NUL sentinel, converted to the wire charset when `--iconv`
    /// applies to the list.
    pub(crate) wire: Vec<u8>,
    /// The same names before conversion, or `None` when nothing was
    /// converted and `wire` already holds them.
    ///
    /// upstream: io.c:89 and io.c:531 call `add_implied_include()` on each
    /// name before `iconvbufs()` converts it, so the implied rules are in the
    /// local charset - the one received names are converted back into.
    pub(crate) local: Option<Vec<u8>>,
}

/// Why the list of a pull could not be staged.
#[derive(Debug)]
pub(crate) enum StageError {
    /// The run is refused.
    Refused(ClientError),
    /// The list is open and cannot be read.
    Unread(std::io::Error),
}

/// Reads the list of a pull into `server_config` and returns its names before
/// conversion ([`StagedFilesFrom::local`]).
///
/// A list that cannot be read ends the run only when the peer is due to get it.
///
/// upstream: main.c client_run() calls start_filesfrom_forwarding() after the
/// handshake, so a failed connection is the first error.
pub(crate) fn stage_files_from(
    config: &ClientConfig,
    server_config: &mut ServerConfig,
) -> Result<Option<Vec<u8>>, ClientError> {
    let plan = config.files_from().resolve_for(false, config.from0());
    if !plan.stage_local_bytes {
        return Ok(None);
    }
    let connection = &mut server_config.connection;
    match read_local_files_from_for_forwarding(config) {
        Ok(staged) => {
            connection.files_from_data = Some(staged.wire);
            Ok(staged.local)
        }
        Err(StageError::Unread(error)) => {
            connection.files_from_failure = Some(logging::upstream_errno_text(&error));
            Ok(None)
        }
        Err(StageError::Refused(error)) => Err(error),
    }
}

/// Wires `--files-from` into the configuration of a pushing client's sender.
///
/// The sender resolves the names relative to its source argument and sends only
/// them. The list is a local file, standard input, or, for a list that the
/// receiver holds, the peer's stream (`-`).
///
/// upstream: options.c opens a local list or takes descriptor 0; main.c
/// client_run() sets `filesfrom_fd = f_in` for one on the other side.
pub(crate) fn apply_files_from_for_sender(config: &ClientConfig, server_config: &mut ServerConfig) {
    let selection = &mut server_config.file_selection;
    let plan = config.files_from().resolve_for(true, config.from0());
    if let Some(path) = plan.sender_files_from_path {
        selection.files_from_path = Some(path);
        selection.files_from_stdin = plan.sender_reads_stdin;
        selection.files_from_file = config.files_from_file().cloned();
        selection.from0 = plan.sender_from0;
    }
    selection.files_from_names = config.listed_names().map(|listed| {
        let names = listed.names.iter();
        names.map(|name| name.as_encoded_bytes().to_vec()).collect()
    });
}

/// Reads the `--files-from` source and serializes it into the wire format
/// for forwarding to a remote peer.
///
/// Handles both `Stdin` (reads from standard input) and `LocalFile` (reads
/// from the given path). The output is NUL-separated filenames terminated
/// by a double-NUL sentinel, matching the format expected by
/// [`protocol::read_files_from_stream`] on the remote side. Returns empty
/// lists for sources that do not require local forwarding (`None`,
/// `RemoteFile`).
pub(crate) fn read_local_files_from_for_forwarding(
    config: &ClientConfig,
) -> Result<StagedFilesFrom, StageError> {
    let eol_nulls = config.from0();
    // upstream: compat.c:836-843 - filesfrom_convert is set when
    // protect_args && files_from && (am_sender ? ic_send : ic_recv) != -1.
    // For pull, this peer is the receiver writing to the wire; the converter
    // transcodes from local charset to the UTF-8 wire encoding.
    let iconv_converter = if config.protect_args().unwrap_or(false) {
        config.iconv().resolve_converter()
    } else {
        None
    };
    // The list is read once, unconverted; the wire form is derived from it so
    // the pre-conversion names stay available for the implied includes.
    let mut wire_data = Vec::new();

    match config.files_from() {
        FilesFromSource::Stdin => {
            protocol::files_from_stdin()
                .and_then(|mut list| {
                    protocol::forward_files_from(&mut list, &mut wire_data, eol_nulls, None)
                })
                .map_err(StageError::Unread)?;
        }
        FilesFromSource::LocalFile(path) => {
            read_list_into(open_list(config, path)?, &mut wire_data, eol_nulls)?;
        }
        FilesFromSource::HybridLocalRemote { local_path, .. } => {
            // upstream: options.c:3140-3185 - a localhost:path hostspec is a
            // single local fd. This function only runs on PULL (gated by the
            // resolver's stage_local_bytes), where the receiver opens the file
            // locally and forwards its bytes to the remote sender. The remote
            // sender reads `--files-from=-`; the stripped path is never sent.
            read_list_into(open_list(config, local_path)?, &mut wire_data, eol_nulls)?;
        }
        FilesFromSource::None | FilesFromSource::RemoteFile(_) => {}
    }

    let Some(converter) = iconv_converter else {
        return Ok(StagedFilesFrom {
            wire: wire_data,
            local: None,
        });
    };
    // The staged list is NUL-separated already, so re-reading it with
    // eol_nulls converts each name and keeps the sentinel unchanged.
    let mut converted = Vec::with_capacity(wire_data.len());
    protocol::forward_files_from(
        &mut wire_data.as_slice(),
        &mut converted,
        true,
        Some(&converter),
    )
    .map_err(|e| {
        let message = format!("failed to convert --files-from: {e}");
        StageError::Refused(invalid_argument_error(&message, 23))
    })?;
    Ok(StagedFilesFrom {
        wire: converted,
        local: Some(wire_data),
    })
}

/// The open list: the caller's, or the file at `path`.
fn open_list(config: &ClientConfig, path: &std::path::Path) -> Result<FilesFromFile, StageError> {
    if let Some(list) = config.files_from_file() {
        return Ok(list.clone());
    }
    // upstream: options.c:3184 - the same `open_no_attacker_symlinks()` guard
    // as the local read. Forwarding the list to a remote sender does not make
    // the local path any less operator-supplied.
    super::operator_file::open_read(path)
        .map(FilesFromFile::new)
        .map_err(|e| {
            let message = format!("failed to open --files-from {}: {e}", path.display());
            StageError::Refused(invalid_argument_error(&message, 23))
        })
}

fn read_list_into(
    mut list: FilesFromFile,
    wire_data: &mut Vec<u8>,
    eol_nulls: bool,
) -> Result<(), StageError> {
    protocol::forward_files_from(&mut list, wire_data, eol_nulls, None)
        .map_err(StageError::Unread)
}
