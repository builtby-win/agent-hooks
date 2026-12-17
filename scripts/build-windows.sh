#!/usr/bin/env bash
# Cross-build the Windows release zips from macOS or Linux (no Windows machine, no CI).
#
#   scripts/build-windows.sh [target...]     default: x86_64 and aarch64 pc-windows-msvc
#
# Uses cargo-xwin, which downloads the MSVC CRT + Windows SDK once into its cache
# (a few GB, slow the first time). Needs: cargo-xwin, clang, zip, a sha256 tool.
#
# Output: dist/win/agent-hooks-<target>/agent-hooks-<target>.zip + .sha256, each zip holding
# agent-hooks-<target>/{agent-hooks.exe,README.md,LICENSE-*}. These names are the contract
# install.ps1 relies on; release-local.sh uploads dist/win/*/agent-hooks-* as they are.
set -euo pipefail

cd "$(dirname "$0")/.."

BIN=agent-hooks
PACKAGE=agent-hooks-cli
TARGETS=(x86_64-pc-windows-msvc aarch64-pc-windows-msvc)
[ $# -gt 0 ] && TARGETS=("$@")

for tool in cargo cargo-xwin clang zip; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool (cargo install cargo-xwin; install clang and zip)" >&2; exit 1; }
done
if command -v sha256sum >/dev/null; then sha256() { sha256sum "$@"; }; else sha256() { shasum -a 256 "$@"; }; fi

# rust-toolchain pins from the caller's environment must not override ours.
unset RUSTUP_TOOLCHAIN
installed=$(rustup target list --installed)
for t in "${TARGETS[@]}"; do
  grep -qx "$t" <<<"$installed" || { echo "missing rust target: rustup target add $t" >&2; exit 1; }
done

target_dir=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

rm -rf dist/win
mkdir -p dist/win

for t in "${TARGETS[@]}"; do
  cargo xwin build --release --locked -p "$PACKAGE" --target "$t"

  exe="$target_dir/$t/release/$BIN.exe"
  # libmagic says "ARM64", some `file` builds say "Aarch64".
  want=$([ "${t%%-*}" = aarch64 ] && echo '(Aarch64|ARM64)' || echo 'x86-64')
  [[ $(file "$exe") =~ PE32\+\ executable.*$want ]] || { echo "$exe is not a Windows ${t%%-*} binary" >&2; exit 1; }
  # The version is embedded as a plain string (clap); this catches a stale target dir.
  grep -aq "$version" "$exe" || { echo "$exe does not contain version $version" >&2; exit 1; }

  name="$BIN-$t"
  out="dist/win/$name"
  stage="$out/$name"
  mkdir -p "$stage"
  cp "$exe" "$stage/$BIN.exe"
  cp README.md LICENSE-MIT LICENSE-APACHE "$stage/"
  (cd "$out" && zip -q -r "$name.zip" "$name" && sha256 "$name.zip" > "$name.zip.sha256")
  rm -rf "$stage"
done

echo "built Windows $version:"
ls dist/win/*/*.zip
