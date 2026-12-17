#!/usr/bin/env bash
# Build the Windows release on the Linux box that hosts the Windows VM, drop the x64
# build into the VM's shared folder (so the VM runs exactly the released version) and
# copy both Windows zips back into dist/win/ for release-local.sh to upload.
#
#   scripts/release-windows-remote.sh [--tag vX.Y.Z] [--host user@host]
#
# The box keeps its own clone (~/builtby.win/agent-hooks-release, separate from any
# working checkout) that is fetched and detached at the tag, then built with
# scripts/build-windows.sh. Output lands in ~/Windows/b2v/ on the box:
#   agent-hooks.exe, agent-hooks-x86_64-pc-windows-msvc.zip(.sha256)
# Override the host with AGENT_HOOKS_WINDOWS_HOST; the tag must already be on origin.
set -euo pipefail

cd "$(dirname "$0")/.."

host="${AGENT_HOOKS_WINDOWS_HOST:-winston@100.66.212.12}"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tag="v$version"
while [ $# -gt 0 ]; do
  case "$1" in
    --tag) tag="$2"; shift 2 ;;
    --host) host="$2"; shift 2 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

# The box has no GitHub SSH key; the repo is cloned over https.
origin=$(git remote get-url origin | sed -E 's#^git@github\.com:#https://github.com/#')
echo "building $tag on $host"
ssh -o BatchMode=yes -o ConnectTimeout=15 "$host" bash -s -- "$tag" "$origin" <<'REMOTE'
set -euo pipefail
tag="$1"; origin="$2"
# A non-interactive ssh shell has no cargo/zig on PATH.
export PATH="$HOME/.cargo/bin:$PATH"
dir="$HOME/builtby.win/agent-hooks-release"
[ -d "$dir/.git" ] || git clone --quiet "$origin" "$dir"
cd "$dir"
git fetch --quiet --force --tags origin
git checkout --quiet --force --detach "$tag"
scripts/build-windows.sh

t=x86_64-pc-windows-msvc
share="$HOME/Windows/b2v"
src="dist/win/agent-hooks-$t"
mkdir -p "$share"
unzip -p "$src/agent-hooks-$t.zip" "agent-hooks-$t/agent-hooks.exe" > "$share/agent-hooks.exe.partial"
mv -f "$share/agent-hooks.exe.partial" "$share/agent-hooks.exe"
cp -f "$src/agent-hooks-$t.zip" "$src/agent-hooks-$t.zip.sha256" "$share/"
echo "installed $tag into $share"
REMOTE

# Same layout build-windows.sh writes locally: dist/win/<name>/<name>.zip(.sha256).
rm -rf dist/win
mkdir -p dist/win
for t in x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do
  mkdir -p "dist/win/agent-hooks-$t"
  scp -q -o BatchMode=yes "$host:builtby.win/agent-hooks-release/dist/win/agent-hooks-$t/agent-hooks-$t.zip*" "dist/win/agent-hooks-$t/"
done
echo "Windows assets:"; ls dist/win/*/*.zip
