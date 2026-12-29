#!/usr/bin/env bash
#
# ubuntu-tcg-devbox.sh
#
# Local Ubuntu 26.04 LTS dev box using QEMU TCG (software emulation).
# No cloud account, paid service, KVM, or nested virtualization required.
#
# Usage:
#   ./ubuntu-tcg-devbox.sh deps
#   ./ubuntu-tcg-devbox.sh preflight
#   ./ubuntu-tcg-devbox.sh prepare
#   ./ubuntu-tcg-devbox.sh start
#   ./ubuntu-tcg-devbox.sh verify
#   ./ubuntu-tcg-devbox.sh status
#   ./ubuntu-tcg-devbox.sh stop
#   ./ubuntu-tcg-devbox.sh snapshot [name]
#   ./ubuntu-tcg-devbox.sh new-overlay [name]
#   ./ubuntu-tcg-devbox.sh discard-overlay [name]
#   ./ubuntu-tcg-devbox.sh ssh [command...]
#   ./ubuntu-tcg-devbox.sh logs [console|evidence]
#   ./ubuntu-tcg-devbox.sh destroy [--purge]
#
# Defaults:
#   2 vCPU, 3072 MiB RAM, 24 GiB system disk, 16 GiB /work disk.
#   SSH forwarded to 127.0.0.1:2222.
#
# Override with environment variables, e.g.:
#   VM_CPUS=2 VM_RAM_MIB=3072 VM_SYSTEM_DISK=20G ./ubuntu-tcg-devbox.sh prepare
#
set -Eeuo pipefail
umask 077

ROOT="${VM_ROOT:-$HOME/ubuntu-tcg-devbox}"
STATE="$ROOT/state"
IMAGES="$ROOT/images"
SEEDS="$ROOT/seeds"
LOGS="$ROOT/logs"
RUN="$ROOT/run"
OVERLAYS="$ROOT/overlays"

VM_NAME="${VM_NAME:-ubuntu-dev}"
VM_CPUS="${VM_CPUS:-2}"
VM_RAM_MIB="${VM_RAM_MIB:-3072}"
VM_SYSTEM_DISK="${VM_SYSTEM_DISK:-24G}"
VM_WORK_DISK="${VM_WORK_DISK:-16G}"
SSH_PORT="${SSH_PORT:-2222}"
UBUNTU_VERSION="${UBUNTU_VERSION:-26.04}"
BASE_URL="${BASE_URL:-https://cloud-images.ubuntu.com/releases/${UBUNTU_VERSION}/release/ubuntu-${UBUNTU_VERSION}-server-cloudimg-amd64.img}"
BASE="$IMAGES/ubuntu-${UBUNTU_VERSION}-server-cloudimg-amd64.img"
BASE_SHA="$BASE.sha256"
OVERLAY="${OVERLAY:-$OVERLAYS/${VM_NAME}-ubuntu-${UBUNTU_VERSION}.qcow2}"
WORK_DISK="$IMAGES/${VM_NAME}-work.qcow2"
SEED_ISO="$SEEDS/${VM_NAME}-seed.iso"
PIDFILE="$RUN/qemu.pid"
QMP_SOCK="$RUN/qmp.sock"
SERIAL_LOG="$LOGS/console.log"
EVIDENCE="$LOGS/evidence.log"
SSH_KEY="${SSH_KEY:-$HOME/.ssh/id_ed25519}"
SSH_PUB="${SSH_PUB:-${SSH_KEY}.pub}"
GUEST_USER="${GUEST_USER:-dev}"

mkdir -p "$STATE" "$IMAGES" "$SEEDS" "$LOGS" "$RUN" "$OVERLAYS"
chmod 700 "$ROOT" "$STATE" "$IMAGES" "$SEEDS" "$LOGS" "$RUN" "$OVERLAYS"

now() { date -Is; }
say() { printf '[%s] %s\n' "$(now)" "$*"; }
die() { say "ERROR: $*" >&2; exit 1; }

record() {
  local label="$1"; shift
  local start rc
  start="$(now)"
  say "RUN: $*"
  set +e
  "$@" 2>&1 | tee -a "$EVIDENCE"
  rc=${PIPESTATUS[0]}
  set -e
  say "EXIT: $rc :: $label"
  printf '%s | exit=%s | command=' "$start" "$rc" >> "$EVIDENCE"
  printf '%q ' "$@" >> "$EVIDENCE"
  printf '\n' >> "$EVIDENCE"
  return "$rc"
}

have() { command -v "$1" >/dev/null 2>&1; }

detect_firmware() {
  [[ -r /usr/share/OVMF/OVMF_CODE_4M.fd ]] && printf '%s\n' /usr/share/OVMF/OVMF_CODE_4M.fd
}

detect_vars_template() {
  [[ -r /usr/share/OVMF/OVMF_VARS_4M.fd ]] && printf '%s\n' /usr/share/OVMF/OVMF_VARS_4M.fd
}

