#!/bin/sh
# Builds the mongot image. Usage: scripts/image.sh [tag] [amd64|arm64], default mongot-decaf:dev amd64.
# The binary is compiled in the image's own distribution, so it links against its glibc. The arm64
# one is cross-compiled; scripts/push.sh publishes both under one name.
# Set CARGO_BUILD_JOBS to use fewer cores.
set -eu
tag="${1:-mongot-decaf:dev}"
arch="${2:-amd64}"
root="$(cd "$(dirname "$0")/.." && pwd)"
builder=rust:1.95-bookworm
case "$arch" in
  amd64)
    triple=x86_64-unknown-linux-gnu
    base=debian@sha256:311f7a192fd9a92b165a86b32fa3aae9005b11849bfb1db2d4fd784559ee464f ;;
  arm64)
    triple=aarch64-unknown-linux-gnu
    base=debian@sha256:2c7d65beae867ab7d97e2dac88cd42dc17224fe1bc8e763c350bc2ce34962a1f
    docker build -q -t mongot-decaf-cross:arm64 - <<END
FROM $builder
RUN rustup target add $triple && apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross && rm -rf /var/lib/apt/lists/*
END
    builder=mongot-decaf-cross:arm64 ;;
  *) echo "unknown architecture $arch" >&2; exit 2 ;;
esac
target="target/docker-$(echo "$tag" | tr -c 'A-Za-z0-9\n' '-')"
"$root/scripts/driver.sh"
# The profile of scripts/pgo.sh, when there is one, lays out the amd64 binary for the paths that
# queries and syncs take. It names functions by the hashes of this build, --target included, so
# pgo.sh builds the same way. A profile of older sources still applies to the functions that did not
# change. Functions the profile does not name are listed as warnings, so a profile that does not fit
# shows.
pgo="target.$triple.rustflags=[]"
[ "$arch" = amd64 ] && [ -f "$root/pgo/mongot.profdata" ] &&
  pgo="target.$triple.rustflags=[\"-Cprofile-use=/src/pgo/mongot.profdata\", \"-Cllvm-args=-no-pgo-warn-mismatch\", \"-Cllvm-args=-pgo-warn-missing-function\"]"
docker run --rm -u "$(id -u):$(id -g)" -e CARGO_HOME=/cargo -e HOME=/tmp -e CARGO_BUILD_JOBS \
  -v mongot-decaf-cargo:/cargo -v "$root":/src -w /src "$builder" sh -euc '
    cargo build --release --locked -p mongot --target "$0" --target-dir "$1" --config "$2"
    (cd crates/mongot && python3 ../../scripts/licences.py "$0" "../../$1/rust-crates.txt")
    cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$1/rust-standard-library.html"
  ' "$triple" "$target" "$pgo"
context="$(mktemp -d)"
trap 'rm -rf "$context"' EXIT
cd "$root"
cp "$target/$triple/release/mongot" docker/Dockerfile docker/config.default.yml "$context/"
mkdir "$context/licenses"
cp LICENSE "$target/rust-crates.txt" "$target/rust-standard-library.html" "$context/licenses/"
cp patches/README.md "$context/licenses/mongodb-driver-changes.md"
# The notices of the embedded data, in the directories that THIRD-PARTY.md names.
(cd crates/mongot/resources && find . -name '*.md' -o -iname '*LICENSE*' -o -iname '*NOTICE*' -o -iname '*README*') |
  while read -r file; do
    mkdir -p "$context/licenses/data/$(dirname "$file")"
    cp "crates/mongot/resources/$file" "$context/licenses/data/$file"
  done
docker build -q --platform "linux/$arch" --build-arg "BASE=$base" -t "$tag" "$context"
