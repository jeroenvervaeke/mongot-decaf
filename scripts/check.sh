#!/bin/sh
# Builds the image mongot-decaf:<tag> from this checkout and runs the conformance runner on it.
# Usage: scripts/check.sh <tag> <runner check arguments>
#   scripts/check.sh dev --file 01-transport
# RUNNER names the runner binary; it defaults to target/release/runner of this checkout.
set -eu
tag="$1"
shift
root="$(cd "$(dirname "$0")/.." && pwd)"
runner="${RUNNER:-$root/target/release/runner}"
"$root/scripts/image.sh" "mongot-decaf:$tag" >/dev/null
exec "$runner" check --jobs 1 --prefix "$tag" --image "mongot-decaf:$tag" --conformance "$root/conformance" "$@"
