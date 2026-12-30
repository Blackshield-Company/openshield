#!/usr/bin/env bash
# install.sh must not say "Installed" when nothing was, nor replace a working
# binary with one that cannot start (no network).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
installer="${here}/../../install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail=0
check() { # name expected actual
    if [ "$2" != "$3" ]; then
        echo "FAIL: $1 (expected '$2', got '$3')"
        fail=1
    else
        echo "ok: $1"
    fi
}

# An archive holding an `openshield` with the given script as its content.
pack() { # name script
    mkdir -p "${work}/$1"
    printf '%s\n' "$2" > "${work}/$1/openshield"
    tar -czf "${work}/$1.tar.gz" -C "${work}/$1" openshield
}
pack works '#!/bin/sh
echo new'
pack broken '#!/nonexistent/interpreter'

# main() with that archive in place of the download.
install_from() { # archive bin-dir
    (
        export BIN_DIR="$2"
        # shellcheck source=/dev/null
        OPENSHIELD_INSTALL_NO_MAIN=1 source "$installer"
        # shellcheck disable=SC2317,SC2329
        detect_target() { echo x86_64-unknown-linux-gnu; }
        # shellcheck disable=SC2317,SC2329
        download() { cp "$packed" "$2"; }
        # shellcheck disable=SC2317,SC2329
        verify_checksum() { return 0; }
        # Never build for real, whatever goes wrong above.
        # shellcheck disable=SC2317,SC2329
        install_from_source() { exit 99; }
        packed="${work}/$1.tar.gz"
        main
    ) > "${work}/out" 2>&1
}

status=0
install_from works "${work}/bin" || status=$?
check "a good archive installs" 0 "$status"
check "the installed binary runs" new "$("${work}/bin/openshield")"
check "nothing else is left in the directory" openshield "$(ls "${work}/bin")"

printf '#!/bin/sh\necho old\n' > "${work}/bin/openshield"
status=0
install_from broken "${work}/bin" || status=$?
check "a binary that cannot start fails" 1 "$status"
check "the working one is kept" old "$("${work}/bin/openshield")"

# A file where a directory has to be: not writable for root either.
: > "${work}/file"
status=0
install_from works "${work}/file/bin" || status=$?
check "an unwritable directory fails" 1 "$status"
check "and does not claim success" "" "$(grep -E '^(Installed|Done)' "${work}/out" || true)"

plan() { # version
    OPENSHIELD_VERSION="$1" OPENSHIELD_FROM_SOURCE=1 DRY_RUN=1 bash "$installer" | grep 'dry-run'
}
# The plan is only printed when cargo is there.
if command -v cargo > /dev/null 2>&1; then
    check "a version without the v gets one" 1 "$(plan 1.3.0 | grep -c -- '--tag v1.3.0')"
    check "a source build replaces an installed binary" 1 "$(plan v1.3.0 | grep -c -- '--force')"
    check "a version that is no number does not crash" 1 "$(plan main | grep -c -- '--tag main')"
fi

exit "$fail"
