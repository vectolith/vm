#!/usr/bin/env bash
# End-to-end lifecycle test for VECTOLITH VM.
#
# Proves the full customer-visible path against a real daemon and a real guest:
#   register application/tenant/key/image -> create instance -> wait for ready ->
#   SSH into the guest -> stop -> start -> delete.
#
# Requirements: qemu-system-x86_64, qemu-img, genisoimage, curl, python3,
# ssh/ssh-keygen, and a qcow2 Ubuntu cloud image. Root (sudo) is only used to
# delegate the cgroup v2 subtree the daemon requires.
#
# Environment:
#   VECTOLITH_VM_E2E_IMAGE          path to a qcow2 cloud image (required)
#   VECTOLITH_VM_BIN                vmctl binary (default ./target/debug/vectolith-vm)
#   VECTOLITH_VMD_BIN               daemon binary (default ./target/debug/vectolith-vmd)
#   VECTOLITH_VM_E2E_DATA_DIR       data directory (default a fresh temp dir)
#   VECTOLITH_VM_CGROUP_ROOT        pre-delegated cgroup v2 subtree (default: created)
#   VECTOLITH_VM_E2E_PORT           daemon listen port (default 8099)
#   VECTOLITH_VM_E2E_TRANSCRIPT     transcript path (default <data dir>/transcript.log)
#   VECTOLITH_VM_E2E_READY_TIMEOUT  seconds to wait for a ready instance (default 1200)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$REPO_ROOT"

BIN="${VECTOLITH_VM_BIN:-$REPO_ROOT/target/debug/vectolith-vm}"
VMD="${VECTOLITH_VMD_BIN:-$REPO_ROOT/target/debug/vectolith-vmd}"
PORT="${VECTOLITH_VM_E2E_PORT:-8099}"
READY_TIMEOUT="${VECTOLITH_VM_E2E_READY_TIMEOUT:-1200}"
BASE="http://127.0.0.1:$PORT"
IMAGE="${VECTOLITH_VM_E2E_IMAGE:-}"

DATA="${VECTOLITH_VM_E2E_DATA_DIR:-}"
if [ -z "$DATA" ]; then
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/vectolith-e2e.XXXXXX")"
fi
TRANSCRIPT="${VECTOLITH_VM_E2E_TRANSCRIPT:-$DATA/transcript.log}"

fail() {
  echo "E2E FAILURE: $*" >&2
  exit 1
}

step() {
  echo
  echo "=== $*"
}

# Every byte of stdout/stderr goes to the transcript as well as the console.
mkdir -p "$DATA"
exec > >(tee -a "$TRANSCRIPT") 2>&1

for tool in qemu-system-x86_64 qemu-img genisoimage curl python3 ssh ssh-keygen; do
  command -v "$tool" >/dev/null 2>&1 || fail "missing required tool: $tool"
done
[ -x "$BIN" ] || fail "vmctl binary not found at $BIN (build with: cargo build --workspace)"
[ -x "$VMD" ] || fail "daemon binary not found at $VMD (build with: cargo build --workspace)"
[ -n "$IMAGE" ] || fail "set VECTOLITH_VM_E2E_IMAGE to a qcow2 cloud image"
[ -f "$IMAGE" ] || fail "image does not exist: $IMAGE"
IMAGE_FORMAT="$(qemu-img info --output=json "$IMAGE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["format"])')"
[ "$IMAGE_FORMAT" = "qcow2" ] || fail "image is not qcow2: $IMAGE ($IMAGE_FORMAT)"

# ---------------------------------------------------------------- cgroup v2 ---
# The daemon refuses to advertise readiness without a delegated cgroup v2
# subtree that already has cpu, memory and pids enabled. Create one when the
# caller did not supply it.
if [ -z "${VECTOLITH_VM_CGROUP_ROOT:-}" ]; then
  step "delegating a cgroup v2 subtree"
  CGROUP_ROOT="/sys/fs/cgroup/vectolith-vm-e2e"
  sudo mkdir -p "$CGROUP_ROOT"
  echo "+cpu +memory +pids" | sudo tee /sys/fs/cgroup/cgroup.subtree_control >/dev/null
  echo "+cpu +memory +pids" | sudo tee "$CGROUP_ROOT/cgroup.subtree_control" >/dev/null
  sudo chown "$(id -u):$(id -g)" "$CGROUP_ROOT"
  export VECTOLITH_VM_CGROUP_ROOT="$CGROUP_ROOT"
