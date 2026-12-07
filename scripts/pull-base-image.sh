#!/usr/bin/env bash
# Mirror the GPU base image into this account's registry so pulls are ours.
#
# The source is addressed by immutable manifest digest, never by tag: the mirror
# cannot drift between runs, and a copy that does not reproduce the pinned digest
# fails loudly. Re-pin by changing PIN_DIGEST (resolve the real value with
# `skopeo inspect --raw docker://<repo>:<tag> | sha256sum`).
#
#   export GH_TOKEN=<token with write:packages>
#   ./scripts/pull-base-image.sh
#
# No credentials live in this file; GH_TOKEN only ever comes from the environment.
set -euo pipefail

SRC_REPO=gcr.io/kaggle-gpu-images/python
DST_REPO=ghcr.io/vectolith/ash-prime-base
DST_TAG=v9

# Pinned source manifest digest, resolved with `skopeo inspect --raw`.
PIN_DIGEST=sha256:fc720c15545eb096a510e1f085b17fc118387a007599424d953a4f327b71cacf

GHCR_USER=vectolith

: "${GH_TOKEN:?export GH_TOKEN=<token with write:packages>}"

command -v skopeo >/dev/null || { echo "skopeo is required"; exit 1; }

SRC="docker://${SRC_REPO}@${PIN_DIGEST}"
DST="docker://${DST_REPO}:${DST_TAG}"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

digest_of() { sha256sum | cut -d' ' -f1; }

echo "== source ${SRC_REPO}@${PIN_DIGEST}"

# 1. The registry must serve exactly the pinned manifest for that digest.
skopeo inspect --raw "$SRC" > "$WORK/src.json"
SRC_DIGEST=sha256:$(digest_of < "$WORK/src.json")
if [ "$SRC_DIGEST" != "$PIN_DIGEST" ]; then
  echo "FATAL: source served $SRC_DIGEST, expected the pinned $PIN_DIGEST" >&2
  exit 1
fi
echo "   manifest digest verified: $SRC_DIGEST"

# 2. Informational only: report if upstream :latest has moved past the pin.
LATEST_DIGEST=sha256:$(skopeo inspect --format '{{.Digest}}' "docker://${SRC_REPO}:latest" | tr -d '\n')
if [ "$LATEST_DIGEST" != "$PIN_DIGEST" ]; then
  echo "   note: upstream :latest is now $LATEST_DIGEST; this run still mirrors the pin"
fi

# 3. Copy registry to registry, layers stream, no local unpack.
echo "== copy -> ${DST_REPO}:${DST_TAG}"
printf '%s' "$GH_TOKEN" | skopeo login "${DST_REPO%%/*}" -u "$GHCR_USER" --password-stdin >/dev/null
skopeo copy --preserve-digests --retry-times 5 "$SRC" "$DST"

# 4. Digest equality after the copy. A partial or torn copy cannot pass this.
skopeo inspect --raw "$DST" > "$WORK/dst.json"
DST_DIGEST=sha256:$(digest_of < "$WORK/dst.json")
if [ "$DST_DIGEST" != "$PIN_DIGEST" ]; then
  echo "FATAL: mirror ${DST_REPO}:${DST_TAG} is $DST_DIGEST, expected $PIN_DIGEST" >&2
  exit 1
fi
TAG_DIGEST=sha256:$(skopeo inspect --format '{{.Digest}}' "$DST" | tr -d '\n')
if [ "$TAG_DIGEST" != "$PIN_DIGEST" ]; then
  echo "FATAL: registry reports tag digest $TAG_DIGEST, expected $PIN_DIGEST" >&2
  exit 1
fi

echo "== digest match: ${DST_REPO}:${DST_TAG} = $PIN_DIGEST"
echo "   done (set the package to Public in GitHub > Packages if pulls are anonymous)"
