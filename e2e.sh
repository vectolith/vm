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
else
  mkdir -p "$DATA"
fi
TRANSCRIPT="${VECTOLITH_VM_E2E_TRANSCRIPT:-$DATA/transcript.log}"

fail() {
  echo "E2E FAILURE: $*" >&2
  if [[ -n "${DAEMON_LOG:-}" && -f "$DAEMON_LOG" ]]; then
    echo "----- daemon log tail -----" >&2
    tail -n 160 "$DAEMON_LOG" >&2
  fi
  exit 1
}

# Never erase a caller-supplied path. The test needs an isolated data root:
# require it to be empty instead of recursively deleting existing contents.
if [ -n "${VECTOLITH_VM_E2E_DATA_DIR:-}" ]; then
  existing_entry="$(find "$DATA" -mindepth 1 -maxdepth 1 -print -quit)"
  [ -z "$existing_entry" ] || fail "VECTOLITH_VM_E2E_DATA_DIR must be empty; refusing to delete existing contents: $DATA"
fi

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
  # cgroup v2 only allows migrating a process between sibling cgroups when the
  # caller may write the common ancestor's cgroup.procs, so the delegated root's
  # control files must be owned by the runner user too, not just the directory.
  sudo chown -R "$(id -u):$(id -g)" "$CGROUP_ROOT"
  export VECTOLITH_VM_CGROUP_ROOT="$CGROUP_ROOT"
fi
echo "cgroup root: $VECTOLITH_VM_CGROUP_ROOT"
for controller in cpu memory pids; do
  grep -qw "$controller" "$VECTOLITH_VM_CGROUP_ROOT/cgroup.subtree_control" \
    || fail "cgroup controller not enabled in delegated subtree: $controller"
done

# cgroup v2 only lets a process migrate a task when it may write the source
# cgroup too, and the runner's own cgroup belongs to root. Enter the
# delegated subtree first so the daemon - and the QEMU it spawns - can be
# moved into per-instance child cgroups as the unprivileged runner user.
# A cgroup that enables controllers in its children cannot hold processes
# itself (the "no internal process" rule), so the shell joins a leaf sibling
# of the per-instance cgroups rather than the delegated root.
SHELL_CGROUP="$VECTOLITH_VM_CGROUP_ROOT/e2e-shell"
sudo mkdir -p "$SHELL_CGROUP"
sudo chown "$(id -u):$(id -g)" "$SHELL_CGROUP"
# Delegated migration needs write access to the *source* cgroup's control files
# too, and chowning the directory does not touch files that already exist.
sudo chown "$(id -u):$(id -g)" "$SHELL_CGROUP"/cgroup.procs "$SHELL_CGROUP"/cgroup.threads 2>/dev/null || true
relative_leaf="${SHELL_CGROUP#/sys/fs/cgroup}"
relative_leaf="${relative_leaf#/}"
if ! grep -qx "0::/${relative_leaf}" /proc/self/cgroup; then
  echo $$ | sudo tee "$SHELL_CGROUP/cgroup.procs" >/dev/null
  grep -qx "0::/${relative_leaf}" /proc/self/cgroup \
    || fail "the e2e shell could not enter the delegated cgroup subtree, so the daemon cannot migrate QEMU into instance cgroups"
fi
echo "e2e shell cgroup: $(cat /proc/self/cgroup)"

# Prove exec still works after entering the delegated subtree: a spawn that
# fails here would surface later as a bare "failed to execute QEMU".
step "verify qemu is executable inside the delegated subtree"
qemu-system-x86_64 --version | head -n 1 \
  || fail "qemu-system-x86_64 cannot be executed from inside the delegated cgroup subtree"
echo "qemu path: $(command -v qemu-system-x86_64)"

# -------------------------------------------------------------------- setup ---
# Do not kill arbitrary daemon processes on a shared/self-hosted runner. If
# the selected port is already serving a daemon, fail rather than taking it
# over or mutating another test's state.
if curl -fsS "$BASE/health/ready" >/dev/null 2>&1; then
  fail "a daemon is already listening at $BASE; choose another VECTOLITH_VM_E2E_PORT"
