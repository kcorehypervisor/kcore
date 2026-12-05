# croit lab cutover

Phase 6 moves external PXE and Ceph installation ownership to croit. Every step
below is gated. This document does not authorize VM evacuation, server power
changes, disk writes, Ceph changes, or MikroTik changes.

## Required operator confirmation

Before any live change:

1. Run the relevant advise operation and answer every blocking question.
2. Produce a plan containing the exact machines, VM destinations, VLAN IDs,
   switch ports, addresses, DHCP owner, boot URLs, and rollback steps.
3. Show the plan to the operator.
4. Apply only after the operator explicitly confirms that plan.

Repeat advise and plan if inventory, health, or the selected management node
changes. A general approval to test croit is not approval for disk installation
or network changes.

## Gated sequence

### 1. Inventory and health

- Record all VM placements, Ceph health, storage watchers, machine service
  tags, BMC addresses, boot MACs, switch ports, and current boot order.
- Require Ceph `HEALTH_OK` and all placement groups active and clean.
- Confirm which Dell will be the croit management node and which nodes are
  installation targets.
- Verify current backups and the rollback access path to each BMC.

Gate: operator approves the named machines and confirms no disk wipe or install
has started.

### 2. Evacuate workloads

- Plan VM migrations away from every machine that croit may reboot or install.
- Preserve Ceph fencing and placement invariants during each migration.
- Verify each destination VM before proceeding to the next source machine.
- Confirm no live VMM still holds an RBD mapped for a machine to be serviced.

Gate: operator confirms the evacuation plan, then confirms the post-evacuation
state before any power or boot change.

### 3. Create the croit boot VLAN

- Plan the VLAN ID, subnet, gateway, DHCP range, DNS path, MTU, tagged uplinks,
  and untagged server ports.
- Keep the Ceph VLAN isolated from the uplink as designed. Do not repurpose its
  ports or subnet for boot traffic.
- Add the network to the kcore catalog with `dhcp_owner: "croit"` and
  `dhcp_enabled: false`.
- Verify the rendered Kea config has no subnet for the croit-owned network and
  that PowerDNS still serves its forward and reverse zones.

Gate: a network-device diff and rollback plan are shown to the operator. Apply
switch changes only after explicit confirmation.

### 4. Prepare the management node

- Install or configure croit only on the approved management node.
- Bind croit's DHCP/PXE service only to the approved boot VLAN.
- Verify routes, DNS, NTP, image checksums, and access to the kcore GRUB,
  kernel, and initrd artifacts.
- Register machines by service tag, BMC address, and boot MAC. Resolve every
  mismatch before enabling DHCP.
- Keep secrets outside Git and command output.

Gate: operator approves enabling croit's DHCP service. Capture packet evidence
that only croit answers on this VLAN.

### 5. Hand off one machine

- Choose one evacuated Dell.
- Set `boot_owner=external`, `boot_owner_kind=croit`, and its croit dashboard
  URL.
- Use a one-time PXE boot. Do not set persistent PXE during the first cutover.
- Follow `croit-direct-boot-spike.md`.
- Verify the dashboard shows “managed by croit” and retains power controls.

Gate: operator approves the one-machine power-on and direct-boot request.

### 6. Install or enroll

- Show the exact target disks, image, checksum, partitioning, encryption, and
  expected Ceph actions in a new plan.
- Apply to one machine at a time.
- Stop on any identity, disk, DHCP, PXE, or health mismatch.
- Do not add a Ceph member until the node identity and network paths have been
  verified after installation.

Gate: disk installation and Ceph membership each need explicit operator
confirmation. Approval of direct boot is not approval to write disks.

### 7. Expand or roll back

Expand only after the first machine survives reboot, returns to the intended
boot order, reports healthy, and passes workload checks. Repeat the same
advise/plan/confirm cycle for each additional machine.

Rollback:

- stop scheduling new croit direct boots;
- restore one-time HDD boot on affected machines;
- disable croit's DHCP service before returning DHCP ownership to Kea;
- remove `dhcp_owner` only in a reviewed plan that enables Kea for the subnet;
- revert the approved switch diff;
- keep affected machines powered off if ownership or disk state is uncertain.

Do not automate destructive rollback. Report the observed state and obtain
operator confirmation before each live action.
