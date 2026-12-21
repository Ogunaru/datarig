#!/bin/sh
# Scratch MongoDB TLS server for the tests (never the dev service or its volume): MongoDB 8.0 on
# 57018 of 127.0.0.1 (MONGO_TLS_PORT chooses another, and MONGO_TLS_IMAGE another image), with
# the certificates of make-certs.sh, on the dev compose network (so the SSH bastion reaches it as
# mongo-tls.test). Throwaway: no volume; `down.sh` removes it.
#   MongoDB: --tlsMode requireTLS (plaintext logins refused); accepts password logins without a
#   client certificate (--tlsAllowConnectionsWithoutCertificates) while still presenting ca.crt.
# Usage: up-mongo.sh <certs dir> [network]
set -eu
certs=$(cd "$1" && pwd)
net=${2:-datarig-dev_default}
mongo_port=${MONGO_TLS_PORT:-57018}
mongo_image=${MONGO_TLS_IMAGE:-mongo:8.0}
seed_js=$(cd "$(dirname "$0")/../init-mongo" && pwd)/01-seed.js

docker run -d --name zz_datarig_mongo_tls --network "$net" --network-alias mongo-tls.test \
    -p "127.0.0.1:$mongo_port:27017" \
    -e MONGO_INITDB_ROOT_USERNAME=datarig-root \
    -e MONGO_INITDB_ROOT_PASSWORD=datarig-root \
    -v "$certs:/src:ro" \
    -v "$seed_js:/docker-entrypoint-initdb.d/01-seed.js:ro" \
    --entrypoint sh "$mongo_image" -c '
        mkdir -p /certs && cp /src/ca.crt /src/server.pem /certs/ &&
        chown mongodb:mongodb /certs/* && chmod 600 /certs/server.pem && chmod 644 /certs/ca.crt &&
        exec docker-entrypoint.sh mongod --tlsMode requireTLS \
            --tlsCertificateKeyFile /certs/server.pem --tlsCAFile /certs/ca.crt \
            --tlsAllowConnectionsWithoutCertificates --bind_ip_all'

for _ in $(seq 1 90); do
    # Probe via the network alias (not localhost): the image's temporary init mongod binds to
    # 127.0.0.1 only with allowTLS, before restarting with --bind_ip_all --tlsMode requireTLS.
    if docker exec zz_datarig_mongo_tls mongosh --quiet \
        "mongodb://datarig:datarig@mongo-tls.test:27017/shop?authSource=admin&tls=true" \
        --tlsCAFile /certs/ca.crt \
        --eval 'quit(db.adminCommand("ping").ok ? 0 : 1)' >/dev/null 2>&1; then
        exit 0
    fi
    sleep 2
done
echo "the MongoDB TLS server did not come up" >&2
docker logs zz_datarig_mongo_tls 2>&1 | tail -20 >&2
exit 1
