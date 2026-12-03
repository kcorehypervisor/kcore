# Native container runtime for kcore nodes (kcore-owned containerd + nerdctl).
#
# Runs a dedicated containerd instance at /run/kcore-containerd/containerd.sock
# with its own root (/var/lib/kcore-containerd) and CNI config directory
# (/etc/kcore/cni/net.d) so it never collides with virtualisation.containerd
# or Kubernetes CNI (/etc/cni/net.d).
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.kcore.containers;

  bridgeName =
    name:
    let
      full = "kbr-${name}";
      hash = builtins.substring 0 8 (builtins.hashString "sha256" name);
      short = "kb-${hash}";
    in
    if builtins.stringLength full <= 15 then full else short;

  netmaskToCidr =
    mask:
    {
      "255.0.0.0" = 8;
      "255.255.0.0" = 16;
      "255.255.128.0" = 17;
      "255.255.192.0" = 18;
      "255.255.224.0" = 19;
      "255.255.240.0" = 20;
      "255.255.248.0" = 21;
      "255.255.252.0" = 22;
      "255.255.254.0" = 23;
      "255.255.255.0" = 24;
      "255.255.255.128" = 25;
      "255.255.255.192" = 26;
      "255.255.255.224" = 27;
      "255.255.255.240" = 28;
      "255.255.255.248" = 29;
      "255.255.255.252" = 30;
    }
    .${mask} or 24;

  pow2 = n: if n <= 0 then 1 else 2 * pow2 (n - 1);

  ipToInt =
    ip:
    let
      octets = map lib.toInt (lib.splitString "." ip);
    in
    (builtins.elemAt octets 0) * 16777216
    + (builtins.elemAt octets 1) * 65536
    + (builtins.elemAt octets 2) * 256
    + (builtins.elemAt octets 3);

  intToIp =
    n:
    let
      a = n / 16777216;
      b = n / 65536 - a * 256;
      c = n / 256 - a * 65536 - b * 256;
      d = n - a * 16777216 - b * 65536 - c * 256;
    in
    "${toString a}.${toString b}.${toString c}.${toString d}";

  internalCidr =
    netCfg:
    let
      ipInt = ipToInt netCfg.gatewayIP;
      prefix = netmaskToCidr (netCfg.internalNetmask or "255.255.255.0");
      hostBits = 32 - prefix;
      block = pow2 hostBits;
      network = ipInt / block * block;
    in
    "${intToIp network}/${toString prefix}";

  vmNetworks = if config ? ch-vm && config.ch-vm ? vms then config.ch-vm.vms.networks else { };
  vmMachines =
    if config ? ch-vm && config.ch-vm ? vms && config.ch-vm.vms ? virtualMachines then
      config.ch-vm.vms.virtualMachines
    else
      { };

  staticVmIpsForNetwork =
    netName:
    lib.concatLists (
      lib.mapAttrsToList (
        _: vmCfg:
        (lib.optional ((vmCfg.network or "") == netName && (vmCfg.dhcpReservedIPv4 or null) != null) (
          ipToInt vmCfg.dhcpReservedIPv4
        ))
        ++ (lib.concatMap (
          nic: lib.optional ((nic.network or "") == netName && (nic.ipv4 or null) != null) (ipToInt nic.ipv4)
        ) (vmCfg.extraNics or [ ]))
      ) vmMachines
    );

  subtractInterval =
    f: intervals:
    lib.concatMap (
      r:
      if f.end < r.start || f.start > r.end then
        [ r ]
      else
        (lib.optional (r.start < f.start) {
          inherit (r) start;
          end = f.start - 1;
        })
        ++ (lib.optional (r.end > f.end) {
          start = f.end + 1;
          inherit (r) end;
        })
    ) intervals;

  containerIpRange =
    netName: netCfg:
    let
      gwInt = ipToInt netCfg.gatewayIP;
      prefix = netmaskToCidr (netCfg.internalNetmask or "255.255.255.0");
      block = pow2 (32 - prefix);
      network = gwInt / block * block;
      broadcast = network + block - 1;
      gwBase = gwInt / 256 * 256;
      # Exclude gateway, VM dnsmasq dynamic pool (.100-.199) and deterministic
      # VM reservations (.10-.249), plus every explicit static VM reservation.
      forbidden = [
        {
          start = gwInt;
          end = gwInt;
        }
        {
          start = gwBase + 10;
          end = gwBase + 249;
        }
      ]
      ++ map (ip: {
        start = ip;
        end = ip;
      }) (staticVmIpsForNetwork netName);
      initial = lib.optional (broadcast - network >= 2) {
        start = network + 1;
        end = broadcast - 1;
      };
      available = lib.foldl' (acc: f: subtractInterval f acc) initial forbidden;
      pickBest =
        best: cur: if best == null || (cur.end - cur.start) > (best.end - best.start) then cur else best;
    in
    lib.foldl' pickBest null available;

  mkNetworkConflist =
    netName: netCfg:
    let
      br = bridgeName netName;
      netType = netCfg.networkType or "nat";
      ipMasq = netType == "nat" || (netType == "vxlan" && (netCfg.enableOutboundNat or true));
      hasGw = (netCfg.gatewayIP or "") != "";
      subnet = if hasGw then internalCidr netCfg else "10.89.0.0/24";
      range = if hasGw then containerIpRange netName netCfg else null;
      ipamRange = {
        inherit subnet;
      }
      // lib.optionalAttrs (hasGw && range != null) {
        rangeStart = intToIp range.start;
        rangeEnd = intToIp range.end;
        gateway = netCfg.gatewayIP;
      };
    in
    lib.nameValuePair "kcore/cni/net.d/10-${netName}.conflist" {
      mode = "0644";
      text = builtins.toJSON {
        cniVersion = "1.0.0";
        name = netName;
        plugins = [
          {
            type = "bridge";
            bridge = br;
            isGateway = true;
            inherit ipMasq;
            hairpinMode = true;
            ipam = {
              type = "host-local";
              ranges = [ [ ipamRange ] ];
              routes = [ { dst = "0.0.0.0/0"; } ];
            };
          }
          {
            type = "portmap";
            capabilities = {
              portMappings = true;
            };
          }
        ];
      };
    };

  networkConflists = lib.mapAttrs' mkNetworkConflist vmNetworks;

  networkRangeAssertions = lib.mapAttrsToList (
    netName: netCfg:
    let
      hasGw = (netCfg.gatewayIP or "") != "";
      range = if hasGw then containerIpRange netName netCfg else null;
    in
    {
      assertion = !hasGw || range != null;
      message = "services.kcore.containers: network '${netName}' (${
        if hasGw then internalCidr netCfg else "none"
      }) cannot be split to yield a container IPAM range disjoint from the gateway, VM DHCP pool (.100-.199), VM deterministic reservations (.10-.249), and static VM reservations.";
    }
  ) vmNetworks;
