#!/usr/bin/env python3
"""Temporary: a server behind a remote shell on the pipes such a shell gives it.

usage: server_pipes.py rows NAME=PROGRAM...
       server_pipes.py speed CLIENT NAME=PROGRAM...
       server_pipes.py delta NAME=PROGRAM...
       server_pipes.py check

Pipes of the server:
4k      4 KiB, opened for overlapped calls, as sshd of OpenSSH for Windows does
64k     64 KiB, opened for calls that block, as a Rust program does
one4k   one two-way pipe for both directions, like 4k (Windows only)
one64k  one two-way pipe for both directions, like 64k (Windows only)

rows: this script stands between a client and the server. Only the server has a
timeout, of 5 seconds.
none    a normal copy, to show that the script itself does no harm
full    after 1 MB nothing more is read from the server, and nothing sent to it. On
        a push of 20,000 empty files after 20 KB, while the server asks for them.
        Then the remote shell ends with the code of the server, and the client goes on
mute    there is no client, and the server never gets a byte
slow1   after 1 MB the client takes 1 KiB a second for 20 seconds, then the rest
slow2   the same with 2 KiB a second
start1  1 KiB a second from the first byte on for 20 seconds, then the rest
drop1   like slow1, but after 5 MB. A server on Windows gives up: it has gone over
        to whole buffers, and one of them takes longer than the timeout.

delta: each program copies to and from itself where an old copy is there, without
--timeout. Neither side reads while it writes on Windows, so both could wait for
ever with full pipes.

check: each kind of pipe with a small Python program as the server, to find a
fault of this script before the long build.

speed: CLIENT copies from and to each program, without and with --timeout=60 for
the server. After every round of the large file it is written out to the disk, which
does not count. "disk" is the control: this script writes 1 GiB over a file of its own,
with no pipe and no program. When it is as slow as a copy, the disk was. "cpu" is the
time of the client and of the server, on Windows only. "reads" says in how many pieces the relay got the server's bytes. With `64k` the server gets the
client's own pipes. With `4k` a Python program passes everything on, which costs
the same for each server, so the difference in seconds says more than the ratio.
"""

import contextlib
import hashlib
import itertools
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

WINDOWS = os.name == "nt"
if WINDOWS:
    import _winapi
    import ctypes
    import msvcrt
else:
    import fcntl

TIMEOUT = 5
LIMIT = 30
SIZE = 8_000_000
STOP_AT = 1_000_000
SLOW_SECONDS = 20
SLOW_FROM = {"slow1": STOP_AT, "slow2": STOP_AT, "start1": 0, "drop1": 5 * STOP_AT}
PIPES = {"4k": (4096, True), "64k": (65536, False)}
ONE_PIPE = {"one4k": PIPES["4k"], "one64k": PIPES["64k"]} if WINDOWS else {}
# PIPE_ACCESS_OUTBOUND of winbase.h. The module _winapi has only the other two.
PIPE_ACCESS_OUTBOUND = 0x00000002
ROUNDS = 5
# One round of this cell took 5 seconds longer on Linux, so it gets more.
MANY = {("small", "4k", "push"): 15 if WINDOWS else 100}
SLOW_ROUND = {"small": 3, "big": 6}
NAMES = itertools.count()


def write_all(fd, data):
    view = memoryview(data)
    while view:
        view = view[os.write(fd, view) :]


