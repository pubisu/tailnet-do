#!/bin/sh
# Move vendor/tailscale to a release and update what depends on it: the patches,
# go/go.mod, go/tags.txt and the test tailnet's go.mod. Stages the new commit
# but commits nothing.
# Usage: scripts/bump-tailscale.sh [v1.2.3] (default: the latest stable release)
set -eu
cd "$(dirname "$0")/.."
root=$PWD
sub=vendor/tailscale

# The Tailscale features the engine needs. All others, including any that a new
# release adds, are left out to keep the wasm small.
keep=advertiseexitnode,advertiseroutes,c2n,dns,health,netstack,peerapiserver

scripts/apply-patches.sh # stops if the submodule holds work of yours

version=${1:-}
if [ -z "$version" ]; then
  # Stable releases have an even minor version.
  version=$(git -C "$sub" ls-remote --tags origin |
    sed -n 's#.*refs/tags/\(v[0-9]*\.[0-9]*[02468]\.[0-9]*\)$#\1#p' | sort -V | tail -n 1)
fi
echo "$sub: moving to $version"
git -C "$sub" fetch -q --depth 1 origin "refs/tags/$version:refs/tags/$version"
git -C "$sub" reset -q --hard
git -C "$sub" checkout -q --detach "$version"
git add "$sub"

if ! git -C "$sub" am -q -3 "$root"/patches/tailscale/*.patch; then
  cat >&2 <<END
The patches need changes for $version. Fix the conflict in $sub, then run:
  git -C $sub am --continue
  scripts/update-patches.sh tailscale
  git submodule update --force $sub
  scripts/bump-tailscale.sh $version
END
  exit 1
fi
scripts/update-patches.sh tailscale
git submodule update --force -- "$sub" >/dev/null

cd go
go mod tidy
go run tailscale.com/cmd/featuretags --min --add="$keep" >"$root/go/tags.txt.new"
mv tags.txt.new tags.txt
cd ..
(cd test/e2e/testnet && go mod tidy)

# go.mod replaces this library with our patched copy, so a new version that
# Tailscale asks for has to be checked out here too.
want=$(cd go && go list -m -f '{{.Version}}' github.com/coder/websocket)
if ! git -C vendor/websocket ls-remote origin "refs/tags/$want" "refs/tags/$want^{}" |
  grep -q "^$(git rev-parse :vendor/websocket)"; then
  echo "Tailscale now uses coder/websocket $want. Move vendor/websocket to it as well."
fi
echo "Now on $version. Run npm run build and npm run test:e2e, and commit."
