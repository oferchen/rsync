"""Tests for tools/ci/interop_oracle.py, the upstream-judged interop cells.

The oracle exists because the interop harness compared destination trees
only, and every defect the cross-implementation audit found (a wrong exit
code, a dropped deletion count, a directory itemized as a file, a silently
lost non-UTF-8 name) left the tree check green. These tests pin the parts of
the comparison that make those defects visible, the masking that keeps two
honest runs equal, and the expectation contract that stops a fixed defect
from hiding behind a stale row.
"""

from __future__ import annotations

import hashlib
import itertools
import os
import socket
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools" / "ci"))

import interop_oracle as oracle  # noqa: E402
import interop_oracle_cells as cells  # noqa: E402

FIXTURE_NS = cells.SRC_MTIME * 10**9
WALL_NS = oracle.WALL_CLOCK_NS + 10**9


def outcome(rc=0, items=(), stats=None, tree=None):
    return oracle.Outcome(rc, sorted(items), stats or {}, tree or {}, "", "cmd")


class TreeDiffTest(unittest.TestCase):
    def test_wall_clock_mtimes_on_both_sides_are_not_compared(self):
        # A directory the transfer creates without preserving its time gets
        # "now" in both runs; the two nows never agree.
        a = {"d": {"t": 4, "mtime": WALL_NS}}
        b = {"d": {"t": 4, "mtime": WALL_NS + 5}}
        self.assertEqual(oracle.tree_diff(a, b), [])

    def test_preserved_fixture_mtime_must_match(self):
        # One side preserved the source time and the other stamped "now":
        # that is a real divergence and must not be masked.
        a = {"f": {"t": 8, "mtime": FIXTURE_NS}}
        b = {"f": {"t": 8, "mtime": WALL_NS}}
        self.assertEqual(len(oracle.tree_diff(a, b)), 1)

    def test_missing_and_extra_entries_are_reported(self):
        self.assertEqual(oracle.tree_diff({"a": {}}, {"b": {}}), ["-a", "+b"])

    def test_ignored_fields_are_skipped(self):
        a = {"f": {"uid": 1}}
        b = {"f": {"uid": 2}}
        self.assertEqual(oracle.tree_diff(a, b, ("uid",)), [])
        self.assertEqual(len(oracle.tree_diff(a, b)), 1)


class ParseOutputTest(unittest.TestCase):
    def test_counts_are_read_from_both_output_styles(self):
        # rsync >= 3.1 groups digits and adds a type breakdown; older
        # releases print the bare count. Only the count is compared.
        new = "Number of files: 1,234 (reg: 1,200, dir: 34)\nNumber of deleted files: 2 (reg: 2)\n"
        old = "Number of files: 1234\nNumber of deleted files: 2\n"
        self.assertEqual(oracle.parse_output(new)[1], oracle.parse_output(old)[1])
        self.assertEqual(oracle.parse_output(new)[1]["Number of deleted files"], 2)

    def test_itemize_and_deleting_lines_are_collected_sorted(self):
        out = ">f+++++++++ b\ncd+++++++++ a/\n*deleting   x\ndeleting y\nsent 1 bytes\n"
        items, _ = oracle.parse_output(out)
        self.assertEqual(items, sorted([">f+++++++++ b", "cd+++++++++ a/",
                                        "*deleting   x", "deleting y"]))

    def test_legacy_normalization_ignores_column_width(self):
        # A 2.6.9 client pads the change string to 9 columns, 3.1+ to 11.
        old = oracle.normalize_items(["*deleting gone"], legacy=True)
        new = oracle.normalize_items(["*deleting   gone"], legacy=True)
        self.assertEqual(old, new)
        self.assertEqual(oracle.normalize_items(["x"], legacy=False), ["x"])


class CompareTest(unittest.TestCase):
    def test_identical_runs_pass(self):
        base = outcome(0, [">f+++++++++ a"], {"Number of files": 2}, {"a": {"t": 8}})
        self.assertEqual(oracle.compare(base, base, False, True), {})

    def test_exit_code_divergence_fails_with_an_identical_tree(self):
        # --max-delete: the tree is the same, only the exit code shows the
        # limit was reported (25) or silently swallowed (0).
        probs = oracle.compare(outcome(25), outcome(0), False, True)
        self.assertEqual(probs, {"rc": "25 -> 0"})

    def test_stats_divergence_fails_with_an_identical_tree(self):
        # The server sender that never echoes NDX_DEL_STATS leaves the tree
        # right and the deletion count at zero.
        base = outcome(stats={"Number of deleted files": 3})
        got = outcome(stats={"Number of deleted files": 0})
        self.assertIn("stats", oracle.compare(base, got, False, True))

    def test_itemize_divergence_fails_with_an_identical_tree(self):
        base = outcome(items=["cd+++++++++ b/"])
        got = outcome(items=["cf+++++++++ "])
        self.assertIn("itemize", oracle.compare(base, got, False, True))