fi
echo "cgroup root: $VECTOLITH_VM_CGROUP_ROOT"
for controller in cpu memory pids; do
  grep -qw "$controller" "$VECTOLITH_VM_CGROUP_ROOT/cgroup.subtree_control" \
    || fail "cgroup controller not enabled in delegated subtree: $controller"
done

# -------------------------------------------------------------------- setup ---
pkill -f 'vectolith-vmd' 2>/dev/null || true
sleep 1
rm -rf "$DATA"
mkdir -p "$DATA"
chmod 700 "$DATA"
umask 077
export VECTOLITH_VM_DATA_DIR="$DATA"
export VECTOLITH_VM_LISTEN="127.0.0.1:$PORT"

SSH_KEY="$DATA/id_ed25519"
ssh-keygen -q -t ed25519 -N '' -f "$SSH_KEY"
PUB="$(cat "$SSH_KEY.pub")"

DAEMON_LOG="$DATA/vmd.log"
cleanup() {
  local status=$?
  if [ -n "${IID:-}" ]; then
    curl -s -X DELETE "$BASE/v1/tenants/e2e-user/instances/$IID" \
      -H "x-api-key: ${KEY:-}" >/dev/null 2>&1 || true
  fi
  pkill -f 'vectolith-vmd' 2>/dev/null || true
  if [ "$status" -ne 0 ]; then
    echo
    echo "--- daemon log tail ---"
    tail -n 80 "$DAEMON_LOG" 2>/dev/null || true
  fi
}
trap cleanup EXIT

step "register application"
APP=$("$BIN" register-application --name e2e --external-key e2e-run --data-dir "$DATA" \
  | awk '$1 == "application_id" { print $2 }')
echo "application_id: $APP"
[ -n "$APP" ] || fail "application registration produced no id"

step "register tenant"
TEN=$("$BIN" register-tenant --application-id "$APP" --subject e2e-user --data-dir "$DATA" \
  | awk '$1 == "tenant_id" { print $2 }')
echo "tenant_id: $TEN"
[ -n "$TEN" ] || fail "tenant registration produced no id"

step "issue api key"
KEY=$("$BIN" register-api-key --application-id "$APP" --data-dir "$DATA" \
  | awk '$1 == "api_key" { print $2 }')
[ -n "$KEY" ] || fail "api key issuance produced no key"
echo "api key issued (${#KEY} bytes, prefix ${KEY:0:8})"

step "register image"
"$BIN" register-image --reference ubuntu-noble --guest-os linux --path "$IMAGE" --data-dir "$DATA" \
  || fail "image registration failed"

step "start daemon"
nohup "$VMD" >"$DAEMON_LOG" 2>&1 &
for _ in $(seq 1 60); do
  if curl -fsS "$BASE/health/ready" >/dev/null 2>&1; then
    break
  fi
  sleep 1
done
curl -fsS "$BASE/health/ready" || fail "daemon never reported ready; see $DAEMON_LOG"

api() {
  local method=$1 path=$2 body=${3:-}
  if [ -n "$body" ]; then
    curl -sS -X "$method" "$BASE$path" -H "x-api-key: $KEY" \
      -H 'content-type: application/json' -d "$body"
  else
    curl -sS -X "$method" "$BASE$path" -H "x-api-key: $KEY"
  fi
}

# Read a field from an instance payload. The daemon returns the instance object
# at the top level; an {instance: ...} envelope is accepted too so the parser
# cannot silently drift from the API again.
instance_field() {
  local field=$1 body=$2
  if [ -z "$body" ]; then
    body=$(api GET "/v1/tenants/e2e-user/instances/$IID")
  fi
  printf '%s' "$body" | FIELD="$field" python3 -c '
import json, os, sys
payload = json.load(sys.stdin)
if isinstance(payload, dict) and isinstance(payload.get("instance"), dict):
    payload = payload["instance"]
value = payload.get(os.environ["FIELD"])
if value is None:
    value = ""
print(value)
' 2>/dev/null
}

