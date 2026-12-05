{ lib, ... }:
let
  networkSubmodule = lib.types.submodule {
    options = {
      externalIP = lib.mkOption {
        type = lib.types.str;
        description = "External IP address for this network (used in NAT).";
      };

      gatewayIP = lib.mkOption {
        type = lib.types.str;
        description = "Gateway IP for the internal bridge (host-side address).";
      };

      internalNetmask = lib.mkOption {
        type = lib.types.str;
        default = "255.255.255.0";
        description = "Netmask for the internal bridge network.";
      };

      allowedTCPPorts = lib.mkOption {
        type = lib.types.listOf lib.types.port;
        default = [ ];
        description = "TCP ports to forward from external IP to VMs.";
      };

      allowedUDPPorts = lib.mkOption {
        type = lib.types.listOf lib.types.port;
        default = [ ];
        description = "UDP ports to forward from external IP to VMs.";
      };

      vlanId = lib.mkOption {
        type = lib.types.int;
        default = 0;
        description = "802.1Q VLAN tag. When > 0, a VLAN sub-interface is created on gatewayInterface and the bridge is placed on top of it instead of the physical NIC.";
      };

      networkType = lib.mkOption {
        type = lib.types.enum [
          "nat"
          "bridge"
          "vxlan"
        ];
        default = "nat";
        description = "Network mode: nat (default, masquerade+DNAT), bridge (passthrough to physical NIC), or vxlan (overlay).";
      };

      vni = lib.mkOption {
        type = lib.types.int;
        default = 0;
        description = "VXLAN Network Identifier (used when networkType = vxlan).";
      };

      vxlanPeers = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "IP addresses of peer hosts for VXLAN FDB flooding.";
      };

      vxlanLocalIp = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "This node's IP address used as VXLAN tunnel source.";
      };

      enableOutboundNat = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Whether to add masquerade rules for outbound internet access. Set to false for fully isolated overlays.";
      };

      ipv6Prefix = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "Optional IPv6 /64 for this bridge. Empty leaves the network IPv4-only.";
      };

      ipv6Gateway = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "Gateway address on ipv6Prefix, placed on the bridge. Empty when ipv6Prefix is empty.";
      };

      eastWestFirewall = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Drop VM-to-VM traffic on this bridge. The gateway, DHCP, and security-group rules that name a target IP stay allowed.";
      };

      securityGroupRules = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              protocol = lib.mkOption {
                type = lib.types.enum [
                  "tcp"
                  "udp"
                ];
                description = "L4 protocol for ingress exposure.";
              };
              hostPort = lib.mkOption {
                type = lib.types.port;
                description = "Host-side ingress port.";
              };
              targetPort = lib.mkOption {
                type = lib.types.port;
                description = "Target VM port.";
              };
              sourceCidr = lib.mkOption {
                type = lib.types.str;
                default = "0.0.0.0/0";
                description = "Source CIDR allowed for this rule.";
              };
              targetIp = lib.mkOption {
                type = lib.types.str;
                default = "";
                description = "Optional VM private IP for DNAT target.";
              };
              enableDnat = lib.mkOption {
                type = lib.types.bool;
                default = false;
                description = "When true, DNAT hostPort to targetIp:targetPort.";
              };
            };
          }
        );
        default = [ ];
        description = "Security-group-derived ingress exposure rules.";
      };
    };
  };

  vmSubmodule = lib.types.submodule {
    options = {
      image = lib.mkOption {
        type = lib.types.path;
        description = "Path to the VM disk image.";
      };

      imageSha256 = lib.mkOption {
        type = lib.types.nullOr (lib.types.strMatching "[0-9a-fA-F]{64}");
        default = null;
        description = ''
          Expected SHA-256 of `image`. Block backends (lvm, zfs, ceph) hash the
          source right before seeding the volume and refuse to seed on a
          mismatch, so a cached image that was corrupted or swapped after
          download never reaches a disk. Null skips the check.
        '';
      };

      imageFormat = lib.mkOption {
        type = lib.types.enum [
          "raw"
          "qcow2"
        ];
        default = "raw";
        description = "Disk image format passed to Cloud Hypervisor (image_type).";
      };

      imageSize = lib.mkOption {
        type = lib.types.int;
        default = 8192;
        description = "Disk image size in MiB (used when auto-creating).";
      };

      storageBackend = lib.mkOption {
        type = lib.types.enum [
          "filesystem"
          "lvm"
          "zfs"
          "ceph"
        ];
        default = "filesystem";
        description = "Storage backend requested for VM data volume provisioning.";
      };

      storageSizeBytes = lib.mkOption {
        type = lib.types.ints.positive;
        default = 10737418240;
        description = "Requested VM storage size in bytes for backend provisioning metadata.";
      };

      rbdImage = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "RBD image name for the root disk; defaults to kcore-<VM name>.";
      };

      dataDisks = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              rbdImage = lib.mkOption {
                type = lib.types.str;
                description = "RBD image name for this data disk.";
              };
              serial = lib.mkOption {
                type = lib.types.str;
                description = "Stable virtio serial (guest /dev/disk/by-id/virtio-<serial>).";
              };
              encrypted = lib.mkOption {
                type = lib.types.bool;
                default = false;
                description = "Host-side LUKS over RBD; CH uses /dev/mapper/<mapperName>.";
              };
              mapperName = lib.mkOption {
                type = lib.types.str;
                default = "";
                description = "dm-crypt name when encrypted=true.";
              };
              readonly = lib.mkOption {
                type = lib.types.bool;
                default = false;
              };
            };
          }
        );
        default = [ ];
        description = "Additional Ceph RBD data disks attached to this VM.";
      };

      filesystems = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              tag = lib.mkOption {
                type = lib.types.str;
                description = "virtio-fs mount tag presented to the guest.";
              };
              # SharedFilesystem resource name; host mounts CephFS under sourcePath.
              sharedFilesystem = lib.mkOption {
                type = lib.types.str;
                description = "kcore SharedFilesystem name (CephFS).";
              };
              sourcePath = lib.mkOption {
                type = lib.types.str;
                default = "";
                description = "Host directory shared into the guest; default /var/lib/kcore/virtiofs/<vm>/<tag>.";
              };
            };
          }
        );
        default = [ ];
        description = "CephFS virtio-fs mounts (cold migrate only; live migration refuses these VMs).";
      };

      cores = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2;
        description = "Number of vCPUs.";
      };

      memorySize = lib.mkOption {
        type = lib.types.ints.positive;
        default = 4096;
        description = "Memory size in MiB.";
      };

      network = lib.mkOption {
        type = lib.types.str;
        default = "default";
        description = "Name of the network (must match a key in ch-vm.vms.networks).";
      };

      cloudInitUserConfigFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "Path to cloud-init user-data YAML file.";
      };

      cloudInitGuestOpsKeys = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = ''
          Node GuestOps public keys to authorize for the `kcore` user in addition
          to a user-supplied `cloudInitUserConfigFile`. Delivered as a second
          cloud-config part that cloud-init merges into the user's document, so a
          custom identity override does not lock GuestOps (volume resize, quiesced
          snapshots) out of the guest.
        '';
      };

      cloudInitNetworkConfigFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "Path to cloud-init network-config YAML file.";
      };

      cloudInitInstanceId = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Cloud-init instance-id. Set to a unique VM lifecycle identifier to force per-create initialization.";
      };

      autoStart = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Whether to start this VM automatically on boot.";
      };

      incomingMigration = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Stage tap, cloud-init seed and firmware for a live-migration receive without starting the guest.";
      };

      macAddress = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "MAC address for the VM NIC. Auto-generated if null.";
      };

      dhcpReservedIPv4 = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional static DHCP reservation IP (used by dnsmasq on NAT networks).";
      };

      dhcpReservedIPv6 = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional static IPv6 address on NIC 0. Configured beside IPv4. No DHCPv6.";
      };

      pciDevices = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              address = lib.mkOption {
                type = lib.types.str;
                example = "0000:03:00.0";
                description = "PCI address to pass through, for example 0000:03:00.0. List every function in the device IOMMU group.";
              };
              vgpuProfile = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                example = "A2-4C";
                description = "vGPU profile of this virtual function. NVIDIA profiles are programmed before the guest starts; intel and amd profiles (intel-2vf) name the card's split. Null means whole-device vfio-pci passthrough.";
              };
              vgpuVendor = lib.mkOption {
                type = lib.types.enum [
                  "nvidia"
                  "intel"
                  "amd"
                ];
                default = "nvidia";
                description = "Vendor of the vGPU slice. intel and amd slices are vfio-pci virtual functions of a card in ch-vm.vgpu.sriovCards.";
              };
            };
          }
        );
        default = [ ];
        description = "PCI devices assigned to this VM with VFIO. Cloud Hypervisor receives one --device per address.";
      };

      # NIC 0 is `network` above and owns the guest default route. Each entry
      # here is another virtio NIC on a different named network.
      extraNics = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              network = lib.mkOption {
                type = lib.types.str;
                description = "Network name (a key in ch-vm.vms.networks).";
              };
              macAddress = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "MAC for this NIC. Generated from the VM name and index when null.";
              };
              ipv4 = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "Address on this network. NAT stores it as a DHCP reservation. VXLAN configures it statically, without a default route.";
              };
              ipv6 = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "Optional static IPv6 address on this NIC. No default route is installed from it.";
              };
            };
          }
        );
        default = [ ];
        description = "Additional NICs. The guest is multi-homed: only NIC 0 installs the default route.";
      };

      extraArgs = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Extra command-line arguments passed to cloud-hypervisor.";
      };
    };
  };