qemu_bin() {
  if have qemu-system-x86_64; then command -v qemu-system-x86_64
  elif have qemu-system-x86_64-spice; then command -v qemu-system-x86_64-spice
  else return 1
  fi
}

size_to_kib() {
  local value="$1" number suffix
  number="${value%[KkMmGgTt]}"
  suffix="${value##*[0-9.]}"
  [[ "$number" =~ ^[0-9]+([.][0-9]+)?$ ]] || return 1
  case "${suffix,,}" in
    k) awk -v n="$number" 'BEGIN {printf "%.0f", n}' ;;
    m) awk -v n="$number" 'BEGIN {printf "%.0f", n*1024}' ;;
    g|"") awk -v n="$number" 'BEGIN {printf "%.0f", n*1024*1024}' ;;
    t) awk -v n="$number" 'BEGIN {printf "%.0f", n*1024*1024*1024}' ;;
    *) return 1 ;;
  esac
}

deps() {
  local -a packages=(qemu-system-x86 qemu-utils cloud-image-utils genisoimage openssl curl)
  local -a command
  local rc

  command=(apt-get install -y "${packages[@]}")
  printf 'Command: '
  if (( EUID == 0 )); then
    printf 'DEBIAN_FRONTEND=noninteractive'
  else
    printf 'sudo DEBIAN_FRONTEND=noninteractive'
  fi
  printf ' %q' "${command[@]}"
  printf '\n'
  set +e
  if (( EUID == 0 )); then
    DEBIAN_FRONTEND=noninteractive "${command[@]}"
  else
    sudo DEBIAN_FRONTEND=noninteractive "${command[@]}"
  fi
  rc=$?
  set -e
  say "EXIT: $rc :: deps"
  return "$rc"
}

