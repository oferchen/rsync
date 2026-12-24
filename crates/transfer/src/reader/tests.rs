use super::*;
use std::io::{Cursor, Read, Write};
use std::sync::{Arc, Mutex};

#[test]
fn server_reader_new_plain() {
    let data = vec![1, 2, 3, 4, 5];
    let reader = ServerReader::new_plain(Cursor::new(data));
    assert!(!reader.is_multiplexed());
}

#[test]
fn server_reader_activate_multiplex() {
    let data = vec![1, 2, 3, 4, 5];
    let reader = ServerReader::new_plain(Cursor::new(data));
    let result = reader.activate_multiplex();
    assert!(result.is_ok());
    let multiplexed = result.unwrap();
    assert!(multiplexed.is_multiplexed());
}

#[test]
fn server_reader_activate_multiplex_twice_fails() {
    let data = vec![1, 2, 3, 4, 5];
    let reader = ServerReader::new_plain(Cursor::new(data));
    let multiplexed = reader.activate_multiplex().unwrap();
    let result = multiplexed.activate_multiplex();
    assert!(result.is_err());
    match result {
        Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists),
        Ok(_) => panic!("expected error"),
    }
}

#[test]
fn server_reader_is_multiplexed_plain() {
    let data = vec![1, 2, 3, 4, 5];
    let reader = ServerReader::new_plain(Cursor::new(data));
    assert!(!reader.is_multiplexed());
}

#[test]
fn server_reader_is_multiplexed_multiplex() {
    let data = vec![1, 2, 3, 4, 5];
    let reader = ServerReader::new_plain(Cursor::new(data))
        .activate_multiplex()
        .unwrap();
    assert!(reader.is_multiplexed());
}

#[test]
fn server_reader_plain_read() {
    let data = vec![1, 2, 3, 4, 5];
    let mut reader = ServerReader::new_plain(Cursor::new(data));
    let mut buf = [0u8; 5];
    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 5);
    assert_eq!(buf, [1, 2, 3, 4, 5]);
}

#[test]
fn server_reader_plain_partial_read() {
    let data = vec![1, 2, 3, 4, 5];
    let mut reader = ServerReader::new_plain(Cursor::new(data));
    let mut buf = [0u8; 3];
    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 3);
    assert_eq!(buf, [1, 2, 3]);
}

#[test]
fn server_reader_plain_empty_read() {
    let data: Vec<u8> = vec![];
    let mut reader = ServerReader::new_plain(Cursor::new(data));
    let mut buf = [0u8; 5];
    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 0);
}

#[test]
fn buffered_input_hint_plain_is_false() {
    // A plain reader has no peekable frame buffer, so it always keeps the
    // conservative pre-read flush.
    let reader = ServerReader::new_plain(Cursor::new(vec![1u8, 2, 3]));
    assert!(!reader.has_buffered_input());
}

#[test]
fn buffered_input_hint_tracks_demuxed_frame() {
    // has_buffered_input mirrors Read::read's short-circuit: it is true exactly
    // while unconsumed demuxed payload remains, guaranteeing the next read is
    // served from the buffer without touching the socket.
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"hello").unwrap();
    let mut reader = ServerReader::new_plain(Cursor::new(stream))
        .activate_multiplex()
        .unwrap();

    // Nothing demuxed yet: the next read must go to the socket.
    assert!(!reader.has_buffered_input());

    // Read 2 of 5 payload bytes; 3 remain buffered.
    let mut buf = [0u8; 2];
    assert_eq!(reader.read(&mut buf).unwrap(), 2);
    assert_eq!(&buf, b"he");
    assert!(
        reader.has_buffered_input(),
        "unconsumed demuxed payload must report buffered input"
    );

    // Drain the rest; the buffer empties, so a further read would block again.
    let mut rest = [0u8; 3];
    assert_eq!(reader.read(&mut rest).unwrap(), 3);
    assert_eq!(&rest, b"llo");
    assert!(
        !reader.has_buffered_input(),
        "a drained frame buffer must report no buffered input"
    );
}

#[test]
fn multiplex_reader_new() {
    let data = vec![1, 2, 3, 4, 5];
    let mux = MultiplexReader::new(Cursor::new(data));
    assert!(mux.buffer.is_empty());
    assert_eq!(mux.pos, 0);
}

#[test]
fn multiplex_reader_buffered_read() {
    let data = vec![];
    let mut mux = MultiplexReader::new(Cursor::new(data));

    // Manually populate the buffer as if we had read a message
    mux.buffer = vec![10, 20, 30, 40, 50];
    mux.pos = 0;

    let mut buf = [0u8; 3];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 3);
    assert_eq!(buf, [10, 20, 30]);
    assert_eq!(mux.pos, 3);
}

