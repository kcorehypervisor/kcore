{
  systemd.services."kcore-evil" = {
    description = "must be refused";
    serviceConfig.Type = "oneshot";
    script = "true";
  };
}
