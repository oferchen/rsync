#!/usr/bin/env python3
"""Two-owner unsafe-code gate: no new `unsafe` outside platform and fast_io.

The unsafe-code policy names exactly two crates that may hold unsafe code:
`platform` (process / identity / environment / signals) and `fast_io` (I/O
syscalls).  `unsafe_owner_deps.py` polices the FFI dependency lists; this gate
polices the code itself.  For every package outside the two owners it counts,
per cargo target:

  * `unsafe` - every use of the `unsafe` keyword in code: blocks, `unsafe fn`,
    `unsafe impl`, `unsafe trait`, `unsafe extern` and unsafe attributes such
    as `#[unsafe(no_mangle)]`;
  * `allow` - every relaxation of the `unsafe_code` lint, i.e. `unsafe_code`
    named inside `allow(...)`, `expect(...)` or `warn(...)`, including inside a
    `cfg_attr`.  `deny` and `forbid` are not relaxations.

Comments, string literals and char literals are blanked before matching, so a
doc comment that mentions `unsafe` or a test fixture string does not count.

Scopes are keyed like the SAFETY-comment audit: the package name for its
`src/` target, and `name (tests)`, `name (benches)`, ... for the other
top-level directories of a package (each a separate crate root that the
library's `#![deny(unsafe_code)]` does not reach).

The tree does not satisfy the rule yet - a few scopes carry unsafe whose
migration is deferred - so the gate is not "zero".  Every scope that carries unsafe today
has a row in tools/ci/unsafe_owner_sites_baseline.tsv with its exact counts
and a reason.  The counts may only go down, and every decrease is committed:

  * a scope ABOVE its row, or carrying unsafe with no row, fails (a new site);
  * a scope BELOW its row fails as STALE - lower the row in the change that
    removed the site, so the committed numbers always describe the tree;
  * a row for an owner crate, a malformed row, or a row without a reason fails.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path

BASELINE = Path(__file__).resolve().parent / "unsafe_owner_sites_baseline.tsv"

# The two crates permitted to hold unsafe code.  Every target of an owner is
# exempt, and an owner must never appear in the baseline.
OWNER_CRATES = frozenset({"platform", "fast_io"})

# Directories that never hold workspace sources: build output and VCS/tool
# state.  Any dot-directory is skipped as well.
SKIP_DIRS = frozenset({"target", "node_modules"})

# Lints whose use on `unsafe_code` relaxes it.  `deny` / `forbid` tighten it.
RELAXING_LINTS = frozenset({"allow", "expect", "warn"})

UNSAFE_RE = re.compile(r"(?<![\w#])unsafe(?!\w)")
UNSAFE_CODE_RE = re.compile(r"(?<!\w)unsafe_code(?!\w)")
RAW_STRING_RE = re.compile(r"[bc]?r(#*)\"")
LINT_NAME_RE = re.compile(r"(\w+)\s*$")


@dataclass(frozen=True)
class Site:
    """One counted occurrence: an `unsafe` use or an `unsafe_code` relaxation."""

    scope: str
    path: str
    line: int
    kind: str


def _is_ident(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _blank(text: str) -> str:
    """Replace every character but newlines with a space, keeping line numbers."""
    return re.sub(r"[^\n]", " ", text)


def strip_non_code(src: str) -> str:
    """Blank out comments, string literals and char literals.

    Line and column positions are preserved, so a match in the result maps to
    the same line in `src`.  Lifetimes and labels (`'a`) are left alone; nested
    block comments are handled; raw strings with any number of `#` are closed
    by the matching delimiter.
    """
    out: list[str] = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        prev_ident = i > 0 and _is_ident(src[i - 1])

        if c == "/" and nxt == "/":
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
            continue
        if c == "/" and nxt == "*":
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            out.append(_blank(src[i:j]))
            i = j
            continue
        raw = None if prev_ident else RAW_STRING_RE.match(src, i)
        if raw:
            close = '"' + raw.group(1)
            j = src.find(close, raw.end())
            j = n if j < 0 else j + len(close)
            out.append(_blank(src[i:j]))
            i = j
            continue
        if c == '"' or (c in "bc" and nxt == '"' and not prev_ident):
            j = i + (1 if c == '"' else 2)
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(_blank(src[i:j]))
            i = j
            continue
        if c == "'" or (c == "b" and nxt == "'" and not prev_ident):
            k = i + (1 if c == "'" else 2)
            if k < n and src[k] == "\\":
                end = src.find("'", k + 2)
            elif k + 1 < n and src[k + 1] == "'":
                end = k + 1
            else:
                end = -1  # a lifetime or label, not a literal
            if end >= 0:
                out.append(_blank(src[i : end + 1]))
                i = end + 1
                continue
        out.append(c)
        i += 1
    return "".join(out)


def _unsafe_kind(code: str, end: int) -> str:
    rest = code[end:].lstrip()
    for token, kind in (("{", "block"), ("(", "attribute")):
        if rest.startswith(token):
            return kind
    word = re.match(r"\w+", rest)
    if word and word.group(0) in ("fn", "impl", "trait", "extern"):
        return word.group(0)
    return "other"


def _enclosing_lint(code: str, pos: int) -> str | None:
    """Name of the call whose argument list contains `pos`, e.g. `allow`."""
    depth, j = 0, pos - 1
    while j >= 0:
        ch = code[j]
        if ch == ")":
            depth += 1
        elif ch == "(":
            if depth == 0:
                name = LINT_NAME_RE.search(code, 0, j)
                return name.group(1) if name else None
            depth -= 1
        elif ch in ";{}":
            return None
        j -= 1
    return None


def scan_source(code: str, scope: str, rel: str) -> list[Site]:
    """All sites in one file's code (already passed through `strip_non_code`)."""

    def line_of(pos: int) -> int:
        return code.count("\n", 0, pos) + 1

    sites = [
        Site(scope, rel, line_of(m.start()), _unsafe_kind(code, m.end()))
        for m in UNSAFE_RE.finditer(code)
    ]
    for m in UNSAFE_CODE_RE.finditer(code):
        lint = _enclosing_lint(code, m.start())
        if lint in RELAXING_LINTS:
            sites.append(Site(scope, rel, line_of(m.start()), f"lint:{lint}"))
    return sites


