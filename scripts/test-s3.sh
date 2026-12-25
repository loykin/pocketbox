#!/bin/sh
# Backups to an S3 storage that is not ours: starts SeaweedFS for this computer only, and runs the
# test that needs it.
#
#   test-s3.sh WEED      the `weed` of https://github.com/seaweedfs/seaweedfs/releases
set -eu
weed=${1:?the weed of SeaweedFS}
cd "$(dirname "$0")/.."
url=http://127.0.0.1:18333

dir=$(mktemp -d)
pid=
# It would take its time to end well, and nothing of it is kept.
trap '[ -z "$pid" ] || { kill -9 "$pid" && wait "$pid"; } 2>/dev/null || true; rm -rf "$dir"' EXIT
trap 'exit 1' INT TERM
mkdir "$dir/data"
cat >"$dir/s3.json" <<'EOF'
{"identities": [{"name": "test", "actions": ["Admin", "Read", "Write", "List"],
  "credentials": [{"accessKey": "test", "secretKey": "test-secret"}]}]}
EOF
HOME=$dir "$weed" server -dir="$dir/data" -ip=127.0.0.1 -ip.bind=127.0.0.1 \
	-master.port=19333 -master.telemetry=false -master.volumeSizeLimitMB=256 \
	-volume.port=18080 -volume.max=40 -filer.port=18888 \
	-s3 -s3.port=18333 -s3.port.iceberg=0 -s3.config="$dir/s3.json" >"$dir/log" 2>&1 &
pid=$!

# Its bucket can be made when all of it has started.
tried=0
until curl -fs -o /dev/null -X PUT --aws-sigv4 aws:amz:us-east-1:s3 --user test:test-secret \
	"$url/bucket"; do
	tried=$((tried + 1))
	if [ $tried = 120 ] || ! kill -0 "$pid" 2>/dev/null; then
		echo "test-s3.sh: SeaweedFS did not start:" >&2
		tail -20 "$dir/log" >&2
		exit 1
	fi
	sleep 0.5
done
POCKETBOX_TEST_S3=$url cargo test --release --locked --workspace --test cli -- \
	--ignored --exact a_box_comes_back_from_real_storage
