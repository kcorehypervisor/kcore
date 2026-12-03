#!/usr/bin/env bash
# End-to-end check of the software RAID1 install path in a UEFI QEMU VM:
#   1. boot the kcoreOS ISO with two blank NVMe disks and a second (management) NIC
#   2. install through `kctl apply -f` (Cluster + NodeInstall with raid and listen)
#   3. boot from the disks, verify both md arrays, LUKS root, data mount, ESP mirror,
#      and that node-agent/controller/dashboard/sshd listen only on the management IP
#   4. boot with only nvme0, then with only nvme1 (degraded), same checks
#
# Usage: scripts/test-raid-install-vm.sh [ISO] [WORKDIR]
# Env:   REUSE=1 skips the install and re-runs the boot checks on the existing disks.
# Needs: /dev/kvm, nix (qemu, OVMF, sshpass, openssl are fetched), target/debug/kctl.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ISO="${1:-$REPO_ROOT/result-iso/iso/$(ls "$REPO_ROOT/result-iso/iso/" | head -n1)}"
WORK="${2:-${TMPDIR:-/tmp}/kcore-raid-vm}"
KCTL="${KCTL:-$REPO_ROOT/target/debug/kctl}"
DISK_SIZE="${DISK_SIZE:-40G}"
OS_SIZE="${OS_SIZE:-12G}"
LIVE_SSH_PORT="${LIVE_SSH_PORT:-12222}"  # live ISO: net0 -> guest eth0:22
AGENT_PORT="${AGENT_PORT:-19091}"      # live ISO: net0 -> guest eth0:9091
MGMT_NET="10.99.0.0/24"                # management network on net1 (QEMU user net)
# 10.99.0.15 is the address QEMU user networking hands out, so the host forward
# (no explicit guest address) reaches the static management IP after install.
MGMT_IP="10.99.0.15"
MGMT_CIDR="$MGMT_IP/24"
MGMT_SSH_PORT="${MGMT_SSH_PORT:-12223}" # installed node: host -> $MGMT_IP:22

QEMU="$(nix build --no-link --print-out-paths nixpkgs#qemu_kvm)/bin"
OVMF="$(nix build --no-link --print-out-paths nixpkgs#OVMF.fd)/FV"
SSHPASS="$(nix build --no-link --print-out-paths nixpkgs#sshpass)/bin/sshpass"
OPENSSL="$(nix build --no-link --print-out-paths nixpkgs#openssl.bin)/bin/openssl"

log() { printf '\n==> %s\n' "$*"; }
die() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }

[ -f "$ISO" ] || die "ISO not found: $ISO"
[ -x "$KCTL" ] || die "kctl not found: $KCTL (cargo build -p kctl)"
[ -w /dev/kvm ] || die "/dev/kvm is not writable"

# REUSE=1 keeps the disks and the management NIC name from the earlier install.
if [ "${REUSE:-0}" != "1" ]; then
  rm -rf "$WORK"
  mkdir -p "$WORK/home"
  "$QEMU/qemu-img" create -q -f qcow2 "$WORK/nvme0.qcow2" "$DISK_SIZE"
  "$QEMU/qemu-img" create -q -f qcow2 "$WORK/nvme1.qcow2" "$DISK_SIZE"
  cp "$OVMF/OVMF_VARS.fd" "$WORK/vars.fd"
  chmod u+w "$WORK/vars.fd"
else
  [ -f "$WORK/listen-nic" ] || die "REUSE=1 needs $WORK/listen-nic from a previous run"
fi

# SSH goes to the live ISO on net0 until install; afterwards to the
# management NIC (net1) only. net0 must never reuse the management port.
SSH_PORT="$LIVE_SSH_PORT"
VM_PID=""
# vm_alive: true only while the QEMU child is running (an exited, unreaped
# child is a zombie and must not count as alive).
vm_alive() {
  [ -n "${VM_PID:-}" ] && [ -n "$(ps -o stat= -p "$VM_PID" 2>/dev/null | grep -v '^Z')" ]
}