def package_name(manifest: Path) -> str | None:
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    name = data.get("package", {}).get("name")
    return name if isinstance(name, str) else None


def _rust_files(root: Path):
    stack = [root]
    while stack:
        directory = stack.pop()
        for entry in sorted(directory.iterdir()):
            if entry.is_dir():
                if entry.name not in SKIP_DIRS and not entry.name.startswith("."):
                    stack.append(entry)
            elif entry.suffix == ".rs":
                yield entry


def scope_of(root: Path, path: Path, names: dict[Path, str | None]) -> str | None:
    """Scope key of `path`, or None when it belongs to no package or to an owner."""
    for pkg_dir in path.parents:
        if pkg_dir not in names:
            manifest = pkg_dir / "Cargo.toml"
            names[pkg_dir] = package_name(manifest) if manifest.is_file() else None
        name = names[pkg_dir]
        if name is not None:
            break
        if pkg_dir == root:
            return None
    else:
        return None
    if name in OWNER_CRATES:
        return None
    first = path.relative_to(pkg_dir).parts[0]
    target = Path(first).stem if first.endswith(".rs") else first
    return name if target == "src" else f"{name} ({target})"


def scan(root: Path) -> list[Site]:
    """Every site outside the owner crates, in path order."""
    names: dict[Path, str | None] = {}
    sites: list[Site] = []
    for path in _rust_files(root):
        scope = scope_of(root, path, names)
        if scope is None:
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        if "unsafe" not in text:
            continue
        sites.extend(scan_source(strip_non_code(text), scope, path.relative_to(root).as_posix()))
    return sorted(sites, key=lambda s: (s.path, s.line, s.kind))


def tally(sites: list[Site]) -> dict[str, tuple[int, int]]:
    """Per scope: (unsafe uses, unsafe_code relaxations)."""
    counts: dict[str, list[int]] = defaultdict(lambda: [0, 0])
    for site in sites:
        counts[site.scope][1 if site.kind.startswith("lint:") else 0] += 1
    return {scope: (u, a) for scope, (u, a) in counts.items()}


