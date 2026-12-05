# croit direct-boot spike

This spike tests whether one Dell can enter the kcore GRUB path through croit
without moving DHCP ownership back to Kea. It is a lab procedure, not
automation. Powering on a Dell, changing its boot order, or changing the lab
network requires the operator's explicit approval.

## Intended path

1. croit owns DHCP on the test boot subnet.
2. croit's `POST /servers/direct-boot` selects one Dell by its croit server ID
   and primary boot MAC.
3. The direct-boot configuration loads the architecture-matched kcore GRUB EFI
   binary from the provisioning HTTP service.
4. GRUB requests `/boot/config/<machine-id-or-mac>`.
5. A kcore-owned machine receives its normal kernel and initrd menu. A machine
   with `boot_owner=external` receives `exit`, returning control to firmware or
   the next configured boot path.

## Preparation

- Choose one evacuated Dell. Record its BMC address, croit server ID, service
  tag, and the MAC used for PXE. Do not power it on yet.
- Confirm the machine is present in the bare-metal provisioner and that its BMC
  details point at the same physical server.
- Register the kcore netboot image and verify these URLs from the croit
  management node:
  - `/boot/efi/x86_64/grub.efi`
  - `/boot/config/<test-machine-mac>`
  - the kernel and initrd URLs referenced by that GRUB config
- For a croit-owned test subnet, set `dhcp_owner: "croit"` and
  `dhcp_enabled: false`. Render the Kea configuration and verify the subnet is
  absent while its DNS zone remains present.
- For a tightly scoped test on a Kea-owned subnet, leave the network owner
  unchanged and mark only the Dell's reservation `ignored: true`. Verify Kea
  renders that MAC with `client-classes: ["DROP"]` and no IP address. Configure
  croit to answer only for that MAC. Do not let both servers offer addresses to
  the same client population.
- If croit should keep control after the test, set the machine's boot ownership
  to `external`, `boot_owner_kind` to `croit`, and `boot_owner_url` to the
  operator-facing croit server page.

## Direct-boot request

Use the request schema published by the installed croit version. The
`/servers/direct-boot` payload has changed between releases, so do not copy a
field list from another release. Export the exact request from croit's API
documentation or UI, then review it before sending.

```bash
export CROIT_API='https://croit.example/api'
export SERVER_ID='<one-evacuated-dell-id>'
export DIRECT_BOOT_JSON=/tmp/croit-direct-boot.json

# DIRECT_BOOT_JSON must select SERVER_ID and the Dell's boot MAC, and point the
# x86_64 UEFI boot artifact at the kcore GRUB EFI URL.
curl --fail-with-body \
  --request POST \
  --header "Authorization: Bearer $CROIT_TOKEN" \
  --header 'Content-Type: application/json' \
  --data-binary "@$DIRECT_BOOT_JSON" \
  "$CROIT_API/servers/direct-boot"
```

Keep the token outside the repository and shell history. Save the redacted
request and response with the test notes.

After the operator approves power and boot changes, set a one-time PXE boot
with `SetBootDevice(device=PXE, mode=ONCE)`. Do not make PXE persistent for the
spike. Power on the selected Dell and watch serial/BMC console output.

## Success checks

- No DHCP offer comes from Kea on the croit-owned subnet.
- croit identifies the expected Dell and MAC.
- Firmware reaches the kcore GRUB binary.
- A kcore-owned test entry loads the expected kernel and initrd.
- Switching the machine to external ownership makes the same GRUB request
  return `exit`, without removing power controls from the dashboard.
- A reboot without another direct-boot request returns to the original HDD
  order.

## Risks and rollback

- Two DHCP servers on one subnet can send conflicting addresses and boot
  options. Stop immediately if Kea is observed answering.
- A persistent PXE override can create a boot loop. Use one-time PXE and record
  the original boot order first.
- The wrong croit server ID or MAC can boot another host. Match the service tag,
  BMC address, and MAC before the request.
- GRUB, kernel, initrd, and API URLs must be reachable from the boot VLAN; do
  not expose controller services on unrelated networks to make the spike pass.
- Direct boot may bypass the installed OS but does not make disk writes safe.
  Use an evacuated server and do not run install or disk-check actions.

Rollback is to cancel the croit direct-boot entry, restore one-time HDD boot
with `SetBootDevice(device=HDD, mode=ONCE)`, and leave the machine powered off.
Any power-on, boot-order change, VLAN change, or lab cutover still requires the
operator's explicit confirmation.
