import { create, type DescMessage, type DescService, type Message } from "@bufbuild/protobuf";
import { createRouterTransport, type ConnectRouter } from "@connectrpc/connect";
import { beforeAll, describe, expect, it } from "vitest";
import { RESOURCES } from "./catalog";
import { PRESETS } from "./columns";
import { bytes, FormError, soak } from "./forms";
import { Auth, Controller, ControllerAdmin } from "./gen/controller_pb";
import { setTransport } from "./rpc";

/** A message with every nested message set and one element in each repeated one, so row mapping runs. */
function sample(desc: DescMessage, depth = 0): Message {
  const init: Record<string, unknown> = {};
  if (depth < 4) {
    for (const field of desc.fields) {
      if (field.oneof) continue;
      if (field.fieldKind === "message") init[field.localName] = sample(field.message, depth + 1);
      if (field.fieldKind === "list" && field.listKind === "message") init[field.localName] = [sample(field.message, depth + 1)];
    }
  }
  return create(desc, init as never);
}

function serveUnary(router: ConnectRouter, service: DescService, succeed = false) {
  const impl: Record<string, () => Message> = {};
  for (const method of service.methods) {
    if (method.methodKind !== "unary") continue;
    impl[method.localName] = () => {
      const reply = sample(method.output) as Record<string, unknown>;
      if (succeed && method.output.fields.some((field) => field.localName === "success")) reply.success = true;
      return reply as unknown as Message;
    };
  }
  router.service(service, impl as never);
}

beforeAll(() => {
  setTransport(
    createRouterTransport((router) => {
      serveUnary(router, Controller);
      serveUnary(router, ControllerAdmin);
      serveUnary(router, Auth);
    }),
  );
});

describe("catalog", () => {
  it("has unique resource ids", () => {
    const ids = RESOURCES.map((resource) => resource.id);
    expect(new Set(ids).size).toBe(ids.length);
  });

  for (const resource of RESOURCES) {
    if (!resource.list) continue;
    it(`lists ${resource.id}`, async () => {
      const rows = await resource.list!({});
      expect(Array.isArray(rows)).toBe(true);
      if (resource.single) {
        expect(rows).toHaveLength(1);
        return;
      }
      for (const row of rows) expect(row).toHaveProperty(resource.idField);
    });
  }

  for (const resource of RESOURCES) {
    const preset = PRESETS[resource.id];
    if (!preset || !resource.list) continue;
    it(`has ${resource.id} columns that exist in its rows`, async () => {
      const rows = await resource.list!({});
      const keys = new Set(rows.flatMap((row) => Object.keys(row)));
      expect(preset.map((column) => column.key).filter((key) => !keys.has(key))).toEqual([]);
    });
  }

  for (const resource of RESOURCES) {
    if (!resource.inspect) continue;
    it(`inspects ${resource.id}`, async () => {
      const rows = (await resource.list?.({})) ?? [];
      const key = String(rows[0]?.[resource.idField] ?? "sample");
      const detail = await resource.inspect!(key);
      expect(detail.detail).toBeDefined();
    });
  }
});

describe("bytes", () => {
  it.each([
    ["4294967296", 4294967296n],
    ["4G", 4n << 30n],
    ["4 GiB", 4n << 30n],
    ["512 MB", 512n << 20n],
    ["1.5 TiB", 3n << 39n],
    ["", 0n],
  ])("reads %s", (input, expected) => {
    expect(bytes({ size: input }, "size")).toBe(expected);
  });

  it.each(["4 GB RAM", "-1", "0.5 B"])("refuses %s", (input) => {
    expect(() => bytes({ size: input }, "size")).toThrow(FormError);
  });
});

