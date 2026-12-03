# NixOS VM end-to-end test for native containers in kcore.
#
# Runs kcore-containerd + nerdctl directly on the node (without a full kcore
# controller) alongside a local htpasswd-protected OCI registry.
#
# Verifies:
# 1. kcore-containerd.service is active with /run/kcore-containerd/containerd.sock,
#    /etc/kcore/nerdctl.toml, and /etc/kcore/cni/net.d/99-kcore-bridge.conflist.
# 2. Pushing images to an htpasswd-authenticated registry succeeds with credentials.
# 3. Pulling without credentials fails; pulling with DOCKER_CONFIG succeeds.
# 4. A container with --restart=always is restarted after its main process is killed.
# 5. After a VM crash/reboot, the --restart=always container is running again.
# 6. Removing the container and re-creating it from the same spec succeeds.
# 7. Upgrading the container image (v1 -> v2) preserves persistent volume data.
{
  pkgs,
  kcoreModules ? [ ../modules/kcore-containers.nix ],
}:

let
  mkTestImage =
    version:
    pkgs.dockerTools.buildLayeredImage {
      name = "kcore-test-app";
      tag = version;
      contents = [
        pkgs.busybox
        (pkgs.writeTextDir "etc/app-version" "${version}\n")
      ];
      config = {
        Cmd = [
          "/bin/sh"
          "-c"
          "exec /bin/sleep 3600"
        ];
      };
    };

  appV1Tar = mkTestImage "v1";
  appV2Tar = mkTestImage "v2";

  registryHtpasswd =
    pkgs.runCommand "registry-htpasswd" { nativeBuildInputs = [ pkgs.apacheHttpd ]; }
      ''
        htpasswd -Bbn testuser testpass > "$out"
      '';

  registryConfig = pkgs.writeText "registry-config.yml" ''
    version: 0.1
    log:
      level: info
    storage:
      filesystem:
        rootdirectory: /var/lib/docker-registry
    http:
      addr: 127.0.0.1:5000
    auth:
      htpasswd:
        realm: kcore-test-registry
        path: ${registryHtpasswd}
  '';
