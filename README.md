# Rust LSP server for Codex

This local fork contains the MCP server and tests from
[fedemagnani/rust-lsp-plugin at 21a1f9b](https://github.com/fedemagnani/rust-lsp-plugin/tree/21a1f9b14b2614d7cb9a41c9db6081d279c906bd).
It omits the marketplace package and the upstream installation scripts.
The nested Cargo workspace keeps the server, lockfile and mock analyzer
independent of the application.

Install `rust-analyzer` on PATH. The server resolves `rust-analyzer.exe` on
Windows. No test binary override is needed for an installed analyzer.

## Workspace Cargo settings

The server reads `rust-analyzer.toml` directly under the requested workspace
root. For VkZ, open the directory containing the root `Cargo.toml` and this
`rust-analyzer.toml`.

```toml
[cargo]
features = "all"
extraArgs = ["--profile=analysis"]
```

Use an array such as `["test-support"]` to select individual features or
`[]` for no additional features. The profile is independent of the features.
Opt in only if the workspace manifest defines `[profile.analysis]`. Cargo
1.100.1 needs the explicit profile flag. The [Cargo changelog](https://doc.rust-lang.org/cargo/CHANGELOG.html#cargo-1101-2026-12-24)
lists support for `build.profile` in 1.101.

The MCP client recognizes only the exact single argument above. It ignores
unrelated argument lists and rejects other `--profile` values, mixed profile
arguments and malformed lists. It never forwards workspace environment
variables, commands or other TOML settings. Missing files or keys leave the
corresponding Cargo defaults in effect. Invalid input stops the operation
before switching roots or updating the running analyzer.

MCP sessions set `checkOnSave = false` during LSP initialization, in
`workspace/configuration` replies and across workspace reloads. This disables
automatic Cargo diagnostics for the session. Cargo still prepares build
scripts and procedural macros, so a `cargo check` for compile-time dependencies
can appear in the analyzer log. Editor settings are independent.

All three paths use the same validated features and profile. After changing
or removing either setting or the file, call `reload_workspace`. This updates
the running session without closing open documents. Check the
document's enabled cfgs using `analyzer_status`. With VkZ's settings,
`workspace_symbols` should find `active_fixture` in Core and `Destination` in
`WindowsCli/src/music/recording.rs`. The analyzer still uses the active
target. Check mutually exclusive branches in separate configurations.

## Navigation on Windows

Use absolute paths for the workspace and documents. Locations returned by
the server can be passed directly to another tool, including drive paths
and UNC shares. For example, pass a definition's `document_path` and
`range.start` to `references`. Macro expansions can yield multiple targets.
Use `hover` on the identifier and check a call outside the enclosing macro
before choosing a declaration.

When the host sets `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR`, forward
those names in the Codex MCP server's `env_vars`. After restarting the server,
check `OUT_DIR` in `analyzer_status` for a crate with a build script.

## Build and verify

Run these checks in this directory with stable Rust and the host linker.

```powershell
cargo fmt --all --check
cargo test --locked
cargo test --locked --all-features
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked --release --bin rust-lsp-plugin
```

For a new installation, set the Codex MCP command for `rust-lsp-plugin` to
the absolute path of the installed release binary. Keep the analyzer on
the server's PATH. Restart the MCP process after updating the binary.
The tests use the bundled mock analyzer for LSP requests.
