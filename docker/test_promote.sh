#!/usr/bin/env bash
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export TRACE="$tmp/log" PATH="$tmp:$PATH"
export DIGEST=sha256:$(printf 'a%.0s' {1..64}) SLIM_DIGEST=sha256:$(printf 'b%.0s' {1..64})
export GITHUB_REPOSITORY=sample/test GITHUB_REF=refs/tags/v1.2.3 VERSION=1.2.3 REPO=example/test
cat >"$tmp/cosign" <<'SH'
#!/bin/bash
echo "$*" >>"$TRACE"
[[ $1 != "$FAIL" ]] || exit 1
if [[ $1 == verify ]]; then
  [[ $3 == https://github.com/sample/test/.github/workflows/release.yml@refs/tags/v1.2.3 ]]
fi
SH
cat >"$tmp/docker" <<'SH'
#!/bin/bash
echo "$*" >>"$TRACE"
if [[ $3 == inspect ]]; then
  if [[ $4 == *slim || $FAIL == mismatch ]]; then echo "Digest: $SLIM_DIGEST"; else echo "Digest: $DIGEST"; fi
fi
SH
chmod +x "$tmp/docker" "$tmp/cosign"
for fail in sign verify; do
  : >"$TRACE"
  if FAIL=$fail bash docker/promote.sh; then exit 1; fi
  if grep -q imagetools "$TRACE"; then exit 1; fi
done
if FAIL=mismatch bash docker/promote.sh; then exit 1; fi
: >"$TRACE"
FAIL=none bash docker/promote.sh
test "$(grep -c '^verify ' "$TRACE")" = 2
test "$(grep -c 'imagetools inspect' "$TRACE")" = 5
