import assert from "node:assert/strict";
import test from "node:test";
import { findKind } from "../src/catalog.js";
import { buildApply, buildDelete, buildPlanCall, buildRead } from "../src/requests.js";

const config = {
  name: "chrony",
  selector: { nodeIds: ["node-103", "node-113"] },
  nix: "{ pkgs, ... }: { services.chrony.enable = true; environment.systemPackages = [ pkgs.htop ]; }",
  params: { ntpServer: "192.168.40.1" },
  rollout: { maxParallel: 1 },
};

test("nix-config is in the catalog", () => {
  const kind = findKind("nix-config");
  assert.equal(kind?.yamlKind, "NixConfig");
  assert.equal(findKind("NixConfig")?.id, "nix-config");
  assert.deepEqual(kind?.immutable, ["name"]);
  assert.deepEqual(kind?.mutable, ["selector", "nix", "params", "dependsOn", "ready", "rollout", "secretFiles"]);
});

test("plan and apply send canonical spec JSON without name or kind", () => {
  const kind = findKind("nix-config")!;
  const plan = buildPlanCall(kind, { ...config, kind: "NixConfig" });
  assert.equal(plan.method, "planNixConfigSpec");
  assert.equal(plan.request.name, "chrony");
  const planSpec = JSON.parse(plan.request.specJson as string);
  assert.equal(planSpec.name, undefined);
  assert.equal(planSpec.kind, undefined);
  assert.deepEqual(planSpec.selector.nodeIds, ["node-103", "node-113"]);
  assert.equal(planSpec.params.ntpServer, "192.168.40.1");

  const [apply] = buildApply(kind, { ...config, kind: "NixConfig" });
  assert.equal(apply.method, "applyNixConfigSpec");
  assert.equal(apply.request.name, "chrony");
  assert.equal(apply.request.specJson, plan.request.specJson);
  assert.deepEqual(apply.request.secrets, []);
});

test("read and delete address the NixConfigSpec RPCs", () => {
  const kind = findKind("nix-config")!;
  assert.equal(buildRead(kind).method, "listNixConfigSpecs");
  assert.equal(buildRead(kind, "chrony").method, "getNixConfigSpec");
  assert.deepEqual(buildRead(kind, "chrony").request, { name: "chrony" });
  assert.equal(buildDelete(kind, "chrony").method, "deleteNixConfigSpec");
  assert.deepEqual(buildDelete(kind, "chrony").request, { name: "chrony" });
});

test("secret names are allowed but secret content is refused through MCP", () => {
  const kind = findKind("nix-config")!;
  const [namesOnly] = buildApply(kind, { ...config, secretFiles: ["consul-token"] });
  assert.deepEqual(JSON.parse(namesOnly.request.specJson as string).secretFiles, ["consul-token"]);

  assert.throws(
    () => buildApply(kind, { ...config, secretFiles: [{ name: "consul-token", content: "secret" }] }),
    /cannot pass through MCP.*kctl/,
  );
  assert.throws(
    () => buildApply(kind, { ...config, secrets: [{ name: "consul-token", content: "secret" }] }),
    /cannot pass through MCP.*kctl/,
  );
});
