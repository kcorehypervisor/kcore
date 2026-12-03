import assert from "node:assert/strict";
import test from "node:test";
import { containerRequest, registryCredentialRequest } from "../src/requests.js";

test("containerRequest expands volumes, memory, placement, and registry credential", () => {
  const req = containerRequest({
    name: "api",
    image: "registry.example.com/app/api:1.4.2",
    network: "mgmt",
    command: ["/bin/api", "--serve"],
    env: { LOG_LEVEL: "info", PORT: 8080 },
    ports: ["8080:8080"],
    desiredState: "running",
    restartPolicy: "on-failure",
    maxRetries: 5,
    cpus: 2,
    memoryBytes: "1G",
    targetNode: "node-1",
    targetDc: "WAW1",
    nodeLabels: { tier: "app" },
    antiAffinity: "api",
    labels: { team: "core" },
    registryCredential: "harbor-prod",
    volumes: [
      { name: "api-data", mountPath: "/data", sizeBytes: "20G", backend: "lvm" },
      { name: "cache", mountPath: "/cache", sizeBytes: 1048576 },
    ],
  });

  assert.equal(req.kind, "WORKLOAD_KIND_CONTAINER");
  assert.equal(req.targetNode, "node-1");
  assert.equal(req.targetDc, "WAW1");
  assert.deepEqual(req.nodeLabels, { tier: "app" });
  assert.equal(req.antiAffinity, "api");

  const spec = req.containerSpec as Record<string, unknown>;
  assert.equal(spec.name, "api");
  assert.equal(spec.image, "registry.example.com/app/api:1.4.2");
  assert.equal(spec.network, "mgmt");
  assert.deepEqual(spec.command, ["/bin/api", "--serve"]);
  assert.deepEqual(spec.env, { LOG_LEVEL: "info", PORT: "8080" });
  assert.deepEqual(spec.ports, ["8080:8080"]);
  assert.equal(spec.restartPolicy, "on-failure");
  assert.equal(spec.maxRetries, 5);
  assert.equal(spec.cpus, 2);
  assert.equal(spec.memoryBytes, String(1024 ** 3));
  assert.deepEqual(spec.labels, { team: "core" });
  assert.equal(spec.registryCredential, "harbor-prod");
  assert.deepEqual(spec.volumes, [
    { name: "api-data", mountPath: "/data", sizeBytes: String(20 * 1024 ** 3), backend: "lvm" },
    { name: "cache", mountPath: "/cache", sizeBytes: "1048576", backend: "" },
  ]);
});

test("containerRequest rejects non-string/non-number sizeBytes and memoryBytes", () => {
  assert.throws(
    () =>
      containerRequest({
        name: "api",
        image: "nginx:latest",
        memoryBytes: { invalid: true },
      }),
    /memoryBytes must be a byte count/,
  );

  assert.throws(
    () =>
      containerRequest({
        name: "api",
        image: "nginx:latest",
        volumes: [{ name: "data", mountPath: "/data", sizeBytes: ["20G"] }],
      }),
    /volume sizeBytes must be a byte count/,
  );
});

test("registryCredentialRequest expands credential fields", () => {
  const req = registryCredentialRequest({
    name: "harbor-prod",
    server: "registry.example.com",
    username: "robot$deploy",
    password: "secret",
  });
  assert.deepEqual(req, {
    name: "harbor-prod",
    server: "registry.example.com",
    username: "robot$deploy",
    password: "secret",
  });
});