class FreePortTest(unittest.TestCase):
    def test_ports_are_unique_and_below_the_ephemeral_range(self):
        # Cells run in parallel; two daemons sharing a port make one cell's
        # start probe reach the other's daemon, and an ephemeral port can be
        # taken by a concurrent client socket before the daemon binds it.
        ports = [oracle.free_port() for _ in range(20)]
        self.assertEqual(len(set(ports)), len(ports))
        self.assertTrue(all(p < 32768 for p in ports), ports)
    def test_bind_free_port_skips_a_port_taken_since_allocation(self):
        # The tap binds its own socket in the allocation loop, so a port taken
        # by another socket is skipped instead of failing the cell. The
        # squatter takes a kernel-assigned port and the allocator's one-port
        # range is pointed at it, so the test touches no port it does not own
        # (a concurrent oracle run can share this run's range: the pid offset
        # has four slots) and never computes a port past the squatter's, which
        # may be 65535. Skipping the held port exhausts the range.
        with socket.socket() as squatter, socket.socket() as tap:
            squatter.bind(("127.0.0.1", 0))
            taken = squatter.getsockname()[1]
            with mock.patch.object(oracle, "_PORT_BASE", taken), \
                    mock.patch.object(oracle, "_ports", itertools.count()), \
                    mock.patch.object(oracle, "PORTS_PER_RUN", 1):
                with self.assertRaisesRegex(RuntimeError, "^daemon port range exhausted$"):
                    oracle.bind_free_port(tap)
            self.assertEqual(tap.getsockname()[1], 0)


class ExpectationTest(unittest.TestCase):
    def write(self, text: str) -> Path:
        fd, path = tempfile.mkstemp()
        os.write(fd, text.encode())
        os.close(fd)
        self.addCleanup(os.unlink, path)
        return Path(path)

    def test_rows_need_an_issue_or_a_dash_and_a_reason(self):
        with self.assertRaises(ValueError):
            oracle.load_expectations(self.write("basic/3.5.1/rsh/push/oc-client\n"))
        with self.assertRaises(ValueError):
            oracle.load_expectations(self.write("basic/3.5.1/rsh/push/oc-client someone\n"))
        with self.assertRaises(ValueError):
            oracle.load_expectations(self.write("basic/3.5.1/rsh/push/oc-client #12\n"))
        with self.assertRaises(ValueError):
            oracle.load_expectations(self.write("basic/3.5.1/rsh/push/oc-client issue-12 why\n"))
        rows = oracle.load_expectations(self.write("a #12 why it differs\nb - no issue yet\n"))
        self.assertEqual(rows, {"a": "#12", "b": "no issue yet"})

    def test_duplicate_rows_are_rejected(self):
        row = "basic/3.5.1/rsh/push/oc-client #1 x\n"
        with self.assertRaises(ValueError):
            oracle.load_expectations(self.write(row + row))

    def test_classification_contract(self):
        results = [oracle.Result("pass"), oracle.Result("xfail", {"rc": "1 -> 2"}),
                   oracle.Result("fail", {"rc": "1 -> 2"}), oracle.Result("xpass")]
        expected = {"xfail": "#1", "xpass": "#2", "gone": "#3"}
        v = oracle.classify(results, expected, {"pass", "xfail", "fail", "xpass"})
        self.assertEqual(v["PASS"], ["pass"])
        self.assertEqual(v["XFAIL"], ["xfail"])
        self.assertEqual(v["FAIL"], ["fail"])
        # A fixed defect must delete its row, and a row for a cell that no
        # longer exists is dead weight that would hide a future regression.
        self.assertEqual(v["XPASS"], ["xpass"])
        self.assertEqual(v["STALE"], ["gone"])


