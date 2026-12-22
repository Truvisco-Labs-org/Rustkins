#!/bin/sh
# Recreate the zenbook Rustkins container with binary hot reload.
set -eu

repo_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
data_dir=${RUSTKINS_DATA_DIR:-"$HOME/Work/Rustkins/rustkins-data"}
bin_dir=${RUSTKINS_BIN_DIR:-"$HOME/.local/share/rustkins/bin"}
image=${RUSTKINS_IMAGE:-rustkins:local}

if [ ! -r "$data_dir/google.env" ]; then
    echo "zenbook-container: missing $data_dir/google.env" >&2
    exit 1
fi
if [ ! -x "$bin_dir/rustkins" ]; then
    echo "zenbook-container: missing $bin_dir/rustkins; run scripts/build_binary.sh first" >&2
    exit 1
fi

docker rm -f rustkins >/dev/null 2>&1 || true
docker run -d --name rustkins --network host --restart unless-stopped \
    --user 1000:1000 --group-add 968 \
    --env-file "$data_dir/google.env" \
    -e HOME=/data/home \
    -v "$data_dir:/data" \
    -v "$data_dir:$data_dir" \
    -v "$data_dir/etc-etcd:/etc/etcd:ro" \
    -v /var/run/docker.sock:/var/run/docker.sock \
    -v "$bin_dir:/opt/rustkins/bin:ro" \
    -v "$repo_dir/packaging/rustkins-watch-entrypoint.py:/opt/rustkins/entrypoint.py:ro" \
    --entrypoint /opt/rustkins/entrypoint.py \
    "$image" serve --host 0.0.0.0 --port 18021 --data-dir "$data_dir"
