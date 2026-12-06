#!/usr/bin/env bash
# mirror Kaggle's notebook base image into your own GHCR namespace
# runs on the box: 2 vCPU / 4 GB is fine, skopeo streams layers (no 22 GB local disk hit)
set -euo pipefail

SRC=gcr.io/kaggle-gpu-images/python
DST=ghcr.io/vectolith/ash-prime-base
USER_GH=vectolith
: "${GH_TOKEN:?export GH_TOKEN=ghp_... with write:packages}"

command -v skopeo >/dev/null || sudo apt-get install -y -qq skopeo

echo "== resolving digest"
DIGEST=$(skopeo inspect --format '{{.Digest}}' docker://$SRC:latest)
echo "latest = $DIGEST"
if [ -n "${SOURCE_DIGEST:-}" ] && [ "$DIGEST" != "$SOURCE_DIGEST" ]; then
  echo "SOURCE_DIGEST mismatch: expected $SOURCE_DIGEST, source now $DIGEST"
  echo "Refusing to copy — upstream moved. Re-pin deliberately."
  exit 1
fi
echo "source digest: $DIGEST"

echo "== login ghcr"
printf '%s' "$GH_TOKEN" | skopeo login ghcr.io -u "$USER_GH" --password-stdin

echo "== copying (streams, no local unpack)"
skopeo copy --retry-times 5 docker://$SRC@$DIGEST docker://$DST:v9
skopeo copy --retry-times 5 docker://$SRC@$DIGEST docker://$DST:latest

echo "== verifying"
NEW=$(skopeo inspect --format '{{.Digest}}' docker://$DST:v9)
echo "mirror = $NEW"
[ "$DIGEST" = "$NEW" ] && echo "DIGEST MATCH" || { echo "DIGEST MISMATCH"; exit 1; }
skopeo inspect --format '{{.Architecture}} {{.Os}} {{.Size}}' docker://$DST:v9

echo "== done: $DST:v9  (set the package to Public in GitHub > Packages)"