describe("Slurm and vGPU controls", () => {
  beforeAll(() => {
    setTransport(createRouterTransport((router) => serveUnary(router, Controller, true)));
  });

  const resource = (id: string) => RESOURCES.find((candidate) => candidate.id === id)!;
  const action = (id: string, name: string) => resource(id).actions.find((candidate) => candidate.name === name)!;

  it("offers plan, node drain and resume on Slurm clusters", () => {
    const names = resource("slurm-cluster").actions.map((candidate) => candidate.name);
    expect(names).toEqual(expect.arrayContaining(["plan", "drain-node", "resume-node", "rotate-munge-key", "delete"]));
    expect(resource("slurm-cluster").create).toBeDefined();
    expect(resource("slurm-cluster").checks).toEqual(["plan"]);
  });

  it("creates and plans a Slurm cluster from a JSON spec", async () => {
    const spec = JSON.stringify({
      clusterName: "hpc-a",
      controller: { nodeId: "node-1", address: "10.0.0.1", iface: "enp6s0" },
      compute: [{ nodeId: "node-2", address: "10.0.0.2", iface: "enp6s0", partitions: ["batch"] }],
      partitions: [{ name: "batch", default: true }],
    });
    await expect(resource("slurm-cluster").create!({ name: "hpc-a", spec })).resolves.toMatchObject({ ok: true });
    await expect(action("slurm-cluster", "plan").run({ name: "hpc-a", spec })).resolves.toBeDefined();
  });

  it("refuses a Slurm spec that is not a Slurm cluster", async () => {
    await expect(resource("slurm-cluster").create!({ name: "x", spec: '{"nope": 1}' })).rejects.toThrow(FormError);
    await expect(resource("slurm-cluster").create!({ name: "x", spec: "[]" })).rejects.toThrow(FormError);
  });

  it("drains and resumes a Slurm node", async () => {
    await expect(action("slurm-cluster", "drain-node").run({ name: "hpc-a", node_id: "node-2", reason: "maintenance" })).resolves.toEqual({ ok: true });
    await expect(action("slurm-cluster", "resume-node").run({ name: "hpc-a", node_id: "node-2" })).resolves.toEqual({ ok: true });
    await expect(action("slurm-cluster", "drain-node").run({ name: "hpc-a" })).rejects.toThrow(FormError);
  });

  it("enables a vGPU host from a node and demands the manager only for NVIDIA", async () => {
    const enable = action("nodes", "vgpu-enable");
    expect(enable.confirm).toBe(true);
    await expect(enable.run({ node_id: "node-1", vendor: "intel", host_cards: "0000:03:00.0", num_vfs: "2" })).resolves.toMatchObject({ ok: true });
    await expect(enable.run({ node_id: "node-1", vendor: "nvidia", host_cards: "0000:61:00.0" })).rejects.toThrow(FormError);
    await expect(action("nodes", "vgpu-disable").run({ node_id: "node-1" })).resolves.toMatchObject({ ok: true });
  });

  it("reboots a node", async () => {
    await expect(action("nodes", "reboot").run({ node_id: "node-1", force: "true" })).resolves.toMatchObject({ ok: true });
  });

  it("names the Terraform resources that now exist", () => {
    expect(resource("ingress-gateways").terraform).toEqual(["kcore_ingress_gateway"]);
    expect(resource("ingress-routes").terraform).toEqual(["kcore_ingress_route"]);
    expect(resource("waf-policies").terraform).toEqual(["kcore_waf_policy"]);
    expect(resource("mail-servers").terraform).toEqual(["kcore_mail_server"]);
    expect(resource("gpus").terraform).toContain("kcore_vgpu_host");
  });
});

