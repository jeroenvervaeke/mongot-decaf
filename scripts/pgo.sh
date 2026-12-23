#!/bin/sh
# Makes pgo/mongot.profdata, the profile that scripts/image.sh compiles the release binary with.
#
#   scripts/pgo.sh        builds an instrumented binary the way image.sh builds, runs it under the
#                         workload of scripts/pgo-train.js against a mongod in docker, and merges
#                         the profiles it writes on SIGTERM
#   scripts/pgo.sh DIR    only merges the .profraw files in DIR
#
# Run it again after changes to the code: a profile of older sources still applies to the
# functions that did not change, and LLVM skips the others (image.sh lists them as warnings), so a
# stale profile costs speed, never a failed build or other results. PGO_PORT (default 28800) is the
# first of four ports on 127.0.0.1; PGO_CPUSET, when set, is the --cpuset-cpus of the containers.
#
# The profile has to be in the format of the LLVM that rustc 1.95 uses, 22.1.2. The llvm-tools of
# the pinned nightly below are that LLVM; a newer llvm-profdata writes a format rustc can't read.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
toolchain=nightly-2026-04-02
profdata="$(rustc +"$toolchain" --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata"
llvm() { "$1" --version 2>/dev/null | sed -n 's/.*LLVM version \([0-9.]*\).*/\1/p' | head -1; }
want="$(rustc +1.95.0 -vV | sed -n 's/^LLVM version: //p')"
have="$(llvm "$profdata")"
if [ "$have" != "$want" ]; then
  echo "llvm-profdata of $toolchain is LLVM $have, rustc 1.95.0 is LLVM $want" >&2
  exit 1
fi

if [ $# -eq 0 ]; then
  work="$root/target/pgo-train"
  port="${PGO_PORT:-28800}"
  mongod="pgo-mongod-$port"
  cpuset="${PGO_CPUSET:+--cpuset-cpus $PGO_CPUSET}"
  rm -rf "$work/raw" "$work/data"
  mkdir -p "$work/raw" "$work/data"
  "$root/scripts/driver.sh"
  # The same build as image.sh, --target included, so the profile names the functions by the
  # hashes of the image build. The profiles go where LLVM_PROFILE_FILE says when the binary runs.
  # shellcheck disable=SC2086
  docker run --rm $cpuset -u "$(id -u):$(id -g)" -e CARGO_HOME=/cargo -e HOME=/tmp \
    -v mongot-decaf-cargo:/cargo -v "$root":/src -w /src rust:1.95-bookworm \
    cargo build --release --locked -p mongot --target x86_64-unknown-linux-gnu --target-dir target/pgo-train/build \
    --config 'target.x86_64-unknown-linux-gnu.rustflags=["-Cprofile-generate=/tmp/pgo"]'

  pid=""
  trap 'docker rm -f "$mongod" > /dev/null 2>&1 || true; [ -z "$pid" ] || kill "$pid" 2> /dev/null || true' EXIT
  # mongod 9.0.9 of conformance/reference.yaml, which sends searches to the mongot on $port + 1.
  # shellcheck disable=SC2086
  docker run -d --rm --name "$mongod" --network host $cpuset \
    mongodb/mongodb-community-server@sha256:03b6ee956c1b6798d9191ee510dfab23d9af54d7faf57ffd6e0e122500cf0576 \
    mongod --port "$port" --bind_ip 127.0.0.1 --replSet pgo \
    --setParameter mongotHost="127.0.0.1:$((port + 1))" \
    --setParameter searchIndexManagementHostAndPort="127.0.0.1:$((port + 1))" \
    --setParameter useGrpcForSearch=true > /dev/null
  shell() { docker exec "$mongod" mongosh --quiet --port "$port" "$@"; }
  until shell --eval 'db.runCommand({ping: 1}).ok' > /dev/null 2>&1; do sleep 1; done
  shell --eval "rs.initiate({_id: 'pgo', members: [{_id: 0, host: '127.0.0.1:$port'}]});
    while (!db.hello().isWritablePrimary) sleep(200);
    db.getSiblingDB('admin').createUser({user: 'mongotUser', pwd: 'pgo', roles: ['searchCoordinator']})" > /dev/null
  printf pgo > "$work/password"
  chmod 600 "$work/password"
  cat > "$work/mongot.yml" <<EOF
syncSource:
  replicaSet:
    hostAndPort: ["127.0.0.1:$port"]
    scramAuth: {username: mongotUser, passwordFile: "$work/password", authSource: admin}
storage: {dataPath: "$work/data"}
server: {grpc: {address: "127.0.0.1:$((port + 1))", tls: {mode: disabled}}}
metrics: {enabled: true, address: "127.0.0.1:$((port + 2))"}
healthCheck: {address: "127.0.0.1:$((port + 3))"}
logging: {verbosity: WARN}
EOF
  LLVM_PROFILE_FILE="$work/raw/%m_%p.profraw" "$root/target/pgo-train/build/x86_64-unknown-linux-gnu/release/mongot" --config "$work/mongot.yml" \
    >> "$work/mongot.log" 2>&1 &
  pid=$!
  until curl -s "127.0.0.1:$((port + 3))/health" | grep -q SERVING; do sleep 1; done
  docker cp "$root/scripts/pgo-train.js" "$mongod:/tmp/pgo-train.js"
  shell --eval 'var phase = "load"' /tmp/pgo-train.js
  # Four clients at once, so the profile also covers searches that run together.
  clients=""
  for client in 1 2 3 4; do
    shell --eval "var phase = 'query', client = $client, rounds = 300" /tmp/pgo-train.js &
    clients="$clients $!"
  done
  # shellcheck disable=SC2086
  wait $clients
  kill -TERM "$pid"
  while kill -0 "$pid" 2> /dev/null; do sleep 1; done
  pid=""
  set -- "$work/raw"
fi

mkdir -p "$root/pgo"
# A sparse profile leaves out the functions that never ran: 4.5 MB instead of 23 MB.
"$profdata" merge --sparse -o "$root/pgo/mongot.profdata" "$1"/*.profraw
echo "wrote $root/pgo/mongot.profdata"
