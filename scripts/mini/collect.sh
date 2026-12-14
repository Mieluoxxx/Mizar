#!/bin/bash
# Run from a workstation. Only a version tag is accepted as input.
set -euo pipefail
tag=${1:-}
if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo 'Usage: scripts/mini/collect.sh vX.Y.Z' >&2
  exit 2
fi
name="mizar-$tag-aarch64-apple-darwin.tar.gz"
ssh -o BatchMode=yes mini "~/Builds/mizar/bin/build-macos.sh $tag"
mkdir -p target/mini
cd target/mini
scp -q "mini:Builds/mizar/dist/$name" "mini:Builds/mizar/dist/$name.sha256" .
shasum -a 256 -c "$name.sha256"
