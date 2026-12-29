// Refusals a daemon run over a remote shell makes after `@RSYNCD: OK`.
//
// Such a daemon has a stderr the user sees, so upstream leaves `msgs2stderr`
// at the client's choice, 2 by default (options.c:108), and `rwrite()` writes
// an error there instead of framing it (log.c:626). A listening daemon clears
// `msgs2stderr` (clientserver.c:1217-1218) and frames everything; see
// `send_multiplexed_error_and_exit`.

/// The point upstream's module session has reached when it refuses a request.
///
/// It decides which queued messages a refusing sender still gets out before
/// it exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefusalPoint {
    /// `rsync_module()` rejected the arguments or the pre-xfer hook failed.
    /// The cause is flushed by itself; nothing reads from the client yet, so
    /// `noop_io_until_death()` returns at once.
    ///
    /// upstream: clientserver.c:1299-1312, options.c:974-985 option_error().
    Arguments,
    /// `do_server_sender()` or `do_server_recv()` rejected the module's access
    /// mode. Nothing is flushed before the exit, but a framing sender drains
    /// its queue while it waits for the client in `noop_io_until_death()`.
    ///
    /// upstream: main.c:1019-1028, main.c:1311-1315.
    Transfer,
}

/// A refusal made after `@RSYNCD: OK`.
#[derive(Clone, Copy, Debug)]
struct PostOkRefusal<'a> {
    /// The FERROR text, without its final newline; it may hold several lines.
    cause: &'a str,
    exit_code: i32,
    point: RefusalPoint,
}

/// What a remote-shell daemon writes for one refusal.
#[derive(Debug, PartialEq, Eq)]
struct RemoteShellRefusal {
    /// Newline-terminated lines for the daemon's own stderr.
    stderr: Vec<u8>,
    /// Multiplexed frames for the client.
    frames: Vec<u8>,
}

impl RemoteShellRefusal {
    /// Splits the cause and `trailer` (one newline-terminated line) between
    /// stderr and the client.
    ///
    /// upstream: log.c:626 rwrite() picks stderr or a frame per line.
    /// cleanup.c:263-277 then queues `MSG_ERROR_EXIT` from protocol 31 on. A
    /// receiver flushes that queue; a sender only loses it in
    /// `noop_io_until_death()`, which returns without any I/O while
    /// `msgs2stderr` is set (io.c:1152-1154) or before input buffering has
    /// started (io.c:1149). So a refused push ends the client with the
    /// daemon's exit code, and a refused pull ends it on end-of-file.
    fn new(
        refusal: PostOkRefusal<'_>,
        trailer: &[u8],
        role: Role,
        route: MessageRoute,
        protocol: ProtocolVersion,
    ) -> io::Result<Self> {
        let to_stderr = route.writes_locally(MessageCode::Error);
        let announces_exit = protocol.as_u8() >= 31;
        let exit_is_flushed = role != Role::Sender
            || (refusal.point == RefusalPoint::Transfer && announces_exit && !to_stderr);

        let mut stderr = Vec::new();
        let mut frames = Vec::new();
        let causes = refusal
            .cause
            .split('\n')
            .map(|line| [line.as_bytes(), b"\n"].concat());
        if to_stderr {
            stderr.extend(causes.flatten());
            stderr.extend_from_slice(trailer);
        } else {
            let code = frame_code(MessageCode::Error, protocol);
            if exit_is_flushed || refusal.point == RefusalPoint::Arguments {
                for line in causes {
                    MessageFrame::new(code, line)?.encode_into_writer(&mut frames)?;
                }
            }
            if exit_is_flushed {
                MessageFrame::new(code, trailer.to_vec())?.encode_into_writer(&mut frames)?;
            }
        }
        if exit_is_flushed && announces_exit {
            // upstream: io.c:1269 send_msg_int() - little-endian 4-byte code.
            MessageFrame::new(
                MessageCode::ErrorExit,
                refusal.exit_code.to_le_bytes().to_vec(),
            )?
            .encode_into_writer(&mut frames)?;
        }
        Ok(Self { stderr, frames })
    }
}

