# Rust LSP server for Codex

This local fork contains the MCP server and tests from
[fedemagnani/rust-lsp-plugin at 21a1f9b](https://github.com/fedemagnani/rust-lsp-plugin/tree/21a1f9b14b2614d7cb9a41c9db6081d279c906bd).
It omits the marketplace package and the upstream installation scripts.
The nested Cargo workspace keeps the server, lockfile and mock analyzer
independent of the application. See the [development rules](../../DEVELOPMENT.md).

Install `rust-analyzer` on PATH. The server resolves `rust-analyzer.exe` on
Windows. No test binary override is needed for an installed analyzer.

Run these checks in this directory with stable Rust and the host linker.

```powershell
cargo fmt --all --check
cargo test --locked
cargo test --locked --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked --release --bin rust-lsp-plugin
```