#[test]
fn multiplex_reader_buffered_read_complete() {
    let data = vec![];
    let mut mux = MultiplexReader::new(Cursor::new(data));

    mux.buffer = vec![10, 20, 30];
    mux.pos = 0;

    let mut buf = [0u8; 5];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 3);
    assert_eq!(&buf[..3], &[10, 20, 30]);
    assert!(mux.buffer.is_empty());
    assert_eq!(mux.pos, 0);
}

#[test]
fn multiplex_reader_buffered_partial_read() {
    let data = vec![];
    let mut mux = MultiplexReader::new(Cursor::new(data));

    mux.buffer = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    mux.pos = 2;

    let mut buf = [0u8; 3];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 3);
    assert_eq!(buf, [3, 4, 5]);
    assert_eq!(mux.pos, 5);
}

#[test]
fn multiplex_reader_accumulates_msg_io_error() {
    // upstream: io.c:1747-1754
    let mut stream = Vec::new();

    let io_err_val: i32 = 1; // IOERR_GENERAL
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::IoError,
        &io_err_val.to_le_bytes(),
    )
    .unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"hello").unwrap();

    let io_err_val2: i32 = 2; // IOERR_VANISHED
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::IoError,
        &io_err_val2.to_le_bytes(),
    )
    .unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"world").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));

    let mut buf = [0u8; 5];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 5);
    assert_eq!(&buf, b"hello");

    assert_eq!(mux.io_error, 1);

    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 5);
    assert_eq!(&buf, b"world");

    // Both flags should be OR'd together: 1 | 2 = 3
    assert_eq!(mux.io_error, 3);

    let taken = mux.take_io_error();
    assert_eq!(taken, 3);
    assert_eq!(mux.io_error, 0);
}

#[test]
fn multiplex_reader_io_error_wrong_payload_length_aborts() {
    // A wrong-sized MSG_IO_ERROR is a stream-integrity violation: upstream jumps
    // to invalid_msg and exit_cleanup(RERR_STREAMIO) (exit 12). Silently dropping
    // it would lose the io_error flags the frame carries and desynchronise the
    // demultiplexer, so the read must abort rather than deliver later data.
    // upstream: io.c:1748 `if (msg_bytes != 4) goto invalid_msg;`
    let mut stream = Vec::new();

    protocol::send_msg(&mut stream, protocol::MessageCode::IoError, &[1, 0, 0]).unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"ok").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let mut buf = [0u8; 2];
    let err = mux
        .read(&mut buf)
        .expect_err("a malformed MSG_IO_ERROR frame must abort the stream");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        mux.io_error, 0,
        "no io_error may be accumulated from a bad frame"
    );
}

/// Feeds one `MSG_IO_ERROR` frame and returns what the reader accumulated.
fn accumulate_one_msg_io_error(value: i32) -> i32 {
    let mut stream = Vec::new();
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::IoError,
        &value.to_le_bytes(),
    )
    .unwrap();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"x").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let mut buf = [0u8; 1];
    assert_eq!(mux.read(&mut buf).unwrap(), 1);
    mux.take_io_error()
}

/// A peer controls all 32 bits of the `MSG_IO_ERROR` payload. Upstream reduces
/// the value to the defined bits at the read site, so undefined bits are never
/// stored locally and never re-forwarded to the next hop.
///
/// upstream: io.c:1748-1755 - `val &= IOERR_VALID_MASK; io_error |= val;`
#[test]
fn msg_io_error_masks_undefined_bits_from_a_hostile_peer() {
    use protocol::{IOERR_GENERAL, IOERR_VALID_MASK, IOERR_VANISHED};

    // A value made entirely of undefined bits must accumulate to nothing.
    assert_eq!(accumulate_one_msg_io_error(0x7fff_fff8), 0);
    // Defined bits survive, undefined ones alongside them do not.
    assert_eq!(accumulate_one_msg_io_error(-1), IOERR_VALID_MASK);
    assert_eq!(
        accumulate_one_msg_io_error(IOERR_VANISHED | 0x0100_0000),
        IOERR_VANISHED
    );
    // The honest path is untouched.
    assert_eq!(accumulate_one_msg_io_error(IOERR_GENERAL), IOERR_GENERAL);
}

