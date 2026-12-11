# Eval-only guard for the live ISO. ZFS must ship in the image so
# install-to-disk --data-disk-mode zfs can modprobe it, but it must not be
# loaded at boot or listed in boot.supportedFilesystems (the ISO has no hostId).
{
  pkgs,
  lib,
  isoConfig,
}:
let
  kernelModulePkgs = isoConfig.boot.extraModulePackages;
  hasZfsKernelModule = lib.any (p: lib.hasPrefix "zfs-kernel" (p.name or "")) kernelModulePkgs;
  hasZfsUserland = lib.any (
    p: lib.hasPrefix "zfs-user" (p.name or "")
  ) isoConfig.environment.systemPackages;
in
assert lib.assertMsg hasZfsKernelModule
  "kcore-iso must ship the ZFS kernel module in boot.extraModulePackages";
assert lib.assertMsg hasZfsUserland "kcore-iso must put the ZFS userland (zpool, zfs) on PATH";
assert lib.assertMsg (
  !(isoConfig.boot.supportedFilesystems.zfs or false)
) "kcore-iso must not enable ZFS in boot.supportedFilesystems; install-to-disk loads it on demand";
assert lib.assertMsg (
  !(builtins.elem "zfs" isoConfig.boot.kernelModules)
) "kcore-iso must not load the ZFS module at boot";
assert lib.assertMsg (!isoConfig.networking.firewall.enable)
  "kcore-iso must disable the host firewall so ssh :22 and node-agent :9091 are reachable for install";
assert lib.assertMsg isoConfig.services.openssh.enable "kcore-iso must enable openssh";
pkgs.runCommand "iso-zfs-eval" { } ''
  echo ok > $out
''
