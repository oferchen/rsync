#!/usr/bin/env bash
# Batch Mode Interoperability Test Script
#
# Tests batch mode compatibility between oc-rsync and upstream rsync versions.
#
# Exit status: non-zero when any sub-test fails without an exemption in
# tools/ci/known_failures.conf, and also when an exempted sub-test passes -
# an unexpected pass means the exemption has outlived the limitation and must
# be deleted. Only the legs listed in that file may fail.
#
# oc-rsync can read upstream rsync batch files (including compressed delta
# batches with CPRES_ZLIB dictionary sync). Cross-tool interop from oc-rsync
# to upstream is exempted; see the batch rule in known_failures.conf.
#
# Known upstream bug: rsync 3.4.1+ cannot read back its own compressed delta
# batch files due to missing inflate dictionary synchronization in the batch
# reader (token.c:611). oc-rsync does not have this limitation.
#
# Every --read-batch replays with the options its batch was written with, as
# upstream's generated "<batch>.sh" companion does (batch.c
# write_batch_shell_file). --read-batch evaluates set_allow_inc_recurse() on
# the replay's own options (main.c:674-676), so a bare replay of an
# inc-recursive batch is refused (compat.c:805-810) by upstream and oc-rsync
# alike; test_inc_recurse_refusal_parity pins that.
#
# Environment variable overrides:
#   OC_RSYNC              - path to oc-rsync binary
#   UPSTREAM_INSTALL_ROOT - root of upstream installs (expects {version}/bin/rsync)
#   UPSTREAM_VERSIONS     - space-separated list of versions

set -euo pipefail

# Resolve workspace root from script location
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# Paths (overridable via environment)
OC_RSYNC="${OC_RSYNC:-${WORKSPACE_ROOT}/target/release/oc-rsync}"
UPSTREAM_INSTALL_ROOT="${UPSTREAM_INSTALL_ROOT:-${WORKSPACE_ROOT}/target/interop/upstream-install}"
# Default matches the versions built by tools/ci/run_interop.sh; anything else
# is silently skipped because the binary is not installed.
UPSTREAM_VERSIONS="${UPSTREAM_VERSIONS:-3.0.9 3.1.3 3.4.4 3.5.0 3.5.1 3.5.2 3.5.3}"

# Shared known failure definitions (is_known_failure_from_conf, version_le).
# shellcheck source=tools/ci/known_failures.conf
source "${WORKSPACE_ROOT}/tools/ci/known_failures.conf"

# Create a temp directory with cleanup trap
TEST_DIR="$(mktemp -d)"
trap 'rm -rf "$TEST_DIR"' EXIT

# Counters
TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0
TESTS_SKIPPED=0
TESTS_XFAIL=0
TESTS_XPASS=0

log_info() {
    echo "[INFO] $1"
}

log_warn() {
    echo "[WARN] $1"
}

log_error() {
    echo "[ERROR] $1" >&2
}

log_test() {
    echo ""
    echo "=== $1 ==="
}

# Is this leg exempted in tools/ci/known_failures.conf?
# Arguments: known_failure_name upstream_version
# An empty name means the leg carries no exemption and must pass.
batch_leg_is_exempt() {
    local kf_name=$1 version=$2
    [ -n "$kf_name" ] || return 1
    BATCH_KNOWN_FAILURE_REASON=""
    is_known_failure_from_conf batch "$kf_name" "" "$version"
}

# Record a failed sub-test. Exempted legs are reported as XFAIL and do not
# fail the run; every other failure does.
# Arguments: known_failure_name upstream_version test_name detail
record_fail() {
    local kf_name=$1 version=$2 test_name=$3 detail=$4
    if batch_leg_is_exempt "$kf_name" "$version"; then
        log_info "$test_name: XFAIL ($detail)"
        log_info "  expected: ${BATCH_KNOWN_FAILURE_REASON}"
        TESTS_XFAIL=$((TESTS_XFAIL + 1))
        return 0
    fi
    log_error "$test_name: FAIL ($detail)"
    TESTS_FAILED=$((TESTS_FAILED + 1))
}

