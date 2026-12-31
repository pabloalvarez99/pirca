# Contributing

Issues and pull requests are welcome.

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo run --release -- selftest
```

- No dependencies: `Cargo.toml` has none, and a change that adds one needs a very good reason.
- A change to what the jail refuses comes with a test that fails without it.
- CI runs the same commands on x86-64 and aarch64, and builds with the Rust version named in `Cargo.toml`.
