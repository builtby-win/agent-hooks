#!/usr/bin/env bash
# Build every release asset on this Mac and publish one complete release.
#
#   scripts/release-local.sh [--tag vX.Y.Z] [--no-upload]
#
# Builds, always, in this order:
#   aarch64-apple-darwin, x86_64-apple-darwin      native cargo
#   universal-apple-darwin                         lipo of the two above
#   x86_64/aarch64-unknown-linux-musl              cargo-zigbuild (static, any distro)
#   x86_64/aarch64-pc-windows-msvc                 scripts/build-windows.sh (cargo-xwin, no CI)
#
# After publishing it also has the Windows VM host build the tag and refresh the VM's
# shared folder (scripts/release-windows-remote.sh); --no-windows-host skips that.
#
# Output: dist/agent-hooks-<target>.tar.gz + .sha256 (gitignored), each holding
# agent-hooks-<target>/{agent-hooks,README.md,LICENSE-*}. These names are the
# contract install.sh, install.ps1 and the npm/PyPI packers rely on.
set -euo pipefail

cd "$(dirname "$0")/.."

BIN=agent-hooks
PACKAGE=agent-hooks-cli
MAC_TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
LINUX_TARGETS=(x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
WINDOWS_TARGETS=(x86_64-pc-windows-msvc aarch64-pc-windows-msvc)
UNIVERSAL=universal-apple-darwin

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tag="v$version"
upload=1
windows_host=1
while [ $# -gt 0 ]; do
  case "$1" in
    --tag) tag="$2"; shift 2 ;;
    --no-upload) upload=0; shift ;;
    --no-windows-host) windows_host=0; shift ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
