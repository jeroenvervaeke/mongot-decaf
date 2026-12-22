#!/bin/sh
# run.sh <name> <mongot image of shard 1> <mongot image of shard 2>
# Starts a sharded cluster (config server, two single-member shards, mongos, a mongot per shard),
# loads data.js, runs queries.js through mongos into $OUT/<name>.jsonl and removes the cluster.
set -eu
NAME=$1; I1=$2; I2=$3
P=${PREFIX:-sharded}-$NAME; NET=${PREFIX:-sharded}-net; M=${MONGOD_IMAGE:-mongodb/mongodb-community-server@sha256:03b6ee956c1b6798d9191ee510dfab23d9af54d7faf57ffd6e0e122500cf0576}
HERE=$(cd "$(dirname "$0")" && pwd); OUT=$(mkdir -p "${OUT:-$PWD}" && cd "${OUT:-$PWD}" && pwd); TMP=$(mktemp -d)
down() { for c in cfg sh1 sh2 mongos mt1 mt2; do docker rm -f -v "$P-$c" >/dev/null 2>&1 || true; done; }
trap 'down; rm -rf "$TMP"' EXIT
down
docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null
printf %s 'shardedclusterkeyfileshardedcluster' > "$TMP/keyfile"; printf %s 'mongotpass' > "$TMP/password"; chmod 400 "$TMP/keyfile" "$TMP/password"
SEARCH() { echo "--setParameter mongotHost=$1:27028 --setParameter searchIndexManagementHostAndPort=$1:27028 --setParameter useGrpcForSearch=true"; }
# mongod refuses a key file that it does not own, so each copies it first.
START() { name=$1; mem=$2; shift 2
  docker run -d ${CPUS:+--cpuset-cpus "$CPUS"} --network "$NET" --name "$name" --hostname "$name" --memory "$mem" -v "$TMP/keyfile:/key:ro" --entrypoint sh "$M" \
    -c "cp /key /tmp/k && chmod 400 /tmp/k && exec $* --keyFile /tmp/k --bind_ip_all" >/dev/null; }
EVAL() { docker exec "$1" mongosh --quiet --port "$2" --eval "$3"; }
UP() { until EVAL "$1" "$2" 'db.runCommand({ping: 1}).ok' >/dev/null 2>&1; do sleep 1; done; }
USERS="db.getSiblingDB('admin').createUser({user: 'root', pwd: 'rootpass', roles: ['root']}); db.getSiblingDB('admin').auth('root', 'rootpass');
  db.getSiblingDB('admin').createUser({user: 'mongotUser', pwd: 'mongotpass', roles: [{role: 'searchCoordinator', db: 'admin'}]});"
START "$P-cfg" 700m mongod --configsvr --replSet cfg --port 27019 --wiredTigerCacheSizeGB 0.25
for s in 1 2; do START "$P-sh$s" 700m mongod --shardsvr --replSet "sh$s" --port 27018 --wiredTigerCacheSizeGB 0.25 $(SEARCH "$P-mt$s"); done
UP "$P-cfg" 27019; EVAL "$P-cfg" 27019 "rs.initiate({_id: 'cfg', configsvr: true, members: [{_id: 0, host: '$P-cfg:27019'}]}); while (!db.hello().isWritablePrimary) sleep(200)" >/dev/null
for s in 1 2; do UP "$P-sh$s" 27018
  EVAL "$P-sh$s" 27018 "rs.initiate({_id: 'sh$s', members: [{_id: 0, host: '$P-sh$s:27018'}]}); while (!db.hello().isWritablePrimary) sleep(200); $USERS" >/dev/null; done
START "$P-mongos" 400m mongos --configdb "cfg/$P-cfg:27019" --port 27017 $(SEARCH "$P-mt1"); UP "$P-mongos" 27017
EVAL "$P-mongos" 27017 "$USERS sh.addShard('sh1/$P-sh1:27018'); sh.addShard('sh2/$P-sh2:27018')" >/dev/null
for s in 1 2; do image=$(eval echo "\$I$s")
  cat > "$TMP/mt$s.yml" <<Y
syncSource:
  replicaSet: {hostAndPort: "$P-sh$s:27018", scramAuth: {username: mongotUser, passwordFile: /secret/password, authSource: admin}}
  router: {hostAndPort: "$P-mongos:27017", scramAuth: {username: mongotUser, passwordFile: /secret/password, authSource: admin}}
storage: {dataPath: /data}
server: {grpc: {address: "0.0.0.0:27028", tls: {mode: disabled}}}
healthCheck: {address: "0.0.0.0:8080"}
Y
  docker run -d ${CPUS:+--cpuset-cpus "$CPUS"} --network "$NET" --name "$P-mt$s" --hostname "$P-mt$s" --memory 1200m -v "$TMP/mt$s.yml:/config.yml:ro" \
    -v "$TMP/password:/secret/password:ro" --tmpfs /data:mode=1777,size=300m --entrypoint /mongot-on-prem/mongot "$image" --config /config.yml >/dev/null
done
# Both mongots log this line once they serve commands.
for s in 1 2; do
  i=0; until docker logs "$P-mt$s" 2>&1 | grep -q 'Indexes built and cache initialized'; do
    i=$((i + 1)); [ $i -lt 120 ] || { docker logs "$P-mt$s" 2>&1 | tail -5; echo "mongot $s did not start"; exit 1; }; sleep 1; done
done
for f in data.js queries.js; do docker cp "$HERE/$f" "$P-mongos:/tmp/$f"; done
docker exec "$P-mongos" mongosh --quiet /tmp/data.js | grep -E '^ready|rror' || { echo "the indexes did not become queryable"; exit 1; }
docker exec "$P-mongos" mongosh --quiet /tmp/queries.js > "$OUT/$NAME.jsonl"
for s in 1 2; do docker logs "$P-mt$s" > "$OUT/$NAME-mt$s.log" 2>&1; done
echo "$(wc -l < "$OUT/$NAME.jsonl") queries in $OUT/$NAME.jsonl"