preflight() {
  local missing=0 qemu="" qemu_img="" available_kib
  local -a missing_bins=()
  say "Host preflight (TCG is accepted; KVM is optional)"
  qemu="$(command -v qemu-system-x86_64 2>/dev/null || true)"
  qemu_img="$(command -v qemu-img 2>/dev/null || true)"

  [[ -n "$qemu" ]] || missing_bins+=(qemu-system-x86_64)
  [[ -n "$qemu_img" ]] || missing_bins+=(qemu-img)
  have curl || missing_bins+=(curl)
  if ((${#missing_bins[@]})); then
    say "REQUIRED EXECUTABLES MISSING: ${missing_bins[*]}"
    say "FIX: sudo apt-get install -y qemu-system-x86 qemu-utils cloud-image-utils genisoimage"
    missing=1
  else
    say "REQUIRED OK: qemu-system-x86_64 ($qemu)"
    say "REQUIRED OK: qemu-img ($qemu_img)"
    say "REQUIRED OK: curl ($(command -v curl))"
  fi

  if have cloud-localds; then
    say "REQUIRED OK: seed media creator cloud-localds ($(command -v cloud-localds))"
  elif have xorriso || have genisoimage || have mkisofs; then
    say "REQUIRED OK: seed media creator available (cloud-localds unavailable; using ISO fallback)"
  else
    say "REQUIRED MISSING: seed media unavailable (cloud-localds, xorriso, genisoimage, mkisofs all absent)"
    say "FIX: sudo apt-get install -y qemu-system-x86 qemu-utils cloud-image-utils genisoimage"
    missing=1
  fi

  available_kib="$(df -Pk "$ROOT" 2>/dev/null | awk 'NR==2 {print $4}')"
  # qcow2 overlays are sparse: require the downloaded base image plus a
  # 10 GiB working allowance, with an independent hard floor of 8 GiB free.
  local base_size_bytes base_size_kib hard_floor_kib working_allowance_kib required_kib response_headers
  if response_headers="$(curl -sIL "$BASE_URL" 2>/dev/null)"; then
    base_size_bytes="$(printf '%s\\n' "$response_headers" | awk 'tolower($1) == "content-length:" {gsub("\\r","",$2); size=$2} END {if (size ~ /^[0-9]+$/) print size}')"
    if [[ "$base_size_bytes" =~ ^[0-9]+$ ]]; then
      base_size_kib=$(( (base_size_bytes + 1023) / 1024 ))
    else
      base_size_kib=0
    fi
  else
    base_size_kib=$(( 1024 * 1024 ))
    say "WARNING: cloud image size request failed; using 1 GiB estimate."
  fi
  hard_floor_kib=$(( 8 * 1024 * 1024 ))
  working_allowance_kib=$(( 10 * 1024 * 1024 ))
  required_kib=$(( base_size_kib + working_allowance_kib ))
  if [[ "$available_kib" =~ ^[0-9]+$ ]]; then
    if (( available_kib < hard_floor_kib )); then
      say "REQUIRED MISSING: filesystem has ${available_kib} KiB free; hard minimum is ${hard_floor_kib} KiB."
      missing=1
    else
      say "REQUIRED OK: filesystem hard floor met (${available_kib} KiB free; minimum ${hard_floor_kib} KiB)."
    fi
    if (( available_kib < 15 * 1024 * 1024 )); then
      say "WARNING: filesystem has under 15 GiB free (${available_kib} KiB); low headroom."
    fi
    if (( available_kib >= required_kib )); then
      say "SPACE OK: ${available_kib} KiB free; base-image allowance ${base_size_kib} KiB + 10 GiB working allowance."
    else
      say "WARNING: free space is below base-image size plus 10 GiB allowance (${required_kib} KiB); continuing because the 8 GiB hard floor is met."
    fi
  else
    say "REQUIRED MISSING: unable to determine writable filesystem free space."
    missing=1
  fi

  [[ -e /dev/kvm ]] && say "OPTIONAL: KVM device present" || say "WARNING: KVM unavailable; using TCG software emulation"
  if [[ -r /usr/share/OVMF/OVMF_CODE_4M.fd && -r /usr/share/OVMF/OVMF_VARS_4M.fd ]]; then
    say "OPTIONAL: matching OVMF 4M CODE/VARS files available"
  else
    say "WARNING: OVMF 4M firmware pair missing; SeaBIOS remains the default"
  fi
  have openssl && say "OPTIONAL: openssl available" || say "WARNING: optional openssl not found"

  if (( missing == 0 )); then
    say "PREFLIGHT PASS: all required host capabilities are present."
    return 0
  fi
  say "PREFLIGHT BLOCKED: one or more required host capabilities are missing."
  return 1
}

check_tools_for_prepare() {
  have curl || die "curl is required to fetch the official Ubuntu cloud image."
  have sha256sum || die "sha256sum is required to verify the image."
  have qemu-img || die "qemu-img is required to create qcow2 disks."
  have ssh-keygen || die "ssh-keygen is required to create an SSH key if none exists."
}

fetch_base() {
  local sums_url="${BASE_URL%/*}/SHA256SUMS"
  if [[ -s "$BASE" ]]; then
    say "Ubuntu base image already exists: $BASE"
  else
    say "Downloading official Ubuntu cloud image: $BASE_URL"
    curl --fail --silent --show-error --location --retry 3 --output "$BASE.part" "$BASE_URL"
    mv "$BASE.part" "$BASE"
  fi

  say "Fetching official checksum manifest: $sums_url"
  curl --fail --silent --show-error --location --retry 3 --output "$BASE_SHA.part" "$sums_url"
  mv "$BASE_SHA.part" "$BASE_SHA"

  local expected actual filename manifest_name
  filename="$(basename "$BASE")"
  # Ubuntu names the image by release (ubuntu-26.04-server-cloudimg-amd64.img) while
  # this script stores it with an ubuntu- prefix, so try the exact name first
  # and then the name without that prefix.
  manifest_name="$filename"
  expected="$(awk -v f="$filename" '$2 == f || $2 == "*" f {print $1; exit}' "$BASE_SHA")"
  if [[ -z "$expected" && "$filename" == ubuntu-* ]]; then
    manifest_name="${filename#ubuntu-}"
    expected="$(awk -v f="$manifest_name" '$2 == f || $2 == "*" f {print $1; exit}' "$BASE_SHA")"
  fi
  [[ -n "$expected" ]] || die "Could not find $filename (or $manifest_name) in official SHA256SUMS manifest."
  actual="$(sha256sum "$BASE" | awk '{print $1}')"
  say "SHA256 expected: $expected"
  say "SHA256 actual:   $actual"
  [[ "$expected" == "$actual" ]] || die "Ubuntu cloud image checksum mismatch."
  say "Ubuntu base image checksum verified."
}

validate_seed() {
  # The seed is written by an unquoted heredoc, so a bare $(...) is expanded while
  # the file is written. That is how `for _ in $(seq 1 20)` became `for _ in 1`
  # followed by 2, 3, ... at column 1, which cloud-init rejects as an invalid YAML
  # key - and the guest then boots with no user and no SSH key. Fail before boot.
  local seed="$SEEDS/user-data" line number=0
  [[ -s "$seed" ]] || die "cloud-init seed was not written: $seed"
  while IFS= read -r line; do
    number=$((number + 1))
    case "$line" in
      ""|\#*|" "*|"\t"*|-*|*:*) continue ;;
      *) die "cloud-init seed line $number starts at column 1 and would break the YAML: $line" ;;
    esac
  done < "$seed"
  grep -q 'for _ in \$(seq 1 20); do' "$seed" \
    || die "cloud-init seed lost its literal loop: a command substitution was expanded while writing it"
  say "Cloud-init seed validated: $number lines, substitutions intact."
}

ensure_ssh_key() {
  if [[ -s "$SSH_PUB" ]]; then
    say "Using existing public key: $SSH_PUB"
  else
    mkdir -p "$(dirname "$SSH_KEY")"
    say "No public key found; generating local Ed25519 key at $SSH_KEY"
    ssh-keygen -t ed25519 -N "" -f "$SSH_KEY" -C "${GUEST_USER}@${VM_NAME}"
  fi
}

write_cloud_init() {
  local pubkey
  pubkey="$(cat "$SSH_PUB")"
  cat > "$SEEDS/user-data" <<EOF
#cloud-config
hostname: ${VM_NAME}
manage_etc_hosts: true
users:
  - name: ${GUEST_USER}
    gecos: Local Development User
    groups: [adm, sudo]
    shell: /bin/bash
    sudo: ALL=(ALL) NOPASSWD:ALL
    lock_passwd: true
    ssh_authorized_keys:
      - ${pubkey}
ssh_pwauth: false
disable_root: true
package_update: true
packages:
  - openssh-server
  - git
  - curl
  - jq
  - build-essential
  - cmake
  - python3
  - python3-venv
  - tmux
  - rsync
  - ripgrep
  - htop
bootcmd:
  - |
    set -Eeuo pipefail
    for _ in \$(seq 1 20); do
      [ -b /dev/vdb ] && break
      sleep 0.25
    done
    if [ ! -b /dev/vdb ]; then
      exit 0
    fi
    # Never format a disk that already contains a filesystem. Older work disks
    # may carry a partition (vdb1); fresh disks are formatted whole, which
    # avoids depending on partitioning tools in the base cloud image.
    if blkid -o value -s TYPE /dev/vdb >/dev/null 2>&1; then
      exit 0
    fi
    if [ ! -b /dev/vdb1 ]; then
      mkfs.ext4 -F -L work /dev/vdb
    elif ! blkid -o value -s TYPE /dev/vdb1 >/dev/null 2>&1; then
      mkfs.ext4 -L work /dev/vdb1
    fi
runcmd:
  - [ mkdir, -p, /work ]
  - [ sh, -c, "/usr/local/sbin/ensure-work-mount" ]
  - [ mkdir, -p, /work/logs ]
  - [ chown, -R, ${GUEST_USER}:${GUEST_USER}, /work ]
write_files:
  - path: /usr/local/sbin/ensure-work-mount
    owner: root:root
    permissions: '0755'
    content: |
      #!/usr/bin/env bash
      set -Eeuo pipefail
      device="\$(findfs LABEL=work 2>/dev/null || true)"
      if [[ -z "\$device" || ! -b "\$device" ]]; then
        echo "ERROR: filesystem with LABEL=work was not found" >&2
        exit 1
      fi
      fstype="\$(blkid -o value -s TYPE "\$device")"
      if [[ "\$fstype" != "ext4" ]]; then
        echo "ERROR: LABEL=work must be ext4; found \$fstype" >&2
        exit 1
      fi
      uuid="\$(blkid -o value -s UUID "\$device")"
      [[ -n "\$uuid" ]] || { echo "ERROR: work filesystem has no UUID" >&2; exit 1; }
      mkdir -p /work
      if mountpoint -q /work; then
        mounted="\$(findmnt -nro UUID --target /work)"
        [[ "\$mounted" == "\$uuid" ]] || {
          echo "ERROR: /work is mounted from an unexpected filesystem (\$mounted)" >&2
          exit 1
        }
      else
        mount "UUID=\$uuid" /work
      fi
      if ! grep -Eq "^[[:space:]]*UUID=\${uuid}[[:space:]]+/work[[:space:]]+ext4([[:space:]]|\$)" /etc/fstab; then
        sed -i '\|[[:space:]]/work[[:space:]]|d' /etc/fstab
        printf 'UUID=%s /work ext4 defaults,nofail 0 2\\n' "\$uuid" >> /etc/fstab
      fi
  - path: /usr/local/bin/vm-task
    owner: root:root
    permissions: '0755'
    content: |
      #!/usr/bin/env bash
      set -Eeuo pipefail
      mkdir -p /work/logs
      stamp=\$(date -u +%Y%m%dT%H%M%SZ)
      logfile="/work/logs/\${stamp}.log"
      if [[ "\${1:-}" == "--" ]]; then shift; fi
      if [[ \$# -eq 0 ]]; then
        echo "Usage: vm-task COMMAND [ARG ...]"
        exit 2
      fi
      echo "[\$(date -Is)] COMMAND: \$*" | tee -a "\$logfile"
      set +e
      "\$@" 2>&1 | tee -a "\$logfile"
      rc=\${PIPESTATUS[0]}
      set -e
      echo "[\$(date -Is)] EXIT: \$rc" | tee -a "\$logfile"
      exit "\$rc"
  - path: /usr/local/bin/vm-task-start
    owner: root:root
    permissions: '0755'
    content: |
      #!/usr/bin/env bash
      set -Eeuo pipefail
      name="\${1:?Usage: vm-task-start NAME COMMAND [ARG ...]}"
      shift
      mkdir -p /work/logs
      logfile="/work/logs/\$(date -u +%Y%m%dT%H%M%SZ)-\${name}.log"
      cmd="\$(printf '%q ' "\$@")\$"
      tmux new-session -d -s "\$name" "vm-task \$cmd"
      echo "Started tmux session \$name"
  - path: /etc/motd
    content: |
      Local Ubuntu ${UBUNTU_VERSION} LTS TCG dev box.
      Use vm-task COMMAND ... for logged foreground tasks.
      Use tmux for interactive work; vm-task-start NAME COMMAND ... for detached tasks.
EOF

  cat > "$SEEDS/meta-data" <<EOF
instance-id: ${VM_NAME}-$(date +%s)
local-hostname: ${VM_NAME}
EOF

  if have cloud-localds; then
    cloud-localds "$SEED_ISO" "$SEEDS/user-data" "$SEEDS/meta-data"
    SEED_MODE="iso"
  elif have xorriso; then
    xorriso -as mkisofs -output "$SEED_ISO" -volid cidata -joliet -rock "$SEEDS/user-data" "$SEEDS/meta-data"
    SEED_MODE="iso"
  elif have genisoimage; then
    genisoimage -output "$SEED_ISO" -volid cidata -joliet -rock "$SEEDS/user-data" "$SEEDS/meta-data"
    SEED_MODE="iso"
  elif have mkisofs; then
    mkisofs -output "$SEED_ISO" -volid cidata -joliet -rock "$SEEDS/user-data" "$SEEDS/meta-data"
    SEED_MODE="iso"
  else
    die "Seed media unavailable: install cloud-localds (cloud-image-utils), xorriso, genisoimage, or mkisofs."
  fi
  printf '%s\\n' "$SEED_MODE" > "$STATE/seed-mode"
}

prepare() {
  if [[ -n "$(vm_pids)" ]]; then
    die "VM ${VM_NAME} is running (pid $(vm_pids | tr '\n' ' ')); run stop first so the disk images are not locked."
  fi
  check_tools_for_prepare
  preflight || say "Preflight reported optional limitations; continuing where required tools exist."
  ensure_ssh_key
  fetch_base
  write_cloud_init
  validate_seed

  if [[ ! -e "$OVERLAY" ]]; then
    say "Creating system overlay (${VM_SYSTEM_DISK}) backed by immutable base image."
    qemu-img create -f qcow2 -F qcow2 -b "$BASE" "$OVERLAY" "$VM_SYSTEM_DISK"
  else
    say "System overlay already exists; preserving it: $OVERLAY"
  fi

  if [[ ! -e "$WORK_DISK" ]]; then
    say "Creating separate /work disk (${VM_WORK_DISK})."
    qemu-img create -f qcow2 "$WORK_DISK" "$VM_WORK_DISK"
  else
    say "Work disk already exists; preserving it: $WORK_DISK"
  fi

  if [[ "${UEFI_MODE:-0}" == "1" ]]; then
    local code vars
    code="$(detect_firmware || true)"
    vars="$(detect_vars_template || true)"
    if [[ -n "$code" && -n "$vars" ]]; then
      cp "$code" "$STATE/OVMF_CODE_4M.fd"
      cp "$vars" "$STATE/OVMF_VARS_4M.fd"
      chmod u+w "$STATE/OVMF_VARS_4M.fd"
    else
      say "WARNING: requested UEFI but matching OVMF 4M CODE/VARS pair is missing; continuing with SeaBIOS."
      UEFI_MODE=0
    fi
  else
    say "Using default SeaBIOS; no OVMF/pflash arguments will be added."
  fi
  printf '%s\\n' "$UEFI_MODE" > "$STATE/uefi-mode"
  say "Prepared. Base image remains untouched."
  say "System overlay: $OVERLAY"
  say "Work disk:      $WORK_DISK"
  say "SSH:            ssh -p $SSH_PORT ${GUEST_USER}@127.0.0.1"
}

build_qemu_firmware_args() {
  QEMU_FIRMWARE_ARGS=()
  if [[ "${UEFI_MODE:-0}" == "1" ]]; then
    QEMU_FIRMWARE_ARGS+=(
      -drive "if=pflash,format=raw,readonly=on,file=$STATE/OVMF_CODE_4M.fd"
      -drive "if=pflash,format=raw,file=$STATE/OVMF_VARS_4M.fd"
    )
  fi
}

build_seed_drive_args() {
  SEED_DRIVE_ARGS=(-drive "file=$SEED_ISO,if=virtio,media=cdrom,readonly=on")
}

wait_for_ssh() {
  local timeout_seconds="${SSH_WAIT_TIMEOUT:-1800}"
  local started="$SECONDS" elapsed

  [[ "$timeout_seconds" =~ ^[0-9]+$ ]] || die "SSH_WAIT_TIMEOUT must be a non-negative integer."
      while :; do
        elapsed=$(( SECONDS - started ))
        say "SSH readiness attempt: elapsed ${elapsed}s"
        # Neither a TCP accept nor a banner is enough. QEMU's user-mode port
        # forward accepts the connection before the guest listens, and cloud-init
        # reinstalls openssh-server mid-boot, so sshd can emit a banner and then
        # restart. Readiness means an authenticated command actually ran.
        if timeout 40 ssh -o BatchMode=yes -o LogLevel=ERROR -o ConnectTimeout=10 \
          -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
          -p "$SSH_PORT" -i "$SSH_KEY" "$GUEST_USER@127.0.0.1" true >/dev/null 2>&1; then
          say "SSH login succeeded after ${elapsed}s; waiting for cloud-init to complete."
          local remaining=$(( timeout_seconds - elapsed ))
          if (( remaining <= 0 )); then
            remaining=60
          fi
          if timeout "$remaining" ssh -o BatchMode=yes -o LogLevel=ERROR -o ConnectTimeout=10 \
            -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
            -p "$SSH_PORT" -i "$SSH_KEY" "$GUEST_USER@127.0.0.1" \
            'cloud-init status --wait'; then
            say "cloud-init completed after $(( SECONDS - started ))s; guest is ready."
            return 0
          fi
          say "cloud-init did not complete within ${timeout_seconds}s. Last 40 lines of $SERIAL_LOG:"
          tail -n 40 "$SERIAL_LOG" 2>/dev/null || say "Serial console log is not present."
          return 1
        fi
    elapsed=$(( SECONDS - started ))
    if (( elapsed >= timeout_seconds )); then
      say "SSH readiness timed out after ${elapsed}s. Last 40 lines of $SERIAL_LOG:"
      tail -n 40 "$SERIAL_LOG" 2>/dev/null || say "Serial console log is not present."
      return 1
    fi
    sleep 2
  done
}

start_vm() {
  local wait_for_ssh_flag=0
  if [[ "${1:-}" == "--wait" ]]; then
    wait_for_ssh_flag=1
    shift
  fi
  [[ $# -eq 0 ]] || die "Usage: $0 start [--wait]"
  [[ -s "$BASE" && -d "$SEEDS" && -s "$OVERLAY" && -s "$WORK_DISK" ]] || die "Run prepare first."
  [[ -s "$STATE/seed-mode" ]] && SEED_MODE="$(cat "$STATE/seed-mode")" || SEED_MODE="iso"
  if [[ "${UEFI_MODE:-0}" == "1" ]]; then
    if [[ -s "$STATE/OVMF_CODE_4M.fd" && -s "$STATE/OVMF_VARS_4M.fd" ]]; then
      :
    else
      say "WARNING: requested UEFI but prepared OVMF files are missing; continuing with SeaBIOS."
      UEFI_MODE=0
    fi
  else
    UEFI_MODE=0
  fi
  if [[ -f "$PIDFILE" ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
    say "VM already running (PID $(cat "$PIDFILE"))."
    say "Serial console log: $SERIAL_LOG"
    if (( wait_for_ssh_flag )); then
      wait_for_ssh
    else
      say "Serial output: $SERIAL_LOG"
      say "Process state alone does not establish guest readiness. Use start --wait to wait for SSH."
    fi
    return $?
  fi
  rm -f "$PIDFILE" "$QMP_SOCK"
  : > "$SERIAL_LOG"
  say "Serial console log: $SERIAL_LOG"
  local qemu
  qemu="$(qemu_bin)" || die "QEMU executable missing."
  local -a args QEMU_FIRMWARE_ARGS SEED_DRIVE_ARGS
  build_qemu_firmware_args
  build_seed_drive_args
  # The comma belongs to the QEMU -accel option value, not to array syntax.
  # shellcheck disable=SC2054
  args=(
    -name "$VM_NAME" -machine pc -accel tcg,thread=multi -cpu max
    -smp "$VM_CPUS" -m "${VM_RAM_MIB}M"
    "${QEMU_FIRMWARE_ARGS[@]}"
    -drive "file=$OVERLAY,if=virtio,format=qcow2,cache=writeback"
    -drive "file=$WORK_DISK,if=virtio,format=qcow2,cache=writeback"
    "${SEED_DRIVE_ARGS[@]}"
    -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22"
    -device virtio-net-pci,netdev=net0
    -display none -serial "file:$SERIAL_LOG" -monitor none
    -qmp "unix:$QMP_SOCK,server=on,wait=off"
    -no-reboot -daemonize -pidfile "$PIDFILE"
  )
  say "Starting $VM_NAME with TCG (software emulation); expect slow CPU performance."
  say "Command: $qemu ${args[*]}"
  "$qemu" "${args[@]}"
  sleep 1
  [[ -s "$PIDFILE" ]] || die "QEMU did not create PID file. Inspect $SERIAL_LOG."
  say "QEMU process started: PID $(cat "$PIDFILE"). Guest boot is not yet verified."
  if (( wait_for_ssh_flag )); then
    wait_for_ssh
  else
    say "Use start --wait to wait for SSH readiness; QEMU running does not establish guest readiness."
  fi
}

verify_vm() {
  local target="${GUEST_USER}@127.0.0.1"
  local failed=0 output rc command
  local -a checks=(
    "uname -r"
    "systemctl is-active ssh"
    "bash -c 'set -euo pipefail; device=\$(findfs LABEL=work); expected=\$(readlink -f \"\$device\"); actual=\$(findmnt -nro SOURCE --target /work); actual=\$(readlink -f \"\$actual\"); fstype=\$(findmnt -nro FSTYPE --target /work); [[ \"\$expected\" == \"\$actual\" && \"\$fstype\" == ext4 ]]'"
    "python3 --version"
    "git --version"
    "tmux -V"
    "free -m"
  )

  for command in "${checks[@]}"; do
    set +e
        # LogLevel=ERROR keeps ssh's host-key warning out of the captured output.
        # The ssh exit status already carries the remote command's status, so no
        # string matching on output is needed (it broke on socket-activated ssh).
            output="$(ssh -o BatchMode=yes -o LogLevel=ERROR -o ConnectTimeout=10 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -p "$SSH_PORT" -i "$SSH_KEY" "$target" "$command" 2>&1)"
        rc=$?
        set -e
    if (( rc == 0 )); then
      say "PASS: $command"
    else
      say "FAIL: $command (exit $rc)"
      failed=1
    fi
    if [[ -n "$output" ]]; then
      printf '%s\n' "$output"
    else
      say "(no output)"
    fi
  done

  if (( failed )); then
    say "VERIFY FAILED."
    return 1
  fi
  say "VERIFY PASSED."
}
vm_pids() {
  pgrep -f "qemu-system-x86_64 .*-name ${VM_NAME}( |\$)" 2>/dev/null || true
}

kill_stray_qemu() {
  local pids
  pids="$(vm_pids)"
  [[ -n "$pids" ]] || return 0
  say "Stopping QEMU process(es) for ${VM_NAME} not tracked by the PID file: ${pids//$'\n'/ }"
  # shellcheck disable=SC2086
  kill -TERM $pids 2>/dev/null || true
  for _ in $(seq 1 15); do
    [[ -n "$(vm_pids)" ]] || break
    sleep 1
  done
  pids="$(vm_pids)"
  if [[ -n "$pids" ]]; then
    say "Process(es) ignored SIGTERM; sending SIGKILL."
    # shellcheck disable=SC2086
    kill -KILL $pids 2>/dev/null || true
    sleep 1
  fi
  rm -f "$QMP_SOCK"
}

stop_vm() {
  if [[ ! -f "$PIDFILE" ]]; then
    say "No PID file; VM is not recorded as running."
    kill_stray_qemu
    return 0
  fi
  local pid
  pid="$(cat "$PIDFILE")"
  if ! kill -0 "$pid" 2>/dev/null; then
    say "Stale PID file; removing it."
    rm -f "$PIDFILE" "$QMP_SOCK"
    kill_stray_qemu
    return 0
  fi
  say "Requesting graceful ACPI shutdown via QMP."
  if have socat && [[ -S "$QMP_SOCK" ]]; then
    printf '{"execute":"qmp_capabilities"}\r\n{"execute":"system_powerdown"}\r\n' | socat - "UNIX-CONNECT:$QMP_SOCK" || true
  elif have nc && [[ -S "$QMP_SOCK" ]]; then
    printf '{"execute":"qmp_capabilities"}\r\n{"execute":"system_powerdown"}\r\n' | nc -U "$QMP_SOCK" || true
  else
    say "No socat/nc QMP client; sending SIGTERM to QEMU (guest may not flush filesystem cleanly)."
    kill -TERM "$pid"
  fi
  for _ in $(seq 1 30); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 1
  done
      if kill -0 "$pid" 2>/dev/null; then
        say "Guest did not stop within 30s; sending SIGKILL to QEMU (pid ${pid})."
        kill -KILL "$pid" 2>/dev/null || true
        for _ in $(seq 1 10); do
          kill -0 "$pid" 2>/dev/null || break
          sleep 1
        done
      fi
      if kill -0 "$pid" 2>/dev/null; then
        say "QEMU pid ${pid} survived SIGKILL; leaving it and keeping the PID file."
        return 1
      fi
      rm -f "$PIDFILE" "$QMP_SOCK"
      say "VM stopped."
    }

status_vm() {
  if [[ -f "$PIDFILE" ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
    say "VM process is running: PID $(cat "$PIDFILE")"
  else
    say "VM process is stopped."
  fi
  say "System overlay: $OVERLAY"
  say "Work disk: $WORK_DISK"
  say "Serial log: $SERIAL_LOG"
  if have qemu-img && [[ -e "$OVERLAY" ]]; then
    qemu-img info --force-share "$OVERLAY" || say "WARNING: could not read system overlay info (it may be locked by the running VM)."
  fi
}

snapshot_vm() {
  local name="${1:-toolchain-ready}"
  [[ "$name" =~ ^[a-zA-Z0-9._-]+$ ]] || die "Snapshot name may contain only letters, digits, dot, underscore, hyphen."
  [[ -e "$OVERLAY" ]] || die "System overlay not found."
  if [[ -f "$PIDFILE" ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
    die "Stop the VM before snapshotting its qcow2 overlay."
  fi
  qemu-img snapshot -c "$name" "$OVERLAY"
  say "Snapshot created on system overlay: $name"
  say "This does not modify the pristine Ubuntu base image."
}

new_overlay() {
  local name="${1:-experiment-$(date +%Y%m%d-%H%M%S)}"
  [[ "$name" =~ ^[a-zA-Z0-9._-]+$ ]] || die "Overlay name may contain only letters, digits, dot, underscore, hyphen."
  [[ -e "$BASE" ]] || die "Pristine base image missing; run prepare first."
  local dest="$OVERLAYS/${name}.qcow2"
  [[ ! -e "$dest" ]] || die "Overlay already exists: $dest"
  qemu-img create -f qcow2 -F qcow2 -b "$BASE" "$dest" "$VM_SYSTEM_DISK"
  say "Created clean experiment overlay: $dest"
  say "Set OVERLAY='$dest' when starting a VM with this overlay."
}

discard_overlay() {
  local name="${1:-}"
  [[ -n "$name" ]] || die "Usage: $0 discard-overlay NAME"
  [[ "$name" =~ ^[a-zA-Z0-9._-]+$ ]] || die "Invalid overlay name."
  local dest="$OVERLAYS/${name}.qcow2"
  [[ "$dest" != "$OVERLAY" ]] || die "Refusing to delete the configured active overlay."
  [[ -e "$dest" ]] || die "Overlay not found: $dest"
  rm -f -- "$dest"
  say "Deleted disposable overlay: $dest"
}

    destroy_vm() {
      local mode="${1:-}"
      stop_vm || true
      if [[ -n "$(vm_pids)" ]]; then
        die "Refusing to delete disks while QEMU is still running (pid $(vm_pids | tr '\n' ' '))."
      fi
      rm -f -- "$OVERLAY" "$WORK_DISK" "$SEED_ISO" "$PIDFILE"
  say "Removed overlay, work disk, and seed for $VM_NAME"
  if [[ "$mode" == "--purge" ]]; then
    rm -rf -- "$ROOT"
    say "Purged all dev box state under $ROOT"
  fi
}

ssh_vm() {
  exec ssh -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/dev/null \
    -p "$SSH_PORT" -i "$SSH_KEY" "$GUEST_USER@127.0.0.1" "$@"
}

logs_vm() {
  local target="${1:-console}"
  case "$target" in
    console) tail -n 200 "$SERIAL_LOG" ;;
    evidence) cat "$EVIDENCE" ;;
    *) die "Unknown log target: $target (expected console or evidence)" ;;
  esac
}

UEFI_MODE=0
if [[ "${1:-}" == "--uefi" ]]; then
  UEFI_MODE=1
  shift
fi

case "${1:-}" in
  deps) deps ;;
  preflight) preflight ;;
  prepare) prepare ;;
  start) if [[ "${2:-}" == "--wait" ]]; then start_vm --wait; else start_vm; fi ;;
  verify) verify_vm ;;
  stop) stop_vm ;;
  status) status_vm ;;
  snapshot) snapshot_vm "${2:-toolchain-ready}" ;;
  new-overlay) new_overlay "${2:-}" ;;
  discard-overlay) discard_overlay "${2:-}" ;;
  destroy) destroy_vm "${2:-}" ;;
  ssh) ssh_vm "${@:2}" ;;
  logs) logs_vm "${2:-console}" ;;
  *)
    cat <<EOF
Usage: $0 [--uefi] {deps|preflight|prepare|start [--wait]|verify|stop|status|ssh [cmd...]|logs [console|evidence]|snapshot [name]|new-overlay [name]|discard-overlay name|destroy [--purge]}

Configuration:
  VM_ROOT=$ROOT
  VM_CPUS=$VM_CPUS
  VM_RAM_MIB=$VM_RAM_MIB
  VM_SYSTEM_DISK=$VM_SYSTEM_DISK
  VM_WORK_DISK=$VM_WORK_DISK
  SSH_PORT=$SSH_PORT
  SSH_KEY=$SSH_KEY

Guest SSH:
  ssh -p $SSH_PORT ${GUEST_USER}@127.0.0.1

Important:
  - TCG is software emulation; no /dev/kvm is required.
  - SeaBIOS is the default. Pass --uefi explicitly to use OVMF when installed.
  - QEMU runs as a host process only while the guest is running.
  - The pristine cloud image is checksum-verified and never modified.
  - The separate /work disk persists independently of system overlays.
  - Run deps to install the required host packages through apt-get.
EOF
    exit 2
    ;;
esac