def make_pipe(kind, server_reads):
    """Returns this side's and the server's descriptor of a new pipe."""
    size, overlapped = PIPES[kind]
    if not WINDOWS:
        reads, writes = os.pipe()
        with contextlib.suppress(AttributeError, OSError):
            fcntl.fcntl(writes, fcntl.F_SETPIPE_SZ, size)
        return (writes, reads) if server_reads else (reads, writes)
    name = rf"\\.\pipe\server-pipes-{os.getpid()}-{next(NAMES)}"
    ours = _winapi.CreateNamedPipe(
        name,
        (PIPE_ACCESS_OUTBOUND if server_reads else _winapi.PIPE_ACCESS_INBOUND)
        | _winapi.FILE_FLAG_FIRST_PIPE_INSTANCE,
        _winapi.PIPE_WAIT,
        1,
        size,
        size,
        0,
        0,
    )
    theirs = _winapi.CreateFile(
        name,
        _winapi.GENERIC_READ if server_reads else _winapi.GENERIC_WRITE,
        0,
        0,
        _winapi.OPEN_EXISTING,
        _winapi.FILE_FLAG_OVERLAPPED if overlapped else 0,
        0,
    )
    return (
        msvcrt.open_osfhandle(ours, os.O_WRONLY if server_reads else os.O_RDONLY),
        msvcrt.open_osfhandle(theirs, os.O_RDONLY if server_reads else os.O_WRONLY),
    )


class Descriptors:
    """This side of the two pipes of a server."""

    def __init__(self, to_server, from_server):
        self.to_server, self.from_server = to_server, from_server

    def read(self, size):
        return os.read(self.from_server, size)

    def write(self, data):
        write_all(self.to_server, data)

    def end_input(self):
        os.close(self.to_server)


class OnePipe:
    """This side of one two-way pipe. Its calls are overlapped, as two threads
    use it at once."""

    def __init__(self, handle):
        self.handle = handle

    def read(self, size):
        try:
            call, _ = _winapi.ReadFile(self.handle, size, overlapped=True)
            count, _ = call.GetOverlappedResult(True)
        except BrokenPipeError:
            return b""
        return bytes(call.getbuffer()[:count])

    def write(self, data):
        while data:
            call, _ = _winapi.WriteFile(self.handle, data, overlapped=True)
            count, _ = call.GetOverlappedResult(True)
            data = data[count:]

    def end_input(self):
        """The server ends without it: one direction cannot be closed alone."""


def start_on_one_pipe(command, kind, **options):
    """Starts `command` on one two-way pipe. Returns it and this side."""
    size, overlapped = ONE_PIPE[kind]
    name = rf"\\.\pipe\server-pipes-{os.getpid()}-{next(NAMES)}"
    ours = _winapi.CreateNamedPipe(
        name,
        _winapi.PIPE_ACCESS_DUPLEX | _winapi.FILE_FLAG_FIRST_PIPE_INSTANCE | _winapi.FILE_FLAG_OVERLAPPED,
        _winapi.PIPE_WAIT,
        1,
        size,
        size,
        0,
        0,
    )
    theirs = _winapi.CreateFile(
        name,
        _winapi.GENERIC_READ | _winapi.GENERIC_WRITE,
        0,
        0,
        _winapi.OPEN_EXISTING,
        _winapi.FILE_FLAG_OVERLAPPED if overlapped else 0,
        0,
    )
    descriptor = msvcrt.open_osfhandle(theirs, os.O_RDWR)
    process = subprocess.Popen(command, stdin=descriptor, stdout=descriptor, **options)
    os.close(descriptor)
    return process, OnePipe(ours)


def start_on_pipes(command, kind, **options):
    """Starts `command`. Returns it, its input and its output."""
    to_server, server_in = make_pipe(kind, True)
    from_server, server_out = make_pipe(kind, False)
    process = subprocess.Popen(command, stdin=server_in, stdout=server_out, **options)
    os.close(server_in)
    os.close(server_out)
    return process, to_server, from_server


def shell_command(*words):
    """The command that starts this script as a remote shell."""
    return " ".join([Path(sys.executable).as_posix(), Path(__file__).resolve().as_posix(), *words])


