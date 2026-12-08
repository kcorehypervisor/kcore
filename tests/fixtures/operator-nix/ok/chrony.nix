{ pkgs, params, ... }:
{
  services.chrony.enable = true;
  environment.systemPackages = [ pkgs.hello ];
  kcore.operator.outputs.bindHost = params.self.host;
}