# Record a passing sub-test. A pass on an exempted leg fails the run: the
# exemption has outlived the limitation and must be deleted.
# Arguments: known_failure_name upstream_version test_name
record_pass() {
    local kf_name=$1 version=$2 test_name=$3
    if batch_leg_is_exempt "$kf_name" "$version"; then
        log_error "$test_name: UNEXPECTED PASS"
        log_error "  drop the batch:${kf_name} exemption from tools/ci/known_failures.conf"
        TESTS_XPASS=$((TESTS_XPASS + 1))
        return 0
    fi
    log_info "$test_name: PASS"
    TESTS_PASSED=$((TESTS_PASSED + 1))
}

# Cross-platform checksum: prefers md5sum (Linux), falls back to md5 (macOS)
file_checksum() {
    if command -v md5sum >/dev/null 2>&1; then
        md5sum "$1" | awk '{print $1}'
    elif command -v md5 >/dev/null 2>&1; then
        md5 -q "$1"
    else
        echo "NO_MD5"
    fi
}

setup_test_data() {
    local src_dir="$1"
    local dest_dir="$2"

    mkdir -p "$src_dir" "$dest_dir"

    # Create test file with specific pattern for delta mode
    dd if=/dev/zero of="$src_dir/testfile.bin" bs=1K count=100 2>/dev/null

    # Copy to dest (this will be the basis for delta transfer)
    cp "$src_dir/testfile.bin" "$dest_dir/testfile.bin"

    # Modify source to create delta
    dd if=/dev/urandom of="$src_dir/testfile.bin" bs=1 count=100 seek=50000 conv=notrunc 2>/dev/null
}

# Save the original basis before any transfer modifies it.
# The --write-batch flag performs the transfer AND records the batch,
# so dest/ ends up synced. We save the pre-sync basis to properly test replay.
setup_test_data_with_basis() {
    local src_dir="$1"
    local dest_dir="$2"
    local basis_dir="$3"

    setup_test_data "$src_dir" "$dest_dir"

    mkdir -p "$basis_dir"
    cp "$dest_dir/testfile.bin" "$basis_dir/testfile.bin"
}

verify_files_match() {
    local file1="$1"
    local file2="$2"
    local test_name="$3"

    if [ ! -f "$file1" ]; then
        log_error "$test_name: File $file1 does not exist"
        return 1
    fi

    if [ ! -f "$file2" ]; then
        log_error "$test_name: File $file2 does not exist"
        return 1
    fi

    local sum1
    local sum2
    sum1=$(file_checksum "$file1")
    sum2=$(file_checksum "$file2")

    if [ "$sum1" = "NO_MD5" ]; then
        if cmp -s "$file1" "$file2"; then
            log_info "$test_name: Files match (byte comparison)"
            return 0
        else
            log_error "$test_name: Files differ (byte comparison)"
            return 1
        fi
    fi

    if [ "$sum1" = "$sum2" ]; then
        log_info "$test_name: Files match (MD5: $sum1)"
        return 0
    else
        log_error "$test_name: Files differ (MD5: $sum1 vs $sum2)"
        return 1
    fi
}

# =========================================================================
# Roundtrip test: oc-rsync write-batch then read-batch
# =========================================================================

test_oc_roundtrip() {
    local test_name="oc-rsync roundtrip (write-batch -> read-batch)"

    log_test "$test_name"
    TESTS_RUN=$((TESTS_RUN + 1))

    local work_dir="$TEST_DIR/oc_roundtrip"
    mkdir -p "$work_dir"/{src,dest,basis,final}

    setup_test_data_with_basis "$work_dir/src" "$work_dir/dest" "$work_dir/basis"

    local opts=(-av --no-whole-file --ignore-times)
    log_info "Creating batch with oc-rsync..."
    if ! "$OC_RSYNC" "${opts[@]}" \
        --write-batch="$work_dir/mybatch" \
        "$work_dir/src/" "$work_dir/dest/" > "$work_dir/write.log" 2>&1; then
        cat "$work_dir/write.log" >&2
        record_fail "" "" "$test_name" "oc-rsync --write-batch failed"
        return 0
    fi

    if [ ! -f "$work_dir/mybatch" ]; then
        record_fail "" "" "$test_name" "batch file not created"
        return 0
    fi

    # Copy the ORIGINAL basis (pre-sync) to final/
    cp "$work_dir/basis/testfile.bin" "$work_dir/final/testfile.bin"

    log_info "Replaying batch with oc-rsync..."
    if ! "$OC_RSYNC" "${opts[@]}" --read-batch="$work_dir/mybatch" "$work_dir/final/" > "$work_dir/read.log" 2>&1; then
        cat "$work_dir/read.log" >&2
        record_fail "" "" "$test_name" "oc-rsync --read-batch failed"
        return 0
    fi

    if verify_files_match "$work_dir/src/testfile.bin" "$work_dir/final/testfile.bin" "$test_name"; then
        record_pass "" "" "$test_name"
    else
        record_fail "" "" "$test_name" "replayed file differs from source"
    fi
}