/// CLASS-level guard: whatever 32-bit value a peer puts on the wire, the two
/// consumers that the value steers - the delete-pass suppression guard
/// (`io_error & IOERR_GENERAL`) and the exit-code mapping - must only ever see
/// defined bits. Masking at one entry point but not the other is exactly the
/// defect upstream fixed, so this asserts the property, not one call site.
///
/// upstream: rsync.h:196-201 (the mask's rationale), generator.c:339 (the
/// delete guard), cleanup.c:213-218 (the exit-code mapping).
#[test]
fn no_peer_value_can_steer_the_delete_guard_or_exit_code_off_the_defined_bits() {
    use crate::generator::io_error_flags::to_exit_code;
    use protocol::IOERR_VALID_MASK;

    const DOCUMENTED_EXIT_CODES: [i32; 4] = [0, 23, 24, 25];

    for value in [
        -1,
        i32::MIN,
        i32::MAX,
        0x7fff_fff8,
        42,
        0x0100_0000,
        0x0000_0008,
    ] {
        let accumulated = accumulate_one_msg_io_error(value);
        assert_eq!(
            accumulated & !IOERR_VALID_MASK,
            0,
            "undefined bits reached local io_error from wire value {value:#x}"
        );
        assert!(
            DOCUMENTED_EXIT_CODES.contains(&to_exit_code(accumulated)),
            "wire value {value:#x} produced an undocumented exit code"
        );
        assert_eq!(
            accumulated,
            value & IOERR_VALID_MASK,
            "the surviving bits must be exactly the masked wire value"
        );
    }
}

#[test]
fn server_reader_take_io_error_plain_returns_zero() {
    let mut reader = ServerReader::new_plain(Cursor::new(vec![]));
    assert_eq!(reader.take_io_error(), 0);
}

/// The receiver folds a sender's MSG_IO_ERROR into its exit-code io_error so a
/// remote pull that loses a source file mid-transfer reports the right code:
/// IOERR_VANISHED -> 24, IOERR_GENERAL -> 23. This is the value the receiver
/// transfer path ORs via `stats.io_error |= reader.take_io_error()`.
/// upstream: io.c:1752 `io_error |= val`; log.c `log_exit` maps to RERR_*.
#[test]
fn server_reader_io_error_drives_receiver_exit_code() {
    use crate::generator::io_error_flags::{IOERR_GENERAL, IOERR_VANISHED, to_exit_code};

    for (bits, expected) in [(IOERR_VANISHED, 24), (IOERR_GENERAL, 23)] {
        let mut stream = Vec::new();
        protocol::send_msg(
            &mut stream,
            protocol::MessageCode::IoError,
            &bits.to_le_bytes(),
        )
        .unwrap();
        protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"x").unwrap();

        let mut reader = ServerReader::new_plain(Cursor::new(stream))
            .activate_multiplex()
            .unwrap();
        let mut buf = [0u8; 1];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 1);
        assert_eq!(&buf, b"x");

        assert_eq!(to_exit_code(reader.take_io_error()), expected);
    }
}

#[test]
fn server_reader_take_io_error_multiplex_accumulates() {
    let mut stream = Vec::new();
    let io_err: i32 = 1; // IOERR_GENERAL
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::IoError,
        &io_err.to_le_bytes(),
    )
    .unwrap();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"data").unwrap();

    let mut reader = ServerReader::new_plain(Cursor::new(stream))
        .activate_multiplex()
        .unwrap();

    let mut buf = [0u8; 4];
    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 4);
    assert_eq!(&buf, b"data");

    let io_error = reader.take_io_error();
    assert_eq!(io_error, 1);

    assert_eq!(reader.take_io_error(), 0);
}

#[test]
fn msg_io_error_round_trip_through_multiplex_layer() {
    // Verifies the full MSG_IO_ERROR round-trip:
    // 1. Sender writes MSG_IO_ERROR via multiplex writer
    // 2. Receiver reads it via multiplex reader (accumulates flags)
    // 3. Receiver forwards accumulated flags via multiplex writer
    // 4. Generator receives the forwarded MSG_IO_ERROR
    //
    // upstream: io.c:1747-1755
    use crate::io_error_flags;
    use protocol::{MessageCode, MplexWriter};
    use std::io::Write;

    // Step 1: Build a wire stream with two MSG_IO_ERROR messages
    let mut wire = Vec::new();
    {
        let mut writer = MplexWriter::new(&mut wire);

        let flags1 = io_error_flags::IOERR_GENERAL;
        writer
            .write_message(MessageCode::IoError, &flags1.to_le_bytes())
            .unwrap();
        writer.write_all(b"part1").unwrap();
        writer.flush().unwrap();

        let flags2 = io_error_flags::IOERR_VANISHED;
        writer
            .write_message(MessageCode::IoError, &flags2.to_le_bytes())
            .unwrap();
        writer.write_all(b"part2").unwrap();
        writer.flush().unwrap();
    }

    // Step 2: Receiver reads through the stream
    let mut reader = MultiplexReader::new(Cursor::new(wire));
    let mut buf = [0u8; 5];

    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 5);
    assert_eq!(&buf, b"part1");

    let first = reader.take_io_error();
    assert_eq!(first, io_error_flags::IOERR_GENERAL);

    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 5);
    assert_eq!(&buf, b"part2");

    let second = reader.take_io_error();
    assert_eq!(second, io_error_flags::IOERR_VANISHED);

    let combined = first | second;
    assert_eq!(
        combined,
        io_error_flags::IOERR_GENERAL | io_error_flags::IOERR_VANISHED
    );

    // Step 3: Receiver forwards the accumulated io_error to the generator
    let mut forward_wire = Vec::new();
    {
        let mut fwd_writer = MplexWriter::new(&mut forward_wire);
        fwd_writer
            .write_message(MessageCode::IoError, &combined.to_le_bytes())
            .unwrap();
    }

    // Step 4: Generator receives the forwarded MSG_IO_ERROR
    let mut fwd_cursor = Cursor::new(forward_wire);
    let frame = protocol::recv_msg(&mut fwd_cursor).unwrap();
    assert_eq!(frame.code(), MessageCode::IoError);
    assert_eq!(frame.payload().len(), 4);
    let forwarded_flags = i32::from_le_bytes(frame.payload().try_into().unwrap());
    assert_eq!(
        forwarded_flags,
        io_error_flags::IOERR_GENERAL | io_error_flags::IOERR_VANISHED
    );

    let exit_code = io_error_flags::to_exit_code(forwarded_flags);
    assert_eq!(exit_code, multiplex::RERR_PARTIAL);
}