in
pkgs.testers.runNixOSTest {
  name = "kcore-containers-vm";

  nodes.node1 =
    { ... }:
    {
      imports = kcoreModules;
      virtualisation.memorySize = 2048;
      virtualisation.cores = 2;
      services.kcore.containers.enable = true;

      systemd.tmpfiles.rules = [
        "d /var/lib/docker-registry 0755 root root -"
        "d /var/lib/kcore-test-vol 0755 root root -"
      ];

      systemd.services.test-registry = {
        description = "Local htpasswd-protected OCI registry for containers-vm test";
        wantedBy = [ "multi-user.target" ];
        after = [ "network.target" ];
        serviceConfig = {
          ExecStart = "${pkgs.distribution}/bin/registry serve ${registryConfig}";
          Restart = "always";
        };
      };
    };

  testScript = ''
    import base64, json

    nerd = "NERDCTL_TOML=/etc/kcore/nerdctl.toml nerdctl"
    auth_dir = "/run/test-docker-config"
    auth_b64 = base64.b64encode(b"testuser:testpass").decode()
    docker_cfg = json.dumps({"auths": {"127.0.0.1:5000": {"auth": auth_b64}}})

    node1.start()
    node1.wait_for_unit("kcore-containerd.service")
    node1.wait_for_unit("test-registry.service")
    node1.wait_for_open_port(5000)

    # 1. Runtime files and nerdctl info.
    node1.succeed("test -S /run/kcore-containerd/containerd.sock")
    node1.succeed("test -f /etc/kcore/nerdctl.toml")
    node1.succeed("test -f /etc/kcore/cni/net.d/99-kcore-bridge.conflist")
    node1.succeed(f"{nerd} info")

    # Prepare temporary DOCKER_CONFIG for authenticated registry access.
    node1.succeed(f"mkdir -p {auth_dir}")
    node1.succeed(f"cat <<'EOF' > {auth_dir}/config.json\n{docker_cfg}\nEOF")

    # 2. Load offline images and push to authenticated registry.
    node1.succeed(f"{nerd} load -i ${appV1Tar}")
    node1.succeed(f"{nerd} load -i ${appV2Tar}")
    node1.succeed(f"{nerd} tag kcore-test-app:v1 127.0.0.1:5000/app:v1")
    node1.succeed(f"{nerd} tag kcore-test-app:v2 127.0.0.1:5000/app:v2")
    node1.succeed(f"DOCKER_CONFIG={auth_dir} {nerd} --insecure-registry push 127.0.0.1:5000/app:v1")
    node1.succeed(f"DOCKER_CONFIG={auth_dir} {nerd} --insecure-registry push 127.0.0.1:5000/app:v2")

    # Remove local images so pulls must hit the registry.
    node1.succeed(f"{nerd} rmi 127.0.0.1:5000/app:v1 127.0.0.1:5000/app:v2 kcore-test-app:v1 kcore-test-app:v2")

    # 3. Pull without credentials must fail; pull with DOCKER_CONFIG must succeed.
    node1.fail(f"DOCKER_CONFIG=/nonexistent {nerd} --insecure-registry pull 127.0.0.1:5000/app:v1")
    node1.succeed(f"DOCKER_CONFIG={auth_dir} {nerd} --insecure-registry pull 127.0.0.1:5000/app:v1")
    node1.succeed(f"DOCKER_CONFIG={auth_dir} {nerd} --insecure-registry pull 127.0.0.1:5000/app:v2")

    # 4. Start container with --restart=always and a persistent volume.
    run_v1 = (
        f"{nerd} run -d --name app --restart=always "
        "-v /var/lib/kcore-test-vol:/data "
        "127.0.0.1:5000/app:v1 "
        "/bin/sh -c 'echo persisted-v1 > /data/state.txt; exec /bin/sleep 3600'"
    )
    node1.succeed(run_v1)
    node1.wait_until_succeeds("grep -qx persisted-v1 /var/lib/kcore-test-vol/state.txt")
    pid1 = node1.succeed(f"{nerd} inspect -f '{{{{.State.Pid}}}}' app").strip()
    assert int(pid1) > 0, f"expected running pid, got {pid1}"

    # Kill main process and verify containerd restart monitor restarts it.
    node1.succeed(f"kill -9 {pid1}")
    def restarted(_):
        pid2 = node1.succeed(f"{nerd} inspect -f '{{{{.State.Pid}}}}' app").strip()
        running = node1.succeed(f"{nerd} inspect -f '{{{{.State.Running}}}}' app").strip()
        return running == "true" and pid2 != pid1 and int(pid2) > 0
    retry(restarted, 60)

    # 5. Crash/reboot the VM and verify the container comes back running.
    node1.crash()
    node1.start()
    node1.wait_for_unit("kcore-containerd.service")
    node1.wait_for_unit("test-registry.service")
    node1.wait_until_succeeds(
        f"test \"$({nerd} inspect -f '{{{{.State.Running}}}}' app)\" = true",
        timeout=60,
    )

    # 6. Remove the container and re-create from the same spec.
    node1.succeed(f"{nerd} rm -f app")
    node1.succeed(run_v1)
    node1.wait_until_succeeds(
        f"test \"$({nerd} inspect -f '{{{{.State.Running}}}}' app)\" = true",
        timeout=30,
    )

    # 7. Change image to v2 while keeping the volume and verify data survives.
    node1.succeed(f"{nerd} rm -f app")
    node1.succeed(
        f"{nerd} run -d --name app --restart=always "
        "-v /var/lib/kcore-test-vol:/data "
        "127.0.0.1:5000/app:v2 "
        "/bin/sh -c 'exec /bin/sleep 3600'"
    )
    ver = node1.succeed(f"{nerd} exec app cat /etc/app-version").strip()
    assert ver == "v2", f"expected image v2, got {ver}"
    data = node1.succeed(f"{nerd} exec app cat /data/state.txt").strip()
    assert data == "persisted-v1", f"expected persisted-v1, got {data}"
  '';
}
