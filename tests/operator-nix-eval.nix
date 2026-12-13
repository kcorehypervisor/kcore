# Eval-only: operator.d fragments import with params, may set
# kcore.operator.outputs, and the guard refuses reserved options and
# disabledModules. See docs/nix-config.md.
{
  pkgs,
  lib,
  nixosSystem,
}:
let
  fixtures = ./fixtures/operator-nix;

  # mkDefault so a reserved fragment that sets the same option wins the
  # merge and the guard assertion can fire (plain conflicts abort first).
  base =
    { lib, ... }:
    {
      networking.hostName = lib.mkDefault "operator-nix-eval";
      system.stateVersion = "25.11";
      boot.loader.grub.enable = false;
      fileSystems."/" = {
        device = "nodev";
        fsType = "tmpfs";
      };
      services.kcore.nodeAgent = {
        enable = lib.mkDefault true;
        package = pkgs.hello;
      };
      services.kcore.controller.package = pkgs.hello;
      services.kcore.dashboard.package = pkgs.hello;
    };

  evalRoot =
    root:
    let
      operatorDir = root;
    in
    nixosSystem {
      inherit (pkgs) system;
      modules = [
        ../modules/kcore-host.nix
        ../modules/kcore-node.nix
        ../modules/ch-vm
        base
        (import ../nix/operator-guard.nix { inherit operatorDir; })
      ]
      ++ import ../nix/operator-import.nix {
        inherit lib operatorDir;
      };
    };

  failing = eval: map (a: a.message) (builtins.filter (a: !a.assertion) eval.config.assertions);

  hasMsg = msgs: needle: lib.any (m: lib.hasInfix needle m) msgs;

  ok = evalRoot (fixtures + "/ok");
  badHostname = evalRoot (fixtures + "/bad-hostname");
  badServicesKcore = evalRoot (fixtures + "/bad-services-kcore");
  badChVm = evalRoot (fixtures + "/bad-ch-vm");
  badKcoreNode = evalRoot (fixtures + "/bad-kcore-node");
  badSystemd = evalRoot (fixtures + "/bad-systemd");
  badDisabled = evalRoot (fixtures + "/bad-disabled");

  okFailing = failing ok;
  # Operator assertions only (ignore unrelated host assertions).
  operatorFailing = msgs: builtins.filter (m: lib.hasInfix "operator.d" m) msgs;
in
assert lib.assertMsg (
  okFailing == [ ] || operatorFailing okFailing == [ ]
) "ok fragment must not fail operator assertions, got: ${lib.concatStringsSep "; " okFailing}";
assert lib.assertMsg ok.config.services.chrony.enable "chrony must be enabled by the ok fragment";
assert lib.assertMsg (
  ok.config.kcore.operator.outputs.bindHost == "10.0.0.5"
) "params.self.host must reach kcore.operator.outputs";
assert lib.assertMsg (hasMsg (failing badHostname) "networking.hostName")
  "hostname fragment must be refused";
assert lib.assertMsg (hasMsg (failing badServicesKcore) "services.kcore")
  "services.kcore fragment must be refused";
assert lib.assertMsg (hasMsg (failing badChVm) "ch-vm") "ch-vm fragment must be refused";
assert lib.assertMsg (hasMsg (failing badKcoreNode) "kcore.node")
  "kcore.node fragment must be refused";
assert lib.assertMsg (hasMsg (failing badSystemd) "systemd.services")
  "kcore-* systemd unit fragment must be refused";
assert lib.assertMsg (hasMsg (failing badDisabled) "disabledModules")
  "disabledModules fragment must be refused";
pkgs.runCommand "operator-nix-eval" { preferLocalBuild = true; } ''
  touch $out
''
