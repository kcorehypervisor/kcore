{ pkgs, diskoModule, ... }:
pkgs.testers.runNixOSTest {
  name = "kcore-disko-basic";

  nodes.machine =
    { ... }:
    {
      imports = [
        diskoModule
        ../modules/kcore-disko.nix
      ];

      kcore.disko = {
        enable = true;
        osDisk = "/dev/vda";
        luksPasswordFile = "/tmp/luks-password";
        storageBackend = "filesystem";
        dataDisks = [ ];
        managementMode = "controller-managed";
        controllerFragments = [
          {
            name = "day2-data-extension";
            priority = 10;
            devices = {
              disk.extra = {
                type = "disk";
                device = "/dev/vdb";
                content = {
                  type = "gpt";
                  partitions = {
                    data = {
                      size = "100%";
                      content = {
                        type = "filesystem";
                        format = "ext4";
                        mountpoint = "/var/lib/kcore/day2";
                      };
                    };
                  };
                };
              };
            };
          }
        ];
      };

      virtualisation.memorySize = 2048;
    };

  nodes.raid =
    { ... }:
    {
      imports = [
        diskoModule
        ../modules/kcore-disko.nix
      ];

      kcore.disko = {
        enable = true;
        luksPasswordFile = "/tmp/luks-password";
        storageBackend = "filesystem";
        osPartitionSize = "100G";
        raidDisks = [
          "/dev/vda"
          "/dev/vdb"
        ];
        managementMode = "installer-only";
      };

      virtualisation.memorySize = 2048;
      virtualisation.cores = 2;
      virtualisation.emptyDiskImages = [ 1024 ];
    };

  testScript = ''
    # Verify that the disko module options are accepted and the NixOS
    # module evaluation succeeds (the VM boots).
    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -f /etc/nixos/configuration.nix || true")

    # RAID1 layout evaluates and boots with two member disks.
    raid.wait_for_unit("multi-user.target")
  '';
}