def relay():
    """A remote shell that hands its arguments and its two pipes to the script."""
    link = socket.create_connection(("127.0.0.1", int(os.environ["PIPES_PORT"])))
    link.sendall(json.dumps(sys.argv[2:]).encode() + b"\n")
    if not WINDOWS:
        # rsync may hand over pipes that do not block.
        for fd in (0, 1):
            os.set_blocking(fd, True)

    def to_script():
        while data := os.read(0, 65536):
            link.sendall(data)
        link.shutdown(socket.SHUT_WR)

    threading.Thread(target=to_script, daemon=True).start()
    while data := link.recv(65536):
        write_all(1, data)
    # The script has written down how the server ended, as sshd would tell ssh.
    code = Path("server.code")
    os._exit(int(code.read_text()) if code.exists() else 0)


def cpu_seconds(process):
    """The processor time of a process that has ended."""
    if not WINDOWS:
        return 0
    times = [ctypes.c_uint64() for _ in range(4)]
    handle = ctypes.c_void_p(int(process._handle))
    if not ctypes.windll.kernel32.GetProcessTimes(handle, *map(ctypes.byref, times)):
        raise ctypes.WinError()
    return (times[2].value + times[3].value) / 1e7


def direct_shell(kind):
    """A remote shell that starts the server here."""
    # The kind and the host come first.
    command = sys.argv[4:]
    if kind == "64k":
        server = subprocess.Popen(command, stdin=0, stdout=1)
        code = server.wait()
        Path("server.cpu").write_text(str(cpu_seconds(server)))
        sys.exit(code)
    if not WINDOWS:
        for fd in (0, 1):
            os.set_blocking(fd, True)
    server, to_server, from_server = start_on_pipes(command, kind)

    def feed():
        with contextlib.suppress(OSError):
            while data := os.read(0, 65536):
                write_all(to_server, data)
        os.close(to_server)

    threading.Thread(target=feed, daemon=True).start()
    reads = total = 0
    while data := os.read(from_server, 65536):
        reads += 1
        total += len(data)
        write_all(1, data)
    print(f"reads | {reads} | {total / max(reads, 1):.0f} bytes each", file=sys.stderr, flush=True)
    code = server.wait()
    Path("server.cpu").write_text(str(cpu_seconds(server)))
    os._exit(code)