class CatalogueTest(unittest.TestCase):
    def test_every_expectation_row_names_a_catalogue_cell(self):
        rows = oracle.load_expectations(REPO / "tools" / "ci" / "interop_oracle_expect.txt")
        known = {c.cell_id for c in cells.catalogue(cells.ALL_VERSIONS)}
        self.assertEqual(sorted(set(rows) - known), [])

    def test_cells_are_limited_to_available_releases(self):
        ids = [c.cell_id for c in cells.catalogue({"3.5.1"})]
        self.assertTrue(ids)
        self.assertTrue(all("/3.5.1/" in i for i in ids))
        # A 3.0.9-only cell must not appear without a 3.0.9 binary.
        self.assertNotIn("files-from/3.0.9/rsh/pull/oc-server", ids)
        self.assertIn("files-from/3.0.9/rsh/pull/oc-server",
                      [c.cell_id for c in cells.catalogue({"3.0.9"})])
        # 3.0.9's own daemon ignores octal outgoing chmod, so no such cell.
        self.assertNotIn("outgoing-chmod/3.0.9/daemon/pull/oc-server",
                         [c.cell_id for c in cells.catalogue({"3.0.9"})])

    def test_core_oc_client_push_cells_avoid_the_inc_recurse_race(self):
        # A race makes these cells pass or fail by timing; the defect is
        # carried by the dedicated inc-recurse-dirs cells instead.
        for c in cells.catalogue({"2.6.9", "3.5.1"}):
            racy = c.role == "oc-client" and c.direction == "push" and c.version != "2.6.9"
            if c.case in {case for case, _, _ in cells.CORE_CASES}:
                self.assertEqual("--no-inc-recursive" in c.opts, racy, c.cell_id)

    def test_core_cells_check_each_release_negotiates_its_native_protocol(self):
        # oc speaks 28 through 33, so every session with an upstream peer runs
        # at the peer's PROTOCOL_VERSION (rsync.h). A cell that silently ran
        # at another protocol would test the wrong wire format.
        core = {case for case, _, _ in cells.CORE_CASES}
        cat = [c for c in cells.catalogue(cells.ALL_VERSIONS) if c.case in core]
        self.assertEqual({c.version for c in cat}, cells.ALL_VERSIONS)
        for c in cat:
            self.assertEqual(c.expect_proto, cells.NATIVE_PROTOCOL[c.version], c.cell_id)
        self.assertEqual({c.expect_proto for c in cat if c.version == "2.6.3"}, {28})
        self.assertEqual({c.expect_proto for c in cat if c.version == "2.6.9"}, {29})
        shapes = {(c.transport, c.direction, c.role) for c in cat if c.version == "2.6.3"}
        self.assertEqual(len(shapes), 8)

    def test_daemon_port_budget_covers_the_whole_catalogue(self):
        # A daemon cell starts a daemon per run and, when it checks the
        # handshake, a tap per run. Running out of ports fails cells with
        # "daemon port range exhausted" instead of testing anything.
        need = sum(4 if c.expect_proto else 2
                   for c in cells.catalogue(cells.ALL_VERSIONS) if c.transport == "daemon")
        self.assertLessEqual(need, oracle.PORTS_PER_RUN)
        self.assertLess(20000 + 4 * oracle.PORTS_PER_RUN, 32768)

    def test_core_cases_skip_releases_without_their_option(self):
        # 2.6.3 has no -F (added with --filter in 2.6.4), so its baseline
        # client would exit 1 on the option instead of transferring.
        ids = {c.cell_id for c in cells.catalogue({"2.6.3", "2.6.9"})}
        self.assertNotIn("dir-merge/2.6.3/rsh/push/oc-client", ids)
        self.assertIn("dir-merge/2.6.9/rsh/push/oc-client", ids)
        self.assertIn("basic/2.6.3/rsh/push/oc-client", ids)
        # --append arrived in 2.6.7; 2.6.9 is the oldest peer that has it and
        # is where appending once failed, so every one of its shapes must run.
        self.assertNotIn("append/2.6.3/daemon/pull/oc-server", ids)
        for t in ("rsh", "daemon"):
            for d in ("push", "pull"):
                for r in ("oc-client", "oc-server"):
                    self.assertIn(f"append/2.6.9/{t}/{d}/{r}", ids)

    def test_the_audit_defects_each_have_a_cell(self):
        ids = {c.cell_id for c in cells.catalogue(cells.ALL_VERSIONS)}
        for wanted in ("non-utf8/3.5.1/rsh/push/oc-server",
                       "non-utf8/3.5.1/rsh/pull/oc-client",
                       "non-utf8/3.5.1/rsh/pull/oc-server",
                       "copy-unsafe-links/3.5.1/rsh/pull/oc-server",
                       "append-longer-dest/3.5.1/rsh/push/oc-server",
                       "outgoing-chmod/3.5.1/daemon/pull/oc-server",
                       "files-from/3.0.9/rsh/pull/oc-server",
                       "prune-empty-dirs/3.5.1/rsh/push/oc-client",
                       "prune-empty-dirs/3.5.1/daemon/push/oc-client",
                       "batch-local/3.4.4/local/push/oc-client",
                       "batch-local-protocol-29/3.5.1/local/push/oc-client",
                       "batch-local-protocol-28/3.5.1/local/push/oc-client",
                       "max-delete/3.5.1/rsh/push/oc-server",
                       "delete/3.5.1/rsh/pull/oc-server",
                       "inc-recurse-dirs/3.5.1/rsh/push/oc-client",
                       "inc-recurse-wide/3.5.1/rsh/pull/oc-server",
                       "inc-recurse-wide/3.5.1/daemon/push/oc-client",
                       "inc-recurse-past-max/3.5.1/rsh/pull/oc-server",
                       "inc-recurse-past-max/3.5.1/daemon/push/oc-client"):
            self.assertIn(wanted, ids)