/// One frame per item: a data payload or the index of a declined file.
enum Frame<'a> {
    Data(&'a [u8]),
    NoSend(i32),
}

fn wire(frames: &[Frame<'_>]) -> Cursor<Vec<u8>> {
    let mut stream = Vec::new();
    for frame in frames {
        match frame {
            Frame::Data(bytes) => {
                protocol::send_msg(&mut stream, protocol::MessageCode::Data, bytes).unwrap();
            }
            Frame::NoSend(ndx) => protocol::send_msg(
                &mut stream,
                protocol::MessageCode::NoSend,
                &ndx.to_le_bytes(),
            )
            .unwrap(),
        }
    }
    Cursor::new(stream)
}

/// WHY: a sender that cannot open a later file says so while the data of an
/// earlier one is still buffered on its side, so the message lands in the
/// middle of that file. The read of the earlier file must not fail and must not
/// be handed the message's payload as file data.
///
/// upstream: io.c:1854-1863 - the message is handled and the read continues.
#[test]
fn a_decline_in_the_middle_of_a_files_data_does_not_disturb_the_read() {
    let mut mux = MultiplexReader::new(wire(&[
        Frame::Data(b"hel"),
        Frame::NoSend(42),
        Frame::Data(b"lo"),
    ]));
    let mut buf = [0u8; 5];
    mux.read_exact(&mut buf).expect("the file's data");
    assert_eq!(&buf, b"hello");
    assert_eq!(mux.next_declined().unwrap(), Some(42));
}

/// The same for the zero-copy read, which has its own frame loop.
#[test]
fn a_decline_before_a_borrowed_token_does_not_disturb_the_read() {
    let mut mux = MultiplexReader::new(wire(&[Frame::NoSend(42), Frame::Data(b"token")]));
    assert_eq!(
        mux.try_borrow_exact(5).expect("the token"),
        Some(&b"token"[..])
    );
    assert_eq!(mux.next_declined().unwrap(), Some(42));
}

/// WHY: no reply follows a declined file. When it is the only one outstanding
/// the stream carries nothing after the message, so waiting for data instead of
/// returning the index would hang (here: fail at the end of the input).
///
/// upstream: sender.c:678,733,761 - each emitter `continue`s without a reply.
#[test]
fn next_declined_returns_each_index_without_waiting_for_data() {
    let mut mux = MultiplexReader::new(wire(&[Frame::NoSend(42), Frame::NoSend(99)]));
    assert_eq!(mux.next_declined().unwrap(), Some(42));
    assert_eq!(mux.next_declined().unwrap(), Some(99));
    let err = mux.next_declined().expect_err("the input has ended");
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

/// WHY: one frame can end a file and start the next reply. That reply is
/// already here, so asking for a declined file must not wait for another frame:
/// the sender may have nothing more to send until it gets a request.
#[test]
fn next_declined_does_not_wait_when_a_reply_shares_the_last_frame() {
    let mut mux = MultiplexReader::new(wire(&[Frame::Data(b"abNEXT")]));
    let mut end_of_file = [0u8; 2];
    mux.read_exact(&mut end_of_file).expect("the file's data");

    let declined = mux.next_declined().expect("no read past the last frame");
    assert_eq!(declined, None);
    let mut next = [0u8; 4];
    mux.read_exact(&mut next).expect("the next reply");
    assert_eq!(&next, b"NEXT");
}

/// WHY: an index recorded while a file was read must be reported although data
/// is buffered: that data may answer a request behind the declined one.
#[test]
fn next_declined_reports_a_recorded_index_before_buffered_data() {
    let mut mux = MultiplexReader::new(wire(&[
        Frame::Data(b"a"),
        Frame::NoSend(7),
        Frame::Data(b"bNEXT"),
    ]));
    let mut end_of_file = [0u8; 2];
    mux.read_exact(&mut end_of_file).expect("the file's data");
    assert_eq!(&end_of_file, b"ab");

    assert_eq!(mux.next_declined().unwrap(), Some(7));
    assert_eq!(mux.next_declined().unwrap(), None);
    let mut next = [0u8; 4];
    mux.read_exact(&mut next).expect("the next reply");
    assert_eq!(&next, b"NEXT");
}

/// WHY: a message's payload is staged in the same buffer as stream data. It
/// must not be taken for data, and an empty data frame is not data either
/// (io.c `io_start_multiplex_out()` sends one).
#[test]
fn next_declined_skips_other_messages_and_empty_data_frames() {
    let mut stream = Vec::new();
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::Redo,
        &3i32.to_le_bytes(),
    )
    .unwrap();
    stream.extend(wire(&[Frame::Data(b""), Frame::Data(b"x")]).into_inner());

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    assert_eq!(mux.next_declined().unwrap(), None);
    assert_eq!(mux.redo_indices, vec![3]);
    let mut buf = [0u8; 1];
    mux.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"x");
}

