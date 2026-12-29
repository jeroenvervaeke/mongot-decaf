#!/bin/sh
# Publishes the images that scripts/image.sh built for both platforms under one name.
# Usage: scripts/push.sh <amd64 tag> <arm64 tag> <name in a registry>
set -eu
name="$3"
# A registry on this machine, as a check of both platforms uses it, has no TLS.
case "$name" in localhost:*) insecure=--insecure ;; *) insecure= ;; esac
publish() {
  found="$(docker image inspect --format '{{.Architecture}}' "$1")"
  [ "$found" = "$2" ] || { echo "$1 is an image for $found, not for $2" >&2; exit 1; }
  docker tag "$1" "$name-$2"
  docker push -q "$name-$2"
}
publish "$1" amd64
publish "$2" arm64
docker manifest create $insecure --amend "$name" "$name-amd64" "$name-arm64"
docker manifest push $insecure --purge "$name"