in
{
  options.services.kcore.containers = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Enable the kcore-owned containerd + nerdctl runtime for native containers.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = networkRangeAssertions;

    environment.systemPackages = with pkgs; [
      nerdctl
      cni-plugins
      runc
      iptables
    ];

    systemd.tmpfiles.rules = [
      "d /var/lib/kcore-containerd 0755 root root -"
      "d /var/lib/kcore-nerdctl 0755 root root -"
      "d /etc/kcore/cni/net.d 0755 root root -"
      "d /run/kcore-containerd 0755 root root -"
    ];

    environment.etc = {
      "kcore/containerd/config.toml" = {
        mode = "0644";
        text = ''
          version = 2
          root = "/var/lib/kcore-containerd"
          state = "/run/kcore-containerd"

          [grpc]
            address = "/run/kcore-containerd/containerd.sock"

          [debug]
            address = "/run/kcore-containerd/debug.sock"

          [plugins."io.containerd.internal.v1.restart"]
            interval = "10s"
        '';
      };

      "kcore/nerdctl.toml" = {
        mode = "0644";
        text = ''
          address         = "unix:///run/kcore-containerd/containerd.sock"
          namespace       = "kcore"
          snapshotter     = "overlayfs"
          cgroup_manager  = "systemd"
          cni_path        = "${pkgs.cni-plugins}/bin"
          cni_netconfpath = "/etc/kcore/cni/net.d"
          data_root       = "/var/lib/kcore-nerdctl"
        '';
      };

      "kcore/cni/net.d/99-kcore-bridge.conflist" = {
        mode = "0644";
        text = builtins.toJSON {
          cniVersion = "1.0.0";
          name = "bridge";
          plugins = [
            {
              type = "bridge";
              bridge = "kcore-cni0";
              isGateway = true;
              ipMasq = true;
              hairpinMode = true;
              ipam = {
                type = "host-local";
                ranges = [ [ { subnet = "10.88.0.0/16"; } ] ];
                routes = [ { dst = "0.0.0.0/0"; } ];
              };
            }
            {
              type = "portmap";
              capabilities = {
                portMappings = true;
              };
            }
          ];
        };
      };
    }
    // networkConflists;

    systemd.services.kcore-containerd = {
      description = "kcore containerd for native containers";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = with pkgs; [
        runc
        iptables
        iproute2
        cni-plugins
      ];
      serviceConfig = {
        Type = "notify";
        ExecStart = "${pkgs.containerd}/bin/containerd --config /etc/kcore/containerd/config.toml";
        Restart = "always";
        RestartSec = "5s";
        Delegate = true;
        KillMode = "process";
        LimitNOFILE = 1048576;
        LimitNPROC = "infinity";
        LimitCORE = "infinity";
        TasksMax = "infinity";
        OOMScoreAdjust = -999;
        RuntimeDirectory = "kcore-containerd";
        StateDirectory = "kcore-containerd";
      };
    };

    systemd.services.kcore-node-agent = lib.mkIf (config.services.kcore.nodeAgent.enable or false) {
      after = [ "kcore-containerd.service" ];
      wants = [ "kcore-containerd.service" ];
      path = [ pkgs.nerdctl ];
      environment = {
        NERDCTL_TOML = "/etc/kcore/nerdctl.toml";
      };
    };
  };
}