@unittest.skipUnless(sys.platform.startswith("linux"),
                     "fixtures need non-UTF-8 file names, which APFS refuses")
class FixtureTest(unittest.TestCase):
    def test_fixtures_are_deterministic_and_keep_non_utf8_names_distinct(self):
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
            cells.build_fixtures(Path(a))
            cells.build_fixtures(Path(b))
            for name in ("basic", "delta", "nonutf8", "symlinks", "fifo", "incdirs"):
                sa = oracle.snapshot(Path(a) / name / "src")
                sb = oracle.snapshot(Path(b) / name / "src")
                # Absolute link targets embed the fixture root.
                for snap in (sa, sb):
                    snap.pop("abs", None)
                self.assertEqual(sa, sb, name)
            names = set(oracle.snapshot(Path(a) / "nonutf8" / "src"))
            self.assertIn("f\\xef", names)
            self.assertIn("g\\xef", names)
            self.assertIn("na\\xefve/a.txt", names)
            self.assertIn("d\\xfe/b", names)
            self.assertIn("d\\xff/a", names)
            self.assertIn("d\\xff/sub/x\\xff", names)

    def test_fixture_times_lie_below_the_wall_clock_mask(self):
        with tempfile.TemporaryDirectory() as a:
            cells.build_fixtures(Path(a))
            for rec in oracle.snapshot(Path(a) / "basic" / "src").values():
                if "mtime" in rec:
                    self.assertLess(rec["mtime"], oracle.WALL_CLOCK_NS)


