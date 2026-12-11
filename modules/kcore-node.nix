# Management-plane node configuration driven by /etc/nixos/kcore-node.json.
# Configures sshd, root authorized_keys, static interface addresses, metrics
# and dashboard bind addresses, and per-interface firewall ports.
{
  config,
  lib,
  ...
}:
let
  cfg = config.kcore.node;

  mgmtAddr = if cfg.managementAddress == "" then "0.0.0.0" else cfg.managementAddress;
  sshAddrs = if cfg.ssh.listenAddresses == [ ] then [ "0.0.0.0" ] else cfg.ssh.listenAddresses;

  parseCidr =
    cidr:
    let
      parts = lib.splitString "/" cidr;
    in
    {
      address = builtins.elemAt parts 0;
      prefixLength = lib.toInt (builtins.elemAt parts 1);
    };

  ifaceIpMap = lib.mapAttrs (_name: iface: map (c: (parseCidr c).address) iface.cidrs) cfg.interfaces;

  # Resolve which interface owns a given IPv4 address. Addresses not listed
  # under kcore.node.interfaces belong to the default-route bridge (br0).
  ownerOf =
    addr:
    let
      matches = lib.attrNames (lib.filterAttrs (_name: ips: builtins.elem addr ips) ifaceIpMap);
    in
    if matches != [ ] then builtins.head matches else "br0";

  mgmtPorts = [
    8443 # management HTTPS / dashboard (appliance console Manage URL)
    9090
    9091
    9092
    8428
  ];

  sshAll = builtins.elem "0.0.0.0" sshAddrs;
  mgmtAll = mgmtAddr == "0.0.0.0";

  sshIfaces = lib.unique (map ownerOf (builtins.filter (a: a != "0.0.0.0") sshAddrs));
  mgmtIfaces = lib.optional (!mgmtAll) (ownerOf mgmtAddr);
  allFwIfaces = lib.unique (sshIfaces ++ mgmtIfaces);

  portsForIface =
    iface:
    lib.unique (
      lib.optionals (builtins.elem iface sshIfaces) [ 22 ]
      ++ lib.optionals (builtins.elem iface mgmtIfaces) mgmtPorts
    );
in
{
  options.kcore.node = {
    managementAddress = lib.mkOption {
      type = lib.types.str;
      default = "0.0.0.0";
      description = ''
        IPv4 address for the kcore management plane (node-agent 9091,
        controller 9090, CRL 9092, dashboard 8443, metrics 8428).
        Empty string or "0.0.0.0" binds all interfaces.
      '';
    };

    ssh = {
      listenAddresses = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "IPv4 addresses sshd listens on. Empty means 0.0.0.0.";
      };

      authorizedKeys = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "SSH public keys installed for the root user.";
      };

      passwordAuthentication = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Whether sshd allows password authentication.";
      };
    };

    interfaces = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options.cidrs = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = "Static IPv4 CIDR addresses assigned to this interface.";
          };
        }
      );
      default = { };
      description = "Static IPv4 interface configurations keyed by interface name.";
    };
  };

  config = {
    services.openssh = {
      listenAddresses = map (addr: {
        inherit addr;
        port = 22;
      }) sshAddrs;
      settings.PasswordAuthentication = cfg.ssh.passwordAuthentication;
    };

    users.users.root.openssh.authorizedKeys.keys = lib.mkIf (
      cfg.ssh.authorizedKeys != [ ]
    ) cfg.ssh.authorizedKeys;

    networking.interfaces = lib.mapAttrs (_name: iface: {
      useDHCP = false;
      ipv4.addresses = map parseCidr iface.cidrs;
    }) cfg.interfaces;

    kcore.metrics = {
      listenAddress = mgmtAddr;
      server = {
        listenAddress = if mgmtAll then ":8428" else "${mgmtAddr}:8428";
        openFirewall = lib.mkDefault false;
      };
    };

    services.kcore.dashboard = {
      listenAddress = "${mgmtAddr}:8443";
      openFirewall = lib.mkDefault false;
    };

    networking.firewall = {
      allowedTCPPorts = lib.unique (lib.optionals sshAll [ 22 ] ++ lib.optionals mgmtAll mgmtPorts);
      interfaces = lib.genAttrs allFwIfaces (iface: {
        allowedTCPPorts = portsForIface iface;
      });
    };
  };
}
