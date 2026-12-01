#!/bin/sh
# Scan one architecture of a multi-platform image: its own manifest digest, read from the
# registry (not whatever the local daemon pulled last), then check that the report is for
# that architecture. Usage:
#   docker/trivy_scan.sh <image@index-digest> <amd64|arm64> <report.json> [trivy options...]
# Trivy's own exit code is kept (with --exit-code 1, a finding fails the scan).
set -eu
ref="$1"; arch="$2"; report="$3"; shift 3
TRIVY="${TRIVY:-aquasec/trivy:0.76.2}"

digest=$(docker buildx imagetools inspect --raw "$ref" \
  | jq -r --arg a "$arch" '[.manifests[] | select(.platform.os == "linux" and .platform.architecture == $a)][0].digest // empty')
if [ -z "$digest" ]; then
  echo "No linux/$arch manifest in $ref" >&2
  exit 1
fi
image="${ref%@*}@$digest"
echo "Scanning linux/$arch: $image"

dir=$(cd "$(dirname "$report")" && pwd)
name=$(basename "$report")
status=0
docker run --rm -v "$dir:/out" -v "$HOME/.docker/config.json:/root/.docker/config.json:ro" "$TRIVY" \
  image --image-src remote --format json --output "/out/$name" --no-progress "$@" "$image" || status=$?

scanned=$(jq -r '.Metadata.ImageConfig.architecture // empty' "$report")
if [ "$scanned" != "$arch" ]; then
  echo "The report for linux/$arch describes '$scanned'" >&2
  exit 1
fi
exit "$status"
