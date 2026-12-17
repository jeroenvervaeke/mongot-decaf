#!/usr/bin/env bash
# Writes the test certificates the TLS scenarios name under <fixtures>/certs. The outputs are
# committed; run this again only to change them. They are valid for 100 years, so they do not
# expire under the suite.
#
#   ca.pem                         the CA every scenario trusts (certificate only)
#   mongod.pem                     mongod and the proxy as TLS servers: m1, m2, m3, proxy
#   mongot-server.pem              mongot's gRPC and metrics server: localhost, 127.0.0.1
#   mongot-server-encrypted.pem    the same key, PKCS#8-encrypted with mongot-server-key-password
#   mongot-client.pem              mongot's x509 identity: CN=mongot,OU=search,O=conformance
#   client.pem                     the runner's client certificate for mTLS
#   stranger-client.pem            signed by the CA, but no $external user has its subject
#   other-ca-client.pem            signed by a CA nobody trusts
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
days=36500

ca() { # name subject
  openssl req -x509 -newkey rsa:2048 -nodes -days "$days" -subj "$2" \
    -keyout "$work/$1.key" -out "$work/$1.crt" \
    -addext "basicConstraints=critical,CA:true" -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
}

leaf() { # name subject ca extensions...
  local name=$1 subject=$2 issuer=$3
  shift 3
  openssl req -newkey rsa:2048 -nodes -subj "$subject" \
    -keyout "$work/$name.key" -out "$work/$name.csr" 2>/dev/null
  printf '%s\n' "$@" > "$work/$name.ext"
  openssl x509 -req -in "$work/$name.csr" -CA "$work/$issuer.crt" -CAkey "$work/$issuer.key" \
    -CAcreateserial -days "$days" -extfile "$work/$name.ext" -out "$work/$name.crt" 2>/dev/null
  cat "$work/$name.crt" "$work/$name.key" > "$name.pem"
}

server='extendedKeyUsage=serverAuth,clientAuth'
client='extendedKeyUsage=clientAuth'

ca ca "/O=conformance/CN=conformance CA"
ca other-ca "/O=elsewhere/CN=other CA"
cp "$work/ca.crt" ca.pem

leaf mongod "/O=conformance/OU=mongod/CN=mongod" ca "$server" \
  "subjectAltName=DNS:m1,DNS:m2,DNS:m3,DNS:proxy,DNS:localhost,IP:127.0.0.1"
leaf mongot-server "/O=conformance/OU=search/CN=mongot-server" ca "$server" \
  "subjectAltName=DNS:localhost,IP:127.0.0.1"
leaf mongot-client "/O=conformance/OU=search/CN=mongot" ca "$client"
leaf client "/O=conformance/OU=runner/CN=client" ca "$client"
leaf stranger-client "/O=conformance/OU=nobody/CN=stranger" ca "$client"
leaf other-ca-client "/O=elsewhere/CN=client" other-ca "$client"

printf '%s' 'conformance-key-password' > mongot-server-key-password
openssl pkcs8 -topk8 -v2 aes-256-cbc -v2prf hmacWithSHA256 -in "$work/mongot-server.key" \
  -passout file:mongot-server-key-password -out "$work/mongot-server-encrypted.key"
cat "$work/mongot-server.crt" "$work/mongot-server-encrypted.key" > mongot-server-encrypted.pem
