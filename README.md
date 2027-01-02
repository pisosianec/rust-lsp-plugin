# Rust LSP server for Codex

This local fork contains the MCP server and tests from
[fedemagnani/rust-lsp-plugin at 21a1f9b](https://github.com/fedemagnani/rust-lsp-plugin/tree/21a1f9b14b2614d7cb9a41c9db6081d279c906bd).
It omits the marketplace package and the upstream installation scripts.
The nested Cargo workspace keeps the server, lockfile and mock analyzer
independent of the application.

Install `rust-analyzer` on PATH. The server resolves `rust-analyzer.exe` on
Windows. No test binary override is needed for an installed analyzer.

See the [semantic query guide](ANALYSIS.md) for navigation, batches, paging,
macro and IR inspection, pull diagnostics, action previews and structural
replacement. The guide includes [suggested skill updates](ANALYSIS.md#proposed-rust-lsp-skill-additions).

## In-process sessions

One registry shares a saved-file analyzer per canonical workspace root.
Switching from A to B and back to A reuses A when its analysis inputs still
match. Concurrent saved queries queue behind one startup. Other roots and
private analyzers can run independently. Cancelling a waiter skips its pending
operation. An admitted launch can finish for other callers. A cancelled
first open can leave its process to a queued open without applying its own
text. A dispatched edit can finish after cancellation. Its cancellation
error marks the outcome as unknown and disables automatic retry advice.

MCP navigation and rename previews can run concurrently on one ready
analyzer, including calls from one connection. Each response travels to
its original request ID. A fair read/write lock protects the selected
workspace and client view until the response arrives. Edits, explicit
refreshes, recovery and arbitrary mutable registry callbacks are exclusive.

MCP reads and refreshes wait up to 60 seconds for admission by default,
including root resolution, queues and worker scheduling. A caller that
times out receives `not_ready` and releases its lock on the client view
while a saved launch continues. The worker keeps consuming indexing
progress on the same saved process for up to three loading intervals (180
seconds after initialization by default). A new request can join the load.
Only the startup continues. An expired query or pending refresh is never
replayed. Stalled loads eventually fail and enter the usual backoff. The
explicit refresh and private document recovery paths keep their own limits.
When a dispatched read times out, queued callers receive the same timeout
duration and retry advice.

### Background warmup and metrics

Call `warm_workspace` once with the intended absolute `workspace_root` when
starting Rust work. Continue reading documentation or working on other files.
The tool validates the root and settings, then returns `scheduled` as soon as
the worker accepts the launch. This does not guarantee a successful load.
Normal queries join the same launch without polling. The tool returns
`ready` for reuse, `private` for an existing private view, or `busy` when
the workspace is busy or both background slots are occupied. No
workspace is inferred from the desktop process's current directory.

`analyzer_metrics` takes no arguments. It reports numeric totals in memory
for the current host configuration across all clients. Saved launch attempts
(`starts`) include explicit `warmups`, current `loading` and completed
`startup_failures`. `startup_ms` sums wall time for completed launch attempts.
`reuses` counts admissions to an existing saved session, including warmup
hits. `idle_evictions` counts live processes released by the idle sweep.
`read_timeouts` includes private and saved reads that expired before dispatch.
Sampling starts no analyzer and leaves idle deadlines untouched. Counters
reset on host configuration replacement or process exit. No source, paths,
queries or environment data are recorded or exported.

`RustAnalyzerMcpServer::new()` creates a registry and its first client.
Use `new_client()` for each additional transport and `serve_connection`
to bind its lifetime. Copies of `state()` refer to the same connection.
Client identity is internal and independent of request IDs, MCP client
metadata and the host's access policy. Standalone processes have separate
registries. Closing standalone stdin cancels outstanding background work.
Compatible Windows frontends can use the same daemon, where a saved launch
can finish after the initiating client disconnects.

Use `open_document` for in-memory text. The first open starts a private
analyzer for that connection and root. All tools on that root, including
cross-file references, workspace symbols and rename previews, use this
view until its last document closes. Rename returns suggested edits without
writing files or modifying buffers. Two clients can open the same path at
version zero and advance independently. Closing a document twice succeeds.
The last close releases the private analyzer and subsequent queries can
reuse the saved one. Disconnect releases every private view after any
dispatched operations finish.

The analyzer starts in the workspace directory so toolchain overrides
follow the requested root. Compatibility includes the analyzer command,
arguments, effective environment (including target and compiler settings),
toolchain and Cargo configuration, feature set and analysis profile.
The server compares canonical paths, sizes and modification times for
executables and Cargo and rustup configuration files. It checks installed
rustup toolchain binaries conservatively, so upgrading another toolchain
can also cause a fresh start. Windows drive and UNC prefixes are normalized
without folding directory names.

The trusted host owns the launch configuration and access context.
Changes to access policy clear all private buffers. Reopen them explicitly
in the new context. Within the same access context, a toolchain or host
configuration change replaces the affected analyzer on demand. After an
analyzer failure or launch change the next private analyzer receives the open
documents with their original URIs, language IDs and current versions.
Failed startup or synchronization keeps those buffers for a later request.
The failed operation is never replayed automatically. Closing a buffer
requires neither a working analyzer nor valid Cargo settings.

Recovery is demand-driven. Queued requests share a failed launch. After a
failure a new request can start an analyzer after 1 second. Further failures
within 60 seconds double the delay up to 30 seconds. During the delay the
server returns `not_ready` with `retry_after_ms`. An isolated exit detected
between requests allows one fresh start before dispatch. The delay belongs
to the saved root or the specific private view and host configuration.
It never sleeps a worker or schedules a restart. A private recovery sends
only the last tracked snapshots as opens to a new process. A sweep can also
release a disconnected tree while keeping those snapshots. An edit without
a matching open buffer returns `document_not_available` with `requires_open`.

## Windows daemon lifetime

The Windows transport and owner supervision are shared through the
[CodexDaemonRS submodule](codex-desktop-host/README.md). The plugin keeps
its own COM class ID, analyzer registry, eviction policy and MCP framing.
Other applications using the same library have independent listeners and jobs.

The default command and `--daemon` serve one stdio client per launch. On
Windows they try a local named pipe before reading stdin. Pass `--standalone`
to bypass discovery and IPC for that launch. Other platforms run standalone.
The listener stays available with zero clients or zero analyzers until
owner exit. An open stdio connection does not keep saved workspaces warm.

The Windows executable uses the [Windows subsystem](https://doc.rust-lang.org/reference/runtime.html#the-windows_subsystem-attribute)
so COM can start the host without opening a console. The MCP client supplies
[redirected standard handles](https://learn.microsoft.com/en-us/windows/console/getstdhandle)
for the frontend. Running the executable directly in a terminal no longer
attaches it to that console. Both daemon and standalone sessions start the
analyzer or rustup proxy with [`CREATE_NO_WINDOW`](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags).
The daemon assigns the suspended child to its job before resuming it.
Standalone stdio supports cancellation without requiring a nested job.

The daemon defaults to **25 minutes** of inactivity per saved workspace.
This keeps the index available through short breaks between tasks. Set
`RUST_LSP_PLUGIN_IDLE_SECONDS` to a positive integer in the launch environment
to override it. Missing, zero or invalid values use 1500 seconds. The setting
participates in the existing environment compatibility check. Each sweep
waits 30 seconds or the configured interval, whichever is shorter. The
interval starts at operation completion. Queued, starting and dispatched
work and live or recovering private buffers are protected. Last close,
cancelled unused opens and disconnect release unused private processes
without waiting for the sweep. Standalone stdio has no ordinary idle timer.

The MCP `pressure` tool takes no arguments. It caps existing idle intervals
at one minute from last use and reports immediate evictions in this host.
Both the tool and `rust-lsp-plugin pressure` broadcast the request to existing
daemon and standalone hosts for the user. They update a timestamp under
`%LOCALAPPDATA%\rust-lsp-plugin\pressure` (on Unix, under `$XDG_RUNTIME_DIR`
or `~/.cache`) without starting a host. Hosts check it once a second.
Repeated signals neither extend nor compound the cap. Active operations
continue, the next use restores normal idle handling and a retired private
analyzer's tracked documents are restored on demand.

On Windows both kinds of hosts subscribe to
[`LowMemoryResourceNotification`](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-creatememoryresourcenotification).
While the event is signaled, the host checks available RAM (including reclaimable
standby pages) and remaining system commit every 250 ms using
[`GetPerformanceInfo`](https://learn.microsoft.com/windows/win32/api/psapi/ns-psapi-performance_information).
The smaller reserve determines the response.

* Above 1 GiB, the signal has no effect.
* Above 256 MiB and up to 1 GiB, the host applies the same one-minute idle cap
  as `pressure`. Active work continues.
* At 256 MiB or less, the host immediately terminates all its analyzers,
  including private sessions and launches in progress. Active and incoming
  tool calls return `low memory` (`cancelled`, code `-32800`, no automatic retry).

Connections stay open. A cleared signal, an unavailable sample or recovery of
both reserves above 256 MiB allows new calls to start analyzers and restore
tracked documents. Interrupted calls are never replayed.

Discovery walks the launch ancestry through wrappers, checking the Windows
session, process creation order and liveness on open handles. It accepts
`app\ChatGPT.exe` and `app\Codex.exe` only in the `OpenAI.Codex_2p2nqsd0c76g0`
package family and follows consecutive desktop helpers to the outer app.
CLI executables and other package families cannot serve as owners. The host retains
the verified process handle with query and synchronization rights. A missing
or ambiguous chain, an unsupported installation or unavailable process
containment leaves this launch in standalone stdio mode.

A short-lived local mutex coordinates startup. The launcher rechecks the
pipe after winning. With no job or a job containing the owner, it starts
the same executable with internal `--pipe-host`,
[no inherited handles](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw)
and [no console window](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags).
The host discovers the desktop owner independently while the launcher waits.
For a client-only job, [per-user activation](#per-user-activation) can
start a separate host. An unreadable job list disables startup.
Both paths keep the original containment check in the host.
It requires the first pipe instance, keeps a listener open between connections
and rejects remote clients. The mutex and pipe have protected
[access lists](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)
granting access to the logon SID.

Both ends check the OS-reported peer PID, live process image, Windows session,
user, logon and primary token context, including groups, privileges, elevation
and integrity. Restricted and AppContainer tokens are unsupported. The host
checks the client's desktop ancestor on each connection. A fixed handshake
checks IPC version 1, owner PID and creation FILETIME, and a digest of the
scope, analyzer path and inherited environment. Even a difference in a custom
build-script variable prevents reuse. No environment values enter object
names or logs. The host acknowledges only after containment and binding.

Every accepted client has its own rmcp service, request IDs, cancellation,
progress and private documents. Only newline-delimited MCP reaches stdout.
Failure before the handshake completes allows standalone fallback. Once
forwarding starts, interruption ends this connection. There is no automatic
reconnect or replay, including when the outcome of an edit is unknown.
On daemon loss the frontend reports the loss of private buffers on stderr
and exits. Initialize a fresh client and explicitly open any current unsaved
text. Only a fresh launch can start a replacement daemon.

The host admits 16 connections including handshakes. Each connection allows
128 pending requests with up to 128 MiB of combined input. Each request
reserves a reply slot until the writer dequeues its response. Queued replies
and notifications share those 128 slots. At capacity the next request waits
in the transport, preserving its ID and deadline. Later frames, including
cancellations behind that request, wait in order until capacity returns.
Each frame is limited to 8 MiB including newline.

Startup has a 5 s budget including a 2 s handshake. MCP initialization has
30 s, partial frames and reply writes 15 s, and pending requests 180 s.
Frontend writes to the daemon allow 180 s for a full pipe to drain. Oversized
or incomplete frames, duplicate outstanding IDs and timeouts close the
affected connection. An initialized idle chat has no request deadline.
Supervised LSP response waits have a 60 s timeout.

The MCP host discards analyzer stderr and raw LSP notifications after tracking
progress and healthy intervals from server status. Each
analyzer can queue 1024 progress events and server requests in total.
Before reuse the host answers queued configuration and progress creation
requests and discards stale progress. Overflow fails that analyzer's
transport so the reader cannot block behind its own event queue. The
library's direct LSP client still exposes the full event stream.

Before launching any analyzer the daemon joins a private unnamed Windows
[job](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
with kill-on-close and no breakaway. Its only job handle is non-inheritable.
An inherited job must already contain the owner and permit
[nesting](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs).
The daemon never assigns Codex, an existing analyzer or the launcher to its
job. Descendants launched inside the job include rustup proxies, analyzers,
proc-macro servers and Cargo workers.

Each supervised analyzer also has its own
[nested job](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs).
The daemon creates the child suspended and assigns it before
[resuming its primary thread](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-resumethread)
(Rust 1.100 or later on Windows). Failure to contain that child fails its
launch. Health checks, active waits and idle sweeps check the original
child handle for exit even if descendants hold its pipes open. Eviction
and recovery close only the affected subtree before joining pipe readers.
The outer job still covers all trees on owner or daemon exit.

The process main thread waits on the owner and runtime thread independently
of MCP and LSP. Owner exit stops admission and cancels active waits. Ready
sessions attempt LSP shutdown and exit. The supervisor allows one second
in total before terminating the private job, including the daemon. A daemon
crash closes the job handle even when Rust destructors cannot run.

### Per-user activation

Some Codex desktop versions give each MCP client a separate job that ends
with that client. Its children cannot survive a chat disconnect. If the
owner is outside that job, the elected frontend requests a single-use
[local COM server](https://learn.microsoft.com/en-us/windows/win32/com/localserver32)
from Windows. Registration is optional. It adds no service, startup task,
shortcut or continuously running broker. Codex still opens normally.

For an installed x64 release, use the absolute executable path configured
as `mcp_servers.rust-lsp-plugin.command` and the absolute path of the user's
Codex TOML file. Run the following from the plugin checkout in 64-bit
PowerShell as that user, with both variables set to those paths.

```powershell
.\Register-DesktopHost.ps1 -Executable $installedExe -Config $codexConfig
```

Use `-WhatIf` to preview. The script writes only the dedicated
`HKCU\Software\Classes\CLSID\{0188db67-f4a1-40b1-a505-889da6ac5c4e}\LocalServer32`
registration. Add `-Unregister` with the same paths to remove it. Unregister
the previous version before changing paths. Conflicting keys are refused.
The script never edits the MCP command or launches a process. A running
standalone connection keeps its mode until a fresh MCP launch.

Windows starts the same executable with `--pipe-host --codex-config` and
the configured file path, appending `-Embedding`. The single-use
[class object](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-cogetclassobject)
returns the host PID through a standard stream. The PID only locates a
one-use local pipe. Each side verifies the live peer image and access
context. The host resolves the packaged desktop through the verified
frontend's ancestry and pins its handle. The host itself can appear under
the Windows COM launcher in a process tree.

The per-user server uses the default [launching user](https://learn.microsoft.com/en-us/windows/win32/com/launching-user)
identity. The client requests only [CLSCTX_LOCAL_SERVER](https://learn.microsoft.com/en-us/windows/win32/api/wtypesbase/ne-wtypesbase-clsctx)
and respects the process-wide activation policy. This path requires a
non-elevated desktop session without UIAccess. Both processes query
`TokenElevation` with exactly one `TOKEN_ELEVATION` structure. An oversized
buffer can fail with `ERROR_BAD_LENGTH` before COM registration.
The client reports failed
registry lookups, COM calls and activation pipe checks on stderr. COM call
failures include the stage and hexadecimal HRESULT. Receiving a PID proves
only COM activation. A verified MCP connection requires the remaining checks.

The frontend sends the existing handshake and up to 64 KiB of JSON
environment variable names. The host reconstructs their values from its
own environment and the server's explicit `env` table in the registered
configuration (up to 4 MiB). It requires an enabled server, the same
executable, an absolute analyzer path and the exact launch digest before
applying the environment to itself. Values never travel over the pipe.
Session-specific values unavailable to COM, different tokens, missing
registration or incompatible containment cause standalone fallback.
The activation pipe carries no MCP requests. The regular listener starts
only after job assignment and repeats the normal peer and launch checks.

For a real desktop verification, check the host image, its command line
and the analyzer parent chain. Close the initiating chat, reconnect from
another compatible chat and compare analyzer PID and creation time before
idle eviction. Test full owner exit separately. A successful standalone
query alone does not establish daemon startup or cleanup.

### Windows fixtures

The Windows fixtures in `tests/support/daemon.rs` use the `e2e-test` feature.
Only that build accepts `--test-client <pid> <creation-filetime>` for a sibling
mock owner. Start several such stdio clients with the same mock environment
to exercise on-demand startup. To keep a child handle for a daemon crash,
launch `--test-daemon <pid> <creation-filetime>` directly and append
`--attach-only` to the test clients. Fixture clients fail closed on connection
failure. Closing the fixture owner's stdin signals normal exit. Forced exits
use only child handles created by the harness. Invalid fixture identities
never trigger desktop discovery. Keep real Codex exit checks separate.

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

Each analyzer watches its own project roots with `files.watcher = "server"`.
The MCP adapter has no file event source. It does not register client
watchers, scan build outputs, or request a reload on ordinary source writes.
External changes are asynchronous. For editable workspace sources, an open
LSP document takes precedence over disk until it is closed.

All three paths use the same validated features and profile. Feature order
and duplicates do not affect compatibility. After changing or removing
either setting or the file, call `reload_workspace` for each affected view.
This updates the running session without closing open documents. A request
that detects different Cargo settings on a compatible warm session returns
`not_ready` with guidance to reload. Invalid settings leave the previous
session intact. Ordinary navigation sends no reload or macro rebuild.
Only `rebuild_proc_macros` requests the latter. Both explicit operations
check loading progress and session health before reporting success. If a
rebuild disconnects or stays in progress past the loading timeout, the
next eligible request can recover any tracked private documents.
Check the document's enabled cfgs using `analyzer_status`. With VkZ's settings,
`workspace_symbols` should find `active_fixture` in Core and `Destination` in
`WindowsCli/src/music/recording.rs`. The analyzer still uses the active
target. Check mutually exclusive branches in separate configurations.

Overlapping `reload_workspace` calls share a completion only on the same
live analyzer, host configuration, launch inputs, effective Cargo settings
and project revision. A later call always runs. The synchronous registry
callback for this operation observes the result after the registry reloads.
Document mutations and explicit macro rebuilds invalidate prior completions.

Explicit reloads compare the root `Cargo.toml`, `Cargo.lock`,
`rust-project.json` and in-tree member manifests before and after the
request. Sampling is limited to 8 MiB and 1024 member entries, including
one-level patterns such as `crates/*`. Unsupported patterns, unreadable
descriptors or exceeded limits disable sharing for that revision. There is
no recursive scan. Other source updates remain with the server watcher.
One additional pass covers an observed change during reload. Continued
changes or replacement of the launch inputs require a fresh explicit call.
No completion is published from a failed or superseded reload.

## Navigation on Windows

Use an absolute `workspace_root`. Pass `document_path` relative to that
root, including in batches and buffer operations. Absolute inputs still
work. MCP returns slash-separated paths relative to the request root,
including `../Core` from WindowsRS. Paths on another drive or UNC share
stay absolute. With a linked workspace root, external paths also stay
absolute because the link can have a different parent. Resolve results
against the same root, never the daemon's working directory or the caller's
Git checkout. A path resolution error affects
only that call and does not retire a shared analyzer. Edits check the exact
buffer before attempting recovery, even when other documents are open.
Pass a location from `definitions` directly to `references` as
`"loc":"src/lib.rs>110:4-110:12"`. A point query uses the first endpoint.
The [compact MCP format](ANALYSIS.md#compact-responses) groups references
by file and direct calls by root. Set `"detail":"full"` on the request for
the previous response format. Separate path and position inputs still work.
Use [macro search](ANALYSIS.md#macro-search) to find declarations by name or
list indexed macros with `kind: "macro"`. Macro expansions can yield multiple targets.
Use `hover` on the identifier and check a call outside the enclosing macro
before choosing a declaration.

When the host sets `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR`, forward
those names in the Codex MCP server's `env_vars`. After restarting the server,
check `OUT_DIR` in `analyzer_status` for a crate with a build script.

## MCP contracts

[ToolId](src/mcp_server/tool.rs) maps handler names to operation identifiers,
execution limits and tool annotations. Register each handler in its router
and in that enum. The registry test checks both directions.

Compose [requests](src/mcp_server/input.rs) from the workspace, selector,
paging and tool options. Serde flattens the shared fields on the wire.
For results, build the full Rust value and implement
[`Compact`](src/mcp_server/output.rs) for its alternate representation.
[Pagination](src/mcp_server/query.rs) runs before grouping so both views
use the same cursor. Generate the output schema from the same types.
Run [catalog checks](tests/mcp_server_runtime.rs) and
[wire tests](tests/server_read_only_tools.rs) when changing a contract.

## Build and verify

Initialize the pinned desktop library with
`git submodule update --init --recursive` in the plugin checkout. If the
plugin itself is a submodule, the same command from its parent initializes
both levels. Run the [host checks](codex-desktop-host/README.md) when updating
the shared library.

Run these checks in this directory with stable Rust and the host linker.

```powershell
cargo fmt --all --check
cargo test --locked
cargo test --locked --all-features
cargo test --locked --test mcp_server_runtime pressure_cli_reaches -- --ignored
cargo test --locked --test server_registry low_memory_pressure_reaches -- --ignored
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --locked --release --bin rust-lsp-plugin
```

For a new installation, set the Codex MCP command for `rust-lsp-plugin` to
the absolute path of the installed release binary. Keep the analyzer on
the server's PATH. Restart the MCP process after updating the binary.
Default tests use the bundled mock analyzer. The opt-in
[release checks](tests/real_analyzer.py) use installed rust-analyzer on
temporary crates or on a VkZ checkout. Run them from the parent checkout.
The checkout runner serializes Cargo commands and keeps test failures visible.

```powershell
$plugin = 'Tools/rust-lsp-plugin'
$exe = 'builds/tools/release/rust-lsp-plugin.exe'
python CiCd run cargo build --locked --offline --manifest-path "$plugin/Cargo.toml" --target-dir builds/tools --release --bin rust-lsp-plugin
python CiCd run python "$plugin/tests/real_analyzer.py" $exe --fixture
python CiCd run python "$plugin/tests/real_analyzer.py" $exe
python CiCd run cargo test --locked --offline --manifest-path "$plugin/Cargo.toml" --target-dir builds/tools --test server_registry real_analyzer_keeps_concurrent_diagnostic_views_private -- --ignored
```

The fixture checks [macro discovery](ANALYSIS.md#macro-search) across local crates,
[compact multi-file diagnostics](ANALYSIS.md#diagnostics-and-refactoring),
filtered outlines, signature and body pages, ambiguous locations,
stale revisions, test references across files,
five indexed implementations and three local ones, a
disabled scope, multi-file SSR, UTF-8, lazy resolution, stale buffers and
disabled diagnostics. The VkZ run reports wire sizes, client encoding costs,
elapsed times and Windows working sets for the host and its analyzer. The
last command uses two in-process MCP connections in the same registry with
installed rust-analyzer. None of these checks install the server.

For a paired VkZ comparison, build revision `e4c87ad` in a separate checkout
using the same release options and toolchain. Run the current script with
the absolute path of that older binary followed by `--baseline`, then run
the current binary on the same VkZ sources. Both runs print the analyzer
version and host revision. The VkZ assertions target the recorded Provider
fixture in that checkout. Review those expectations when its source changes.
