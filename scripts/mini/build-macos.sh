#!/bin/bash
# Install alongside build.sb in ~/Builds/mizar/bin on the Apple Silicon builder.
set -euo pipefail
umask 077
export PATH="$HOME/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin"
root="$HOME/Builds/mizar"
repo=https://github.com/Mieluoxxx/Mizar.git
target=aarch64-apple-darwin
tag=${1:-}
expected=${2:-}
fail() { echo "$*" >&2; exit 1; }
[[ $(uname -sm) == 'Darwin arm64' ]] || fail 'Requires native Apple Silicon macOS'
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]] || fail 'Usage: build-macos.sh vX.Y.Z [commit]'
[[ -z $expected || $expected =~ ^[0-9a-f]{40}$ ]] || fail 'Invalid commit'
cd "$root"
if [[ ${3:-} != --locked ]]; then
  exec /usr/bin/lockf -t 0 "$root/build.lock" "$root/bin/build-macos.sh" "$tag" "$expected" --locked
fi
free_kib=$(df -k . | awk 'END{print $4}')
((free_kib >= 25 * 1024 * 1024)) || fail 'Less than 25 GiB available'
mkdir -p work/{home,tmp,target} deps dist
if [[ ! -d source/.git ]]; then
  git clone --single-branch --branch main "$repo" source
fi
cd source
export GIT_TERMINAL_PROMPT=0
git fetch --quiet --no-tags "$repo" '+refs/heads/main:refs/remotes/origin/main' "refs/tags/$tag:refs/tags/$tag"
commit=$(git rev-parse "refs/tags/$tag^{commit}")
[[ -z $expected || $commit == "$expected" ]] || fail 'Tag commit changed'
git merge-base --is-ancestor "$commit" refs/remotes/origin/main || fail 'Tag is not on main'
# This checkout is reserved for tagged source. Never discard local edits.
[[ -z $(git status --porcelain) ]] || fail 'Dirty builder checkout'
git checkout --quiet --detach "$commit"
[[ -z $(git status --porcelain) ]] || fail 'Unexpected changes in builder checkout'
version=${tag#v}
[[ $(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml | head -1) == "$version" ]] || fail 'Cargo version does not match tag'
channel=$(sed -n 's/^channel = "\([^"]*\)"$/\1/p' rust-toolchain.toml)
[[ $channel =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Expected pinned Rust release'
cargo_path=$(rustup which --toolchain "$channel" cargo)
toolchain=$(dirname "$(dirname "$cargo_path")")
[[ -x $toolchain/bin/cargo ]] || fail "Install Rust $channel before building"
clean_env=(/usr/bin/env -i HOME="$root/work/home" CARGO_HOME="$root/deps" CARGO_TARGET_DIR="$root/work/target"
  TMPDIR="$root/work/tmp" PATH="$toolchain/bin:/usr/bin:/bin:/usr/sbin:/sbin" LANG=en_US.UTF-8
  MIZAR_VERSION="$version" SDKROOT="$(xcrun --show-sdk-path)")
isolated=("${clean_env[@]}" /usr/bin/sandbox-exec -D SOURCE="$root/source" -D DEPS="$root/deps"
  -D WORK="$root/work" -D TOOLCHAIN="$toolchain" -f "$root/bin/build.sb"
  /usr/bin/env DYLD_FALLBACK_LIBRARY_PATH="$toolchain/lib")
# Only fetch dependencies when the locked set isn't already cached.
if ! "${isolated[@]}" cargo fetch --frozen --target "$target" 2>/dev/null; then
  "${clean_env[@]}" cargo fetch --locked --target "$target"
fi
"${isolated[@]}" cargo build --frozen -j 6 --release --target "$target" -p mizar-tui --bin mizar
bin="$root/work/target/$target/release/mizar"
[[ $(lipo -archs "$bin") == arm64 ]] || fail 'Unexpected binary architecture'
codesign --verify "$bin"
"${isolated[@]}" "$bin" --version | grep -Fx "mizar $version"
name="mizar-$tag-$target"
stage=$(mktemp -d "$root/dist/.stage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/$name"
cp LICENSE README.md "$stage/$name/"
install -m 755 "$bin" "$stage/$name/mizar"
chmod 755 "$stage/$name"
chmod 644 "$stage/$name/"{LICENSE,README.md}
# Keep local account details and packaging timestamps out of the shared archives.
stamp=$(date -u -r "$(git show -s --format=%ct "$commit")" +%Y%m%d%H%M.%S)
TZ=UTC touch -t "$stamp" "$stage/$name" "$stage/$name/"*
COPYFILE_DISABLE=1 tar --format ustar --uid 0 --gid 0 --uname root --gname wheel \
  -cf - -C "$stage" "$name" | gzip -n > "$stage/$name.tar.gz"
mv "$stage/$name.tar.gz" "$root/dist/"
cd "$root/dist"
shasum -a 256 "$name.tar.gz" | tee "$name.tar.gz.sha256"
echo "Built $tag at $commit"