#[test]
fn multiplex_reader_no_send_wrong_payload_length_aborts() {
    // A wrong-sized MSG_NO_SEND is fatal upstream (invalid_msg ->
    // exit_cleanup(RERR_STREAMIO)). Dropping it would lose the no-send file index
    // the generator needs, so the read must abort instead of continuing.
    // upstream: io.c:1855 `if (msg_bytes != 4) goto invalid_msg;`
    let mut stream = Vec::new();

    protocol::send_msg(&mut stream, protocol::MessageCode::NoSend, &[1, 0, 0]).unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"ok").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let mut buf = [0u8; 2];
    let err = mux
        .read(&mut buf)
        .expect_err("a malformed MSG_NO_SEND frame must abort the stream");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(mux.no_send_indices.is_empty());
}

/// The receiver reads through `ServerReader`; a plain stream carries no
/// messages, so asking it must neither block nor consume.
#[test]
fn server_reader_next_declined_follows_the_reader_mode() {
    let mut reader = ServerReader::new_plain(wire(&[Frame::NoSend(7), Frame::Data(b"data")]))
        .activate_multiplex()
        .unwrap();
    assert_eq!(reader.next_declined().unwrap(), Some(7));
    assert_eq!(reader.next_declined().unwrap(), None);
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"data");

    let mut plain = ServerReader::new_plain(Cursor::new(b"data".to_vec()));
    assert_eq!(plain.next_declined().unwrap(), None);
    plain.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"data");
}

#[test]
fn multiplex_reader_accumulates_msg_redo() {
    // upstream: io.c:1740-1746, receiver.c:1375
    let mut stream = Vec::new();

    let ndx1: i32 = 5;
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::Redo,
        &ndx1.to_le_bytes(),
    )
    .unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"chunk1").unwrap();

    let ndx2: i32 = 17;
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::Redo,
        &ndx2.to_le_bytes(),
    )
    .unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"chunk2").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));

    let mut buf = [0u8; 6];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 6);
    assert_eq!(&buf, b"chunk1");

    assert_eq!(mux.redo_indices, vec![5]);

    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 6);
    assert_eq!(&buf, b"chunk2");

    assert_eq!(mux.redo_indices, vec![5, 17]);

    let taken = mux.take_redo_indices();
    assert_eq!(taken, vec![5, 17]);
    assert!(mux.redo_indices.is_empty());
}

#[test]
fn multiplex_reader_redo_wrong_payload_length_aborts() {
    // A wrong-sized MSG_REDO is fatal upstream (invalid_msg ->
    // exit_cleanup(RERR_STREAMIO)). Dropping it would lose the redo file index
    // the generator must reprocess, so the read must abort instead of continuing.
    // upstream: io.c:1741 `if (msg_bytes != 4 || !am_generator) goto invalid_msg;`
    let mut stream = Vec::new();

    protocol::send_msg(&mut stream, protocol::MessageCode::Redo, &[1, 0, 0]).unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"ok").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let mut buf = [0u8; 2];
    let err = mux
        .read(&mut buf)
        .expect_err("a malformed MSG_REDO frame must abort the stream");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(mux.redo_indices.is_empty());
}

#[test]
fn server_reader_take_redo_indices_plain_returns_empty() {
    let mut reader = ServerReader::new_plain(Cursor::new(vec![]));
    assert!(reader.take_redo_indices().is_empty());
}

