# Semantic queries and safe previews

Use the [session lifecycle](README.md#in-process-sessions) and
[workspace-relative document paths](README.md#navigation-on-windows).
Coordinates are zero-based. Columns count UTF-8 bytes. MCP returns a point
as `"110:4"` and a range as `"110:4-110:12"` with an exclusive end.
Pass a returned range directly to `range` or as an item in `selections`.
In a `position` field the same string selects its start. For a declaration
use the identifier's `at`, since the full range can begin with comments.

Clients that previously read `range.start.line` must parse the string or
pass it through unchanged. Inputs still accept `{line, character}` points
and `{start, end}` ranges. The analyzer can clamp out-of-line point columns.
Expression selections and preview ranges are checked against UTF-8 boundaries.

## Compact responses

Every tool defaults to `"detail":"compact"`. Set `"detail":"full"` on the
outer request to read the previous format, including in a batch. This
selects the response shape independently of `full` on status or graph
queries and `compact` on references. Both views share the same snapshots,
limits, page boundaries and error handling. No cross-request cache is needed.

Use the fields advertised by `tools/list`. Unknown arguments and conflicting
selectors return `invalid_input`. Omit unused selectors. In a batch, set
`detail` once on the outer request.

* Use `loc` in place of `document_path`. Supply a path alone for file
  operations. Point queries accept `path>line:byte` or `path>range` and
  use the first endpoint. For expression hover, pass a separate `range`.
  Action tools take both endpoints or expand a point to an empty range.
  Use only one path and selection. Use `document_path` for literal file
  names containing `>` without coordinates.
* `definitions`, `type_definitions` and `implementations` return location
  strings. Workspace symbols, related tests with locations and call targets
  use `loc`. Within a file, `at` is the identifier position. Symbol kinds
  include `fn`, `mod`, `const` and `var`. Methods remain distinct.
* Compact responses omit routine completion, finished pages and repeated
  selectors. A missing source and version on a document read means saved
  text. Open buffers keep their source and version. Preview edits, revision
  keys, limitations, incomplete results and continuation cursors remain visible.
* When filtering a reply locally, replace only the displayed rows. Keep
  `incomplete`, `reliable`, `page` and any revision or preview ID. For example,
  use `{...result, data: result.data.filter(matches)}` on a list. An empty
  filtered page can still have a continuation. Follow the original cursor
  with the same selector and filters before claiming complete coverage.

For example, a definition result can feed a references request.

```json
{"data":["src/lib.rs>1:3-1:9"]}
```

```json
{"workspace_root":"D:/demo","loc":"src/lib.rs>1:3-1:9"}
```

```json
{"data":{"src/lib.rs":["1:3-1:9","5:4-5:10"]}}
```

## Choosing a tool

| Question | Call and result |
|---|---|
| Where is a symbol or its type defined? | `definitions` and `type_definitions` return file locations. |
| What is this expression? | Give `hover` either `position` or a nonempty `range`. |
| What do several points resolve to? | `batch` accepts 1–32 mixed queries under one workspace root. Each has a method, document path, position or hover range, and optional page. Results follow input order. Any failure fails the batch. |
| What does a file contain? | [Filter the outline](#filtering-an-outline) with `document_symbols`. Use `detail: "full"` for name and declaration ranges, parent and analyzer detail. |
| Which macros can I reuse? | Use [macro search](#macro-search) with `kind: "macro"` on `workspace_symbols` or `document_symbols`. |
| What does one declaration do? | Use [`read_symbol`](#reading-a-declaration) for the source including attached comments and attributes. |
| Who calls this and what does it call? | `call_hierarchy` groups by `root`. Use `in` (incoming), `out` (outgoing) or the default `both`. Long names still work. Each peer's `sites` are ranges in the caller. Up to eight prepared roots, indicated by `roots_truncated`. Long site lists continue in groups of 64. |
| Where is it referenced? | `references` maps file paths to ranges including the declaration. Set `compact: true` for `at`, enclosing symbols and source lines. This option requires extra requests per file and limits pages to 100 hits and 16 files. Each snippet flags truncation. |
| What implements this? | Start with `implementations` in default `fast` mode. For local implementations, set `mode: "extended"`. Inspect `limitations` even when the page is complete. |
| What did the macro generate? | `expand_macro` returns the macro name and an expansion page, or null. Optional case-sensitive literal `search` filters lines and prefixes their original zero-based numbers. Offsets then address that filtered text. |
| What tests reference the point? | [`related_tests`](#related-tests) combines analyzer candidates with direct references inside individual tests. No tests run. |
| Which crates depend on which? | `view_crate_graph` returns crates and outgoing dependency IDs. Use IDs within the same graph since names can repeat. `full: true` includes external crates. `format: "dot"` returns the original graph, including on unknown DOT dialects. |
| How did the analyzer lower this code? | `view_hir` and `view_mir` return text. Point inside a function body. A non-lowerable position can return an explanatory string. |
| What is the analyzer doing? | `analyzer_status` keeps the status string and summarizes settings by default. `full: true` returns the detailed report, which can include environment and build paths. Keep it private. |

### Filtering an outline

`document_symbols` combines filters before paging. `name` matches a
case-sensitive literal substring. `kind` accepts a single kind or a nonempty
list of alternatives, using compact or full names. Macro declarations are
classified separately from functions. `depth` matches exactly and
`max_depth` is inclusive. Top-level items have depth zero. A depth filter
skips flat analyzer entries of unknown depth and sets `incomplete`.

```json
{"workspace_root":"D:/demo","loc":"src/lib.rs","name":"load","kind":["fn","method"],"max_depth":1}
```

The compact outline omits depth zero and parents already visible on that page.
Pass `at` directly as `position` in the same file.

### Macro search

`workspace_symbols` searches all symbol kinds. Exact names and literal fragments
rank ahead of fuzzy matches. Use `{"query":"enum","kind":"macro"}` to find
`string_enum!` without matching types. Omit the query to list indexed macros,
or use `{"query":"string_enum!"}` as a shortcut. The filter runs before paging.
Pass the returned `loc` to `read_symbol` for the declaration and its documentation.
When selecting by name in a file, `symbol: "string_enum!"` excludes same-name modules and functions.
The optional `doc` field previews up to 160 characters of the first doc line.

Rust-analyzer reports macros as functions. The plugin checks the declaration
header in the saved or private document and labels `macro_rules!`, `macro` and
procedural macro definitions as `macro`. A re-export or generated item may
lack a source declaration. Check `incomplete` before inferring absence.
Narrow the query if the analyzer reaches 32,768 candidates or inspection
exceeds 4,096 files or 64 MiB of source. A stale snapshot can return `not_ready`.

### Batch example

```json
{
  "workspace_root": "D:/demo",
  "items": [
    {"method":"hover","document_path":"src/lib.rs","range":"4:8-4:17"},
    {"method":"definitions","loc":"src/main.rs>7:12"},
    {"method":"type_definitions","loc":"src/lib.rs>4:8"}
  ]
}
```

### Reading a declaration

Pass an exact outline name or a point on the declaration name. Ambiguous
names return `invalid_input` with up to eight entries in
`error.data.details.candidates`, plus `total` and `truncated`. Retry with a
candidate's `loc` instead of the original selector. For more choices, filter
the file outline by name.
The analyzer's full declaration range includes attached line, block and doc
comments and outer attributes. Flat symbol lists lack a reliable body range.

```json
{"workspace_root":"D:/demo","document_path":"src/lib.rs","symbol":"schedule","mode":"signature"}
```

`mode: "body"` (default) reads the complete declaration. `mode: "signature"`
keeps attached comments, outer attributes and the original declaration header,
including generics and where clauses. It omits braced bodies, macro bodies
and constant, static and discriminant initializers. Bodyless declarations
keep their original spelling. Use body mode for incomplete Rust syntax.

`data.text` comes from the open buffer or the checked saved file. The full
declaration is identified by `data.range` in both modes. Page offsets apply
to the selected text and the revision binds the mode. Each page defaults to 4096 UTF-8
bytes and accepts up to 8192. Pages end at a newline when possible. A long
line can span pages at character boundaries. To continue, repeat the selector
with `offset` set to `page.next_offset` and `revision` set to `data.revision`.
If the revision changes, discard earlier pages and start again without either
field. If the client clips a result, retry that page with a smaller `limit`.

### Related tests

`related_tests` combines the analyzer's static candidates with individual
Cargo tests whose runnable ranges contain references to the selected symbol.
It checks up to 16 referenced Rust files per query, prioritizing `tests/`,
`tests.rs` and `*_tests.rs`. This includes inline tests. A reference in a
helper or module import alone does not select an entire suite.

Results contain labels, kinds and available locations. Commands, arguments
and environments are omitted. Identical located candidates merge before
paging. Keep `incomplete: true` even on the last page. Check indirect,
generated and feature-gated coverage separately.

### Extended implementation search

On [rust-analyzer 1.100.1](https://github.com/rust-lang/rust/blob/20ddd01716a87c0fcf06ae4752d85a4abc15bcdf/src/tools/rust-analyzer/crates/hir/src/lib.rs#L3841-L3859)
the trait lookup checks the crate indexes and the trait's own block. Other
[block indexes](https://github.com/rust-lang/rust/blob/20ddd01716a87c0fcf06ae4752d85a4abc15bcdf/src/tools/rust-analyzer/crates/hir-ty/src/method_resolution.rs#L697-L715)
can contain local implementations. The extended pass keeps the standard
locations, inspects syntax trees in the declaration and reference files and
checks the identity of the outer trait or nominal type path. It considers
aliased paths even when the alias use is missing from references. Generic
arguments, bounds and macro token trees do not supply implementation heads.
A reverse lookup checks attributed candidates. Overlapping native and extra
targets are deduplicated by implementation or receiver range.

This is a conservative supplement. Macro expansions, unresolved code,
inactive configurations, wrapped receivers, alias chains, files reached only
through re-exports, ambiguous declarations and unfamiliar syntax trees can
leave omissions. Search bounds are 64 files, 8 MiB per tree, 64 MiB in total
and 256 candidate checks. A complete page does not imply complete semantic
coverage.

## Diagnostics and refactoring

Prefer one `diagnostics` call per workspace with 1–32 `document_paths`.
Use this form even for one file when only a compact report is needed.

```json
{"workspace_root":"D:/demo","document_paths":["src/lib.rs","src/net.rs"]}
```

When both files are reliable and have no matching diagnostics, the complete
result can be as small as

```json
{"checked":2,"errors":0,"reliable":true}
```

`checked` counts distinct requested files, including open buffers. Only files
with matching `items` or an `incomplete_reason` appear in `files`. Each has
a `document_path` and open buffers also have a `version`. An unreliable
result cannot establish a clean check. A missing or stale input fails the
call. The error identifies the zero-based input index when available.
Larger results page by diagnostic across files. Follow `page.next_offset`
while truncated. A complete first page omits `page`.

* Use `document_path` or a bare `loc` for one file. A clean saved file can
  return `{"errors":0,"reliable":true}`. Findings appear in `items`.
  Only the single-file request accepts `expected_version`. Add `detail: "full"`
  for the original `data.source`, `data.version`, `data.reliable` and `data.items`.
* Both forms count native analyzer errors before filtering by `severity`
  (error, warning, information or hint) and exact string `code`. A filter
  can hide all items even when `errors` is positive. Set `related: false`
  to omit related documents and messages. A directly requested report takes
  precedence over related copies. Cargo and Clippy checks remain separate.
* Supply `expected_version` to require a particular private buffer version for
  diagnostics, assists or SSR. Saved versions are null or omitted. A mismatched
  snapshot, stale version, cancelled request, health transition, incomplete
  report or missing local crate cannot establish a clean result. Status
  interpretation is conservative for unknown server formats. The analyzer
  [can return identical empty reports](https://github.com/rust-lang/rust/blob/20ddd01716a87c0fcf06ae4752d85a4abc15bcdf/src/tools/rust-analyzer/crates/rust-analyzer/src/handlers/request.rs#L508-L584)
  in several of these states.
* `code_actions` takes a range. Use equal endpoints at a cursor. To preview an
  action, pass the same arguments and its `action_id` to `resolve_code_action`.
  The server relists current candidates, checks the source and action identity
  and resolves a lazy edit when necessary. Disabled or command-only actions
  have no usable ID. No executable command or opaque input is accepted.
* `ssr` takes a position and a structural rule such as
  `leaf($x) ==>> leaf($x + 1)`. Use `parse_only: true` to validate syntax.
  Restrict the search with nonempty disjoint `selections` in that document.
  Omitting selections requests workspace-wide search. Maximum 256 selections
  and 16 KiB of query text.
* Both previews validate the entire edit before pagination. Inspect every
  page, require an unchanged `preview_id` and recheck target contents before
  applying manually. Additional saved targets have no LSP versions. The
  server checks text and modification timestamps. These checks cannot make
  external writes atomic. Snippets, annotations, resource operations,
  ambiguous document sequences, invalid boundaries and overlaps fail closed.
  Preview limits are 64 files, 8,192 edits and 4 MiB of paths and replacement
  text. Saved snapshots are limited to 8 MiB per document. Legacy
  `rename_symbol` keeps its separate complete workspace-edit response and
  rejects an oversized preview. All operations leave files and buffers alone.

Pull reports exclude explicit compiler checks. The analyzer's
[runFlycheck notification](https://github.com/rust-lang/rust/blob/20ddd01716a87c0fcf06ae4752d85a4abc15bcdf/src/tools/rust-analyzer/crates/rust-analyzer/src/lsp/ext.rs#L386-L417)
has no request-correlated final report. Use the host's existing offline
Cargo and Clippy workflow. See [Cargo settings](README.md#workspace-cargo-settings).

## Limits and failures

Use the same arguments and set `offset` to `page.next_offset` while
`page.truncated` is true. An absent page means no further results for
this request. Paging counts rows before grouping. `limit` is in items
(default 100, maximum 500, 128 KiB per collection before shortening paths) or UTF-8 bytes (default
16 KiB, maximum 64 KiB, full status defaults to 64 KiB). A text page ends
at a character boundary. Oversized indivisible items return errors.
Pages recompute results on the selected analyzer. Restart paging if inputs
change. The batch limit is 384 KiB and the structured query response limit
is 512 KiB before MCP's text copy. The supervised LSP reader rejects frames
over 32 MiB or headers over 16 KiB and retires the transport.

Reads share a view for all dependent lookups. Cancellation drops the current
wait and sends `$/cancelRequest` for its own outstanding request. The total
read budget is the admission interval plus 60 seconds. No tool retries or
replays the operation. Standard providers and advertised experiments are
checked first. Some [extensions](https://rust-analyzer.github.io/book/contributing/lsp-extensions.html)
lack advertisements. An unavailable method returns `capability_unsupported`.
Stale analyses return `not_ready` or an explicit incomplete result. Invalid
inputs, cancellation and timeouts remain distinct from empty data.

## Proposed rust-lsp skill additions

After the navigation workflow, link to this page and add the following
selection guidance.

> For several independent lookups on one root, use a mixed batch. Choose
> call hierarchy for actual calls and compact references for surrounding code.
> Check extended implementations before concluding that no local impl exists.
> Search a macro expansion before paging its full text. Treat related tests
> as candidates. Group diagnostics by workspace using `document_paths`.
> Inspect reliability, version and all preview pages before
> drawing conclusions or changing source. Discard stale previews.

Keep existing setup and document lifecycle guidance in the installed skill.
