# API compatibility contract

This is the wire and client contract for kcore. Product version, API
generation, and the controller SQLite schema version are three different
numbers. `GetClusterVersion` is the rollout tag; it is not the protocol
handshake. Use `GetApiInfo` for that.

Related: [update-lifecycle.md](./update-lifecycle.md) (n-2 skew window),
[release.md](./release.md) (release artifacts), [client-parity.md](./client-parity.md).

## Generations

Generation **1** is the packages that ship today:

- `kcore.controller`, `kcore.node`, `kcore.vault`, `kcore.vault.install`,
  `kcore.provisioning`
- `kcore.network.v1` (already version-suffixed; stays as it is)

They are not renamed to `*.v1`. A later generation is an escape hatch: a
break that cannot be done by adding a field ships as a second package,
served beside the old one for the whole skew window, then removed. No RPC
serves two field layouts inside one generation.

## Skew window

Decided 2026-11-04 (same rule as [update-lifecycle.md](./update-lifecycle.md)
section 5):

- A process on product minor **N** speaks to peers on **N, N-1, and N-2**.
- While the product is `0.x`, the minor is the middle number (`0.9` ↔ `0.7`
  through `0.9`).
- Agents are never ahead of the controller.
- HA controller peers stay inside the same window.
- External clients (`kctl`, dashboard, MCP, Terraform) use that window too.

The release that introduced this contract only **warns** on mismatches. The
following minor **rejects** out-of-window callers. See
`crates/kcore-api` (`EnforcementMode`).

## Compatible inside a generation

- Add an RPC, message, field, or enum value.
- Widen a validation.
- Add an optional YAML key whose absence keeps the previous behaviour.
- Zero value of a new field must do what the previous minor did.

## Breaking inside a generation

- Delete or renumber a field or RPC.
- Change a type, JSON name, or `oneof` member.
- Change a default.
- Tighten validation so a previously accepted request fails.
- Change a documented status code.
- Make an optional field required.
- Switch a scalar to `optional` presence or back.

Semantic breaks that `buf breaking` cannot see are still breaks. The PR
must call them out. CI covers the mechanical half only (`buf.yaml`).

## Deprecations

- A deprecation lives at least **two product minors**.
- Removal is the minor named in [`api/deprecations.toml`](../api/deprecations.toml),
  not "someday".
- A permanent alias (`kctl start` / `kctl stop`) is allowed only when the
  ledger marks `permanent = true`.
- Every `option deprecated = true` has a ledger row, and every ledger row
  that names an RPC or message matches the proto option.

Deprecated methods set the trailer `kcore-deprecated: <symbol> removed-in=<version>`
(or `permanent=true`). `kctl` prints that once per process.

## Feature catalog

prost 0.13 does not keep unknown fields. A new client talking to an old
server drops any field the old binary does not know.

- Fields that existed when this contract landed are grandfathered as
  feature `core`.
- A field, RPC, or YAML key added after that is annotated
  `// feature: <id> since: X.Y.Z`.
- Clients refuse locally any key whose feature the server does not
  advertise in `GetApiInfo`. The request is not sent.
- HA replication events carry `api_generation` and feature ids. A peer that
  does not know a feature refuses the event and does not strip unknown JSON
  keys then write the document back.

## Manifests

- Stable kinds use `apiVersion: kcore.io/v1`.
- A kind still expected to change may be served as `kcore.io/v1beta1` for
  one minor, listed in `ApiInfo.kinds`. Graduation is one in-tree function
  from beta YAML to the storage spec. The beta spelling stays accepted for
  two minors. No webhook.
- Missing `apiVersion` is treated as `kcore.io/v1` and warned for two
  minors from the warn release, then required.
- An unknown `apiVersion` is a hard error immediately.

## Call metadata

Every call (except health, `GetApiInfo`, and `GetClusterVersion`) should
send:

| Metadata | Values |
|---|---|
| `kcore-client-name` | `kctl`, `node-agent`, `controller`, `dashboard`, `mcp`, `terraform` |
| `kcore-client-version` | product version of the caller |
| `kcore-api-generation` | `1` |

Stable `google.rpc.ErrorInfo.reason` values for the life of generation 1:

- `API_GENERATION_MISMATCH`
- `CLIENT_TOO_OLD`
- `AGENT_AHEAD`
- `PEER_OUTSIDE_WINDOW`

## Three versions, named apart

| Number | Where | Meaning |
|---|---|---|
| Product `VERSION` | `VERSION`, crate versions, release tag | What an operator installs |
| API generation | `GetApiInfo.api_generation`, `lib.kcore.apiGeneration` | Wire contract family |
| Schema version | `SCHEMA_VERSION` / `MIN_COMPATIBLE_SCHEMA_READER` | Controller SQLite file |

NixOS module options stay on `system.stateVersion` and are not part of this
contract. A new persisted proto field is either ignorable by a reader at
`MIN_COMPATIBLE_SCHEMA_READER`, or the release is a barrier in the update
graph.

## Out of scope

- Conversion webhooks, admission webhooks, CSR approval queues
- Serving two field layouts for the same RPC at once (except the single
  in-tree beta-to-storage function while a kind graduates)
- gRPC server reflection
- Versioning NixOS module options
- Turning `GetClusterVersion` into the API handshake

Vault and the bare-metal provisioner implement the same `GetApiInfo`,
metadata, and buf rules in their own repositories. Until they do, `kctl`
and MCP treat those connections as outside this contract.
