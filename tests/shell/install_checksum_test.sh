#!/usr/bin/env bash
# Regression tests for install.sh checksum handling (no network).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
installer="${here}/../../install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# shellcheck source=/dev/null
OPENSHIELD_INSTALL_NO_MAIN=1 source "$installer"
set +e

fail=0
check() { # name expected-status actual-status
    if [ "$2" != "$3" ]; then
        echo "FAIL: $1 (expected $2, got $3)"
        fail=1
    else
        echo "ok: $1"
    fi
}

printf 'binary' > "${work}/a.tar.gz"
good="$(if command -v sha256sum > /dev/null 2>&1; then sha256sum "${work}/a.tar.gz"; else shasum -a 256 "${work}/a.tar.gz"; fi | awk '{print $1}')"

# Stub download: copies a prepared checksum file, or fails when absent.
# shellcheck disable=SC2317,SC2329
download() { [ -f "${work}/published.sha256" ] && cp "${work}/published.sha256" "$2"; }

rm -f "${work}/published.sha256"
verify_checksum "https://x/a.tar.gz.sha256" "${work}/a.tar.gz" > /dev/null 2>&1
check "missing checksum file fails closed" 1 $?

OPENSHIELD_SKIP_CHECKSUM=1 verify_checksum "https://x/a.tar.gz.sha256" "${work}/a.tar.gz" > /dev/null 2>&1
check "missing checksum file with explicit override" 0 $?

printf '%s  a.tar.gz\n' "deadbeef" > "${work}/published.sha256"
OPENSHIELD_SKIP_CHECKSUM=1 verify_checksum "https://x/a.tar.gz.sha256" "${work}/a.tar.gz" > /dev/null 2>&1
check "mismatch fails even with override" 1 $?

printf '%s  a.tar.gz\n' "$good" > "${work}/published.sha256"
verify_checksum "https://x/a.tar.gz.sha256" "${work}/a.tar.gz" > /dev/null 2>&1
check "matching checksum passes" 0 $?

# shellcheck disable=SC2317,SC2329
sha256_of() { echo ""; }
verify_checksum "https://x/a.tar.gz.sha256" "${work}/a.tar.gz" > /dev/null 2>&1
check "no sha256 tool fails closed" 1 $?

exit "$fail"
