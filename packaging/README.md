# OpenShield packaging drafts

Drafts only. Nothing in this directory has been published. The systemd unit in `systemd/` is described in [docs/channels.md](../docs/channels.md).

- Version: 1.2.2
- License: Apache-2.0
- Repository: https://github.com/Blackshield-Company/openshield
- Maintainer: synthalorian <212206047+synthalorian@users.noreply.github.com>
- Release asset: `openshield-<target>.tar.gz` extracts to `openshield-<target>/` containing `openshield`, `LICENSE`, `README.md`, and `CHANGELOG.md`
- Tag archive: https://github.com/Blackshield-Company/openshield/archive/refs/tags/v1.2.2.tar.gz

## What each draft is

| Path | What it is |
| --- | --- |
| `aur/openshield-bin/` | AUR binary package. Installs from `$srcdir/openshield-$CARCH-unknown-linux-gnu/` (`CARCH` `x86_64`/`aarch64` maps to that Rust triple) to `/usr/bin/openshield`, plus `LICENSE` and `README.md` from the tarball. `provides`/`conflicts` `openshield`. `depends=(gcc-libs glibc)`. Per-arch `source_*` and `sha256sums_*` only. |
| `aur/openshield/` | AUR source package. Builds the v1.2.2 tag archive with cargo. No extra `--features` (gateways are default in 1.2.2). Installs the binary, `LICENSE`, and `README.md`. Conflicts with `openshield-bin`. `options=(!lto)` because the crate already sets release LTO and makepkg LTO breaks the bundled sqlite build. |
| `homebrew/openshield.rb` | Formula for the `Blackshield-Company/homebrew-tap` tap (`brew tap Blackshield-Company/tap`). Prebuilt release tarballs for macOS arm/intel and Linux arm/intel. `bin.install "openshield"` is enough: brew strips the single top-level dir. `prefix.install` also ships `LICENSE` and `README.md`. |

The tag archive unpacks to `openshield-1.2.2` (GitHub strips a leading `v`). The source `PKGBUILD` `cd`s there. The release tarball is different: it unpacks to `openshield-<target>/`.

## crates.io

`cargo publish` does not work at the moment. The `openshield` crate depends on three crates of this workspace (`crates/openshield-sdk`, `extensions/replay`, `extensions/eval`) by path only, and those are marked `publish = false`. `cargo package` stops with "dependency `openshield-eval` does not specify a version". To publish, the three crates have to be published first and named with a version in the root `Cargo.toml`.

`Cargo.toml` `exclude` drops `*.whl`, `docs/`, `packaging/`, and `.github/`. `assets/sprites/` must stay in: `src/tui/sprites.rs` embeds `blackshield-mercenary.ans` with `include_str!`. `build.rs` only calls `git`; outside a git checkout it falls back to `unknown`.

## Validate

Do this before any publish. These commands are not part of creating the drafts.

AUR (each package directory):

```bash
namcap PKGBUILD
makepkg --printsrcinfo > .SRCINFO
namcap PKGBUILD .SRCINFO
```

`makepkg --printsrcinfo` is the source of truth for `.SRCINFO`. The copies here match the `PKGBUILD`s by hand; regenerate them so field order matches the local makepkg.

A full build (downloads sources, runs cargo) is `makepkg -f` in `aur/openshield` or `makepkg -f` in `aur/openshield-bin`. Not required to review the drafts.

Homebrew, from a checkout of this repo or after copying the formula into the tap:

```bash
brew audit --new --formula packaging/homebrew/openshield.rb
```

`brew style` may also want the frozen-string comment (already present). A custom tap may still warn that the formula ships a prebuilt binary; that is intentional and is not a homebrew-core submission.

`namcap` on a built package may report extra shared libraries. Update `depends=` from that output; do not guess.

## After a release

These files follow the last release, not `Cargo.toml`: they hold checksums of published files, so they can only be changed once the release is public. Do it as part of each release. For 2.0.0, once `https://github.com/Blackshield-Company/openshield/releases/tag/v2.0.0` is published:

1. Fetch the checksums. `SHA256SUMS` covers the release tarballs; the tag archive has to be hashed:

   ```bash
   V=2.0.0
   R=https://github.com/Blackshield-Company/openshield
   curl -fsSL "$R/releases/download/v$V/SHA256SUMS"
   curl -fsSL "$R/archive/refs/tags/v$V.tar.gz" | sha256sum
   ```

2. `aur/openshield-bin/PKGBUILD`: set `pkgver=2.0.0` and `pkgrel=1`, and both `sha256sums_*` (the two `unknown-linux-gnu` tarballs). Set `depends=(gcc-libs glibc openssl)`: the binary links `libssl.so.3`.
3. `aur/openshield/PKGBUILD`: set `pkgver=2.0.0` and `pkgrel=1`, and `sha256sums` (the tag archive). The gateways are no longer default features, so also set:

   ```bash
   depends=(gcc-libs glibc openssl)
   makedepends=(cargo pkgconf)
   # build()
   cargo build --frozen --release --features gateways
   # check()
   cargo test --frozen --features gateways
   ```

4. In each AUR directory, run `makepkg --printsrcinfo > .SRCINFO`. (`updpkgsums` can fill in the sums instead of steps 1 to 3; compare them with `SHA256SUMS`.)
5. `homebrew/openshield.rb`: set `version "2.0.0"`, `v2.0.0` in the four URLs, and the four `sha256` lines (two `apple-darwin`, two `unknown-linux-gnu` tarballs). The Linux builds need OpenSSL 3: add `depends_on "openssl@3"` inside `on_linux`.
6. This file: the version and the tag archive in the list at the top, `v1.2.2` and `openshield-1.2.2` below it, and the notes on features and `depends` in the table.
7. Run the validate commands above, then check that no old version is left:

   ```bash
   grep -rn '1\.2\.2' packaging/
   ```

## Publishing requires synth's approval: AUR account push, tap repo creation, crates.io publish

Do not push to the AUR, create `Blackshield-Company/homebrew-tap`, or run `cargo publish` without synth's approval.

The crates.io name `openshield` was unclaimed as of 2026-10-14. Re-check `cargo search openshield` (or the crates.io page) immediately before any publish; the name can be taken in the meantime.