class Cell:
    def __init__(self, program, kind, route, mode):
        self.program, self.kind, self.route, self.mode = program, kind, route, mode
        self.pull = route == "pull"
        self.root = Path(tempfile.mkdtemp(prefix="pipes"))
        for directory in ("src", "dst"):
            (self.root / directory).mkdir()
        (self.root / "src" / "f").write_bytes(os.urandom(SIZE))
        self.stop_at = STOP_AT
        if mode == "full" and not self.pull:
            self.stop_at = 20_000
            for index in range(20_000):
                (self.root / "src" / f"{index:05}").touch()
        self.stopped = threading.Event()
        self.stopped_at = None
        self.server = self.client = self.link = None

    def stop(self):
        if not self.stopped.is_set():
            self.stopped_at = time.monotonic()
            self.stopped.set()

    def start_server(self, arguments):
        command = [self.program, *arguments]
        options = {"cwd": self.root, "stderr": (self.root / "server.err").open("wb"), "start_new_session": True}
        if self.kind in ONE_PIPE:
            self.server, self.pipes = start_on_one_pipe(command, self.kind, **options)
        else:
            self.server, *descriptors = start_on_pipes(command, self.kind, **options)
            self.pipes = Descriptors(*descriptors)

    def start_client(self):
        """Starts the client, takes its connection and starts the server it asks for."""
        # One letter would be a drive on Windows.
        operands = ["host:src/", "dst/"] if self.pull else ["src/", "host:dst/"]
        with socket.create_server(("127.0.0.1", 0)) as listener:
            listener.settimeout(LIMIT)
            environment = {**os.environ, "PIPES_PORT": str(listener.getsockname()[1])}
            self.client = subprocess.Popen(
                [self.program, "-rt", f"-M--timeout={TIMEOUT}", "-e", shell_command("relay"), *operands],
                cwd=self.root,
                env=environment,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=(self.root / "client.err").open("wb"),
                start_new_session=True,
            )
            self.link, _ = listener.accept()
        self.link.settimeout(None)
        line = b""
        while not line.endswith(b"\n"):
            line += self.link.recv(1)
        # The host and the name of the program come first.
        self.start_server(json.loads(line)[2:])

    def to_server(self):
        with contextlib.suppress(OSError):
            while data := self.link.recv(65536):
                if self.stopped.is_set():
                    continue
                self.pipes.write(data)
            if not self.stopped.is_set():
                self.pipes.end_input()

    def from_server(self):
        passed = 0
        slow_until = None
        with contextlib.suppress(OSError):
            while not (self.stopped.is_set() and self.mode == "full"):
                slow = self.mode in SLOW_FROM and passed >= SLOW_FROM[self.mode]
                if slow and slow_until is None:
                    slow_until = time.monotonic() + SLOW_SECONDS
                slow = slow and time.monotonic() < slow_until
                if slow:
                    time.sleep(1)
                data = self.pipes.read(1024 * int(self.mode[-1]) if slow else 65536)
                if not data:
                    break
                if self.link:
                    self.link.sendall(data)
                passed += len(data)
                if self.mode == "full" and passed >= self.stop_at:
                    self.stop()
            if self.link and not self.stopped.is_set():
                self.link.shutdown(socket.SHUT_WR)

    def run(self):
        """Returns what happened, and whether a normal copy was one."""
        if self.mode == "mute":
            side = ["--sender"] if self.pull else []
            directory = "src/" if self.pull else "dst/"
            self.start_server(["--server", *side, "-re.iLsfxCIvu", f"--timeout={TIMEOUT}", ".", directory])
            self.stop()
            threads = [self.from_server]
        else:
            try:
                self.start_client()
            except TimeoutError:
                return self.end("the client did not start its remote shell", False)
            threads = [self.to_server, self.from_server]
        for target in threads:
            threading.Thread(target=target, daemon=True).start()
        if self.mode not in ("full", "mute"):
            return self.finish_copy()
        if not self.stopped.wait(LIMIT):
            return self.end("the copy did not get to the stop", False)
        try:
            code = self.server.wait(LIMIT)
        except subprocess.TimeoutExpired:
            return self.end(f"STILL RUNNING {LIMIT} s after the stop", False)
        took = time.monotonic() - self.stopped_at
        text = f"ended {took:.1f} s after the stop, code {code}"
        if self.client:
            text += f", client {self.end_client(code)}"
        return self.end(text, True)

    def end_client(self, code):
        """Ends the remote shell with the code of the server. Returns the client's."""
        (self.root / "server.code").write_text(str(code))
        with contextlib.suppress(OSError):
            self.link.shutdown(socket.SHUT_RDWR)
        try:
            return self.client.wait(LIMIT)
        except subprocess.TimeoutExpired:
            return f"STILL RUNNING after {LIMIT} s"

    def finish_copy(self):
        try:
            code = self.client.wait(3 * LIMIT)
            self.server.wait(LIMIT)
        except subprocess.TimeoutExpired:
            return self.end("the copy did not end", False)
        same = (self.root / "dst" / "f").exists()
        same = same and (self.root / "dst" / "f").read_bytes() == (self.root / "src" / "f").read_bytes()
        return self.end(f"copied {same}, client {code}, server {self.server.returncode}", same and code == 0)

    def end(self, text, right):
        if self.link:
            # Lets relay() end, which outlives its client on Windows.
            with contextlib.suppress(OSError):
                self.link.shutdown(socket.SHUT_RDWR)
        for process in (self.server, self.client):
            if not process:
                continue
            if not WINDOWS:
                # rsync forks, and the child outlives a parent that is killed.
                with contextlib.suppress(ProcessLookupError, PermissionError):
                    os.killpg(process.pid, signal.SIGKILL)
            elif process.poll() is None:
                process.kill()
            process.wait()
        for name in ("server.err", "client.err"):
            path = self.root / name
            if name == "client.err" and right:
                continue
            lines = path.read_text(errors="replace").splitlines() if path.exists() else []
            if lines:
                text += f" | {name}: {' / '.join(lines)[-300:]}"
        return text, right


