#!/usr/bin/env bash
# Install musl-native static libacl and libattr into a musl sysroot from
# Alpine packages, for the musl CI jobs and the release cross images alike.
#
# DIGESTS (sha256sum format) is the only package list: each entry is a path
# under https://dl-cdn.alpinelinux.org/alpine/ with its digest, and the arch
# is the path component before the file name. Every package of ARCH is
# downloaded once (a CDN outage fails with curl's error, no retry) and all of
# them are checked against their digests before anything is unpacked.
# PREFIX is the cross sysroot (/usr/local/ARCH-linux-musl), which
# crates/metadata/build.rs adds to the link search path for musl targets.
#
# Usage: install_musl_libacl.sh ARCH DIGESTS PREFIX
set -euo pipefail

usage='usage: install_musl_libacl.sh {x86_64|aarch64} DIGESTS PREFIX'
arch=${1:?${usage}}
digests=${2:?${usage}}
prefix=${3:?${usage}}
mirror='https://dl-cdn.alpinelinux.org/alpine'

case "${arch}" in
  x86_64 | aarch64) ;;
  *)
    printf '::error::unsupported arch %s; %s\n' "${arch}" "${usage}" >&2
    exit 1
    ;;
esac

work=$(mktemp -d)
awk -v a="${arch}" '{ n = split($2, p, "/"); if (n >= 2 && p[n - 1] == a) print }' \
  "${digests}" > "${work}/expected.sha256"
if [ ! -s "${work}/expected.sha256" ]; then
  printf '::error::no %s packages listed in %s\n' "${arch}" "${digests}" >&2
  exit 1
fi

mkdir -p "${work}/root" "${prefix}/lib" "${prefix}/include"
while read -r _ path; do
  mkdir -p "${work}/packages/${path%/*}"
  curl --fail --silent --show-error --location --max-time 120 \
    --output "${work}/packages/${path}" "${mirror}/${path}"
done < "${work}/expected.sha256"

if ! (cd "${work}/packages" && sha256sum --check --strict "${work}/expected.sha256"); then
  printf '::error::Alpine package digests do not match %s\n' "${digests}" >&2
  exit 1
fi

while read -r _ path; do
  # APK files are gzip-compressed tar streams whose signature members GNU tar
  # warns about; the payload extracts as a normal tree.
  tar -xzf "${work}/packages/${path}" -C "${work}/root" --warning=no-unknown-keyword
done < "${work}/expected.sha256"

cp -R "${work}/root/usr/include/." "${prefix}/include/"
cp "${work}"/root/usr/lib/*.a "${prefix}/lib/"

for lib in libacl.a libattr.a; do
  if [ ! -f "${prefix}/lib/${lib}" ]; then
    printf '::error::%s missing after unpacking the %s packages\n' "${lib}" "${arch}" >&2
    exit 1
  fi
done
printf 'musl libacl and libattr (%s) installed under %s\n' "${arch}" "${prefix}"
