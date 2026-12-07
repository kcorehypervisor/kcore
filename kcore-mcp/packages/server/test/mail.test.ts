import assert from "node:assert/strict";
import test from "node:test";
import { findKind } from "../src/catalog.js";
import { buildApply, buildDelete, buildPlanCall, buildRead } from "../src/requests.js";

const server = {
  name: "mx",
  node: "node-a",
  hostname: "mail.example.com",
  acme: { email: "postmaster@example.com", staging: true },
  adminSecret: "hunter2",
};

test("mail-server is in the catalog", () => {
  assert.equal(findKind("mail-server")?.yamlKind, "MailServer");
  assert.equal(findKind("MailServer")?.id, "mail-server");
});

test("apply sends adminSecret as bytes and strips it from specJson", () => {
  const kind = findKind("mail-server")!;
  const [call] = buildApply(kind, { ...server, kind: "MailServer" });
  assert.equal(call.method, "createMailServer");
  const request = call.request as {
    name: string;
    specJson: string;
    adminSecret: Uint8Array;
  };
  assert.equal(request.name, "mx");
  assert.equal(new TextDecoder().decode(request.adminSecret), "hunter2");
  const spec = JSON.parse(request.specJson);
  assert.equal(spec.node, "node-a");
  assert.equal(spec.hostname, "mail.example.com");
  assert.equal(spec.name, undefined);
  assert.equal(spec.adminSecret, undefined);
  assert.equal(spec.kind, undefined);
});

test("read, plan and delete address the right RPCs", () => {
  assert.equal(buildRead(findKind("mail-server")!).method, "listMailServers");
  assert.equal(buildRead(findKind("mail-server")!, "mx").method, "getMailServer");
  assert.equal(buildDelete(findKind("mail-server")!, "mx").method, "deleteMailServer");
  const plan = buildPlanCall(findKind("mail-server")!, server);
  assert.equal(plan.method, "planMail");
  const request = plan.request as { name: string; specJson: string };
  assert.equal(request.name, "mx");
  assert.equal(JSON.parse(request.specJson).node, "node-a");
});