# =========================================================================
# Cross-tool tests
# =========================================================================

test_oc_to_upstream() {
    local upstream_rsync="$1"
    local version="$2"
    local test_name="oc-rsync -> upstream $version"

    log_test "$test_name"
    TESTS_RUN=$((TESTS_RUN + 1))

    local work_dir="$TEST_DIR/oc_to_${version//./_}"
    mkdir -p "$work_dir"/{src,dest,basis,final}

    setup_test_data_with_basis "$work_dir/src" "$work_dir/dest" "$work_dir/basis"

    local opts=(-av --no-whole-file --ignore-times)
    oc_batch_protocol_args "$version"
    log_info "Creating batch with oc-rsync..."
    if ! "$OC_RSYNC" "${opts[@]}" \
        ${OC_BATCH_PROTOCOL_ARGS[@]+"${OC_BATCH_PROTOCOL_ARGS[@]}"} \
        --write-batch="$work_dir/mybatch" \
        "$work_dir/src/" "$work_dir/dest/" > "$work_dir/write.log" 2>&1; then
        cat "$work_dir/write.log" >&2
        record_fail "" "" "$test_name" "oc-rsync --write-batch failed"
        return 0
    fi

    if [ ! -f "$work_dir/mybatch" ]; then
        record_fail "" "" "$test_name" "batch file not created"
        return 0
    fi

    cp "$work_dir/basis/testfile.bin" "$work_dir/final/testfile.bin"

    # A delta batch must be replayed with the option set it was recorded
    # under - that is exactly what upstream's generated "<batch>.sh" companion
    # re-runs (batch.c:write_batch_shell_file). Replaying a delta batch bare
    # crashes upstream 3.4.1 and 3.4.4 with SIGSEGV, reproducible with a batch
    # upstream wrote itself, so a bare invocation here tests the wrong thing.
    log_info "Replaying batch with upstream rsync $version..."
    if ! "$upstream_rsync" "${opts[@]}" \
        --read-batch="$work_dir/mybatch" "$work_dir/final/" > "$work_dir/read.log" 2>&1; then
        cat "$work_dir/read.log" >&2
        record_fail "oc-to-upstream" "$version" "$test_name" \
            "upstream rsync --read-batch failed"
        return 0
    fi

    if verify_files_match "$work_dir/src/testfile.bin" "$work_dir/final/testfile.bin" "$test_name"; then
        record_pass "oc-to-upstream" "$version" "$test_name"
    else
        record_fail "oc-to-upstream" "$version" "$test_name" "replayed file differs from source"
    fi
}

test_upstream_to_oc() {
    local upstream_rsync="$1"
    local version="$2"
    local test_name="upstream $version -> oc-rsync"

    log_test "$test_name"
    TESTS_RUN=$((TESTS_RUN + 1))

    local work_dir="$TEST_DIR/${version//./_}_to_oc"
    mkdir -p "$work_dir"/{src,dest,basis,final}

    setup_test_data_with_basis "$work_dir/src" "$work_dir/dest" "$work_dir/basis"

    local opts=(-av --no-whole-file --ignore-times)
    log_info "Creating batch with upstream rsync $version..."
    if ! "$upstream_rsync" "${opts[@]}" \
        --write-batch="$work_dir/mybatch" \
        "$work_dir/src/" "$work_dir/dest/" > "$work_dir/write.log" 2>&1; then
        cat "$work_dir/write.log" >&2
        record_fail "" "" "$test_name" "upstream rsync --write-batch failed"
        return 0
    fi

    if [ ! -f "$work_dir/mybatch" ]; then
        record_fail "" "" "$test_name" "batch file not created"
        return 0
    fi

    cp "$work_dir/basis/testfile.bin" "$work_dir/final/testfile.bin"

    log_info "Replaying batch with oc-rsync..."
    if ! "$OC_RSYNC" "${opts[@]}" --read-batch="$work_dir/mybatch" "$work_dir/final/" > "$work_dir/read.log" 2>&1; then
        cat "$work_dir/read.log" >&2
        record_fail "" "" "$test_name" "oc-rsync --read-batch failed"
        return 0
    fi

    if verify_files_match "$work_dir/src/testfile.bin" "$work_dir/final/testfile.bin" "$test_name"; then
        record_pass "" "" "$test_name"
    else
        record_fail "" "" "$test_name" "replayed file differs from source"
    fi
}