/// Refuses the request after `@RSYNCD: OK`: finishes the protocol setup the
/// client is running, reports the refusal by the route this daemon has, and
/// records the session's exit status.
///
/// `parsed_args` is the part of the client's argv that was parsed before the
/// refusal; a `--stderr` choice after that has not taken effect.
fn refuse_post_handshake(
    ctx: &mut ModuleRequestContext<'_>,
    refusal: PostOkRefusal<'_>,
    protocol_version: Option<ProtocolVersion>,
    client_args: &[String],
    parsed_args: &[String],
) -> io::Result<()> {
    finalize_post_ok_protocol_for_error(ctx, protocol_version, client_args)?;
    if !ctx.reader.get_ref().is_remote_shell() {
        return send_multiplexed_error_and_exit(
            ctx.reader.get_mut(),
            ctx.limiter,
            refusal.cause,
            refusal.exit_code,
            ctx.session_exit_code,
        );
    }

    let exit = ExitCode::from_raw(refusal.exit_code);
    let protocol = protocol_version.unwrap_or(ProtocolVersion::NEWEST);
    let role = argv_parse_role(client_args);
    let brand = branding::detect_brand(env::args_os().next().as_deref());
    let trailer = rsync_error!(refusal.exit_code, exit.description())
        .with_role(role)
        .with_brand(brand)
        .to_line_bytes()?;
    let route = MessageRoute::resolve(daemon_message_route(true, parsed_args), protocol);
    let output = RemoteShellRefusal::new(refusal, &trailer, role, route, protocol)?;

    // upstream: log.c:588-598 - rwrite() logs a daemon's line before routing
    // it. A refusal at the argument stage has had its cause logged already.
    if let Some(log) = ctx.log_sink {
        if refusal.point == RefusalPoint::Transfer {
            log_raw_line(log, refusal.cause.as_bytes());
        }
        log_raw_line(log, trailer.strip_suffix(b"\n").unwrap_or(&trailer));
    }
    *ctx.session_exit_code = Some(SessionExit::Reported(exit));
    write_stderr_copy(&mut io::stderr().lock(), &output.stderr);
    let stream = ctx.reader.get_mut();
    write_limited(stream, ctx.limiter, &output.frames)?;
    stream.flush()?;
    linger_before_close(RefusalPhase::PostHandshake);
    Ok(())
}

/// The arguments upstream has parsed when it meets the first refused one, as
/// far as the message route is concerned: popt walks the argv in order and
/// `parse_arguments()` stops there, so a later `--no-msgs2stderr` is not seen.
fn args_parsed_before_refusal<'a>(
    module: &ModuleDefinition,
    client_args: &'a [String],
) -> &'a [String] {
    let end = client_args
        .iter()
        .enumerate()
        .filter(|(_, arg)| MessageRoute::from_server_flag(arg).is_some())
        .map(|(index, _)| index)
        .find(|&index| refused_client_arg(module, &client_args[..index]).is_some())
        .unwrap_or(client_args.len());
    &client_args[..end]
}

#[cfg(test)]
mod rsh_refusal_tests {
    use super::*;

    const TRAILER: &[u8] = b"rsync error: x (code 4)\n";

    fn plan(
        point: RefusalPoint,
        role: Role,
        route: MessageRoute,
        protocol: u8,
    ) -> (String, Vec<(MessageCode, Vec<u8>)>) {
        let refusal = PostOkRefusal {
            cause: "one\ntwo",
            exit_code: 4,
            point,
        };
        let protocol = ProtocolVersion::from_supported(protocol).expect("protocol");
        let out = RemoteShellRefusal::new(refusal, TRAILER, role, route, protocol).expect("plan");
        let mut frames = Vec::new();
        let mut rest = out.frames.as_slice();
        while !rest.is_empty() {
            let frame = protocol::recv_msg(&mut rest).expect("frame");
            frames.push((frame.code(), frame.payload().to_vec()));
        }
        (String::from_utf8(out.stderr).expect("utf-8"), frames)
    }