instance_state() {
  local body state
  body=$(api GET "/v1/tenants/e2e-user/instances/$IID")
  state=$(instance_field state "$body")
  [ -n "$state" ] || fail "instance payload carried no state: $body"
  echo "$state"
}

wait_for_state() {
  local wanted=$1 timeout=$2 deadline
  deadline=$((SECONDS + timeout))
  local state
  while [ "$SECONDS" -lt "$deadline" ]; do
    state=$(instance_state)
    echo "  state=$state (waited ${SECONDS}s of ${timeout}s)"
    if [ "$state" = "$wanted" ]; then
      return 0
    fi
    if [ "$state" = "failed" ] || [ "$state" = "deleted" ]; then
      api GET "/v1/tenants/e2e-user/instances/$IID"; echo
      fail "instance entered the failed state while waiting for $wanted"
    fi
    sleep 10
  done
  fail "timed out after ${timeout}s waiting for state $wanted"
}

step "create instance"
BODY=$(PUB="$PUB" python3 -c '
import json, os
print(json.dumps({
    "external_subject": "e2e-user",
    "idempotency_key": "e2e-run-1",
    "spec": {
        "profile": "standard",
        "resources": {"vcpus": 2, "memory_mib": 2048, "disk_capacity_bytes": 8589934592},
        "guest_os": "linux",
        "image_reference": "ubuntu-noble",
        "ssh_authorized_keys": [os.environ["PUB"]],
    },
}))
')
RESP=$(api POST /v1/instances "$BODY")
echo "$RESP" | head -c 1200; echo
IID=$(echo "$RESP" | python3 -c 'import json,sys; print(json.load(sys.stdin)["instance"]["id"])' 2>/dev/null || true)
[ -n "$IID" ] || fail "instance creation returned no id"
echo "instance_id: $IID"

step "wait for ready"
wait_for_state ready "$READY_TIMEOUT"
DETAIL=$(api GET "/v1/tenants/e2e-user/instances/$IID")
echo "$DETAIL" | head -c 1200; echo
SSH_PORT=$(instance_field ssh_host_port "$DETAIL")
[ -n "$SSH_PORT" ] || fail "ready instance has no ssh_host_port"

step "ssh into guest on 127.0.0.1:$SSH_PORT"
SSH_OK=0
for attempt in $(seq 1 12); do
  if OUT=$(ssh -i "$SSH_KEY" -p "$SSH_PORT" \
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
      -o ConnectTimeout=15 -o BatchMode=yes vectolith@127.0.0.1 \
      'echo CONNECTED; uname -srm; nproc; free -m | head -2; id' 2>&1); then
    echo "$OUT"
    SSH_OK=1
    break
  fi
  echo "  ssh attempt $attempt failed; retrying"
  sleep 10
done
[ "$SSH_OK" -eq 1 ] || fail "could not SSH into the guest"

step "stop"
api POST "/v1/tenants/e2e-user/instances/$IID/stop" | head -c 300; echo
wait_for_state stopped 300

step "start again"
api POST "/v1/tenants/e2e-user/instances/$IID/start" | head -c 300; echo
wait_for_state ready "$READY_TIMEOUT"
SSH_PORT_2=$(api GET "/v1/tenants/e2e-user/instances/$IID" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["instance"]["ssh_host_port"] or "")')
[ "$SSH_PORT_2" = "$SSH_PORT" ] || fail "ssh port changed across stop/start: $SSH_PORT -> $SSH_PORT_2"
echo "ssh port stable at $SSH_PORT"

step "delete"
api DELETE "/v1/tenants/e2e-user/instances/$IID" | head -c 300; echo
wait_for_state deleted 300
IID=""

echo
echo "E2E PASSED: create, ready, ssh, stop, start, delete ($(date -u +%Y-%m-%dT%H:%M:%SZ))"
echo "transcript: $TRANSCRIPT"
