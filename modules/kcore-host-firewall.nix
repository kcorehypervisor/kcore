# Host firewall driven by node-attached security groups. Loads one
# `inet kcore-host` table ahead of nixos-fw (priority filter - 10) with
# `policy continue`, so only claimed ports get a verdict here.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.kcore.hostFirewall;

  groupChainName = group: chain: "${group}-${chain}";

  portMatch =
    port: portEnd:
    if portEnd > 0 && portEnd != port then "${toString port}-${toString portEnd}" else toString port;

  protoMatch =
    protocol:
    if protocol == "tcp" || protocol == "udp" then
      "${protocol} dport"
    else if protocol == "icmp" then
      "ip protocol icmp"
    else
      null;

  ruleMatch =
    group: rule:
    let
      iface = if rule.iif != "" then rule.iif else group.interface;
      proto = protoMatch rule.protocol;
      port =
        if rule.hostPort > 0 && (rule.protocol == "tcp" || rule.protocol == "udp") then
          " ${portMatch rule.hostPort rule.hostPortEnd}"
        else
          "";
      saddr =
        if rule.sourceCidr == "" || rule.sourceCidr == "0.0.0.0/0" then
          ""
        else
          "ip saddr ${rule.sourceCidr} ";
      iif = "iifname \"${iface}\" ";
    in
    if rule.action == "jump" then
      "${iif}${saddr}jump ${groupChainName group.name rule.jump}"
    else if proto == null && rule.protocol == "all" then
      "${iif}${saddr}${rule.action}"
    else if proto == "ip protocol icmp" then
      "${iif}${saddr}${proto} ${rule.action}"
    else if proto != null then
      "${iif}${saddr}${proto}${port} ${rule.action}"
    else
      null;

  claimsFor =
    group: rule:
    let
      iface = if rule.iif != "" then rule.iif else group.interface;
      end = if rule.hostPortEnd > 0 then rule.hostPortEnd else rule.hostPort;
      actionOk = builtins.elem rule.action [
        "accept"
        "drop"
        "reject"
      ];
      protoOk = builtins.elem rule.protocol [
        "tcp"
        "udp"
      ];
    in
    if actionOk && protoOk && rule.hostPort > 0 then
      lib.genList (i: {
        inherit iface;
        protocol = rule.protocol;
        port = rule.hostPort + i;
        chain = rule.chain;
      }) (end - rule.hostPort + 1)
    else
      [ ];

  claimDrop = claim: "iifname \"${claim.iface}\" ${claim.protocol} dport ${toString claim.port} drop";

  rulesForChain =
    group: chainName:
    let
      user = builtins.filter (r: r != null) (
        map (rule: ruleMatch group rule) (builtins.filter (rule: rule.chain == chainName) group.rules)
      );
      claims = lib.unique (
        lib.concatMap (rule: claimsFor group rule) (
          builtins.filter (rule: rule.chain == chainName) group.rules
        )
      );
      drops = map claimDrop claims;
    in
    user ++ drops;

  baseRules = lib.concatLists (map (group: rulesForChain group "") cfg.groups);

  namedChains = lib.concatLists (
    map (
      group:
      map (chain: {
        inherit group chain;
        nftName = groupChainName group.name chain.name;
        rules = rulesForChain group chain.name;
        isHook = chain.hook != "";
      }) group.chains
    ) cfg.groups
  );

  indent = rules: lib.concatMapStrings (rule: "      ${rule}\n") rules;

  ruleset = pkgs.writeText "kcore-host-firewall.nft" ''
    add table inet kcore-host
    delete table inet kcore-host
    table inet kcore-host {
      chain kcore-input {
        type filter hook input priority filter - 10; policy continue;
    ${indent ([ "ct state established,related accept" ] ++ baseRules)}  }
    ${lib.concatMapStrings (c: ''
        chain ${c.nftName} {
          ${
            if c.isHook then
              "type filter hook ${c.chain.hook} priority ${toString c.chain.priority}; policy ${c.chain.policy};"
            else
              ""
          }
      ${indent c.rules}  }
    '') namedChains}
    }
  '';
in
{
  options.kcore.hostFirewall = {
    enable = lib.mkEnableOption "kcore host firewall from node-attached security groups";

    groups = lib.mkOption {
      type = lib.types.listOf (
        lib.types.submodule {
          options = {
            name = lib.mkOption { type = lib.types.str; };
            interface = lib.mkOption {
              type = lib.types.str;
              default = "br0";
            };
            chains = lib.mkOption {
              type = lib.types.listOf (
                lib.types.submodule {
                  options = {
                    name = lib.mkOption { type = lib.types.str; };
                    hook = lib.mkOption {
                      type = lib.types.str;
                      default = "";
                    };
                    policy = lib.mkOption {
                      type = lib.types.str;
                      default = "return";
                    };
                    priority = lib.mkOption {
                      type = lib.types.int;
                      default = 0;
                    };
                  };
                }
              );
              default = [ ];
            };
            rules = lib.mkOption {
              type = lib.types.listOf (
                lib.types.submodule {
                  options = {
                    chain = lib.mkOption {
                      type = lib.types.str;
                      default = "";
                    };
                    action = lib.mkOption {
                      type = lib.types.str;
                      default = "accept";
                    };
                    jump = lib.mkOption {
                      type = lib.types.str;
                      default = "";
                    };
                    protocol = lib.mkOption {
                      type = lib.types.str;
                      default = "tcp";
                    };
                    hostPort = lib.mkOption {
                      type = lib.types.int;
                      default = 0;
                    };
                    hostPortEnd = lib.mkOption {
                      type = lib.types.int;
                      default = 0;
                    };
                    sourceCidr = lib.mkOption {
                      type = lib.types.str;
                      default = "0.0.0.0/0";
                    };
                    iif = lib.mkOption {
                      type = lib.types.str;
                      default = "";
                    };
                  };
                }
              );
              default = [ ];
            };
          };
        }
      );
      default = [ ];
      description = "Node-attached security groups rendered into inet kcore-host.";
    };
  };

  config = lib.mkIf (cfg.enable && cfg.groups != [ ]) {
    networking.nftables.enable = true;

    systemd.services.kcore-host-firewall = {
      description = "kcore host firewall from security groups";
      after = [ "nftables.service" ];
      wants = [ "nftables.service" ];
      wantedBy = [ "multi-user.target" ];
      reloadIfChanged = true;
      path = [ pkgs.nftables ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${pkgs.nftables}/bin/nft -f ${ruleset}";
        ExecReload = "${pkgs.nftables}/bin/nft -f ${ruleset}";
      };
      preStop = ''
        nft delete table inet kcore-host 2>/dev/null || true
      '';
    };
  };
}