describe("release controls", () => {
  beforeAll(() => {
    setTransport(createRouterTransport((router) => serveUnary(router, Controller, true)));
  });

  const resource = (id: string) => RESOURCES.find((candidate) => candidate.id === id)!;
  const action = (id: string, name: string) => resource(id).actions.find((candidate) => candidate.name === name)!;

  it("sets a version with a canary soak, or with no canary", async () => {
    const set = action("release", "set-version");
    expect(set.confirm).toBe(true);
    await expect(set.run({ version: "0.7.0", soak: "4h", canary_node: "node-2" })).resolves.toMatchObject({ ok: true });
    await expect(set.run({ version: "v0.7.0", no_canary: "true" })).resolves.toMatchObject({ ok: true });
    await expect(set.run({ version: "v0.7.0", no_canary: "true", soak: "1h" })).rejects.toThrow(FormError);
    await expect(set.run({ version: "v0.7.0", soak: "8d" })).rejects.toThrow(FormError);
    expect(resource("release").terraform).toEqual(["kcore_cluster", "kcore_cluster_version"]);
  });

  it("promotes the canary of a cluster update, and refuses with no rollout", async () => {
    await expect(action("release", "promote").run({})).rejects.toThrow(/No version update/);
    await expect(action("cluster-updates", "promote").run({ name: "version-v0-7-0" })).resolves.toMatchObject({ ok: true });
  });

  it("creates a canary cluster update and refuses canary fields without it", async () => {
    const base = { name: "release-0-7-0", version: "0.7.0", flake_ref: "github:kcorehypervisor/kcore", all_nodes: "true" };
    await expect(resource("cluster-updates").create!({ ...base, strategy: "canary", canary_soak: "30m", canary_node: "node-2" })).resolves.toMatchObject({ ok: true });
    await expect(resource("cluster-updates").create!({ ...base, canary_node: "node-2" })).rejects.toThrow(FormError);
  });
});

describe("soak", () => {
  it.each([
    ["", 0],
    ["5400", 5400],
    ["90s", 90],
    ["45m", 2700],
    ["2h", 7200],
    ["1d", 86400],
  ])("reads %s", (input, expected) => {
    expect(soak({ soak: input }, "soak")).toBe(expected);
  });

  it.each(["0", "soon", "8d", "-1h"])("refuses %s", (input) => {
    expect(() => soak({ soak: input }, "soak")).toThrow(FormError);
  });
});

describe("Ceph controls", () => {
  beforeAll(() => {
    setTransport(createRouterTransport((router) => serveUnary(router, Controller, true)));
  });

  const ceph = () => RESOURCES.find((candidate) => candidate.id === "ceph")!;
  const base = { name: "kcore-san", public_network: "192.168.40.0/24", nodes: JSON.stringify([{ node_id: "node-103", osd_device: "/dev/sda", role: "full", weight: "1.82" }]) };

  it("creates a cluster with pools, recovery and client settings", async () => {
    const form = {
      ...base,
      pools: JSON.stringify([{ name: "kcore-vms", application: "rbd", size: "3", min_size: "2", quota_bytes: "1 TiB" }]),
      max_backfills: "1",
      scrub_begin_hour: "22",
      nearfull_percent: "85",
      ms_mode: "secure",
      cache_policy: "writethrough",
      lost_members: "node-118",
    };
    await expect(ceph().create!(form)).resolves.toMatchObject({ ok: true });
  });

  it("creates an external croit cluster and switches the visible fields", async () => {
    const form = {
      name: "croit-san",
      mode: "external",
      mon_hosts: "10.0.0.10:6789,10.0.0.11:6789",
      pool: "kcore-vms",
      client_name: "client.kcore",
      client_keyring: "[client.kcore]\nkey = secret",
      provider: "croit",
      ui_url: "https://croit.example.com",
      clients: "node-1,node-2",
      croit_api_url: "https://croit.example.com/api",
      croit_token_file: "/run/keys/croit-api-token",
      croit_access: "read",
    };
    await expect(ceph().create!(form)).resolves.toMatchObject({ ok: true });
    const visible = ceph().fields.filter((field) => !field.visible || field.visible(form)).map((field) => field.name);
    expect(visible).toEqual(expect.arrayContaining(["mon_hosts", "pool", "client_name", "client_keyring", "provider", "ui_url", "clients", "croit_api_url"]));
    expect(visible).not.toEqual(expect.arrayContaining(["nodes", "force_wipe", "encrypt_osds"]));
  });

  it("requires a keyring when an external cluster is first connected", async () => {
    await expect(
      ceph().create!({ name: "external", mode: "external", mon_hosts: "10.0.0.10:6789", pool: "vms", client_name: "client.kcore", provider: "generic" }),
    ).rejects.toThrow(/keyring/i);
    await expect(
      ceph().create!({
        name: "croit-write",
        mode: "external",
        mon_hosts: "10.0.0.10:6789",
        pool: "vms",
        client_name: "client.kcore",
        provider: "croit",
        croit_api_url: "https://croit.example.com/api",
        croit_token_file: "/run/keys/croit-api-token",
        croit_access: "write",
      }),
    ).resolves.toMatchObject({ ok: true });
  });

  it("refuses a bad role, pool application, or scrub hour", async () => {
    await expect(ceph().create!({ ...base, nodes: JSON.stringify([{ node_id: "n", role: "mds" }]) })).rejects.toThrow(FormError);
    await expect(ceph().create!({ ...base, pools: JSON.stringify([{ name: "p", application: "nfs" }]) })).rejects.toThrow(FormError);
    await expect(ceph().create!({ ...base, scrub_end_hour: "24" })).rejects.toThrow(FormError);
  });

  it("updates from the stored spec", () => {
    const update = ceph().actions.find((candidate) => candidate.name === "update")!;
    expect(update.preload).toBe(true);
    expect(update.fields.map((field) => field.name)).toEqual(expect.arrayContaining(["mode", "pools", "lost_members", "ms_mode", "cache_policy", "image_features", "mon_hosts", "ui_url", "croit_api_url"]));
  });
});