# Wait until nothing listens on the management forward port, so the next
# QEMU instance can bind it.
wait_port_free() {
  local port="$1"
  for _ in $(seq 1 60); do
    ss -ltnH "sport = :$port" | grep -q . || return 0
    sleep 1
  done
  die "port $port still in use"
}

stop_vm() {
  if [ -n "${VM_PID:-}" ] && vm_alive; then
    kill "$VM_PID" 2>/dev/null || true
    # Escalate to SIGKILL after 60s, then reap the child so its host
    # port forwards (the management SSH port) are released before the next VM.
    ( sleep 60; kill -9 "$VM_PID" 2>/dev/null ) &
    local watchdog=$!
    wait "$VM_PID" 2>/dev/null || true
    kill "$watchdog" 2>/dev/null || true
    wait "$watchdog" 2>/dev/null || true
  fi
  VM_PID=""
}
trap stop_vm EXIT

# start_vm <tag> <with-iso:yes|no> <disk indexes...>
start_vm() {
  local tag="$1" with_iso="$2"
  shift 2
  local args=(
    -enable-kvm -machine q35 -cpu host -smp 6 -m 12288
    -drive "if=pflash,format=raw,readonly=on,file=$OVMF/OVMF_CODE.fd"
    -drive "if=pflash,format=raw,file=$WORK/vars.fd"
    -netdev "user,id=net0,hostfwd=tcp::$LIVE_SSH_PORT-:22,hostfwd=tcp::$AGENT_PORT-:9091"
    -device virtio-net-pci,netdev=net0
    -netdev "user,id=net1,net=$MGMT_NET,hostfwd=tcp:127.0.0.1:$MGMT_SSH_PORT-:22"
    -device virtio-net-pci,netdev=net1
    -display none -serial "file:$WORK/serial-$tag.log"
  )
  local i
  for i in "$@"; do
    args+=(-drive "file=$WORK/nvme$i.qcow2,if=none,id=n$i,format=qcow2")
    args+=(-device "nvme,drive=n$i,serial=KCRAID$i,bootindex=$((i + 1))")
  done
  if [ "$with_iso" = "yes" ]; then
    args+=(-drive "file=$ISO,if=none,id=cd,media=cdrom,readonly=on")
    args+=(-device ide-cd,drive=cd,bootindex=0)
  fi
  wait_port_free "$MGMT_SSH_PORT"
  "$QEMU/qemu-system-x86_64" "${args[@]}" &
  VM_PID=$!
}

vm_ssh() {
  "$SSHPASS" -p kcore ssh -q -p "$SSH_PORT" \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o ConnectTimeout=5 -o ServerAliveInterval=10 -o ServerAliveCountMax=6 \
    -o PreferredAuthentications=password root@127.0.0.1 "$@"
}

wait_ssh() {
  local deadline=$((SECONDS + ${1:-600}))
  until vm_ssh true 2>/dev/null; do
    vm_alive || die "VM exited while waiting for SSH"
    [ $SECONDS -lt $deadline ] || die "timed out waiting for SSH"
    sleep 5
  done
}

wait_vm_exit() {
  local deadline=$((SECONDS + ${1:-3600}))
  while vm_alive; do
    [ $SECONDS -lt $deadline ] || die "timed out waiting for VM to finish"
    sleep 10
  done
  VM_PID=""
}