def parse_baseline(path: Path) -> tuple[dict[str, dict], list[str]]:
    """Parse `scope<TAB>unsafe<TAB>allow<TAB>reason` rows keyed on scope."""
    entries: dict[str, dict] = {}
    errors: list[str] = []
    if not path.exists():
        return entries, [f"baseline not found: {path}"]
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        parts = raw.split("\t")
        if len(parts) != 4:
            errors.append(f"{path.name}:{lineno}: expected 4 tab-separated fields")
            continue
        scope, unsafe, allow, reason = (p.strip() for p in parts)
        if not reason:
            errors.append(f"{path.name}:{lineno}: {scope}: empty reason")
            continue
        if scope.split(" (")[0] in OWNER_CRATES:
            errors.append(
                f"{path.name}:{lineno}: {scope} is an owner crate - the rule "
                f"does not apply to it, so it must not have a row"
            )
            continue
        try:
            counts = (int(unsafe), int(allow))
        except ValueError:
            errors.append(f"{path.name}:{lineno}: {scope}: counts must be integers")
            continue
        if min(counts) < 0 or counts == (0, 0):
            errors.append(
                f"{path.name}:{lineno}: {scope}: counts must be non-negative and "
                f"not both zero - remove a row whose scope is clean"
            )
            continue
        if scope in entries:
            errors.append(f"{path.name}:{lineno}: duplicate entry for {scope}")
            continue
        entries[scope] = {"counts": counts, "lineno": lineno}
    return entries, errors


def run_gate(root: Path, baseline_path: Path) -> int:
    live = tally(scan(root))
    entries, problems = parse_baseline(baseline_path)

    for scope in sorted(set(live) | set(entries)):
        cur = live.get(scope, (0, 0))
        entry = entries.get(scope)
        if entry is None:
            problems.append(
                f"{scope}: {cur[0]} unsafe use(s) and {cur[1]} unsafe_code "
                f"relaxation(s) outside {' and '.join(sorted(OWNER_CRATES))}. "
                f"Route the operation through their safe APIs (run "
                f"`{Path(__file__).name} report` for the sites)."
            )
            continue
        base = entry["counts"]
        where = f"{baseline_path.name}:{entry['lineno']}"
        if cur[0] > base[0] or cur[1] > base[1]:
            problems.append(
                f"{scope}: {cur[0]} unsafe / {cur[1]} allow exceeds the baseline "
                f"{base[0]} / {base[1]} ({where}). New unsafe outside the owners "
                f"- route it through platform or fast_io instead of raising the row."
            )
        elif cur != base:
            problems.append(
                f"stale baseline row: {scope} is now {cur[0]} unsafe / {cur[1]} "
                f"allow, below {base[0]} / {base[1]} ({where}). Lower the row "
                f"(or remove it at zero) in this change."
            )

    if problems:
        print(f"unsafe-owner-sites gate: {len(problems)} problem(s)", file=sys.stderr)
        for p in problems:
            print(f"error: {p}", file=sys.stderr)
        return 1
    total = tuple(sum(c[k] for c in live.values()) for k in (0, 1))
    print(
        f"unsafe-owner-sites gate: OK ({total[0]} unsafe use(s) and {total[1]} "
        f"unsafe_code relaxation(s) outside {'/'.join(sorted(OWNER_CRATES))}, "
        f"in {len(live)} scope(s), all at their committed baseline)"
    )
    return 0


def run_report(root: Path) -> int:
    sites = scan(root)
    for site in sites:
        print(f"{site.path}:{site.line}\t{site.scope}\t{site.kind}")
    print()
    for scope, (unsafe, allow) in sorted(tally(sites).items()):
        print(f"{scope}\t{unsafe}\t{allow}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "mode",
        choices=["gate", "report"],
        nargs="?",
        default="gate",
        help="gate: enforce the baseline (CI); report: list every site and the per-scope counts",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parents[2],
        help="repository root to scan",
    )
    parser.add_argument("--baseline", type=Path, default=BASELINE)
    args = parser.parse_args(argv)

    if args.mode == "report":
        return run_report(args.root)
    return run_gate(args.root, args.baseline)


if __name__ == "__main__":
    sys.exit(main())
