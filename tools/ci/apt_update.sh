#!/usr/bin/env bash
# Refresh the APT indexes without letting an unrelated third-party repository
# fail the job.
#
# WHY THIS EXISTS
#
# The GitHub runner image ships source lists for repositories this project has
# no interest in - Google Chrome, Microsoft, and whatever a future image adds.
# When one of them republishes its Release between the Release fetch and the
# index fetch, `apt-get update` reports:
#
#     Err:24 https://dl.google.com/linux/chrome-stable/deb stable/main amd64 Packages
#       Hash Sum mismatch
#     ...
#     E: Failed to fetch https://dl.google.com/.../Packages.gz  Hash Sum mismatch
#     E: Some index files failed to download. They have been ignored, or old ones used instead.
#
# and exits 100. Measured on run 34376473178 (2026-09-09), where it failed
# `Linux musl (stable)` and `Linux musl (nightly)` at the "Install musl
# toolchain" step - before a single line of this project was compiled - on a
# pull request whose entire diff was doc comments.
#
# When one of them refuses the fetch of its InRelease instead, apt skips that
# repository - it fetches none of its indexes - and prints no summary:
#
#     Err:6 https://packages.microsoft.com/ubuntu/26.04/prod resolute InRelease
#       403  Forbidden [IP: 13.107.246.70 443]
#     ...
#     E: Failed to fetch https://packages.microsoft.com/.../dists/resolute/InRelease  403  Forbidden [IP: 13.107.246.70 443]
#     E: The repository 'https://packages.microsoft.com/ubuntu/26.04/prod resolute InRelease' is no longer signed.
#
# and exits 100 as well. Measured on run 50674622589 (2026-12-20), where it
# failed `interop with upstream rsync` on master about 30 seconds after two
# other jobs of the same run had fetched that same file.
#
# THE CONTRACT
#
# `apt-get update` is a best-effort index refresh; `apt-get install` is the
# gate. That split is apt's own: the summary line above says the failed indexes
# were IGNORED and the cached ones used, and the Ubuntu archive indexes this
# project actually needs fetched successfully in the same run. If the package a
# caller wants is genuinely unresolvable, its `apt-get install` says so by name
# and fails there, which is a better diagnostic than exit 100 from a repository
# nobody asked for.
#
# So: exit 0 when every error apt reported is a per-URL index fetch covered by
# its own "they have been ignored" summary, or belongs to a repository apt
# skipped because the fetch of that repository's own InRelease failed, and emit
# a warning naming the URLs so the degradation is visible rather than silent.
# Exit non-zero - unchanged - for anything else, including a lock conflict, a
# broken sources.list, a failure apt gives no reason for, or a "no longer
# signed" repository whose InRelease apt did not report as a failed fetch.
#
# This is not a retry. A retry would paper over a genuine outage and cost a
# minute doing it; this reclassifies two specific failures in which apt names
# what it could not refresh, and leaves every other one fatal.
set -uo pipefail

readonly IGNORED_SUMMARY='Some index files failed to download. They have been ignored, or old ones used instead.'
readonly APT_ETC="${APT_ETC:-/etc/apt}"
readonly MIRROR_TIMEOUT_SECONDS=30

# The runner image lists its Ubuntu sources as mirror+file:apt-mirrors.txt: the
# Azure geographic mirror first, then https://archive.ubuntu.com. apt moves to
# the next mirror when one fails, so neither host is a single point of failure.
# Pinning every source to one archive host removed that failover, and on
# 2026-10-06/07 port 80 of archive.ubuntu.com refused connections often enough
# to fail 134 CI jobs while jobs on the image's own list fell through to the
# https archive and passed. The sources are therefore left as shipped.
#
# What the failover cannot catch is a mirror that accepts the connection and
# then stops sending: on 2026-09-30 the Azure mirror stalled three PR jobs in
# this step until the 45 minute job timeout (#8073, #8074, #8078). apt's own
# per-connection timeout turns that stall into a failure of that mirror, which
# the mirror list then routes around. It bounds a wait; it adds no retry.
bound_mirror_waits() {
    printf 'Acquire::http::Timeout "%s";\nAcquire::https::Timeout "%s";\n' \
        "$MIRROR_TIMEOUT_SECONDS" "$MIRROR_TIMEOUT_SECONDS" \
        | sudo tee "$APT_ETC/apt.conf.d/99-ci-mirror-timeout" >/dev/null
}

bound_mirror_waits || { printf '::error::could not write the APT mirror timeout to %s\n' "$APT_ETC/apt.conf.d"; exit 1; }

output=$(sudo apt-get update 2>&1) && status=0 || status=$?
printf '%s\n' "$output"

if [ "$status" -eq 0 ]; then
    exit 0
fi

errors=$(grep '^E: ' <<<"$output")
failed_urls=$(awk '/^E: Failed to fetch / { print $5 }' <<<"$errors")
has_summary=false
grep -qxF "E: $IGNORED_SUMMARY" <<<"$errors" && has_summary=true

# Prints the InRelease URL of the repository a "no longer signed" line names,
# and nothing for any other line. apt describes the repository as
# 'URI SUITE InRelease' and fetches that file from URI/dists/SUITE/InRelease.
release_url() {
    local described uri suite
    case "$1" in
        "E: The repository '"*" InRelease' is no longer signed.") ;;
        *) return ;;
    esac
    described=${1#*\'}
    read -r uri suite _ <<<"${described%\'*}"
    printf '%s/dists/%s/InRelease\n' "$uri" "$suite"
}

# The repositories apt skipped, by InRelease URL. Only the failed fetch of that
# same file shows the "no longer signed" line came from an outage of that one
# repository; without it the cause is unknown and the line stays fatal.
skipped_urls=$(
    while IFS= read -r line; do
        url=$(release_url "$line")
        [ -n "$url" ] && grep -xF "$url" <<<"$failed_urls"
    done <<<"$errors"
)

# apt did not declare the failure recoverable, so it is not.
if ! "$has_summary" && [ -z "$skipped_urls" ]; then
    printf '::error::apt-get update failed (exit %s); apt did not report the failure as ignorable\n' "$status"
    exit "$status"
fi

# The summary covers index downloads, and a skipped repository covers its own
# two lines. Any other error - a lock, a malformed source, a missing key - rides
# in on the same exit code and must still be fatal, so it is matched out
# explicitly rather than assumed absent.
unexplained=''
while IFS= read -r line; do
    case "$line" in
        "E: $IGNORED_SUMMARY")
            continue ;;
        "E: Failed to fetch "*)
            "$has_summary" && continue
            url=$(awk '{ print $5 }' <<<"$line") ;;
        *)
            url=$(release_url "$line") ;;
    esac
    if [ -z "$url" ] || ! grep -qxF "$url" <<<"$skipped_urls"; then
        unexplained+="$line"$'\n'
    fi
done <<<"$errors"
if [ -n "$unexplained" ]; then
    printf '::error::apt-get update reported errors beyond the ignored index downloads:\n%s' "$unexplained"
    exit "$status"
fi

printf '::warning::apt-get update ignored %s unreachable index file(s); the install step remains the gate: %s\n' \
    "$(grep -c . <<<"$failed_urls")" "$(tr '\n' ' ' <<<"$failed_urls")"
exit 0
