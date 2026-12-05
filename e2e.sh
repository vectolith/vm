#!/bin/bash
set -uo pipefail
cd /home/sprite/work/vm_clone || exit 1
BIN=./target/debug/vectolith-vm
DATA=/home/sprite/vm-e2e
PORT=8099
BASE=http://127.0.0.1:$PORT
step() { echo "=== $*"; }

pkill -f vectolith-vmd 2>/dev/null; sleep 2
rm -rf "$DATA"; mkdir -p "$DATA"

export VECTOLITH_VM_DATA_DIR="$DATA"
export VECTOLITH_VM_LISTEN=127.0.0.1:$PORT

# The daemon enforces resource limits through a service-owned delegated cgroup
# v2 subtree and refuses to start without one.
: "${VECTOLITH_VM_CGROUP_ROOT:?set VECTOLITH_VM_CGROUP_ROOT to a delegated cgroup v2 subtree with cpu, memory and pids controllers enabled}"
export VECTOLITH_VM_CGROUP_ROOT

step "register application"
APP=$($BIN register-application --name e2e --external-key e2e-run --data-dir "$DATA" 2>&1 | tail -1)
echo "app=$APP"
step "register tenant"
TEN=$($BIN register-tenant --application-id "$APP" --subject e2e-user --data-dir "$DATA" 2>&1 | tail -1)
echo "tenant=$TEN"
step "register api key"
KEY=$($BIN register-api-key --application-id "$APP" --data-dir "$DATA" 2>&1 | tail -1)
echo "key prefix: $(echo "$KEY" | cut -c1-10)"
step "register image"
IMG=/home/sprite/ubuntu-tcg-devbox/images/ubuntu-noble-server-cloudimg-amd64.img
$BIN register-image --reference ubuntu-noble --guest-os linux --path "$IMG" --data-dir "$DATA" 2>&1 | tail -5
step "start daemon"
nohup ./target/debug/vectolith-vmd > /home/sprite/work/out/vmd.log 2>&1 &
for i in $(seq 1 40); do
  if curl -fsS "$BASE/readyz" >/dev/null 2>&1; then echo "ready after $i s"; break; fi
  sleep 1
done
curl -s "$BASE/readyz"; echo
step "create instance"
PUB=$(cat /home/sprite/.ssh/id_ed25519.pub)
BODY=$(python3 -c '
import json,os
print(json.dumps({
  "external_subject": "e2e-user",
  "idempotency_key": "e2e-run-1",
  "spec": {
    "profile": "standard",
    "resources": {"vcpus": 1, "memory_mib": 1024, "disk_capacity_bytes": 8589934592},
    "guest_os": "linux",
    "image_reference": "ubuntu-noble",
    "ssh_authorized_keys": [os.environ["PUB"]],
  },
}))
')
RESP=$(curl -s -X POST "$BASE/v1/applications/$APP/tenants/$TEN/instances" -H "x-api-key: $KEY" -H 'content-type: application/json' -d "$BODY")
echo "$RESP" | head -c 1200; echo
IID=$(echo "$RESP" | python3 -c 'import json,sys; print(json.load(sys.stdin)["instance"]["id"])' 2>/dev/null)
echo "instance=$IID"
if [ -z "$IID" ]; then echo "CREATE FAILED"; exit 1; fi
step "poll for ready"
ST=""
for i in $(seq 1 90); do
  J=$(curl -s "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID" -H "x-api-key: $KEY")
  ST=$(echo "$J" | python3 -c 'import json,sys; d=json.load(sys.stdin)["instance"]; print(d["state"], d.get("ssh_host_port"))' 2>/dev/null)
  echo "t=$((i*10))s state=$ST"
  case "$ST" in ready*) break;; failed*|deleted*) echo "$J" | head -c 600; break;; esac
  sleep 10
done
PORTF=$(echo "$ST" | awk '{print $2}')
step "ssh into guest on host port $PORTF"
timeout 90 ssh -i /home/sprite/.ssh/id_ed25519 -p "$PORTF" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=25 vectolith@127.0.0.1 'echo CONNECTED; uname -srm; nproc; free -m | head -2; id' 2>&1 | tail -12
step "stop"
curl -s -X POST "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID/stop" -H "x-api-key: $KEY" | head -c 300; echo
for i in $(seq 1 24); do
  ST=$(curl -s "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID" -H "x-api-key: $KEY" | python3 -c 'import json,sys; print(json.load(sys.stdin)["instance"]["state"])' 2>/dev/null)
  echo "stop poll: $ST"; if [ "$ST" = "stopped" ]; then break; fi; sleep 5
done
step "start again"
curl -s -X POST "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID/start" -H "x-api-key: $KEY" | head -c 300; echo
for i in $(seq 1 40); do
  ST=$(curl -s "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID" -H "x-api-key: $KEY" | python3 -c 'import json,sys; print(json.load(sys.stdin)["instance"]["state"])' 2>/dev/null)
  echo "start poll: $ST"; if [ "$ST" = "ready" ]; then break; fi; sleep 5
done
step "delete"
curl -s -X DELETE "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID" -H "x-api-key: $KEY" | head -c 300; echo
for i in $(seq 1 20); do
  ST=$(curl -s "$BASE/v1/applications/$APP/tenants/$TEN/instances/$IID" -H "x-api-key: $KEY" | python3 -c 'import json,sys; print(json.load(sys.stdin)["instance"]["state"])' 2>/dev/null)
  echo "delete poll: $ST"; if [ "$ST" = "deleted" ]; then break; fi; sleep 3
done
step "done"