ECHO = """
import os
left = 100_000
while left:
    data = os.read(0, 4096)
    left -= len(data)
    while data:
        data = data[os.write(1, data):]
"""


def check():
    wrong = False
    for kind in [*PIPES, *ONE_PIPE]:
        command = [sys.executable, "-c", ECHO]
        if kind in ONE_PIPE:
            process, pipes = start_on_one_pipe(command, kind)
        else:
            process, *descriptors = start_on_pipes(command, kind)
            pipes = Descriptors(*descriptors)
        data, back = os.urandom(100_000), []

        def collect(pipes=pipes, back=back):
            while piece := pipes.read(65536):
                back.append(piece)

        reader = threading.Thread(target=collect, daemon=True)
        writer = threading.Thread(target=pipes.write, args=(data,), daemon=True)
        reader.start()
        writer.start()
        reader.join(LIMIT)
        if process.poll() is None:
            with contextlib.suppress(subprocess.TimeoutExpired):
                process.wait(1)
        right = b"".join(back) == data and process.poll() == 0
        wrong |= not right
        print(f"check | {kind} | right {right} | {len(b''.join(back))} bytes back, code {process.poll()}", flush=True)
        if process.poll() is None:
            process.kill()
    sys.exit("a pipe of this script does not work" if wrong else 0)


def rows(programs):
    broken = False
    for name, program in programs:
        for kind in [*PIPES, *ONE_PIPE]:
            for route, modes in (("pull", ("none", "full", "mute", *SLOW_FROM)), ("push", ("none", "full", "mute"))):
                for mode in modes:
                    if kind in ONE_PIPE and mode in SLOW_FROM:
                        continue
                    try:
                        text, right = Cell(program, kind, route, mode).run()
                    except OSError as error:
                        text, right = f"FAULT OF THIS SCRIPT: {error!r}", False
                    print(f"row | {name} | {kind} | {route} | {mode} | {text}", flush=True)
                    broken |= mode == "none" and not right
    # The rows are to be read. Only a normal copy that fails makes them worthless.
    sys.exit("a normal copy failed" if broken else 0)


def make_trees(root):
    """One file of 1 GiB, and 10,000 files of 1 KiB."""
    big, small = root / "big", root / "small"
    big.mkdir()
    block = os.urandom(1 << 24)
    with (big / "f").open("wb") as file:
        for index in range(64):
            file.write(index.to_bytes(8, "little") + block[8:])
    for directory in range(100):
        (small / f"d{directory:02}").mkdir(parents=True)
        for index in range(100):
            (small / f"d{directory:02}" / f"f{index:02}").write_bytes(os.urandom(1024))
    return big, small


def digest(tree):
    total = hashlib.sha256()
    for path in sorted(path for path in tree.rglob("*") if path.is_file()):
        total.update(path.relative_to(tree).as_posix().encode())
        with path.open("rb") as file:
            while data := file.read(1 << 20):
                total.update(data)
    return total.hexdigest()


def family(pid):
    """The process and all that it started, on Linux."""
    parents = {}
    for stat in Path("/proc").glob("[0-9]*/stat"):
        with contextlib.suppress(OSError):
            parents[int(stat.parent.name)] = int(stat.read_text().rpartition(")")[2].split()[1])
    members = [pid]
    for member in members:
        members += [child for child, parent in parents.items() if parent == member]
    return members