# =========================================================================
# Compressed batch test: upstream writes compressed, oc-rsync reads
#
# Note: upstream rsync 3.4.1+ has a limitation where the batch file format
# does not record which compression algorithm was used (only that
# compression was active via bit 8 in stream flags). On read-batch,
# upstream's parse_compress_choice() (compat.c:199-200) always assumes
# CPRES_ZLIB. If the original write-batch auto-negotiated zstd (builds
# with SUPPORT_ZSTD), the batch file contains zstd data but the reader
# uses a zlib decoder, causing "WARNING: failed verification" errors.
#
# The workaround is --compress-choice=zlib during --write-batch.
# oc-rsync avoids this issue by recording uncompressed data in batch files.
# =========================================================================

test_upstream_compressed_to_oc() {
    local upstream_rsync="$1"
    local version="$2"
    local test_name="upstream $version -z -> oc-rsync (compressed batch)"

    log_test "$test_name"
    TESTS_RUN=$((TESTS_RUN + 1))

    local work_dir="$TEST_DIR/${version//./_}_z_to_oc"
    mkdir -p "$work_dir"/{src,dest,basis,final}

    setup_test_data_with_basis "$work_dir/src" "$work_dir/dest" "$work_dir/basis"

    local opts=(-av -z --no-whole-file --ignore-times)
    log_info "Creating compressed batch with upstream rsync $version..."
    if ! "$upstream_rsync" "${opts[@]}" \
        --write-batch="$work_dir/mybatch" \
        "$work_dir/src/" "$work_dir/dest/" > "$work_dir/write.log" 2>&1; then
        cat "$work_dir/write.log" >&2
        record_fail "" "" "$test_name" "upstream rsync --write-batch -z failed"
        return 0
    fi

    if [ ! -f "$work_dir/mybatch" ]; then
        record_fail "" "" "$test_name" "batch file not created"
        return 0
    fi

    cp "$work_dir/basis/testfile.bin" "$work_dir/final/testfile.bin"

    log_info "Replaying compressed batch with oc-rsync..."
    if ! "$OC_RSYNC" "${opts[@]}" --read-batch="$work_dir/mybatch" "$work_dir/final/" > "$work_dir/read.log" 2>&1; then
        cat "$work_dir/read.log" >&2
        record_fail "" "" "$test_name" "oc-rsync --read-batch failed"
        return 0
    fi

    if verify_files_match "$work_dir/src/testfile.bin" "$work_dir/final/testfile.bin" "$test_name"; then
        record_pass "" "" "$test_name"
    else
        record_fail "" "" "$test_name" "replayed file differs from source"
    fi
}

# =========================================================================
# Refusal parity: a bare replay of an inc-recursive batch
#
# upstream: main.c:674-676 - --read-batch runs set_allow_inc_recurse() on the
# replay's own options, where !recurse disallows inc-recursion
# (compat.c:177-178); compat.c:805-810 then refuses a batch whose compat flags
# carry CF_INC_RECURSE with RERR_SYNTAX. Both readers must refuse the same
# batch the same way, and neither may touch the destination.
# =========================================================================

INC_RECURSE_BATCH_REFUSAL="Incompatible options specified for inc-recursive batch file."