    fn exit_frame() -> (MessageCode, Vec<u8>) {
        (MessageCode::ErrorExit, vec![4, 0, 0, 0])
    }

    fn text_frames(code: MessageCode, lines: &[&[u8]]) -> Vec<(MessageCode, Vec<u8>)> {
        lines.iter().map(|line| (code, line.to_vec())).collect()
    }

    /// With the default route every line is the daemon's own stderr's. Only a
    /// refused push tells the client the exit code: a refused pull must leave
    /// the client to end on end-of-file (exit 12), as rsync 3.5.2's does.
    #[test]
    fn the_default_route_writes_stderr_and_only_a_push_announces_the_exit() {
        let text = "one\ntwo\nrsync error: x (code 4)\n".to_owned();
        for route in [MessageRoute::ErrorsToStderr, MessageRoute::AllToStderr] {
            for point in [RefusalPoint::Arguments, RefusalPoint::Transfer] {
                assert_eq!(plan(point, Role::Sender, route, 32), (text.clone(), vec![]));
                assert_eq!(
                    plan(point, Role::PreForkReceiver, route, 32),
                    (text.clone(), vec![exit_frame()])
                );
                assert_eq!(
                    plan(point, Role::PreForkReceiver, route, 30),
                    (text.clone(), vec![])
                );
            }
        }
    }

    /// `--stderr=client` frames the lines. What a refusing sender had queued
    /// after its last flush is lost, except where it waits for the client.
    #[test]
    fn a_framed_pull_refusal_sends_only_what_upstream_flushes() {
        let frames = MessageRoute::Frames;
        let cause: [&[u8]; 2] = [b"one\n", b"two\n"];
        assert_eq!(
            plan(RefusalPoint::Arguments, Role::Sender, frames, 32),
            (String::new(), text_frames(MessageCode::Error, &cause))
        );
        let mut all = text_frames(MessageCode::Error, &[b"one\n", b"two\n", TRAILER]);
        all.push(exit_frame());
        assert_eq!(
            plan(RefusalPoint::Transfer, Role::Sender, frames, 31),
            (String::new(), all)
        );
        assert_eq!(
            plan(RefusalPoint::Transfer, Role::Sender, frames, 30),
            (String::new(), vec![])
        );
    }

    /// Below protocol 30 the frame code is `MSG_ERROR_XFER`, and below 31 no
    /// `MSG_ERROR_EXIT` exists, so the client only sees the text.
    #[test]
    fn a_framed_push_refusal_sends_cause_and_trailer() {
        let lines: [&[u8]; 3] = [b"one\n", b"two\n", TRAILER];
        for point in [RefusalPoint::Arguments, RefusalPoint::Transfer] {
            assert_eq!(
                plan(point, Role::PreForkReceiver, MessageRoute::Frames, 28),
                (String::new(), text_frames(MessageCode::ErrorXfer, &lines))
            );
        }
    }

    /// rsync 3.5.2 still writes the refusal of `-c` to stderr when the client
    /// asked for frames, because the bundled short options come first; the
    /// refusal of a `--delete` that follows the flag is framed.
    #[test]
    fn a_message_flag_after_the_refused_option_is_not_seen() {
        let module = ModuleDefinition {
            refuse_options: vec!["checksum".to_owned(), "delete".to_owned()],
            ..Default::default()
        };
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let late = args(&["--server", "-rce.LsfxCIvu", "--no-msgs2stderr", ".", "mod/"]);
        assert_eq!(args_parsed_before_refusal(&module, &late), &late[..2]);
        let early = args(&[
            "--server",
            "-re.LsfxCIvu",
            "--no-msgs2stderr",
            "--delete",
            ".",
        ]);
        assert_eq!(args_parsed_before_refusal(&module, &early), &early[..]);
    }
}