def show_waits(pid, done, seconds):
    """Prints every second what each thread waits for, once a round is slow."""
    while not done.wait(seconds):
        seconds = 1
        for member in family(pid):
            for task in Path(f"/proc/{member}/task").glob("*"):
                with contextlib.suppress(OSError):
                    fields = (task / "stat").read_text().rpartition(")")[2].split()
                    name = (task / "comm").read_text().strip()
                    wchan = (task / "wchan").read_text()
                    call = (task / "syscall").read_text().strip()
                    cpu = f"user {fields[11]} system {fields[12]}"
                    print(f"wait | {member}/{task.name} {name} | {fields[0]} | {wchan} | {call} | {cpu}", flush=True)
        for name in ("/proc/pressure/io", "/proc/loadavg"):
            with contextlib.suppress(OSError):
                print(f"wait | {name} | {' / '.join(Path(name).read_text().splitlines())}", flush=True)


def write_out(path):
    """Has the system write the file to the disk. Returns the seconds."""
    began = time.perf_counter()
    with path.open("r+b") as file:
        os.fsync(file.fileno())
    return time.perf_counter() - began


def disk_round(path):
    """Writes 1 GiB over `path`, as a copy with --inplace does. Returns the seconds."""
    block = bytes(1 << 18)
    path.touch()
    began = time.perf_counter()
    with path.open("r+b", buffering=0) as file:
        for _ in range(1 << 12):
            file.write(block)
    return time.perf_counter() - began


def run_round(command, root, limit):
    """Returns the seconds that `command` took, and the CPU time of both sides."""
    done = threading.Event()
    began = time.perf_counter()
    process = subprocess.Popen(command, cwd=root, stdin=subprocess.DEVNULL)
    if not WINDOWS:
        threading.Thread(target=show_waits, args=(process.pid, done, limit), daemon=True).start()
    code = process.wait()
    took = time.perf_counter() - began
    done.set()
    if code:
        sys.exit(f"exit {code}: {command}")
    return took, cpu_seconds(process) + float((root / "server.cpu").read_text())


def speed(client, programs):
    root = Path(tempfile.mkdtemp(prefix="pipes"))
    wrong = False
    for tree in make_trees(root):
        # Every run writes the same files again, so that the disk does not fill up.
        options = ["-rI", "-W", *(["--inplace"] if tree.name == "big" else [])]
        for kind in PIPES:
            for route, limit in itertools.product(("pull", "push"), ("", "-M--timeout=60")):
                copy = root / f"{tree.name}-{kind}-{route}{limit}"
                seconds = {name: [] for name, _ in programs}
                cpu = {name: [] for name, _ in programs}
                # The first round makes the files and does not count.
                for turn in range(MANY.get((tree.name, kind, route + limit), ROUNDS) + 1):
                    for name, program in programs if turn % 2 else programs[::-1]:
                        source, target = f"{tree.name}/", f"{copy.name}/"
                        operands = [f"host:{source}", target] if route == "pull" else [source, f"host:{target}"]
                        command = [client, *options, *filter(None, [limit]), "-e", shell_command("shell", kind), f"--rsync-path={program}"]
                        took, used = run_round([*command, *operands], root, SLOW_ROUND[tree.name])
                        text = f"{took:.2f} s, cpu {used:.2f} s"
                        if tree.name == "big":
                            text += f", written out in {write_out(copy / 'f'):.2f} s"
                        print(f"round {turn} | {tree.name} | {kind} | {route} {limit} | {name} | {text}", flush=True)
                        if turn:
                            seconds[name].append(took)
                            cpu[name].append(used)
                    if tree.name == "big":
                        control = root / f"{copy.name}.disk"
                        text = f"{disk_round(control):.2f} s, written out in {write_out(control):.2f} s"
                        print(f"round {turn} | {tree.name} | {kind} | {route} {limit} | disk | {text}", flush=True)
                same = digest(copy) == digest(tree)
                wrong |= not same
                medians = {name: statistics.median(times) for name, times in seconds.items()}
                first, last = (medians[programs[index][0]] for index in (0, -1))
                times = " | ".join(f"{name} {' '.join(f'{t:.2f}' for t in taken)}" for name, taken in seconds.items())
                print(
                    f"speed | {tree.name} | {kind} | {route} {limit} | same {same} | {first:.2f} s to {last:.2f} s,"
                    f" ratio {last / first:.3f}, {last - first:+.2f} s | cpu"
                    f" {' to '.join(f'{statistics.median(used):.2f}' for used in cpu.values())} s | {times}",
                    flush=True,
                )
    sys.exit("a copy differs" if wrong else 0)


