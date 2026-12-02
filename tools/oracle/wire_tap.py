#!/usr/bin/env python3
"""Record the bytes a sender writes to a receiver, with no client in between.

Starts `SENDER --server --sender FLAGS . SRC` and `RECEIVER --server FLAGS . DST`
and joins their stdio, saving everything the sender writes.  With a fixed
`--checksum-seed`, two runs that differ only in one binary produce byte-equal
captures when that binary is wire-identical, so `cmp` on the outputs is the
oracle:

    python3 tools/oracle/wire_tap.py --sender rsync-3.5.2 --receiver oc-rsync \\
        --flags -logDtpre.iLsfxCIvu src/ dst/ up.bin
    python3 tools/oracle/wire_tap.py --sender oc-rsync --receiver oc-rsync \\
        --flags -logDtpre.iLsfxCIvu src/ dst2/ oc.bin
    cmp up.bin oc.bin

`--reverse OUT` also records what the receiver writes back.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
import threading
from collections.abc import Sequence
from pathlib import Path
from typing import BinaryIO, IO

CHUNK = 65536


def pump(source: BinaryIO, sink: IO[bytes], tap: bytearray | None) -> None:
    """Copy until EOF, then close the sink so the peer sees end of input."""
    while chunk := source.read1(CHUNK):
        if tap is not None:
            tap.extend(chunk)
        try:
            sink.write(chunk)
            sink.flush()
        except BrokenPipeError:
            break
    try:
        sink.close()
    except BrokenPipeError:
        pass


def tap(sender_argv: Sequence[str], receiver_argv: Sequence[str]) -> tuple[bytes, bytes, list[int], list[bytes]]:
    """Run both ends; return (sender->receiver bytes, receiver->sender bytes, exit codes, stderrs)."""
    procs = [subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
             for argv in (sender_argv, receiver_argv)]
    forward, backward = bytearray(), bytearray()
    errors = [b"", b""]

    def drain(index: int) -> None:
        errors[index] = procs[index].stderr.read()

    threads = [
        threading.Thread(target=pump, args=(procs[0].stdout, procs[1].stdin, forward)),
        threading.Thread(target=pump, args=(procs[1].stdout, procs[0].stdin, backward)),
        threading.Thread(target=drain, args=(0,)),
        threading.Thread(target=drain, args=(1,)),
    ]
    for thread in threads:
        thread.start()
    codes = [proc.wait() for proc in procs]
    for thread in threads:
        thread.join()
    for proc in procs:
        proc.stdout.close()
        proc.stderr.close()
    return bytes(forward), bytes(backward), codes, errors


def server_argv(binary: str, sender: bool, seed: str, flags: Sequence[str], path: str) -> list[str]:
    role = ["--sender"] if sender else []
    return [binary, "--server", *role, f"--checksum-seed={seed}", *flags, ".", path]


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--sender", required=True, help="binary for the sending end")
    parser.add_argument("--receiver", required=True, help="binary for the receiving end")
    parser.add_argument("--flags", required=True, action="append",
                        help="server flags exactly as a client would send them (repeatable)")
    parser.add_argument("--seed", default="12345", help="--checksum-seed for both ends")
    parser.add_argument("--reverse", type=Path, help="also save receiver->sender bytes here")
    parser.add_argument("src")
    parser.add_argument("dst")
    parser.add_argument("out", type=Path, help="sender->receiver capture")
    args = parser.parse_args(argv)

    forward, backward, codes, errors = tap(
        server_argv(args.sender, True, args.seed, args.flags, args.src),
        server_argv(args.receiver, False, args.seed, args.flags, args.dst),
    )
    args.out.write_bytes(forward)
    if args.reverse:
        args.reverse.write_bytes(backward)
    for role, code, err in zip(("sender", "receiver"), codes, errors):
        text = err.decode(errors="replace").strip()
        print(f"{role}: exit {code}" + (f"\n{text}" if text else ""))
    print(f"captured {len(forward)} bytes -> {args.out}")
    return 0 if codes == [0, 0] else 1


if __name__ == "__main__":
    sys.exit(main())
