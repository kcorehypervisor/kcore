# API compatibility

kcore keeps one protobuf generation and an n-2 product-version window.
Details for developers live in [api-compatibility.md](../api-compatibility.md).

## Check what the controller speaks

```bash
kctl version --server
kctl api-info
```

`version --server` prints the controller product version, API generation, and
whether this `kctl` is inside the peer window. `api-info` lists features,
deprecations, and kinds.

## Manifests

Stable resources use:

```yaml
apiVersion: kcore.io/v1
kind: VM
metadata:
  name: web
spec:
  cpu: 2
```

A missing `apiVersion` is treated as `kcore.io/v1` with a warning for two
minors, then required. An unknown `apiVersion` is refused immediately.

## Terraform

Cut `terraform-provider-kcore` at the same product version as the cluster.
The provider must call `GetApiInfo` and refuse fields whose features the
controller does not advertise before the release that flips warn-mode skew
to reject.