#[test]
fn server_reader_take_redo_indices_multiplex_accumulates() {
    let mut stream = Vec::new();
    let ndx: i32 = 13;
    protocol::send_msg(&mut stream, protocol::MessageCode::Redo, &ndx.to_le_bytes()).unwrap();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"data").unwrap();

    let mut reader = ServerReader::new_plain(Cursor::new(stream))
        .activate_multiplex()
        .unwrap();

    let mut buf = [0u8; 4];
    let n = reader.read(&mut buf).unwrap();
    assert_eq!(n, 4);
    assert_eq!(&buf, b"data");

    let indices = reader.take_redo_indices();
    assert_eq!(indices, vec![13]);

    assert!(reader.take_redo_indices().is_empty());
}

#[test]
fn multiplex_reader_batch_recorder_captures_demuxed_data() {
    // Verify that the batch recorder captures post-demux MSG_DATA payloads.
    // upstream: io.c:read_buf() tees data to batch_fd after demultiplexing.
    let payload = b"hello batch reader";
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, payload).unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let recorder_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    mux.batch_recorder = Some(recorder_buf.clone());

    let mut buf = vec![0u8; 64];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], payload);

    let recorded = recorder_buf.lock().unwrap();
    assert_eq!(
        &*recorded, payload,
        "recorder should capture exact demuxed bytes"
    );
}

#[test]
fn multiplex_reader_batch_recorder_captures_try_borrow_exact() {
    // try_borrow_exact is the zero-copy fast path used by literal-delta-token
    // reads. Before the fix, this path bypassed the batch recorder, so
    // --write-batch over SSH / daemon produced batch files missing every
    // literal payload that fit inside a single MSG_DATA frame. The downstream
    // --read-batch then failed with "Failed to read literal data (N bytes):
    // failed to fill whole buffer" once the reader exhausted the truncated
    // batch body. This regression test exercises the zero-copy path and
    // asserts the bytes still reach the recorder.
    let payload = b"zero-copy literal block";
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, payload).unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let recorder_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    mux.batch_recorder = Some(recorder_buf.clone());

    let borrowed = mux
        .try_borrow_exact(payload.len())
        .unwrap()
        .expect("frame buffer must contain full payload");
    assert_eq!(borrowed, payload);

    let recorded = recorder_buf.lock().unwrap();
    assert_eq!(
        &*recorded, payload,
        "try_borrow_exact must tee bytes to the batch recorder"
    );
}

#[test]
fn multiplex_reader_batch_recorder_skips_control_messages() {
    // Verify that control messages (MSG_IO_ERROR) are NOT recorded -
    // only MSG_DATA payloads go to the batch recorder.
    let mut stream = Vec::new();
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::IoError,
        &1i32.to_le_bytes(),
    )
    .unwrap();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"data").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let recorder_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    mux.batch_recorder = Some(recorder_buf.clone());

    let mut buf = vec![0u8; 64];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"data");

    let recorded = recorder_buf.lock().unwrap();
    assert_eq!(
        &*recorded, b"data",
        "recorder should only contain MSG_DATA payloads"
    );
}

#[test]
fn multiplex_reader_batch_recorder_multiple_reads() {
    // Verify that multiple reads accumulate correctly in the recorder.
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"first").unwrap();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"second").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let recorder_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    mux.batch_recorder = Some(recorder_buf.clone());

    let mut buf = vec![0u8; 64];
    let n1 = mux.read(&mut buf).unwrap();
    let n2 = mux.read(&mut buf).unwrap();

    assert!(n1 > 0);
    assert!(n2 > 0);

    let recorded = recorder_buf.lock().unwrap();
    assert_eq!(&*recorded, b"firstsecond");
}

#[test]
fn server_reader_set_batch_recorder_multiplex() {
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"test").unwrap();

    let reader = ServerReader::new_plain(Cursor::new(stream));
    let mut mux_reader = reader.activate_multiplex().unwrap();

    let recorder: Arc<Mutex<dyn Write + Send>> = Arc::new(Mutex::new(Vec::<u8>::new()));
    mux_reader.set_batch_recorder(recorder);
}

#[test]
fn server_reader_pending_batch_recorder_propagates_on_activate() {
    // Verify that a batch recorder set in Plain mode gets propagated
    // to the MultiplexReader when activate_multiplex() is called.
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"propagated").unwrap();

    let mut reader = ServerReader::new_plain(Cursor::new(stream));

    let recorder_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder: Arc<Mutex<dyn Write + Send>> = recorder_buf.clone();
    reader.set_batch_recorder(recorder);

    // Activate multiplex - recorder should propagate
    let mut mux_reader = reader.activate_multiplex().unwrap();

    let mut buf = vec![0u8; 64];
    let n = mux_reader.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"propagated");

    let recorded = recorder_buf.lock().unwrap();
    assert_eq!(&*recorded, b"propagated");
}

