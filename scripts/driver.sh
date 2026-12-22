#!/bin/sh
# Puts the MongoDB driver with our patch in target/driver/mongodb, where [patch.crates-io] in
# Cargo.toml expects it. Run it once before the first cargo command; scripts/image.sh runs it too.
# It fails when Cargo.toml asks for another driver version or when the patch does not apply.
set -eu
version=3.11.0
sha256=60938225c35a391e1664afbfcfcf597959a6b0deaf55e9c7a32cd10944b21ec1
root="$(cd "$(dirname "$0")/.." && pwd)"
patch="$root/patches/mongodb-$version.patch"
driver="$root/target/driver"

if ! grep -q "^mongodb = { version = \"=$version\"" "$root/Cargo.toml"; then
  echo "Cargo.toml does not ask for mongodb =$version, the version that $patch is for" >&2
  exit 1
fi
stamp="$sha256 $(sha256sum "$patch" | cut -d' ' -f1)"
[ "$(cat "$driver/stamp" 2>/dev/null)" = "$stamp" ] && exit 0

rm -rf "$driver"
mkdir -p "$driver"
cached="$(find "${CARGO_HOME:-$HOME/.cargo}/registry/cache" -name "mongodb-$version.crate" 2>/dev/null | head -n 1)"
if [ -n "$cached" ]; then
  cp "$cached" "$driver/crate"
else
  curl --fail --silent --show-error --location --max-time 60 -o "$driver/crate" \
    "https://static.crates.io/crates/mongodb/mongodb-$version.crate"
fi
echo "$sha256  $driver/crate" | sha256sum --check --quiet
tar -xzf "$driver/crate" -C "$driver"
patch --directory="$driver/mongodb-$version" --strip=1 --fuzz=0 --batch --forward --quiet <"$patch"
mv "$driver/mongodb-$version" "$driver/mongodb"
rm "$driver/crate"
echo "$stamp" >"$driver/stamp"