run_install() {
  log "Booting ISO with two blank NVMe disks and a management NIC"
  start_vm iso yes 0 1
  wait_ssh 600
  vm_ssh 'until ss -ltn | grep -q ":9091 "; do sleep 2; done'
  vm_ssh 'lsblk -d -o NAME,SIZE,SERIAL,TYPE'

  VM_IP="$(vm_ssh "ip -4 route get 1.1.1.1 | awk '{for(i=1;i<=NF;i++) if(\$i==\"src\") print \$(i+1)}'")"
  log "Live ISO guest IP: $VM_IP"

  # The management NIC is the one that is not the default-route NIC.
  LISTEN_NIC="$(vm_ssh 'def=$(ip -4 route show default | awk "NR==1{print \$5}"); for i in $(ls /sys/class/net); do [ "$i" = lo ] || [ "$i" = "$def" ] || { echo "$i"; break; }; done')"
  [ -n "$LISTEN_NIC" ] || die "no second NIC found in the live guest"
  echo "$LISTEN_NIC" > "$WORK/listen-nic"
  log "Management NIC: $LISTEN_NIC (will carry $MGMT_CIDR after install)"

  cat > "$WORK/cluster.yaml" <<EOF
kind: Cluster
metadata:
  name: raidvm
spec:
  controller: $VM_IP:9090
---
kind: NodeInstall
metadata:
  name: raidvm-node
spec:
  node: 127.0.0.1:$AGENT_PORT
  runController: true
  dcId: DC1
  storageBackend: filesystem
  insecure: true
  raid:
    level: 1
    osSize: $OS_SIZE
    disks:
      - /dev/nvme0n1
      - /dev/nvme1n1
  listen:
    interface: $LISTEN_NIC
    address: $MGMT_CIDR
EOF

  log "kctl apply -f cluster.yaml (Cluster + NodeInstall raid + listen)"
  HOME="$WORK/home" "$KCTL" apply -f "$WORK/cluster.yaml"

  log "Waiting for install-to-disk to finish (log: $WORK/install.log)"
  # The installer reboots on success and the live ISO keeps its log on tmpfs,
  # so stream it out while the VM is still up.
  # Reconnect if the stream drops; each reconnect replays the log from the top.
  (
    while :; do
      vm_ssh 'until ls /var/log/kcore/install-to-disk-*.log >/dev/null 2>&1; do sleep 1; done
        exec tail -n +1 -F /var/log/kcore/install-to-disk-*.log' 2>/dev/null
      sleep 5
    done
  ) >"$WORK/install.log" &
  TAIL_PID=$!
  local deadline=$((SECONDS + 3600))
  local rc
  until grep -q "Installation complete" "$WORK/install.log"; do
    # The live system builds kcoreOS in RAM and can be too busy to answer SSH;
    # only pgrep's "no match" (exit 1) means the installer is gone.
    rc=0
    vm_ssh 'pgrep -f "[b]in/install-to-disk" >/dev/null' 2>/dev/null || rc=$?
    if [ "$rc" -eq 1 ]; then
      sleep 5
      grep -q "Installation complete" "$WORK/install.log" && break
      tail -n 40 "$WORK/install.log" >&2
      die "install-to-disk exited without completing (see $WORK/install.log)"
    fi
    [ $SECONDS -lt $deadline ] || die "install did not finish within an hour"
    sleep 10
  done
  grep -E "Seeded secondary ESP|RAID1 OS/data|Management plane" "$WORK/install.log" || true
  sleep 20
  pkill -P "$TAIL_PID" 2>/dev/null || true
  kill "$TAIL_PID" 2>/dev/null || true
  stop_vm
}

