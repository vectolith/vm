#!/usr/bin/env bash
set -Eeuo pipefail

readonly RELEASE_URL="https://cloud-images.ubuntu.com/releases/26.04/release"
readonly RELEASE="26.04"
readonly CACHE_ROOT="${VECTOLITH_VM_IMAGE_CACHE:-${XDG_CACHE_HOME:-${HOME:?HOME is not set}/.cache}/vectolith-vm/ubuntu-${RELEASE}}"

usage() {
  printf 'Usage: %s <x86_64|aarch64>\n' "$0" >&2
  exit 2
}

[[ $# -eq 1 ]] || usage
case "$1" in
  x86_64)
    image_arch="amd64"
    ;;
  aarch64)
    image_arch="arm64"
    ;;
  *)
    usage
    ;;
esac

for command in curl sha256sum awk install; do
  command -v "$command" >/dev/null 2>&1 || {
    printf 'Required command not found: %s\n' "$command" >&2
    exit 127
  }
done

image="ubuntu-${RELEASE}-server-cloudimg-${image_arch}.img"
cache_dir="${CACHE_ROOT}/$1"
destination="${cache_dir}/${image}"
work_dir="$(mktemp -d "${TMPDIR:-/tmp}/vectolith-ubuntu-image.XXXXXXXX")"
cleanup() { rm -rf "$work_dir"; }
trap cleanup EXIT

install -d -m 0755 "$cache_dir"
printf 'Fetching the official Ubuntu %s SHA256SUMS manifest...\n' "$RELEASE"
curl --fail --location --retry 3 --silent --show-error \
  "${RELEASE_URL}/SHA256SUMS" -o "${work_dir}/SHA256SUMS"

expected="$(awk -v name="$image" '$2 == ("*" name) || $2 == name { print $1; exit }' "${work_dir}/SHA256SUMS")"
if [[ ! "$expected" =~ ^[[:xdigit:]]{64}$ ]]; then
  printf 'No valid published SHA-256 entry for %s in the official manifest.\n' "$image" >&2
  exit 1
fi

if [[ -f "$destination" ]]; then
  if printf '%s  %s\n' "$expected" "$destination" | sha256sum --check --status -; then
    printf '%s\n' "$expected" > "${destination}.sha256.tmp"
    mv -f "${destination}.sha256.tmp" "${destination}.sha256"
    printf '%s\n' "$destination"
    exit 0
  fi
  printf 'Cached image checksum mismatch; removing the untrusted cache entry.\n' >&2
  rm -f "$destination" "${destination}.sha256"
fi

printf 'Downloading %s...\n' "$image"
curl --fail --location --retry 3 --silent --show-error \
  "${RELEASE_URL}/${image}" -o "${work_dir}/${image}"

printf '%s  %s\n' "$expected" "${work_dir}/${image}" | sha256sum --check -
install -m 0644 "${work_dir}/${image}" "${destination}.tmp"
mv -f "${destination}.tmp" "$destination"
printf '%s\n' "$expected" > "${destination}.sha256.tmp"
mv -f "${destination}.sha256.tmp" "${destination}.sha256"
printf 'Verified image cached at %s\n' "$destination"
printf '%s\n' "$destination"