#[test]
fn batch_recorder_roundtrip_writer_reader_capture_same_data() {
    // End-to-end: write data through MultiplexWriter with recorder,
    // read back through MultiplexReader with recorder, verify both
    // recorders captured identical pre-mux / post-demux data.
    use crate::writer::multiplex::MultiplexWriter;

    let mut wire = Vec::new();

    // Writer side: record pre-mux data
    let write_recorder: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let mut mux_writer = MultiplexWriter::new(&mut wire);
        mux_writer.batch_recorder = Some(write_recorder.clone());
        mux_writer.write_all(b"roundtrip test data").unwrap();
        mux_writer.flush().unwrap();
    }

    // Reader side: record post-demux data
    let read_recorder: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let mut mux_reader = MultiplexReader::new(Cursor::new(wire));
    mux_reader.batch_recorder = Some(read_recorder.clone());

    let mut buf = vec![0u8; 64];
    let n = mux_reader.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"roundtrip test data");

    let write_recorded = write_recorder.lock().unwrap();
    let read_recorded = read_recorder.lock().unwrap();
    assert_eq!(
        &*write_recorded, &*read_recorded,
        "writer and reader recorders should capture identical data"
    );
    assert_eq!(&*write_recorded, b"roundtrip test data");
}

#[test]
fn batch_recorder_roundtrip_try_borrow_exact_matches_write_side() {
    // Same as `batch_recorder_roundtrip_writer_reader_capture_same_data` but
    // drains the reader through `try_borrow_exact` instead of `Read::read`.
    // This is the zero-copy path used by literal delta-token reads, and it
    // must produce a byte-identical recording so `--write-batch` over wire
    // transfers (SSH, daemon) captures the same payload as a local copy. The
    // bug fixed alongside this test left the batch file truncated to the
    // header + flist, causing `--read-batch` to fail with "Failed to read
    // literal data (N bytes): failed to fill whole buffer".
    use crate::writer::multiplex::MultiplexWriter;

    let payload = b"literal payload taken via zero-copy borrow";
    let mut wire = Vec::new();

    let write_recorder: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let mut mux_writer = MultiplexWriter::new(&mut wire);
        mux_writer.batch_recorder = Some(write_recorder.clone());
        mux_writer.write_all(payload).unwrap();
        mux_writer.flush().unwrap();
    }

    let read_recorder: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let mut mux_reader = MultiplexReader::new(Cursor::new(wire));
    mux_reader.batch_recorder = Some(read_recorder.clone());

    let borrowed = mux_reader
        .try_borrow_exact(payload.len())
        .unwrap()
        .expect("frame buffer must hold the full payload");
    assert_eq!(borrowed, payload);

    let write_recorded = write_recorder.lock().unwrap();
    let read_recorded = read_recorder.lock().unwrap();
    assert_eq!(
        &*write_recorded, &*read_recorded,
        "zero-copy reader path must produce the same batch recording as the writer side"
    );
    assert_eq!(&*write_recorded, payload);
}

#[test]
fn multiplex_reader_exit_23_aborts_and_the_late_error_xfer_is_read_after() {
    // upstream: io.c:1899-1937 - MSG_ERROR_EXIT(23) ends the read like any
    // other code. A daemon may send it ahead of the FERROR_XFER that caused
    // it; that frame is read by the wait for the peer's exit
    // (cleanup.c:242-253 noop_io_until_death), not by the transfer.
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"hello").unwrap();
    let exit_code: i32 = multiplex::RERR_PARTIAL;
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::ErrorExit,
        &exit_code.to_le_bytes(),
    )
    .unwrap();
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::ErrorXfer,
        b"daemon refused\n",
    )
    .unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));
    let mut buf = [0u8; 5];
    assert_eq!(mux.read(&mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");

    let err = mux.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
    assert_eq!(mux.take_error_exit(), Some(multiplex::RERR_PARTIAL));
    assert_eq!(mux.xfer_error_count, 0);

    let close = mux.read(&mut buf).unwrap_err();
    assert_eq!(close.kind(), std::io::ErrorKind::UnexpectedEof, "{close}");
    assert_eq!(mux.xfer_error_count, 1);
}

#[test]
fn multiplex_reader_non_23_exit_aborts_immediately() {
    // Non-23 exit codes must abort immediately, even if FERROR_XFER
    // frames follow on the wire.
    let mut stream = Vec::new();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"hello").unwrap();

    let exit_code: i32 = 5; // RERR_SYNTAX
    protocol::send_msg(
        &mut stream,
        protocol::MessageCode::ErrorExit,
        &exit_code.to_le_bytes(),
    )
    .unwrap();

    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"unreachable").unwrap();

    let mut mux = MultiplexReader::new(Cursor::new(stream));

    let mut buf = [0u8; 5];
    let n = mux.read(&mut buf).unwrap();
    assert_eq!(n, 5);
    assert_eq!(&buf, b"hello");

    let err = mux.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::ConnectionAborted);
    assert!(err.to_string().contains("code 5"));
}