verify_listen() {
  local listen_nic
  listen_nic="$(cat "$WORK/listen-nic")"

  vm_ssh "ip -4 -o addr show dev $listen_nic | grep -q ' $MGMT_IP/24'" ||
    die "management NIC $listen_nic does not carry $MGMT_CIDR"

  # Every management port must be bound to the management IP only.
  # Services start after network-online; give them time before asserting.
  local listeners port missing
  for _ in $(seq 1 60); do
    listeners="$(vm_ssh 'ss -ltnH')"
    missing=""
    for port in 22 9090 9091 9092 9443 8428 9100; do
      echo "$listeners" | awk '{print $4}' | grep -qx "$MGMT_IP:$port" || missing="$missing $port"
    done
    [ -z "$missing" ] && break
    sleep 2
  done
  for port in 22 9090 9091 9092 9443 8428 9100; do
    echo "$listeners" | awk '{print $4}' | grep -qx "$MGMT_IP:$port" ||
      die "port $port is not listening on $MGMT_IP"
    if echo "$listeners" | awk '{print $4}' | grep -Eq "^(0\.0\.0\.0|\*|\[::\]|::):$port$"; then
      die "port $port is also listening on all addresses"
    fi
  done
  echo "listeners OK: 22, 9090, 9091, 9092, 9443, 8428, 9100 on $MGMT_IP only"

  # Nothing answers on the other (public) addresses.
  local open
  open="$(vm_ssh "for ip in \$(ip -4 -o addr show scope global | awk '{print \$4}' | cut -d/ -f1); do
      [ \"\$ip\" = $MGMT_IP ] && continue
      timeout 3 bash -c \"</dev/tcp/\$ip/9091\" 2>/dev/null && echo \"OPEN \$ip:9091\"
      timeout 3 bash -c \"</dev/tcp/\$ip/22\" 2>/dev/null && echo \"OPEN \$ip:22\"
    done; true")"
  [ -z "$open" ] || die "management ports reachable on other addresses: $open"
  echo "public addresses: 9091 and 22 closed"

  # The node certificate names the management IP, so the controller can dial it there.
  vm_ssh 'cat /etc/kcore/certs/node.crt' >"$WORK/node.crt"
  "$OPENSSL" x509 -in "$WORK/node.crt" -noout -ext subjectAltName | grep -q "IP Address:$MGMT_IP" ||
    die "node certificate SAN does not include $MGMT_IP"
  echo "node certificate SAN includes $MGMT_IP"
}

verify_installed() {
  local expect="$1"
  # SSH is up before multi-user.target; unit checks need the boot finished.
  vm_ssh 'systemctl is-system-running --wait >/dev/null || true'
  vm_ssh 'cat /proc/mdstat'
  vm_ssh 'lsblk -o NAME,SIZE,TYPE,FSTYPE,MOUNTPOINT'
  vm_ssh 'findmnt -no SOURCE /' | grep -q '/dev/mapper/cryptroot' || die "/ is not on cryptroot"
  vm_ssh 'cryptsetup status cryptroot | grep -q "device:.*/dev/md"' || die "cryptroot is not backed by an md array"
  vm_ssh 'findmnt -no SOURCE /var/lib/kcore/volumes | grep -q "^/dev/md"' || die "/var/lib/kcore/volumes is not on md"
  local md_count
  md_count="$(vm_ssh "grep -c '^md' /proc/mdstat")"
  [ "$md_count" -ge 2 ] || die "expected 2 md arrays, found $md_count"
  verify_listen
  if [ "$expect" = "clean" ]; then
    vm_ssh "grep -A1 '^md' /proc/mdstat | grep -c '\[UU\]'" | grep -q '^2$' ||
      die "arrays are not both [UU]"
    vm_ssh 'systemctl is-active kcore-esp-sync.path' | grep -q '^active$' || die "kcore-esp-sync.path is not active"
    vm_ssh 'systemctl show -p Result kcore-esp-sync.service' | grep -q 'Result=success' ||
      die "kcore-esp-sync.service failed"
    vm_ssh 'set -e
      esp2=$(grep -o "/dev/disk/by-partuuid/[^ ;]*" /etc/kcore/esp-sync.sh | head -n1)
      m=$(mktemp -d); mount -o ro "$esp2" "$m"
      diff -r /boot "$m" >/dev/null; rc=$?
      umount "$m"; rmdir "$m"; exit $rc' || die "secondary ESP differs from /boot"
  else
    vm_ssh "grep -A1 '^md' /proc/mdstat"
  fi
  vm_ssh 'systemctl is-system-running || true'
  vm_ssh 'systemctl --failed --no-pager || true'
}

if [ "${REUSE:-0}" != "1" ]; then
  run_install
fi

# After install the node is reached on its management IP only.
SSH_PORT="$MGMT_SSH_PORT"

log "Booting installed system from both disks"
start_vm disks no 0 1
wait_ssh 600
verify_installed clean
vm_ssh 'sync; poweroff' 2>/dev/null || true
wait_vm_exit 120 || stop_vm

log "Degraded boot: nvme0 only"
start_vm only0 no 0
wait_ssh 600
verify_installed degraded
vm_ssh 'sync; poweroff' 2>/dev/null || true
wait_vm_exit 120 || stop_vm

log "Degraded boot: nvme1 only (primary ESP gone)"
start_vm only1 no 1
wait_ssh 600
verify_installed degraded
vm_ssh 'sync; poweroff' 2>/dev/null || true
wait_vm_exit 120 || stop_vm

log "PASS: RAID1 install, management-only listen, clean boot, and both degraded boots succeeded"