want="${tag#v}"
[ "$want" = "$version" ] || { echo "tag $tag does not match Cargo.toml version $version" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || { echo "run this on macOS (lipo + native macOS builds)" >&2; exit 1; }
for tool in cargo cargo-zigbuild cargo-xwin zig lipo shasum file zip clang; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool (brew install zig llvm; cargo install cargo-zigbuild cargo-xwin)" >&2; exit 1; }
done
installed=$(rustup target list --installed)
for t in "${MAC_TARGETS[@]}" "${LINUX_TARGETS[@]}" "${WINDOWS_TARGETS[@]}"; do
  grep -qx "$t" <<<"$installed" || { echo "missing rust target: rustup target add $t" >&2; exit 1; }
done
if [ "$upload" = 1 ]; then
  command -v gh >/dev/null || { echo "missing tool: gh" >&2; exit 1; }
  # Published binaries must come from exactly the tagged commit.
  sha=$(git rev-parse "$tag^{commit}" 2>/dev/null) || { echo "no local tag $tag" >&2; exit 1; }
  [ -z "$(git status --porcelain)" ] || { echo "working tree is dirty; commit or stash first" >&2; exit 1; }
  [ "$(git rev-parse HEAD)" = "$sha" ] || { echo "HEAD is not at $tag ($sha); check out the tag's commit" >&2; exit 1; }
  # Never let `gh release create` mint the tag from the default branch; the
  # origin tag must resolve to the same commit as the local one.
  remote=$(git ls-remote origin "refs/tags/$tag" "refs/tags/$tag^{}" | awk 'END{print $1}')
  [ -n "$remote" ] || { echo "tag $tag is not on origin; push it first" >&2; exit 1; }
  [ "$remote" = "$sha" ] || { echo "origin $tag ($remote) differs from local $tag ($sha)" >&2; exit 1; }
fi

target_dir=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')

rm -rf dist
mkdir dist

for t in "${MAC_TARGETS[@]}"; do
  cargo build --release --locked -p "$PACKAGE" --target "$t"
done
for t in "${LINUX_TARGETS[@]}"; do
  cargo zigbuild --release --locked -p "$PACKAGE" --target "$t"
done

# Universal binary: one file a Mac app can drop into Contents/Helpers.
mkdir -p "$target_dir/$UNIVERSAL/release"
lipo -create -output "$target_dir/$UNIVERSAL/release/$BIN" \
  "$target_dir/aarch64-apple-darwin/release/$BIN" \
  "$target_dir/x86_64-apple-darwin/release/$BIN"

package() {
  local t="$1" stage="dist/$BIN-$1"
  mkdir "$stage"
  cp "$target_dir/$t/release/$BIN" "$stage/"
  cp README.md LICENSE-MIT LICENSE-APACHE "$stage/"
  tar -czf "$stage.tar.gz" -C dist "$BIN-$t"
  (cd dist && shasum -a 256 "$BIN-$t.tar.gz" > "$BIN-$t.tar.gz.sha256")
}
for t in "${MAC_TARGETS[@]}" "$UNIVERSAL" "${LINUX_TARGETS[@]}"; do package "$t"; done

# Windows: cross-built into dist/win/agent-hooks-<target>/agent-hooks-<target>.zip(.sha256).
scripts/build-windows.sh "${WINDOWS_TARGETS[@]}"

# Smoke test: every binary, from the packaged copy.
fail() { echo "smoke test failed: $*" >&2; exit 1; }
arm="dist/$BIN-aarch64-apple-darwin/$BIN"
[ "$("$arm" --version)" = "$BIN $want" ] || fail "arm64 --version != $BIN $want"
"$arm" list-adapters --json >/dev/null || fail "arm64 list-adapters"
uni="dist/$BIN-$UNIVERSAL/$BIN"
[ "$("$uni" --version)" = "$BIN $want" ] || fail "universal --version != $BIN $want"
archs=$(lipo -archs "$uni")
[[ "$archs" == *arm64* && "$archs" == *x86_64* ]] || fail "universal archs: $archs"
if arch -x86_64 true 2>/dev/null; then
  [ "$(arch -x86_64 "dist/$BIN-x86_64-apple-darwin/$BIN" --version)" = "$BIN $want" ] || fail "x86_64 --version under Rosetta"
else
  file "dist/$BIN-x86_64-apple-darwin/$BIN" | grep -q x86_64 || fail "x86_64 Mach-O header"
fi
file "dist/$BIN-x86_64-unknown-linux-musl/$BIN" | grep -q 'ELF 64-bit.*x86-64' || fail "linux x64 ELF"
file "dist/$BIN-aarch64-unknown-linux-musl/$BIN" | grep -q 'ELF 64-bit.*ARM aarch64' || fail "linux arm64 ELF"
echo "built and smoke-tested:"; ls dist/*.tar.gz

[ "$upload" = 1 ] || { echo "--no-upload: nothing pushed"; exit 0; }

# Draft first, publish only when every asset is attached, so releases/latest
# never points at a partial release. install.sh/.ps1 come from the tagged tree.
gh release view "$tag" >/dev/null 2>&1 || gh release create "$tag" --draft --generate-notes
gh release upload "$tag" --clobber dist/*.tar.gz dist/*.tar.gz.sha256 dist/win/*/agent-hooks-* install.sh install.ps1

expected=(install.sh install.ps1)
for t in "${MAC_TARGETS[@]}" "$UNIVERSAL" "${LINUX_TARGETS[@]}"; do
  expected+=("$BIN-$t.tar.gz" "$BIN-$t.tar.gz.sha256")
done
for t in x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do
  expected+=("$BIN-$t.zip" "$BIN-$t.zip.sha256")
done
have=$(gh release view "$tag" --json assets --jq '.assets[].name')
missing=0
for a in "${expected[@]}"; do
  grep -qx "$a" <<<"$have" || { echo "missing on release: $a" >&2; missing=1; }
done
[ "$missing" = 0 ] || { echo "release $tag left as draft" >&2; exit 1; }

gh release edit "$tag" --draft=false
if [ "$windows_host" = 1 ]; then
  # The release is already public, so an unreachable box must not fail it.
  scripts/release-windows-remote.sh --tag "$tag" \
    || echo "WARNING: Windows host build failed; rerun scripts/release-windows-remote.sh --tag $tag" >&2
fi
echo "published $tag with ${#expected[@]} assets. Publish the SDKs: gh workflow run sdk-publish.yml -f tag=$tag"