/// Builds a stream carrying one `MSG_BLOCK_STATS` frame with `payload`,
/// followed by a `MSG_DATA` frame, as a peer's goodbye tail would.
fn block_stats_stream(payload: &[u8]) -> Vec<u8> {
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::BlockStats, payload).unwrap();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"ok").unwrap();
    stream
}

/// WHY: a protocol-33 sender stores the remote receiver's count from the
/// 8-byte LE int64 payload and keeps reading - the frame precedes the final
/// goodbye NDX_DONE, so dropping or mis-decoding it would print the wrong
/// `Number of 4 KiB logical blocks touched` line.
/// upstream: io.c:1734 `stats.touched_blocks_4k = IVAL64(b, 0);`
#[test]
fn server_reader_block_stats_accepted_on_sender_is_stored() {
    let payload = 1_024i64.to_le_bytes();
    let mut reader = ServerReader::new_plain(Cursor::new(block_stats_stream(&payload)));
    reader.accept_block_stats();
    let mut reader = reader.activate_multiplex().unwrap();

    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");
    assert_eq!(reader.touched_blocks_4k(), 1_024);
}

/// WHY: before protocol 33, and on any reader that is not the sender, tag 11 is
/// an unknown message upstream - `invalid_msg` exits RERR_STREAMIO. A reader
/// that silently accepted it would let a proto-32 peer inject a stats value.
/// upstream: io.c:1731 `protocol_version < 33 || (!am_generator && !am_sender)`.
#[test]
fn server_reader_block_stats_rejected_when_not_accepted() {
    let payload = 7i64.to_le_bytes();
    let mut reader = ServerReader::new_plain(Cursor::new(block_stats_stream(&payload)))
        .activate_multiplex()
        .unwrap();

    let mut buf = [0u8; 2];
    let err = reader
        .read_exact(&mut buf)
        .expect_err("MSG_BLOCK_STATS must be fatal where it is not accepted");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(reader.touched_blocks_4k(), 0);
}

/// WHY: upstream requires `msg_bytes == 8` exactly; any other length is the
/// fatal invalid-message path even on an accepting sender.
/// upstream: io.c:1731 `if (msg_bytes != 8 || ...) goto invalid_msg;`
#[test]
fn server_reader_block_stats_wrong_length_rejected() {
    for payload in [&[0u8; 4][..], &[0u8; 9][..], &[][..]] {
        let mut reader = ServerReader::new_plain(Cursor::new(block_stats_stream(payload)));
        reader.accept_block_stats();
        let mut reader = reader.activate_multiplex().unwrap();

        let mut buf = [0u8; 2];
        let err = reader
            .read_exact(&mut buf)
            .expect_err("a MSG_BLOCK_STATS that is not 8 bytes must abort");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(reader.touched_blocks_4k(), 0);
    }
}

/// WHY: acceptance registered after multiplexing is active must still apply;
/// the sender may set it on an already-multiplexed reader.
#[test]
fn server_reader_block_stats_accept_after_activation() {
    let payload = 3i64.to_le_bytes();
    let mut reader = ServerReader::new_plain(Cursor::new(block_stats_stream(&payload)))
        .activate_multiplex()
        .unwrap();
    reader.accept_block_stats();

    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf).unwrap();
    assert_eq!(reader.touched_blocks_4k(), 3);
}

/// WHY: no MSG_BLOCK_STATS arriving leaves the count at 0, which upstream
/// still prints at protocol 33 (main.c:446-448).
#[test]
fn server_reader_block_stats_defaults_to_zero() {
    let mut reader = ServerReader::new_plain(Cursor::new(Vec::new()));
    assert_eq!(reader.touched_blocks_4k(), 0);
}

/// Below protocol 31 the forwarded `--files-from` names sit raw between
/// multiplexed frames. The unframed view must first hand out payload left
/// over from the current frame, then read the raw bytes without treating
/// them as a frame header, and dropping the view must resume demultiplexing
/// exactly at the next frame. upstream: flist.c:2806-2808 / 3013-3014.
#[test]
fn server_reader_unframed_view_reads_raw_bytes_between_frames() {
    let mut stream = Vec::new();
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"ab").unwrap();
    stream.extend_from_slice(b"a.txt\0\0");
    protocol::send_msg(&mut stream, protocol::MessageCode::Data, b"ndx").unwrap();
    let mut reader = ServerReader::new_plain(Cursor::new(stream))
        .activate_multiplex()
        .unwrap();

    let mut first = [0u8; 1];
    reader.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"a");

    let mut unframed = [0u8; 8];
    reader.unframed().read_exact(&mut unframed).unwrap();
    assert_eq!(&unframed, b"ba.txt\0\0");

    let mut after = [0u8; 3];
    reader.read_exact(&mut after).unwrap();
    assert_eq!(&after, b"ndx");
}
