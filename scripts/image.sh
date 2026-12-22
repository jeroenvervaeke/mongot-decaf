#!/bin/sh
# Builds the mongot image. Usage: scripts/image.sh [tag], default mongot-decaf:dev.
# The binary is compiled in the image's own distribution, so it links against its glibc.
set -eu
tag="${1:-mongot-decaf:dev}"
root="$(cd "$(dirname "$0")/.." && pwd)"
target="target/docker-$(echo "$tag" | tr -c 'A-Za-z0-9\n' '-')"
"$root/scripts/driver.sh"
# The profile of scripts/pgo.sh, when there is one, lays out the binary for the paths that queries
# and syncs take. A profile of older sources still applies to the functions that did not change.
pgo='build.rustflags=[]'
[ -f "$root/pgo/mongot.profdata" ] && pgo='build.rustflags=["-Cprofile-use=/src/pgo/mongot.profdata", "-Cllvm-args=-no-pgo-warn-mismatch"]'
docker run --rm -u "$(id -u):$(id -g)" -e CARGO_HOME=/cargo -e HOME=/tmp \
  -v mongot-decaf-cargo:/cargo -v "$root":/src -w /src rust:1.95-bookworm \
  cargo build --release --locked -p mongot --target-dir "$target" --config "$pgo"
context="$(mktemp -d)"
trap 'rm -rf "$context"' EXIT
cp "$root/$target/release/mongot" "$root/docker/Dockerfile" "$root/docker/config.default.yml" "$context/"
docker build -q -t "$tag" "$context"
