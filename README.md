# database

A standalone local key-value database written in Rust using only the standard library (`std` only, zero external crates, `#![forbid(unsafe_code)]`).

## Workspace

| Crate | Path | Description | Documentation |
| --- | --- | --- | --- |
| `db-engine` | `crates/engine` | Indexed, doubly-checksummed append-only key-value storage engine (Format v2) with atomic batches, CAS, crash recovery, and online compaction. | [crates/engine/README.md](crates/engine/README.md) |
| `db-cli` (`db`) | `crates/cli` | Standalone command-line interface built on `db-engine`. | [crates/cli/README.md](crates/cli/README.md) |

## Setup & Build

Requires Rust 1.89+ (Edition 2024).

```bash
# Build the standalone release CLI binary (target/release/db)
cargo build --release -p db-cli

# Or install `db` directly into Cargo's bin directory
cargo install --path crates/cli
```

## Verification & Tests

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace
```

## License

MIT — see [LICENSE](LICENSE).
