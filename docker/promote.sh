#!/usr/bin/env bash
# Both scanned index digests must be signed and verified before the first tag.
set -euo pipefail
[[ $DIGEST =~ ^sha256:[a-f0-9]{64}$ && $SLIM_DIGEST =~ ^sha256:[a-f0-9]{64}$ ]]
[[ $GITHUB_REF == "refs/tags/v$VERSION" && $VERSION =~ ^[0-9][A-Za-z0-9._-]*$ ]]
identity="https://github.com/$GITHUB_REPOSITORY/.github/workflows/release.yml@$GITHUB_REF"
cosign sign --yes "$REPO@$DIGEST" "$REPO@$SLIM_DIGEST"
for digest in "$DIGEST" "$SLIM_DIGEST"; do
  cosign verify --certificate-identity "$identity" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com "$REPO@$digest" >/dev/null
done

promote() {
  local digest=$1 tag actual
  shift
  local tags=()
  for tag in "$@"; do tags+=(-t "$REPO:$tag"); done
  docker buildx imagetools create "${tags[@]}" "$REPO@$digest"
  for tag in "$@"; do
    actual=$(docker buildx imagetools inspect "$REPO:$tag" | awk '$1=="Digest:" {print $2}')
    if [[ $actual != "$digest" ]]; then
      echo "Digest mismatch for $REPO:$tag" >&2
      exit 1
    fi
  done
}
promote "$DIGEST" "v$VERSION" "$VERSION" latest
promote "$SLIM_DIGEST" "$VERSION-slim" slim
