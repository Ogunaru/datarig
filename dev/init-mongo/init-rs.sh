#!/bin/sh
# Initiates the single-node replica set `rs0` on the `mongodb-rs` compose service and seeds
# the same Atlas-like dataset as standalone `mongodb` (01-seed.js). Safe to re-run.
# Usage: sh dev/init-mongo/init-rs.sh
set -eu

# Guard against being sourced if mounted into /docker-entrypoint-initdb.d by standalone `mongodb`
# (mongo's docker-entrypoint.sh sources all *.sh files with `. "$f"`).
case "${0##*/}" in
    docker-entrypoint.sh) return 0 ;;
esac

container=${MONGO_RS_CONTAINER:-datarig-mongo-rs}
rs_host=${MONGO_RS_HOST:-mongodb-rs:27017}
script_dir=$(cd "$(dirname "$0")" && pwd)

docker exec "$container" mongosh --quiet --eval "
try {
    const status = rs.status();
    if (status.ok === 1) {
        print('rs0 already initiated');
    }
} catch (e) {
    if (e.code === 94 || e.codeName === 'NotYetInitialized') {
        const res = rs.initiate({ _id: 'rs0', members: [{ _id: 0, host: '$rs_host' }] });
        if (res.ok !== 1) {
            throw new Error('rs.initiate failed: ' + JSON.stringify(res));
        }
        print('rs0 initiated with host $rs_host');
    } else {
        throw e;
    }
}
"

# Wait until the node elects itself primary before seeding.
primary=""
for _ in $(seq 1 60); do
    if docker exec "$container" mongosh --quiet --eval 'quit(db.hello().isWritablePrimary ? 0 : 1)' >/dev/null 2>&1; then
        primary=ok
        break
    fi
    sleep 1
done

if [ "$primary" != ok ]; then
    echo "mongodb-rs ($container) did not become primary in time" >&2
    docker logs "$container" 2>&1 | tail -20 >&2
    exit 1
fi

docker exec -i "$container" mongosh --quiet --file /dev/stdin < "$script_dir/01-seed.js"
echo "mongodb-rs ($container) initiated and seeded."
