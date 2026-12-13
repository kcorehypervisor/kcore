# Eval-only guard: modules/kcore-node.nix wires managementAddress, sshd
# listenAddresses/passwordAuthentication/authorizedKeys, static interfaces,
# dashboard/metrics bind addresses, and per-interface firewall ports, while
# keeping the default 0.0.0.0 behaviour when kcore.node is not configured.
{
  pkgs,
  lib,
  nixosSystem,
}:
let
  mkEval =
    extraModules:
    nixosSystem {
      inherit (pkgs) system;
      modules = [
        ../modules/kcore-host.nix
        ../modules/kcore-node.nix
        (_: {
          networking.hostName = "node-module-eval";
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
          services.kcore.controller = {
            enable = true;
            package = pkgs.hello;
          };
          services.kcore.dashboard = {
            enable = true;
            package = pkgs.hello;
          };
        })
      ]
      ++ extraModules;
    };

  configured =
    (mkEval [
      {
        kcore.node = {
          managementAddress = "203.0.113.10";
          ssh = {
            listenAddresses = [
              "203.0.113.10"
              "198.51.100.2"
            ];
            authorizedKeys = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest admin@laptop" ];
            passwordAuthentication = false;
          };
          interfaces.enp2s0f1np1.cidrs = [ "198.51.100.2/24" ];
        };
      }
    ]).config;

  unconfigured = (mkEval [ ]).config;

  sshAddrs = map (a: a.addr) configured.services.openssh.listenAddresses;
  defaultSshAddrs = map (a: a.addr) unconfigured.services.openssh.listenAddresses;
in
assert lib.assertMsg (
  builtins.elem "203.0.113.10" sshAddrs && builtins.elem "198.51.100.2" sshAddrs
) "sshd listenAddresses must contain both 203.0.113.10 and 198.51.100.2";
assert lib.assertMsg (
  configured.services.openssh.settings.PasswordAuthentication == false
) "PasswordAuthentication must be false";
assert lib.assertMsg (
  configured.networking.interfaces.enp2s0f1np1.ipv4.addresses == [
    {
      address = "198.51.100.2";
      prefixLength = 24;
    }
  ]
) "static address 198.51.100.2/24 must be set on enp2s0f1np1";
assert lib.assertMsg (
  configured.networking.interfaces.enp2s0f1np1.useDHCP == false
) "useDHCP must be false on static interface enp2s0f1np1";
assert lib.assertMsg
  (lib.hasPrefix "203.0.113.10:" configured.services.kcore.dashboard.listenAddress)
  "dashboard listenAddress must start with 203.0.113.10:";
assert lib.assertMsg (
  builtins.elem 22 configured.networking.firewall.interfaces.br0.allowedTCPPorts
  && builtins.elem 9091 configured.networking.firewall.interfaces.br0.allowedTCPPorts
  && builtins.elem 8443 configured.networking.firewall.interfaces.br0.allowedTCPPorts
) "br0 must allow management and ssh ports when managementAddress is on br0";
assert lib.assertMsg
  (builtins.elem 22 configured.networking.firewall.interfaces.enp2s0f1np1.allowedTCPPorts)
  "enp2s0f1np1 must allow port 22";
assert lib.assertMsg (
  defaultSshAddrs == [ "0.0.0.0" ]
) "unconfigured node must keep sshd listening on 0.0.0.0";
assert lib.assertMsg (
  unconfigured.services.kcore.dashboard.listenAddress == "0.0.0.0:8443"
) "unconfigured node must keep dashboard listening on 0.0.0.0:8443";
assert lib.assertMsg (
  unconfigured.services.openssh.settings.PasswordAuthentication == true
) "unconfigured node must keep PasswordAuthentication true";
pkgs.runCommand "node-module-eval-ok" { } ''
  echo ok > "$out"
''
