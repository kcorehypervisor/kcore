import { existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import * as grpc from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";
import { InputError } from "./names.js";
import { resolveConnection, resolveProvisioning, resolveVault, type ConnectionOptions, type ResolvedConnection } from "./connection.js";

type GrpcClient = {
  close: () => void;
  [method: string]: unknown;
};

export const SERVICE_NAMES = [
  "controller",
  "controller-admin",
  "node-compute",
  "node-container",
  "node-storage",
  "node-info",
  "node-admin",
  "provisioning",
  "vault",
  "vault-mover",
  "vault-install",
] as const;

export type ServiceName = (typeof SERVICE_NAMES)[number];

type Loaded = Record<ServiceName, grpc.ServiceClientConstructor>;

let loaded: Loaded | undefined;

export function protoDir(): string {
  const here = dirname(fileURLToPath(import.meta.url));
  const candidates = [join(here, "proto"), join(here, "..", "proto")];
  for (const dir of candidates) {
    if (existsSync(join(dir, "controller.proto"))) return dir;
  }
  throw new InputError("controller.proto is missing from the kcore MCP package");
}

function services(): Loaded {
  if (loaded) return loaded;
  const dir = protoDir();
  const definition = protoLoader.loadSync(
    [
      // api.proto is imported by controller/node for GetApiInfo.
      join(dir, "api.proto"),
      join(dir, "controller.proto"),
      join(dir, "node.proto"),
      join(dir, "provisioning.proto"),
      join(dir, "vault.proto"),
      join(dir, "vault_install.proto"),
    ],
    {
      keepCase: false,
      longs: String,
      enums: String,
      defaults: true,
      oneofs: true,
      includeDirs: [dir],
    },
  );
  const pkg = grpc.loadPackageDefinition(definition) as {
    kcore: {
      controller: { Controller: grpc.ServiceClientConstructor; ControllerAdmin: grpc.ServiceClientConstructor };
      node: {
        NodeCompute: grpc.ServiceClientConstructor;
        NodeContainer: grpc.ServiceClientConstructor;
        NodeStorage: grpc.ServiceClientConstructor;
        NodeInfo: grpc.ServiceClientConstructor;
        NodeAdmin: grpc.ServiceClientConstructor;
      };
      provisioning: { Provisioning: grpc.ServiceClientConstructor };
      vault: {
        Vault: grpc.ServiceClientConstructor;
        VaultMover: grpc.ServiceClientConstructor;
        install: { VaultInstall: grpc.ServiceClientConstructor };
      };
    };
  };
  loaded = {
    controller: pkg.kcore.controller.Controller,
    "controller-admin": pkg.kcore.controller.ControllerAdmin,
    "node-compute": pkg.kcore.node.NodeCompute,
    "node-container": pkg.kcore.node.NodeContainer,
    "node-storage": pkg.kcore.node.NodeStorage,
    "node-info": pkg.kcore.node.NodeInfo,
    "node-admin": pkg.kcore.node.NodeAdmin,
    provisioning: pkg.kcore.provisioning.Provisioning,
    vault: pkg.kcore.vault.Vault,
    "vault-mover": pkg.kcore.vault.VaultMover,
    "vault-install": pkg.kcore.vault.install.VaultInstall,
  };
  return loaded;
}

export function serviceClient(name: ServiceName): grpc.ServiceClientConstructor {
  return services()[name];
}

export function controllerMethods(): string[] {
  return Object.keys(services().controller.service);
}

function credentials(conn: ResolvedConnection): grpc.ChannelCredentials {
  if (conn.insecure) return grpc.credentials.createInsecure();
  if (!conn.ca || !conn.cert || !conn.key) {
    throw new InputError("Controller mTLS needs a CA, client certificate, and client key in the kcore context.");
  }
  return grpc.credentials.createSsl(conn.ca, conn.key, conn.cert);
}

function channelOptions(conn: ResolvedConnection): grpc.ChannelOptions {
  const options: grpc.ChannelOptions = {
    "grpc.keepalive_time_ms": 30_000,
  };
  if (conn.tlsServerName) options["grpc.ssl_target_name_override"] = conn.tlsServerName;
  return options;
}

export async function callController(options: ConnectionOptions, method: string, request: Record<string, unknown>): Promise<unknown> {
  return callApi("controller", undefined, options, method, request);
}

/** Refuse a controller that does not advertise `core`. A pre-contract server
 *  (no GetApiInfo) is left alone until the reject release. */
export async function requireAdvertisedFeatures(options: ConnectionOptions, required: string[]): Promise<void> {
  let info: { features?: { id?: string }[] };
  try {
    info = (await callController(options, "getApiInfo", {})) as { features?: { id?: string }[] };
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    if (/unimplemented|no getApiInfo method|12 UNIMPLEMENTED/i.test(detail)) return;
    throw error;
  }
  const advertised = new Set((info.features ?? []).map((feature) => feature.id).filter((id): id is string => Boolean(id)));
  for (const id of required) {
    if (!advertised.has(id)) {
      throw new InputError(`controller does not advertise feature ${id}`);
    }
  }
}

export async function callNode(address: string, options: ConnectionOptions, method: string, request: Record<string, unknown>): Promise<unknown> {
  return callApi("node-admin", address, options, method, request);
}

export async function callNodeCompute(address: string, options: ConnectionOptions, method: string, request: Record<string, unknown>): Promise<unknown> {
  return callApi("node-compute", address, options, method, request);
}

export async function callApi(
  service: ServiceName,
  address: string | undefined,
  options: ConnectionOptions,
  method: string,
  request: Record<string, unknown>,
): Promise<unknown> {
  if (service === "provisioning") {
    const conn = resolveProvisioning(options);
    return callService(services().provisioning, conn.address, conn, method, request);
  }
  if (service === "vault" || service === "vault-mover" || service === "vault-install") {
    const conn = resolveVault(options);
    return callService(services()[service], conn.address, conn, method, request);
  }
  const conn = resolveConnection(address ? { ...options, controller: address } : options);
  return callService(services()[service], conn.address, conn, method, request);
}

function callService(
  Ctor: grpc.ServiceClientConstructor,
  address: string,
  conn: ResolvedConnection,
  method: string,
  request: Record<string, unknown>,
): Promise<unknown> {
  const client = new Ctor(address, credentials(conn), channelOptions(conn)) as unknown as GrpcClient;
  const fn = client[method];
  if (typeof fn !== "function") {
    client.close();
    throw new InputError(`The gRPC API has no ${method} method.`);
  }
  const deadline = new Date(Date.now() + conn.timeoutMs);
  const metadata = new grpc.Metadata();
  if (conn.authorization) metadata.set("authorization", conn.authorization);
  // Vault and the bare-metal provisioner ignore these until they serve GetApiInfo.
  metadata.set("kcore-client-name", "mcp");
  metadata.set("kcore-client-version", "0.9.1");
  metadata.set("kcore-api-generation", "1");
  return new Promise((resolve, reject) => {
    (fn as (
      req: unknown,
      meta: grpc.Metadata,
      options: { deadline: Date },
      cb: (err: grpc.ServiceError | null, res: unknown) => void,
    ) => void).call(client, request, metadata, { deadline }, (error, response) => {
      client.close();
      if (error) {
        const detail = error.details || error.message;
        const missingToken = /authentication required|no authentication provided/i.test(detail) && !conn.authorization;
        reject(new Error(missingToken ? `${detail}. Set connection.token, or KCORE_PROVISIONING_TOKEN / KCORE_VAULT_TOKEN.` : detail));
        return;
      }
      resolve(response);
    });
  });
}

export function redact(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(redact);
  if (!value || typeof value !== "object") return value;
  const out: Record<string, unknown> = {};
  for (const [key, item] of Object.entries(value as Record<string, unknown>)) {
    if (typeof item === "string" && item.length > 0 && /key.?pem|private.?key|password|secret|token|authorization/i.test(key)) out[key] = "[redacted]";
    else out[key] = redact(item);
  }
  return out;
}