class Protocol33Test(unittest.TestCase):
    """Protocol 33 differs from 32 only by the touched-blocks count, so the
    cells must see both the negotiated protocol and that stats line, and must
    fail when either is missing rather than skip the comparison."""

    TOUCHED = "Number of 4 KiB logical blocks touched: 1,024\n"

    def test_touched_line_is_read_verbatim_and_its_absence_is_none(self):
        self.assertEqual(oracle.parse_touched("Literal data: 5 bytes\n" + self.TOUCHED), "1,024")
        self.assertIsNone(oracle.parse_touched("Literal data: 5 bytes\n"))

    def test_negotiated_protocol_is_taken_from_the_named_side_only(self):
        # In an oc-client cell only the upstream server's line is evidence.
        text = ("(Server) Protocol versions: remote=33, negotiated=33\n"
                "(Client) Protocol versions: remote=33, negotiated=32\n")
        self.assertEqual(oracle.parse_negotiated(text, "Server"), [33])
        self.assertEqual(oracle.parse_negotiated(text, "Client"), [32])

    def test_greeting_major_ignores_the_digest_list(self):
        self.assertEqual(oracle.greeting_protocol(b"@RSYNCD: 33.0 sha512 md5"), 33)
        self.assertIsNone(oracle.greeting_protocol(b"@ERROR: denied"))

    def test_varint_matches_upstream_write_varint(self):
        # upstream io.c write_varint(0x1ff) emits 0x81 0xff; small values are one byte.
        self.assertEqual(oracle.read_varint(b"\x05"), 5)
        self.assertEqual(oracle.read_varint(b"\x81\xff"), 0x1FF)
        self.assertIsNone(oracle.read_varint(b"\x81"))

    def test_rsh_handshake_takes_the_lower_protocol_and_the_inc_recurse_bit(self):
        c2s = (33).to_bytes(4, "little")
        s2c = (33).to_bytes(4, "little") + b"\x81\xff"
        self.assertEqual(oracle.decode_handshake(c2s, s2c), (33, True))
        s2c = (32).to_bytes(4, "little") + b"\x81\xfe"
        self.assertEqual(oracle.decode_handshake(c2s, s2c), (32, False))
        # Nothing recorded is no observation, never a default.
        self.assertEqual(oracle.decode_handshake(b"", b""), (None, None))

    def test_daemon_handshake_reads_flags_after_the_ok_line(self):
        c2s = b"@RSYNCD: 32.0 md5\nm\n"
        s2c = b"@RSYNCD: 33.0 sha512 md5\n@RSYNCD: OK\n\x05"
        self.assertEqual(oracle.decode_handshake(c2s, s2c), (32, True))

    def test_expected_inc_negotiated_when_on(self):
        def cell(direction, role, inc="on"):
            return cells.Cell(case="c", version="3.5.1", transport="rsh", direction=direction,
                              role=role, fixture="f", opts=(), inc=inc)
        for d, r in (("push", "oc-server"), ("push", "oc-client"), ("pull", "oc-server"), ("pull", "oc-client")):
            self.assertTrue(cells.expected_inc(cell(d, r)))
            self.assertFalse(cells.expected_inc(cell(d, r, "off")))
    def test_a_missing_touched_line_is_a_divergence(self):
        # compare() skips stats a side lacks; the proto-33 line must not be.
        base, got = outcome(), outcome()
        base.touched = "10"
        self.assertIn("touched", oracle.compare(base, got, False, True))

    def test_expectations_hold_the_baseline_too(self):
        cell = cells.Cell(case="c", version="3.5.1", transport="rsh", direction="push",
                          role="oc-client", fixture="f", opts=(), expect_proto=33,
                          expect_touched="10")
        good = outcome()
        good.touched, good.proto = "10", [33]
        self.assertEqual(oracle.check_expectations(cell, good, good), {})
        drifted = outcome()
        drifted.touched, drifted.proto = "11", [33]
        self.assertEqual(set(oracle.check_expectations(cell, drifted, good)),
                         {"baseline-touched"})
        # No observation at all is a failure, not a pass.
        self.assertEqual(set(oracle.check_expectations(cell, good, outcome())),
                         {"candidate-protocol", "candidate-touched"})

    def test_absent_means_no_line(self):
        cell = cells.Cell(case="c", version="3.5.0", transport="rsh", direction="push",
                          role="oc-client", fixture="f", opts=(), expect_proto=32,
                          expect_touched="absent")
        o = outcome()
        o.proto = [32]
        self.assertEqual(oracle.check_expectations(cell, o, o), {})
        o.touched = "0"
        self.assertIn("candidate-touched", oracle.check_expectations(cell, o, o))

    def test_every_touched_case_runs_in_all_eight_shapes_and_both_inc_modes(self):
        cat = cells.catalogue({"3.5.0", "3.5.1"})
        for case, _, _, touched in cells.TOUCHED_CASES:
            for inc, suffix in (("on", ""), ("off", "-no-inc")):
                mine = [c for c in cat if c.case == case + suffix and c.version == "3.5.1"]
                self.assertEqual(len({(c.transport, c.direction, c.role) for c in mine}), 8,
                                 case + suffix)
                self.assertTrue(all(c.expect_proto == 33 and c.expect_touched == touched
                                    and c.inc == inc
                                    and ("--no-inc-recursive" in c.opts) == (inc == "off")
                                    for c in mine))
        controls = [c for c in cat
                    if c.case.startswith("touched") and c.expect_proto == 32]
        self.assertTrue(controls)
        self.assertTrue(all(c.expect_touched == "absent" for c in controls))
        self.assertIn("touched-batch/3.5.1/rsh/push/oc-server", {c.cell_id for c in cat})