DELTA_LIMIT = 120


def make_old_and_new(root):
    """One file of 1 GiB, 1,000 files of 1 MiB, and one file of 512 MiB before
    3,000 long names in directories. The old files differ in half of each
    256 KiB, so that both directions have much to carry. The block sums of the
    512 MiB take about 160 KiB in one request."""
    trees = []
    for name, files, size in (("big", 1, 1 << 30), ("many", 1000, 1 << 20), ("lists", 1, 1 << 29)):
        new, old = root / name, root / f"{name}-old"
        new.mkdir()
        old.mkdir()
        block = os.urandom((1 << 18) - 8)
        for index in range(files):
            with (new / f"f{index}").open("wb") as after, (old / f"f{index}").open("wb") as before:
                for part in range(size >> 18):
                    head = (index << 32 | part).to_bytes(8, "little")
                    after.write(head + block)
                    before.write(bytes(1 << 17) + block[(1 << 17) - 8 :])
        trees.append((new, old))
    # Names that share no beginning, as the list leaves out what they share.
    for directory in range(3):
        (new / f"d{directory}").mkdir()
        for index in range(1000):
            name = 2 * hashlib.sha256(f"{directory} {index}".encode()).hexdigest()
            (new / f"d{directory}" / name).touch()
    return trees


def delta_cells():
    """The pipes, the direction and more options for each tree."""
    cells = [(kind, route, []) for kind in PIPES for route in ("pull", "push")]
    # With nothing between the programs, and once more with the whole list first.
    lists = [("64k", route, more) for more in ([], ["--no-inc-recursive"]) for route in ("pull", "push")]
    return {"big": cells, "many": cells, "lists": lists}


def delta(programs):
    root = Path(tempfile.mkdtemp(prefix="pipes"))
    stats = root / "stats"
    cells = delta_cells()
    for new, old in make_old_and_new(root):
        copy = root / f"{new.name}-copy"
        for (name, program), (kind, route, more) in itertools.product(programs, cells[new.name]):
            shutil.copytree(old, copy, dirs_exist_ok=True)
            source, target = f"{new.name}/", f"{copy.name}/"
            operands = [f"host:{source}", target] if route == "pull" else [source, f"host:{target}"]
            command = [program, "-rI", "--stats", *more, "-e", shell_command("shell", kind), f"--rsync-path={program}"]
            began = time.perf_counter()
            with stats.open("wb") as output:
                process = subprocess.Popen([*command, *operands], cwd=root, stdin=subprocess.DEVNULL, stdout=output)
            try:
                process.wait(DELTA_LIMIT)
                took = time.perf_counter() - began
                literal = [line for line in stats.read_text().splitlines() if line.startswith("Literal")]
                text = f"code {process.returncode}, same {digest(copy) == digest(new)}, {took:.2f} s, {literal}"
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                text = f"NO END after {DELTA_LIMIT} s"
                # The server and its shell end now, and let go of the files.
                time.sleep(5)
            print(f"delta | {name} | {' '.join([new.name, *more])} | {kind} | {route} | {text}", flush=True)


def named(items):
    return [tuple(item.split("=", 1)) for item in items]


if __name__ == "__main__":
    what = sys.argv[1]
    if what == "relay":
        relay()
    elif what == "shell":
        direct_shell(sys.argv[2])
    elif what == "rows":
        rows(named(sys.argv[2:]))
    elif what == "delta":
        delta(named(sys.argv[2:]))
    elif what == "check":
        check()
    elif what == "speed":
        speed(sys.argv[2], named(sys.argv[3:]))
    else:
        sys.exit(__doc__)
