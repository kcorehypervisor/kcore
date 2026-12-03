# Eval-only guard: services.kcore.containers evaluates cleanly alongside
# kcore-host without touching virtualisation.containerd or /etc/cni/net.d,
# mirrors ch-vm networkType/enableOutboundNat for ipMasq, and assigns container
# IPAM ranges disjoint from VM DHCP and static reservations.
{
  pkgs,
  lib,
  nixosSystem,
}:
let
  mkEval =
    extraConfig:
    nixosSystem {
      inherit (pkgs) system;
      modules = [
        ../modules/kcore-host.nix
        (_: {
          networking.hostName = "containers-eval";
          system.stateVersion = "25.11";
          boot.loader.grub.enable = false;
          fileSystems."/" = {
            device = "nodev";
            fsType = "tmpfs";
          };
          services.kcore.nodeAgent = {
            enable = true;
            package = pkgs.hello;
          };
        })
        extraConfig
      ];
    };

  eval = mkEval {
    ch-vm.vms.networks = {
      mgmt = {
        networkType = "nat";
        gatewayIP = "10.200.1.1";
        internalNetmask = "255.255.255.0";
      };
      lan = {
        networkType = "bridge";
        vlanId = 100;
        gatewayIP = "10.200.3.1";
        internalNetmask = "255.255.255.0";
      };
      overlay-nat = {
        networkType = "vxlan";
        vni = 100;
        enableOutboundNat = true;
        gatewayIP = "10.200.4.1";
        internalNetmask = "255.255.255.0";
      };
      overlay-iso = {
        networkType = "vxlan";
        vni = 101;
        enableOutboundNat = false;
        gatewayIP = "10.200.5.1";
        internalNetmask = "255.255.255.0";
      };
      very-long-network-name = {
        networkType = "nat";
        gatewayIP = "10.200.2.1";
        internalNetmask = "255.255.255.0";
      };
    };
    ch-vm.vms.virtualMachines.vm1 = {
      network = "mgmt";
      dhcpReservedIPv4 = "10.200.1.5";
    };
  };

  cfg = eval.config;
  longBridge = "kb-${builtins.substring 0 8 (builtins.hashString "sha256" "very-long-network-name")}";

  parseConflist =
    name: builtins.fromJSON cfg.environment.etc."kcore/cni/net.d/10-${name}.conflist".text;
  bridgePlugin = name: builtins.head (parseConflist name).plugins;
  ipamRange = name: builtins.head (builtins.head (bridgePlugin name).ipam.ranges);

  ipToInt =
    ip:
    let
      octets = map lib.toInt (lib.splitString "." ip);
    in
    (builtins.elemAt octets 0) * 16777216
    + (builtins.elemAt octets 1) * 65536
    + (builtins.elemAt octets 2) * 256
    + (builtins.elemAt octets 3);

  mgmtRange = ipamRange "mgmt";
  mgmtStart = ipToInt mgmtRange.rangeStart;
  mgmtEnd = ipToInt mgmtRange.rangeEnd;

  # Unsplittable /26 completely inside .10-.249 (10.200.9.128/26 -> .129..190).
  unsplittableEval = mkEval {
    ch-vm.vms.networks.tiny = {
      networkType = "nat";
      gatewayIP = "10.200.9.129";
      internalNetmask = "255.255.255.192";
    };
  };
  unsplittableFailures = lib.filter (a: !a.assertion) unsplittableEval.config.assertions;
in
assert cfg.services.kcore.containers.enable;
assert !(cfg.virtualisation.containerd.enable or false);
assert cfg.systemd.services ? kcore-containerd;
assert cfg.environment.etc ? "kcore/containerd/config.toml";
assert cfg.environment.etc ? "kcore/nerdctl.toml";
assert cfg.environment.etc ? "kcore/cni/net.d/99-kcore-bridge.conflist";
assert cfg.environment.etc ? "kcore/cni/net.d/10-mgmt.conflist";
assert cfg.environment.etc ? "kcore/cni/net.d/10-lan.conflist";
assert cfg.environment.etc ? "kcore/cni/net.d/10-overlay-nat.conflist";
assert cfg.environment.etc ? "kcore/cni/net.d/10-overlay-iso.conflist";
assert cfg.environment.etc ? "kcore/cni/net.d/10-very-long-network-name.conflist";
# NC-26: bridge names and ipMasq mirror ch-vm networkType + enableOutboundNat.
assert (bridgePlugin "mgmt").bridge == "kbr-mgmt";
assert (bridgePlugin "mgmt").ipMasq == true;
assert (bridgePlugin "lan").bridge == "kbr-lan";
assert (bridgePlugin "lan").ipMasq == false;
assert (bridgePlugin "overlay-nat").bridge == "kbr-overlay-nat";
assert (bridgePlugin "overlay-nat").ipMasq == true;
assert (bridgePlugin "overlay-iso").bridge == "kbr-overlay-iso";
assert (bridgePlugin "overlay-iso").ipMasq == false;
assert (bridgePlugin "very-long-network-name").bridge == longBridge;
# NC-27: container IPAM range on mgmt is disjoint from gateway (.1), static VM
# reservation (.5), VM deterministic reservations (.10-.249), and VM DHCP pool (.100-.199).
assert mgmtRange.subnet == "10.200.1.0/24";
assert mgmtRange.rangeStart == "10.200.1.250";
assert mgmtRange.rangeEnd == "10.200.1.254";
assert mgmtStart > ipToInt "10.200.1.249" && mgmtEnd < ipToInt "10.200.1.255";
assert !(mgmtStart <= ipToInt "10.200.1.5" && ipToInt "10.200.1.5" <= mgmtEnd);
assert !(mgmtStart <= ipToInt "10.200.1.100" && ipToInt "10.200.1.199" <= mgmtEnd);
# Valid config has no failing container assertions.
assert
  lib.filter (a: !a.assertion && lib.hasPrefix "services.kcore.containers:" a.message) cfg.assertions
  == [ ];
# Unsplittable network fails with a clear assertion message.
assert lib.any (
  a: lib.hasInfix "network 'tiny'" a.message && lib.hasInfix "disjoint" a.message
) unsplittableFailures;
assert cfg.systemd.services.kcore-node-agent.environment.NERDCTL_TOML == "/etc/kcore/nerdctl.toml";
assert lib.elem "kcore-containerd.service" cfg.systemd.services.kcore-node-agent.after;
pkgs.runCommand "containers-module-eval-ok" { } ''
  echo ok > "$out"
''
