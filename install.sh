#!/usr/bin/env bash
# OpenShield installer
#
#   curl -fsSL https://raw.githubusercontent.com/Blackshield-Company/openshield/main/install.sh | bash
#
# Downloads the prebuilt release binary for your OS/arch from GitHub Releases,
# verifies its SHA-256 checksum, and installs it to $BIN_DIR. If no prebuilt
# binary is available, falls back to `cargo install --git` (`--features gateways`
# only for latest and tags newer than v1.2.2, the last release with gateways as
# default features).
#
# Environment overrides:
#   OPENSHIELD_VERSION  release tag to install (default: latest), e.g. v1.1.0 or 1.1.0
#   BIN_DIR             install directory (default: ~/.local/bin)
#   OPENSHIELD_FROM_SOURCE=1  skip the binary download, build with cargo
#   OPENSHIELD_SKIP_CHECKSUM=1  install even when the .sha256 file or a sha256
#                       tool is missing (NOT recommended; a mismatch always fails)
#   DRY_RUN=1           print what would happen without downloading/installing
#
# A source build of "latest" builds the latest release tag (looked up from the
# GitHub API), not the main branch; if the lookup fails it says so loudly.
set -euo pipefail

OWNER_REPO="Blackshield-Company/openshield"
REPO_URL="https://github.com/${OWNER_REPO}"
VERSION="${OPENSHIELD_VERSION:-latest}"
BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"
DRY_RUN="${DRY_RUN:-0}"
# Release tags start with a v: `1.3.0` means v1.3.0.
case "$VERSION" in
    [0-9]*) VERSION="v${VERSION}" ;;
esac

say() { printf '%s\n' "$*"; }
err() { printf 'error: %s\n' "$*" >&2; }
run() {
    if [ "$DRY_RUN" = "1" ]; then
        say "[dry-run] $*"
    else
        "$@"
    fi
}

# Map uname output to a Rust target triple (matches release asset names).
detect_target() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$arch" in
        x86_64 | amd64) arch="x86_64" ;;
        aarch64 | arm64) arch="aarch64" ;;
        *) err "unsupported architecture: $arch"; return 1 ;;
    esac
    case "$os" in
        Linux) echo "${arch}-unknown-linux-gnu" ;;
        Darwin) echo "${arch}-apple-darwin" ;;
        MINGW* | MSYS* | CYGWIN*)
            if [ "$arch" = "x86_64" ]; then
                echo "x86_64-pc-windows-msvc"
            else
                err "unsupported Windows architecture: $arch"; return 1
            fi
            ;;
        *) err "unsupported OS: $os"; return 1 ;;
    esac
}

download() { # url dest
    if command -v curl > /dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
    elif command -v wget > /dev/null 2>&1; then
        wget -qO "$2" "$1"
    else
        err "need curl or wget"; return 1
    fi
}

sha256_of() {
    if command -v sha256sum > /dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum > /dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo ""
    fi
}

release_base_url() {
    if [ "$VERSION" = "latest" ]; then
        echo "${REPO_URL}/releases/latest/download"
    else
        echo "${REPO_URL}/releases/download/${VERSION}"
    fi
}

install_binary() {
    local target="$1" ext archive base tmp exe
    case "$target" in
        *windows*) ext="zip"; exe="openshield.exe" ;;
        *) ext="tar.gz"; exe="openshield" ;;
    esac
    archive="openshield-${target}.${ext}"
    base="$(release_base_url)"
    say "Downloading ${base}/${archive}"
    if [ "$DRY_RUN" = "1" ]; then
        say "[dry-run] verify ${archive}.sha256, extract ${exe} -> ${BIN_DIR}/${exe}"
        return 0
    fi

    tmp="$(mktemp -d)"
    # shellcheck disable=SC2064
    trap "rm -rf '$tmp'" EXIT
    if ! download "${base}/${archive}" "${tmp}/${archive}"; then
        err "no prebuilt binary at ${base}/${archive}"
        return 1
    fi
    verify_checksum "${base}/${archive}.sha256" "${tmp}/${archive}" || exit 1

    case "$ext" in
        zip) unzip -q "${tmp}/${archive}" -d "${tmp}/x" ;;
        *) mkdir -p "${tmp}/x" && tar -xzf "${tmp}/${archive}" -C "${tmp}/x" ;;
    esac
    local found
    found="$(find "${tmp}/x" -type f -name "$exe" | head -n 1)"
    if [ -z "$found" ]; then
        err "${exe} not found in ${archive}"
        exit 1
    fi
    chmod 0755 "$found"
    if ! "$found" --version > /dev/null; then
        err "the downloaded ${exe} does not start on this system (see above); nothing was installed"
        err "(Linux builds need glibc 2.35 or newer and libssl.so.3; OPENSHIELD_FROM_SOURCE=1 builds one here;"
        err "if ${tmp} does not allow programs to run, set TMPDIR to a directory that does)"
        exit 1
    fi
    # `set -e` is off in here (the caller tests our status), so check each step.
    if ! mkdir -p "$BIN_DIR" || ! place_binary "$found" "${BIN_DIR}/${exe}"; then
        err "could not write ${BIN_DIR}/${exe}"
        exit 1
    fi
    say "Installed ${BIN_DIR}/${exe}"
}

# Put the new binary beside the old one, then rename it over: a full disk or a
# running openshield must not leave half a file or none.
place_binary() { # from to
    local fresh="${2}.new.$$"
    if cp "$1" "$fresh" && chmod 0755 "$fresh" && mv -f "$fresh" "$2"; then
        return 0
    fi
    rm -f "$fresh"
    return 1
}