test_inc_recurse_refusal_parity() {
    local upstream_rsync="$1"
    local version="$2"
    local test_name="upstream $version -a batch, bare --read-batch refused by both"

    log_test "$test_name"
    TESTS_RUN=$((TESTS_RUN + 1))

    local work_dir="$TEST_DIR/${version//./_}_ir_parity"
    mkdir -p "$work_dir"/{src,dest,up_out,oc_out}
    echo "inc-recursive payload" > "$work_dir/src/file.txt"

    if ! "$upstream_rsync" -a --write-batch="$work_dir/mybatch" \
        "$work_dir/src/" "$work_dir/dest/" > "$work_dir/write.log" 2>&1; then
        cat "$work_dir/write.log" >&2
        record_fail "" "" "$test_name" "upstream rsync --write-batch failed"
        return 0
    fi

    local up_rc=0 oc_rc=0
    "$upstream_rsync" --read-batch="$work_dir/mybatch" "$work_dir/up_out/" \
        > "$work_dir/up_read.log" 2>&1 || up_rc=$?
    "$OC_RSYNC" --read-batch="$work_dir/mybatch" "$work_dir/oc_out/" \
        > "$work_dir/oc_read.log" 2>&1 || oc_rc=$?

    local detail=""
    [ "$up_rc" -eq 1 ] || detail+="upstream exit $up_rc (want 1); "
    [ "$oc_rc" -eq 1 ] || detail+="oc-rsync exit $oc_rc (want 1); "
    grep -qF "$INC_RECURSE_BATCH_REFUSAL" "$work_dir/up_read.log" \
        || detail+="upstream lacks the refusal text; "
    grep -qF "$INC_RECURSE_BATCH_REFUSAL" "$work_dir/oc_read.log" \
        || detail+="oc-rsync lacks the refusal text; "
    [ -e "$work_dir/oc_out/file.txt" ] && detail+="oc-rsync wrote the destination; "

    if [ -z "$detail" ]; then
        record_pass "" "" "$test_name"
    else
        cat "$work_dir/up_read.log" "$work_dir/oc_read.log" >&2
        record_fail "" "" "$test_name" "$detail"
    fi
}

main() {
    log_info "Starting Batch Mode Interoperability Tests"
    log_info "oc-rsync: $OC_RSYNC"
    log_info "Upstream install root: $UPSTREAM_INSTALL_ROOT"
    log_info "Test directory: $TEST_DIR"
    log_info ""
    log_info "Only the legs exempted in tools/ci/known_failures.conf may fail."
    log_info "Any other failure, and any pass on an exempted leg, fails the run."

    # Verify oc-rsync binary exists
    if [ ! -x "$OC_RSYNC" ]; then
        log_error "oc-rsync binary not found or not executable: $OC_RSYNC"
        exit 1
    fi

    # =====================================================================
    # Roundtrip test
    # =====================================================================
    log_info ""
    log_info "=== Roundtrip Tests ==="
    test_oc_roundtrip

    # =====================================================================
    # Cross-tool tests (uncompressed and compressed)
    # =====================================================================
    log_info ""
    log_info "=== Cross-tool Compatibility Tests ==="

    local available_versions=()
    for version in $UPSTREAM_VERSIONS; do
        local binary="$UPSTREAM_INSTALL_ROOT/$version/bin/rsync"
        if [ -x "$binary" ]; then
            available_versions+=("$version")
        else
            log_warn "Upstream rsync $version not found at $binary, skipping"
            TESTS_SKIPPED=$((TESTS_SKIPPED + 4))
        fi
    done

    if [ ${#available_versions[@]} -gt 0 ]; then
        for version in "${available_versions[@]}"; do
            test_oc_to_upstream "$UPSTREAM_INSTALL_ROOT/$version/bin/rsync" "$version"
        done
        for version in "${available_versions[@]}"; do
            test_upstream_to_oc "$UPSTREAM_INSTALL_ROOT/$version/bin/rsync" "$version"
        done
        for version in "${available_versions[@]}"; do
            test_upstream_compressed_to_oc "$UPSTREAM_INSTALL_ROOT/$version/bin/rsync" "$version"
        done
        for version in "${available_versions[@]}"; do
            test_inc_recurse_refusal_parity "$UPSTREAM_INSTALL_ROOT/$version/bin/rsync" "$version"
        done
    else
        log_warn "No upstream rsync versions available, skipping cross-tool tests"
    fi

    # Summary
    echo ""
    echo "========================================="
    echo "Batch Mode Interoperability Test Summary"
    echo "========================================="
    echo "Total tests run:    $TESTS_RUN"
    echo "Tests passed:       $TESTS_PASSED"
    echo "Tests failed:       $TESTS_FAILED"
    echo "Expected failures:  $TESTS_XFAIL"
    echo "Unexpected passes:  $TESTS_XPASS"
    echo "Tests skipped:      $TESTS_SKIPPED"
    echo "========================================="

    if [ $TESTS_FAILED -gt 0 ] || [ $TESTS_XPASS -gt 0 ]; then
        log_error "Batch mode interoperability tests failed"
        exit 1
    fi

    exit 0
}

main "$@"