in
{
  options.ch-vm.vms = {
    enable = lib.mkEnableOption "kcore declarative VM management";

    cloudHypervisorPackage = lib.mkOption {
      type = lib.types.package;
      description = "Cloud Hypervisor package to use.";
    };

    cloudHypervisorPatches = lib.mkOption {
      type = lib.types.listOf lib.types.path;
      default = [
        ./patches/cloud-hypervisor-51.1-tolerate-tsc-khz-einval.patch
        ./patches/cloud-hypervisor-51.1-vfio-config-identity.patch
        ./patches/cloud-hypervisor-51.1-vgpu-qemu-uuid.patch
        ./patches/cloud-hypervisor-51.1-vgpu-dma-before-open.patch
        ./patches/cloud-hypervisor-51.1-vfio-bar-writethrough.patch
        ./patches/cloud-hypervisor-51.1-vfio-sparse-mmap-msix.patch
      ];
      defaultText = lib.literalExpression ''
        [
          ./patches/cloud-hypervisor-51.1-tolerate-tsc-khz-einval.patch
          ./patches/cloud-hypervisor-51.1-vfio-config-identity.patch
          ./patches/cloud-hypervisor-51.1-vgpu-qemu-uuid.patch
          ./patches/cloud-hypervisor-51.1-vgpu-dma-before-open.patch
          ./patches/cloud-hypervisor-51.1-vfio-bar-writethrough.patch
          ./patches/cloud-hypervisor-51.1-vfio-sparse-mmap-msix.patch
        ]
      '';
      description = ''
        Patches applied on top of cloudHypervisorPackage. The TSC patch lets a
        live migration restore a guest whose TSC rate is below the destination
        host's on CPUs without hardware TSC scaling (KVM returns EINVAL there;
        QEMU warns and continues, upstream Cloud Hypervisor aborts). The VFIO
        identity patch keeps a guest's vendor, class, and subsystem registers
        equal to the device config space. An NVIDIA vGPU virtual function
        needs that, because those registers carry the physical GPU's id. The
        UUID patch leaves QEMU's `-uuid` on the VMM command line so the vGPU
        manager can virtualize the slice. Set to [] to run the package unmodified.
      '';
    };

    socketDir = lib.mkOption {
      type = lib.types.str;
      default = "/run/kcore";
      description = "Directory for Cloud Hypervisor API sockets.";
    };

    sysfsRoot = lib.mkOption {
      type = lib.types.str;
      default = "/sys";
      description = "Sysfs root the PCI bind scripts read. Tests point this at a fake tree. Cloud Hypervisor still opens /sys/bus/pci/devices.";
    };

    firmwarePath = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional firmware path passed to Cloud Hypervisor. Defaults to OVMF-cloud-hypervisor firmware from nixpkgs.";
    };

    gatewayInterface = lib.mkOption {
      type = lib.types.str;
      description = "Host network interface used as the upstream gateway.";
      example = "eno1";
    };

    networks = lib.mkOption {
      type = lib.types.attrsOf networkSubmodule;
      default = { };
      description = "Named networks, each backed by a bridge with NAT.";
    };

    lvmVgName = lib.mkOption {
      type = lib.types.str;
      default = "vg_kcore";
      description = "LVM volume group used for VM disk volumes when storageBackend = lvm.";
    };

    zfsPoolName = lib.mkOption {
      type = lib.types.str;
      default = "tank0";
      description = "ZFS pool used for VM zvol volumes when storageBackend = zfs.";
    };

    rbdPool = lib.mkOption {
      type = lib.types.str;
      default = "kcore-vms";
      description = "Ceph RBD pool used for VM disks when storageBackend = ceph.";
    };

    rbdUser = lib.mkOption {
      type = lib.types.str;
      default = "";
      description = ''
        Cephx entity for rbd CLI calls (without the client. prefix). Empty means
        the default identity from /etc/ceph (usually client.admin, or client.kcore
        when that keyring is present).
      '';
    };

    virtualMachines = lib.mkOption {
      type = lib.types.attrsOf vmSubmodule;
      default = { };
      description = "Named virtual machines managed by Cloud Hypervisor.";
    };
  };
}
