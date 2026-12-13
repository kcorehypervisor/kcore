# Eval-only guard for modules/kcore-host-firewall.nix: claimed ports emit
# accept-then-drop and the base chain uses policy continue.
{
  pkgs,
  lib,
  nixosSystem,
}:
let
  eval = nixosSystem {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [
      ../modules/kcore-host-firewall.nix
      {
        networking.hostName = "host-fw-eval";
        system.stateVersion = "25.05";
        boot.loader.grub.enable = false;
        fileSystems."/" = {
          device = "nodev";
          fsType = "tmpfs";
        };
        kcore.hostFirewall = {
          enable = true;
          groups = [
            {
              name = "limburg-mgmt";
              interface = "br0";
              chains = [
                {
                  name = "mgmt";
                  policy = "return";
                }
              ];
              rules = [
                {
                  action = "jump";
                  jump = "mgmt";
                  protocol = "all";
                }
                {
                  chain = "mgmt";
                  protocol = "tcp";
                  hostPort = 22;
                  sourceCidr = "192.168.40.0/24";
                  iif = "br0";
                  action = "accept";
                }
              ];
            }
          ];
        };
      }
    ];
  };
  unit = eval.config.systemd.services.kcore-host-firewall;
  start = unit.serviceConfig.ExecStart;
  ruleset =
    let
      # ExecStart is "${nft}/bin/nft -f ${ruleset}"
      parts = lib.splitString " -f " start;
    in
    builtins.elemAt parts 1;
  text = builtins.readFile ruleset;
in
assert unit != null;
assert lib.hasInfix "policy continue" text;
assert lib.hasInfix "iifname \"br0\" jump limburg-mgmt-mgmt" text;
assert lib.hasInfix "tcp dport 22" text;
assert lib.hasInfix "ip saddr 192.168.40.0/24" text;
assert lib.hasInfix "tcp dport 22 drop" text;
pkgs.runCommand "host-firewall-module-eval" { } ''
  echo ok > "$out"
''
