#!/usr/bin/env bash
# Print the APT packages a Linux CI job needs to build oc-rsync and upstream
# rsync, followed by any extra packages named on the command line, as one
# space-separated line with duplicates removed.
#
# The base list used to be copied into eleven workflow steps; the copies drifted
# (some gained acl or the compression headers, some did not), so a job could
# build an upstream oracle without a library its neighbour linked. Callers now
# name only their extras:
#
#     bash tools/ci/apt_build_deps.sh libzstd-dev liblz4-dev
#
# Consumers: .github/actions/apt-packages and .github/actions/ci-setup-linux.
set -euo pipefail

base=(
    # Toolchain for the upstream autoconf build (run_interop.sh build-only).
    build-essential pkg-config autoconf automake libtool curl
    # Libraries both builds link: zlib, POSIX ACLs, xattrs, IDN host names.
    zlib1g-dev libacl1-dev libattr1-dev libidn2-dev
)

out=" "
for arg in "${base[@]}" "$@"; do
    # Accept a single space-separated argument as well as separate words.
    for pkg in $arg; do
        [[ "$out" == *" $pkg "* ]] || out+="$pkg "
    done
done
out="${out# }"
printf '%s\n' "${out% }"
