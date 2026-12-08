{
  disabledModules = [ "services/networking/ssh/sshd.nix" ];
  services.chrony.enable = true;
}
