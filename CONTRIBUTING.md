# Contributing

Issues and pull requests go to [kcorehypervisor/kcore](https://github.com/kcorehypervisor/kcore). Pull requests target `main`.

## Build and test

The toolchain comes from the Nix flake:

```bash
nix develop
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- --deny warnings
cargo fmt --check
```

`make check` runs clippy, fmt, `cargo audit`, and the Nix linters. Protobuf changes need the proto sources in `proto/` and the generated copies kept in step with `kcore-mcp`.

Do not commit secrets, CA keys, or `.env`.

## Changes

Open an issue first when the change is a new resource kind or a behaviour change operators will see. A small doc or bug fix can go straight to a pull request.

Say what you ran. If a lab or a VM test is the only way to see the bug, name the command and the result.

## Conduct

[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