# Verify archive against the published .sha256. Fails closed: a missing
# checksum file or sha256 tool aborts unless OPENSHIELD_SKIP_CHECKSUM=1, and a
# mismatch always aborts.
verify_checksum() { # sha256-url archive-path
    local sum_file expected actual
    sum_file="${2}.sha256"
    if ! download "$1" "$sum_file"; then
        if [ "${OPENSHIELD_SKIP_CHECKSUM:-0}" = "1" ]; then
            say "warning: checksum file not found; installing unverified (OPENSHIELD_SKIP_CHECKSUM=1)"
            return 0
        fi
        err "checksum file not found at $1; refusing to install an unverified binary"
        err "(set OPENSHIELD_SKIP_CHECKSUM=1 to override, or OPENSHIELD_FROM_SOURCE=1 to build)"
        return 1
    fi
    expected="$(awk '{print $1}' "$sum_file")"
    actual="$(sha256_of "$2")"
    if [ -z "$actual" ]; then
        if [ "${OPENSHIELD_SKIP_CHECKSUM:-0}" = "1" ]; then
            say "warning: no sha256 tool found; installing unverified (OPENSHIELD_SKIP_CHECKSUM=1)"
            return 0
        fi
        err "no sha256 tool (sha256sum or shasum) found; refusing to install an unverified binary"
        return 1
    fi
    if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
        err "checksum mismatch for $(basename "$2"): expected ${expected:-<empty>}, got ${actual}"
        return 1
    fi
    say "Checksum OK (${actual})"
}

# Tag of the latest GitHub release, or empty when it cannot be looked up.
latest_release_tag() {
    local json
    if command -v curl > /dev/null 2>&1; then
        json="$(curl -fsSL --proto '=https' --tlsv1.2 "https://api.github.com/repos/${OWNER_REPO}/releases/latest" 2> /dev/null)" || return 0
    elif command -v wget > /dev/null 2>&1; then
        json="$(wget -qO- "https://api.github.com/repos/${OWNER_REPO}/releases/latest" 2> /dev/null)" || return 0
    else
        return 0
    fi
    printf '%s\n' "$json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1
}

version_gt() {
    local a b a_major a_minor a_patch b_major b_minor b_patch
    a="${1#v}"
    b="${2#v}"
    a="${a%%[-+]*}"
    b="${b%%[-+]*}"
    # A name such as `main` is no number; git will say whether it is a tag.
    case "$a$b" in
        *[!0-9.]*) return 1 ;;
    esac
    IFS=. read -r a_major a_minor a_patch <<< "$a"
    IFS=. read -r b_major b_minor b_patch <<< "$b"
    a_major=$((10#${a_major:-0}))
    a_minor=$((10#${a_minor:-0}))
    a_patch=$((10#${a_patch:-0}))
    b_major=$((10#${b_major:-0}))
    b_minor=$((10#${b_minor:-0}))
    b_patch=$((10#${b_patch:-0}))
    if ((a_major != b_major)); then
        ((a_major > b_major))
    elif ((a_minor != b_minor)); then
        ((a_minor > b_minor))
    else
        ((a_patch > b_patch))
    fi
}

install_from_source() {
    say "Building from source with cargo (this can take a while)..."
    if ! command -v cargo > /dev/null 2>&1; then
        err "cargo not found. Install Rust from https://rustup.rs and re-run this script."
        exit 1
    fi
    # --force: cargo refuses to replace a binary it did not install itself.
    local args=(install --git "${REPO_URL}.git" --locked --force)
    local tag="$VERSION"
    if [ "$tag" = "latest" ]; then
        tag="$(latest_release_tag)"
        if [ -z "$tag" ]; then
            say "warning: could not look up the latest release tag; building the main branch (unreleased code)"
            tag="latest"
        else
            say "Latest release: ${tag}"
        fi
    fi
    if [ "$tag" = "latest" ] || version_gt "$tag" "v1.2.2"; then
        args+=(--features gateways)
    fi
    args+=(--root "$(dirname "$BIN_DIR")" openshield)
    if [ "$tag" != "latest" ]; then
        args+=(--tag "$tag")
    fi
    run cargo "${args[@]}"
    if [ "$(dirname "$BIN_DIR")/bin" != "$BIN_DIR" ] && [ "$DRY_RUN" != "1" ]; then
        mkdir -p "$BIN_DIR"
        mv "$(dirname "$BIN_DIR")/bin/openshield" "$BIN_DIR/"
    fi
}

main() {
    say "OpenShield installer (${OWNER_REPO}, version: ${VERSION})"
    local target=""
    if [ "${OPENSHIELD_FROM_SOURCE:-0}" != "1" ]; then
        target="$(detect_target)" || target=""
    fi
    if [ -n "$target" ]; then
        say "Detected target: ${target}"
        if ! install_binary "$target"; then
            say "Falling back to building from source."
            install_from_source
        fi
    else
        install_from_source
    fi

    case ":$PATH:" in
        *":$BIN_DIR:"*) ;;
        *) say "Note: ${BIN_DIR} is not on your PATH. Add it with:"
           say "  export PATH=\"${BIN_DIR}:\$PATH\"" ;;
    esac
    say "Done. Run 'openshield setup' to configure a provider, then 'openshield'."
}

# Tests source this file with OPENSHIELD_INSTALL_NO_MAIN=1 to reach the helpers.
if [ "${OPENSHIELD_INSTALL_NO_MAIN:-0}" != "1" ]; then
    main "$@"
fi