fi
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
  if [ -n "${DAEMON_PID:-}" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    kill "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
  fi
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
"$BIN" register-image --reference ubuntu-resolute --guest-os linux --path "$IMAGE" --data-dir "$DATA" \
  || fail "image registration failed"

start_daemon() {
  nohup "$VMD" >>"$DAEMON_LOG" 2>&1 &
  DAEMON_PID=$!
  for _ in $(seq 1 60); do
    if curl -fsS "$BASE/health/ready" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  return 1
}

step "start daemon"
start_daemon || fail "daemon never reported ready; see $DAEMON_LOG"

api() {
  local method=$1 path=$2 body=${3:-}
  if [ -n "$body" ]; then
    curl --connect-timeout 5 --max-time 180 -sS -X "$method" "$BASE$path" -H "x-api-key: $KEY" \
      -H 'content-type: application/json' -d "$body"
  else
    curl --connect-timeout 5 --max-time 180 -sS -X "$method" "$BASE$path" -H "x-api-key: $KEY"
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

step "create workspace volume"
VBODY=$(python3 -c '
import json
print(json.dumps({
    "external_subject": "e2e-user",
    "idempotency_key": "e2e-volume-1",
    "image_reference": "ubuntu-resolute",
    "capacity_bytes": 8589934592,
}))
')
VRESP=$(api POST /v1/volumes "$VBODY") || fail "workspace volume creation request failed"
echo "$VRESP" | head -c 800; echo
VID=$(echo "$VRESP" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])' 2>/dev/null || true)
[ -n "$VID" ] || fail "volume creation returned no id"
echo "volume_id: $VID"

step "create instance"
BODY=$(PUB="$PUB" VID="$VID" python3 -c '
import json, os
print(json.dumps({
    "external_subject": "e2e-user",
    "idempotency_key": "e2e-run-1",
    "spec": {
        "profile": "standard",
        "resources": {"vcpus": 2, "memory_mib": 2048, "disk_capacity_bytes": 8589934592},
        "guest_os": "linux",
        "image_reference": "ubuntu-resolute",
        "ssh_authorized_keys": [os.environ["PUB"]],
        "volume_id": os.environ["VID"],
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
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
      -o ConnectTimeout=15 -o BatchMode=yes runner@127.0.0.1 \
      'echo CONNECTED; uname -srm; nproc; free -m | head -2; id' 2>&1); then
    echo "$OUT"
    SSH_OK=1
    break
  fi
  echo "  ssh attempt $attempt failed; retrying"
  sleep 10
done
[ "$SSH_OK" -eq 1 ] || fail "could not SSH into the guest"

step "verify guest HTTPS egress to api.github.com"
HTTPS_OK=0
for attempt in $(seq 1 3); do
  if ssh -i "$SSH_KEY" -p "$SSH_PORT" \
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
      -o ConnectTimeout=15 -o BatchMode=yes runner@127.0.0.1 \
      'python3 -c "import urllib.request; response = urllib.request.urlopen(\"https://api.github.com/zen\", timeout=20); assert response.status == 200; print(\"HTTPS egress: ok\")"'; then
    HTTPS_OK=1
    break
  fi
  echo "  HTTPS egress attempt $attempt failed; retrying"
  sleep 5
done
[ "$HTTPS_OK" -eq 1 ] || fail "guest cannot reach https://api.github.com/zen"

step "write a file into the workspace"
MARKER="persist-$(date +%s)-$$"
WROTE=0
for attempt in $(seq 1 6); do
  if OUT=$(ssh -i "$SSH_KEY" -p "$SSH_PORT" \
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
      -o ConnectTimeout=15 -o BatchMode=yes runner@127.0.0.1 \
      "printf '%s' '$MARKER' > workspace-keep.txt && cat workspace-keep.txt" 2>&1); then
    [ "$OUT" = "$MARKER" ] || fail "guest did not echo the marker back: $OUT"
    WROTE=1
    break
  fi
  echo "  write attempt $attempt failed; retrying"
  sleep 5
done
[ "$WROTE" -eq 1 ] || fail "could not write the marker file into the guest"
echo "marker $MARKER written to workspace-keep.txt in the guest home"

step "stop"
api POST "/v1/tenants/e2e-user/instances/$IID/stop" | head -c 300; echo
wait_for_state stopped 300

step "restart the daemon while the workspace is stopped"
kill "$DAEMON_PID" 2>/dev/null || true
wait "$DAEMON_PID" 2>/dev/null || true
start_daemon || fail "daemon did not come back after restart; see $DAEMON_LOG"
echo "daemon restarted"

step "volume and instance survived the daemon restart"
VOL_RESPONSE="$DATA/volume-after-restart.json"
VOL_HTTP_STATUS=$(curl --connect-timeout 5 --max-time 30 -sS -o "$VOL_RESPONSE" -w '%{http_code}' \
  "$BASE/v1/tenants/e2e-user/volumes/$VID" -H "x-api-key: $KEY")
VOL=$(cat "$VOL_RESPONSE")
echo "volume GET HTTP status: $VOL_HTTP_STATUS"
echo "$VOL" | head -c 800; echo
[ "$VOL_HTTP_STATUS" = "200" ] \
  || fail "workspace volume lookup returned HTTP $VOL_HTTP_STATUS after daemon restart"
echo "$VOL" | VID="$VID" python3 -c '
import json, os, sys
payload = json.load(sys.stdin)
if isinstance(payload, dict) and not payload.get("id"):
    payload = payload.get("volume", payload)
assert payload.get("id") == os.environ["VID"], "volume id changed after restart"
assert payload.get("disk_path"), "volume lost its disk path after restart"
' || fail "workspace volume did not survive the daemon restart"
STATE_AFTER_RESTART=$(instance_state)
[ "$STATE_AFTER_RESTART" = "stopped" ] \
  || fail "instance should still be stopped after the restart, got $STATE_AFTER_RESTART"
echo "volume $VID and instance $IID still present and consistent"

step "start again"
api POST "/v1/tenants/e2e-user/instances/$IID/start" | head -c 300; echo
wait_for_state ready "$READY_TIMEOUT"
SSH_PORT_2=$(instance_field ssh_host_port "$(api GET "/v1/tenants/e2e-user/instances/$IID")")
[ "$SSH_PORT_2" = "$SSH_PORT" ] || fail "ssh port changed across stop/start: $SSH_PORT -> $SSH_PORT_2"
echo "ssh port stable at $SSH_PORT"

step "verify restarted QEMU is contained in its instance cgroup"
INSTANCE_CGROUP="$VECTOLITH_VM_CGROUP_ROOT/$IID"
[ -f "$INSTANCE_CGROUP/cgroup.procs" ] || fail "instance cgroup is missing after restart: $INSTANCE_CGROUP"
QEMU_PID="$(cat "$DATA/runtime/$IID.pid")"
grep -qx "$QEMU_PID" "$INSTANCE_CGROUP/cgroup.procs" \
  || fail "restarted QEMU pid $QEMU_PID is not a member of $INSTANCE_CGROUP"
[ "$(cat "$INSTANCE_CGROUP/memory.max")" = "2415919104" ] \
  || fail "instance cgroup memory limit was not restored: $(cat "$INSTANCE_CGROUP/memory.max")"
echo "restarted QEMU pid $QEMU_PID is contained in $INSTANCE_CGROUP with restored limits"

step "read the marker back after stop/start"
RESTORED=0
for attempt in $(seq 1 12); do
  if OUT=$(ssh -i "$SSH_KEY" -p "$SSH_PORT_2" \
      -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
      -o ConnectTimeout=15 -o BatchMode=yes runner@127.0.0.1 \
      'cat workspace-keep.txt' 2>&1); then
    [ "$OUT" = "$MARKER" ] || fail "workspace lost the marker: expected $MARKER, got $OUT"
    RESTORED=1
    break
  fi
  echo "  read attempt $attempt failed; retrying"
  sleep 10
done
[ "$RESTORED" -eq 1 ] || fail "could not read the marker back after stop/start"
echo "workspace persisted $MARKER across stop, start and a daemon restart"

step "delete"
api DELETE "/v1/tenants/e2e-user/instances/$IID" | head -c 300; echo
wait_for_state deleted 300
IID=""

step "the workspace volume is detached, not destroyed"
VOL_AFTER_DELETE=$(api GET "/v1/tenants/e2e-user/volumes/$VID")
echo "$VOL_AFTER_DELETE" | head -c 500; echo
echo "$VOL_AFTER_DELETE" | python3 -c '
import json, sys
payload = json.load(sys.stdin)
if isinstance(payload, dict) and not payload.get("id"):
    payload = payload.get("volume", payload)
assert not payload.get("attached_instance"), "volume is still attached after instance delete"
assert payload.get("state") in ("ready", "detached"), "unexpected volume state: " + str(payload.get("state"))
' || fail "workspace volume was destroyed or left attached"

echo
echo "E2E PASSED: volume, create, ready, ssh, write, stop, daemon restart, start, read-back, delete ($(date -u +%Y-%m-%dT%H:%M:%SZ))"
echo "transcript: $TRANSCRIPT"