@unittest.skipUnless(sys.platform.startswith("linux"), "sparse fixture sizes are ext4/xfs specific")
class TouchedFixtureTest(unittest.TestCase):
    def test_edits_touch_the_blocks_upstream_expects(self):
        with tempfile.TemporaryDirectory() as a:
            fx = cells._touched_fixtures(Path(a))
            pre = (fx["tb-scattered"] / "pre/base.bin").read_bytes()
            src = (fx["tb-scattered"] / "src/base.bin").read_bytes()
            diff = {i // 4096 for i in range(len(src)) if src[i] != pre[i]}
            self.assertEqual(diff, set(range(1, 11)))
            self.assertEqual((fx["tb-identical"] / "src/base.bin").read_bytes(), pre)
            sparse = fx["tb-sparse"] / "src/sparse.bin"
            self.assertEqual(sparse.stat().st_size, 4 * 1024 * 1024 + 8192)


class TouchedChecksumSeedTest(unittest.TestCase):
    """The pinned seed must not let tb-full's sender take a false block match.

    tb-full shares no block between src and basis, yet some src windows hit a
    basis block's rolling sum. A hit becomes a match when the 2-byte seeded MD5
    prefix collides too, which flips the cell to a phase-2 redo. This replays
    upstream's match decision (match.c hash_search) for the pinned seed.
    """

    BLOCK = 2048  # sum_sizes_sqroot: sqrt(4 MiB), already a multiple of 8
    S2LENGTH = 2  # (10 + 2*22 - 11 + 1 - 32 + 7) // 8

    @staticmethod
    def _signed(data: bytes) -> list[int]:
        # get_checksum1 sums schar values (checksum.c), not unsigned bytes.
        return [b - 256 if b > 127 else b for b in data]

    @classmethod
    def _weak(cls, block: list[int]) -> int:
        s1 = sum(block) & 0xFFFF
        s2 = sum((len(block) - i) * v for i, v in enumerate(block)) & 0xFFFF
        return s1 | s2 << 16

    @classmethod
    def setUpClass(cls):
        with tempfile.TemporaryDirectory() as a:
            fx = cells._touched_fixtures(Path(a))["tb-full"]
            cls.src = (fx / "src/base.bin").read_bytes()
            cls.basis = (fx / "pre/base.bin").read_bytes()
        n, src = cls.BLOCK, cls._signed(cls.src)
        sbasis = cls._signed(cls.basis)
        blocks: dict[int, list[int]] = {}
        for i in range(0, len(sbasis), n):
            blocks.setdefault(cls._weak(sbasis[i:i + n]), []).append(i // n)
        s1 = sum(src[:n]) & 0xFFFF
        s2 = sum((n - i) * v for i, v in enumerate(src[:n])) & 0xFFFF
        cls.hits = []
        for k in range(len(src) - n + 1):
            if k:
                s1 = (s1 - src[k - 1] + src[k + n - 1]) & 0xFFFF
                s2 = (s2 - n * src[k - 1] + s1) & 0xFFFF
            cls.hits += [(k, i) for i in blocks.get(s1 | s2 << 16, ())]

    def _false_matches(self, seed: int) -> list[tuple[int, int]]:
        # proper_seed_order (compat.c:784): the seed precedes the data.
        prefix = seed.to_bytes(4, "little")
        n, out = self.BLOCK, []
        for k, i in self.hits:
            a = hashlib.md5(prefix + self.src[k:k + n]).digest()[:self.S2LENGTH]
            b = hashlib.md5(prefix + self.basis[i * n:(i + 1) * n]).digest()[:self.S2LENGTH]
            if a == b:
                out.append((k, i))
        return out

    def test_pinned_seed_takes_no_false_match_on_tb_full(self):
        self.assertTrue(self.hits, "no weak-sum hit: the model cannot tell seeds apart")
        self.assertIn(f"--checksum-seed={cells.TOUCHED_CHECKSUM_SEED}", cells.DELTA_INPLACE)
        self.assertEqual(self._false_matches(cells.TOUCHED_CHECKSUM_SEED), [])

    def test_a_known_bad_seed_is_detected(self):
        # Seed 9209 made upstream and oc both redo tb-full on a 3.5.1 daemon.
        self.assertNotEqual(self._false_matches(9209), [])


class RunInteropWiringTest(unittest.TestCase):
    SCRIPT = (REPO / "tools" / "ci" / "run_interop.sh").read_text()

    def test_update_cell_stamps_the_future_time_in_utc(self):
        # touch -t reads local time; the check compares a UTC epoch. East of
        # UTC the stamp lands before the threshold and the cell fails.
        self.assertIn("env TZ=UTC0 touch -t 203001010000", self.SCRIPT)

    def test_oracle_failure_fails_the_harness(self):
        self.assertIn("interop_oracle.py", self.SCRIPT)
        self.assertIn('failed+=("oracle")', self.SCRIPT)


if __name__ == "__main__":
    unittest.main()