describe("ingress controls", () => {
  const resource = (id: string) => RESOURCES.find((candidate) => candidate.id === id)!;
  const action = (id: string, name: string) => resource(id).actions.find((candidate) => candidate.name === name)!;

  it("plans each ingress document before it is applied", async () => {
    for (const id of ["ingress-gateways", "ingress-routes", "waf-policies"]) expect(resource(id).checks).toEqual(["plan"]);
    await expect(action("ingress-gateways", "plan").run({ name: "edge", spec: '{"nodes":["node-1"]}' })).resolves.toBeDefined();
    await expect(action("ingress-routes", "plan").run({ name: "shop", spec: '{"gateway":"edge","hosts":["a.example.com"]}' })).resolves.toBeDefined();
    await expect(action("waf-policies", "plan").run({ name: "strict", spec: "" })).resolves.toBeDefined();
  });

  it("will not plan a route without a gateway", async () => {
    await expect(action("ingress-routes", "plan").run({ name: "shop", spec: '{"hosts":["a.example.com"]}' })).rejects.toThrow(FormError);
  });

  it("sets a gateway secret file", async () => {
    await expect(action("ingress-gateways", "set-secret").run({ name: "edge", secret_name: "dns.env", content: "TOKEN=x" })).resolves.toEqual({ ok: true });
    await expect(action("ingress-gateways", "set-secret").run({ name: "edge", secret_name: "dns.env" })).rejects.toThrow(FormError);
  });
});

describe("mail controls", () => {
  beforeAll(() => {
    setTransport(createRouterTransport((router) => serveUnary(router, Controller, true)));
  });

  const resource = (id: string) => RESOURCES.find((candidate) => candidate.id === id)!;
  const action = (id: string, name: string) => resource(id).actions.find((candidate) => candidate.name === name)!;

  it("plans and sets the admin secret", async () => {
    expect(resource("mail-servers").checks).toEqual(["plan"]);
    await expect(
      action("mail-servers", "plan").run({
        name: "mx",
        spec: '{"node":"node-a","hostname":"mail.example.com","acme":{"email":"a@b.c"}}',
      }),
    ).resolves.toBeDefined();
    await expect(action("mail-servers", "set-admin-secret").run({ name: "mx", content: "secret" })).resolves.toEqual({ ok: true });
    await expect(action("mail-servers", "set-admin-secret").run({ name: "mx" })).rejects.toThrow(FormError);
  });
});
