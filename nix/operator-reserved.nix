# Options and trees that operator.d fragments must not define.
# The guard module and the docs both read this file.
{
  # Attribute paths under `options` that are whole reserved trees. Every leaf
  # option under the path is checked. `kcore` is handled separately so
  # `kcore.operator` stays allowed.
  trees = [
    [
      "services"
      "kcore"
    ]
    [ "ch-vm" ]
  ];

  # Single options that a fragment must not set.
  options = [
    [
      "networking"
      "hostName"
    ]
    [
      "system"
      "stateVersion"
    ]
    [
      "nixpkgs"
      "hostPlatform"
    ]
    [
      "boot"
      "initrd"
      "luks"
      "devices"
    ]
    [
      "fileSystems"
      "/"
    ]
    [
      "fileSystems"
      "/boot"
    ]
    [
      "fileSystems"
      "/nix"
    ]
    [
      "networking"
      "bridges"
      "br0"
    ]
    [
      "networking"
      "interfaces"
      "br0"
    ]
  ];

  # Keys under systemd.services that start with this prefix are reserved.
  systemdServicePrefix = "kcore-";
}
