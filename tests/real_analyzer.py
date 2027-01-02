"""Opt-in release stdio checks. Run from the VkZ checkout, with no mock override."""

import json
import os
from pathlib import Path
from queue import Queue
import statistics
import subprocess
import sys
import tempfile
from threading import Thread
import time


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def start_line(item):
    span = item.rsplit(">", 1)[1] if isinstance(item, str) else item["range"]
    start, end = span.split("-")
    first, last = (tuple(map(int, point.split(":"))) for point in (start, end))
    assert len(first) == len(last) == 2 and first <= last
    return first[0]


class Client:
    def __init__(self, binary, root):
        self.root = str(root.resolve())
        env = dict(os.environ, CARGO_NET_OFFLINE="true")
        env.pop("__RUST_LSP_PLUGIN_TEST_BIN", None)
        self.process = subprocess.Popen(
            [binary, "--standalone"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            env=env,
        )
        self.sequence = 0
        self.inbox = Queue()
        self.reader = Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.process.stdout:
            self.inbox.put(line)
        self.inbox.put(None)

    def receive(self):
        raw = self.inbox.get(timeout=130)
        if raw is None:
            raise EOFError("MCP closed before replying")
        self.size = len(raw)
        return json.loads(raw)

    def __enter__(self):
        try:
            self.request("initialize", {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "offline-check", "version": "1"},
            })
            self.send("notifications/initialized", {})
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_):
        self.process.stdin.close()
        try:
            assert self.process.wait(timeout=20) == 0
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise
        finally:
            self.reader.join(timeout=2)
            self.process.stdout.close()

    def send(self, method, params, **extra):
        self.process.stdin.write(encode(dict(jsonrpc="2.0", method=method, params=params, **extra)) + b"\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.sequence += 1
        self.send(method, params, id=self.sequence)
        reply = self.receive()
        assert reply["id"] == self.sequence
        if "error" in reply:
            raise ValueError(reply["error"])
        return reply["result"]

    def call(self, tool, **args):
        if tool not in ("analyzer_metrics", "pressure"):
            args["workspace_root"] = self.root
        response = self.request("tools/call", {"name": tool, "arguments": args})
        assert not response.get("isError"), tool
        return response["structuredContent"]


def position(path, snippet, token):
    text = path.read_text(encoding="utf-8")
    prefix = text[:text.index(snippet) + snippet.index(token)]
    return f"{prefix.count(chr(10))}:{len(prefix.split(chr(10))[-1].encode())}"


def point(path, snippet, token):
    return {"document_path": str(path.resolve()), "position": position(path, snippet, token)}


def report_memory(server):
    if os.name != "nt":
        return
    command = (
        f"$serverId = {server.pid}; "
        "Get-Process -Id $serverId | ForEach-Object { $_.WorkingSet64 }; "
        "Get-Process -Name rust-analyzer -ErrorAction SilentlyContinue | "
        "Where-Object { $_.Parent.Id -eq $serverId -or "
        "($_.Parent.Name -eq 'rustup' -and $_.Parent.Parent.Id -eq $serverId) } | "
        "ForEach-Object { $_.WorkingSet64 }"
    )
    out = subprocess.check_output(["pwsh", "-NoProfile", "-Command", command], text=True)
    host, *children = [round(int(n) / 2**20, 1) for n in out.splitlines()]
    print("working set MiB server", host, "analyzer", children or "unavailable")


LEGACY = set("""
    analyzer_metrics analyzer_status warm_workspace workspace_symbols view_syntax_tree
    hover definitions references open_document change_document replace_document
    close_document rename_symbol reload_workspace rebuild_proc_macros
""".split())
ADDITIONS = set("""
    pressure batch implementations type_definitions document_symbols read_symbol call_hierarchy
    diagnostics code_actions resolve_code_action ssr expand_macro related_tests
    view_crate_graph view_hir view_mir
""".split())


def expected_impls(root):
    auth = root / "Core/src/auth"
    indexed = set()
    local = set()
    for name, target in [
        ("fixture/network.rs", "Link"),
        ("fixture.rs", "Fixture"),
        ("tests/accounts.rs", "Rotator<AUTO>"),
        ("tests.rs", "Arc<Device>"),
        ("vk/client.rs", "Vk<T>"),
        ("tests/accounts.rs", "Delayed"),
        ("tests.rs", "Waiting"),
    ]:
        path = auth / name
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines()):
            if line.strip().endswith(f"Provider for {target} {{"):
                (local if line[0].isspace() else indexed).add((path, number))
    assert len(indexed) == 5 and len(local) == 3
    return {"fast": indexed, "extended": indexed | local}


def measure(binary, baseline):
    root = Path.cwd()
    session = root / "Core/src/auth/session.rs"
    provider = point(session, "trait Provider", "Provider")
    cli = point(root / "WindowsCli/src/main.rs", "use vkz_core::auth::AuthError", "AuthError")
    macro = point(root / "Core/src/music/cache/schema.rs", "diesel::table!", "table")
    print("checkout", subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip())
    with Client(binary, root) as c:
        def bench(label, run, n=9):
            elapsed = []
            for _ in range(n):
                start = time.perf_counter()
                data = run()
                elapsed.append((time.perf_counter() - start) * 1000)
            sizes = len(encode(data))
            samples = []
            for _ in range(25):
                start = time.perf_counter_ns()
                encode(data)
                samples.append((time.perf_counter_ns() - start) / 1000)
            print(
                label, "ms", round(statistics.median(elapsed), 2), "wire", c.size,
                "json", sizes, "encode_us", round(statistics.median(samples), 1), flush=True,
            )
            return data

        listing = bench("list", lambda: c.request("tools/list", {}))
        names = {t["name"] for t in listing["tools"]}
        expected = LEGACY if baseline else LEGACY | ADDITIONS
        assert names == expected and len(listing["tools"]) == len(expected), names ^ expected
        print("tools", len(names), "input bytes", sum(len(encode(t["inputSchema"])) for t in listing["tools"]))
        hits = bench("cold", lambda: c.call("definitions", **cli), 1)
        def target(row):
            return Path(row.rsplit(">", 1)[0] if isinstance(row, str) else row["document_path"])
        assert any("Core" in target(x).parts for x in hits["data"]), hits
        bench("hover", lambda: c.call("hover", **provider))
        bench("definitions", lambda: c.call("definitions", **cli))
        refs = bench("references", lambda: c.call("references", **provider))
        groups = refs["data"]
        count = sum(map(len, groups.values())) if isinstance(groups, dict) else len(groups)
        print("references", count)
        assert count == 29
        status = dict(document_path=macro["document_path"])
        bench("status", lambda: c.call("analyzer_status", **status))
        items = [provider, cli] * 4
        def individual():
            out, size = [], 0
            for item in items:
                out.append(c.call("hover", **item))
                size += c.size
            c.size = size
            return out
        singles = bench("8 hover", individual)
        report_memory(c.process)
        if not baseline:
            batch = bench("batch", lambda: c.call("batch", items=[dict(method="hover", **item) for item in items]))
            assert [r["data"] for r in batch["data"]] == [r["data"] for r in singles]
            compact = bench("compact", lambda: c.call("references", compact=True, **provider))
            assert sum(map(len, compact["data"].values())) == count
            bench("full", lambda: c.call("analyzer_status", full=True, **status))
            for mode, expected_heads in expected_impls(root).items():
                res = bench(mode, lambda: c.call("implementations", mode=mode, **provider), 3)
                print(mode, len(res["data"]), res.get("limitations"))
                actual = {(root / target(r), start_line(r)) for r in res["data"]}
                assert len(res["data"]) == len(actual) and actual == expected_heads, actual ^ expected_heads
            expansion = bench("diesel", lambda: c.call("expand_macro", **macro), 3)
            print("expansion", expansion["page"], expansion["data"]["total_lines"])
            assert expansion["page"]["truncated"]
            continuation = c.call("expand_macro", offset=expansion["page"]["next_offset"], limit=65536, **macro)
            whole = expansion["data"]["expansion"] + continuation["data"]["expansion"]
            assert len(whole.encode()) == expansion["page"]["total"]
            assert c.call("expand_macro", search="impl", **macro)["data"]["matched_lines"] > 0
            assert any(row["dependencies"] for row in c.call("view_crate_graph")["data"]["crates"])
            c.sequence += 1
            c.send("tools/call", {"name": "implementations", "arguments": {
                "workspace_root": c.root, "mode": "extended", **provider}}, id=c.sequence)
            c.send("notifications/cancelled", {"requestId": c.sequence, "reason": "offline check"})
            reply = c.receive()
            assert reply["id"] == c.sequence and reply["error"]["code"] == -32800, reply.get("error")
            assert c.call("definitions", **cli)["data"] == hits["data"]
            assert c.call("analyzer_metrics")["data"]["starts"] == 1
        print("metrics", c.call("analyzer_metrics")["data"])
        if not baseline:
            report_memory(c.process)


FIXTURE = """pub trait Provider<T=()> {}
struct A; impl Provider for A {}
struct B; impl Provider for B {}
struct C; impl Provider for C {}
struct D; impl Provider for D {}
struct E; impl<T> Provider<T> for E {}
fn first() { struct X; impl Provider for X {} }
fn second() { struct Y; impl crate::Provider for Y {} }
fn third() { use crate::Provider as Alias; struct Z; impl Alias for Z {} }
mod other { trait Provider {} struct N; impl Provider for N {} }
fn bound<T: Provider>() {}
trait Wrapper<T> {}
struct F; impl<T: Provider> Wrapper<T> for F {}
macro_rules! ignore { ($($t:tt)*) => {} }
ignore!(impl Provider for F {});
struct Number(i32);
fn leaf(x: i32) -> i32 { x + 1 }
pub fn middle() -> i32 { leaf(1) + leaf(2) }
pub fn top() -> i32 { let café = Number(middle()); café.0 }
#[test] fn direct() { assert_eq!(middle(), 5); }
mod extra;
#[cfg(any())] fn disabled() { struct Local; impl Provider for Local {} }
struct EnumOptions;
mod string_enum {}
/// Maps each variant to a stable name.
macro_rules! string_enum { () => { 42 } }
fn parse_enum() -> i32 { string_enum!() }
#[cfg(test)] mod tests;
"""

BROKEN = """mod tools { pub struct Needed; }
pub fn import() { let _ = Needed; }
enum Color { Red, Blue }
fn select(c: Color) { match c { Color::Red => () } }
trait Runner { fn run(&self); }
struct App;
impl Runner for App {}
fn bad() { let a: i32 = false; }
"""


def rejected(action, *kinds):
    try:
        action()
    except ValueError as exc:
        assert exc.args[0]["data"]["kind"] in kinds, exc
        return exc.args[0]["data"]["details"]
    raise AssertionError("expected an MCP error")


def check_macro_search(c, source):
    # A type hit must not suppress a macro hit or change a same-name module.
    hits = c.call("workspace_symbols", query="enum")["data"]
    assert {s["kind"] for s in hits if s["name"] == "string_enum"} == {"macro", "mod"}, hits
    assert any(s["name"] == "EnumOptions" for s in hits)
    assert any(s["name"] == "parse_enum" and s["kind"] == "fn" for s in hits)
    match, = c.call("workspace_symbols", kind="macro", query="enum")["data"]
    assert match["name"] == "string_enum" and match["doc"] == "Maps each variant to a stable name."
    assert c.call("workspace_symbols", query="string_enum!")["data"] == [match]
    body = c.call("read_symbol", loc=match["loc"])["data"]["text"]
    assert "macro_rules!" in body
    assert c.call("read_symbol", loc="src/lib.rs", symbol="string_enum!")["data"]["text"] == body
    choices = rejected(lambda: c.call("read_symbol", loc="src/lib.rs", symbol="string_enum"), "invalid_input")
    assert {s["kind"] for s in choices["candidates"]} == {"mod", "macro"}, choices
    rejected(lambda: c.call("read_symbol", loc="src/lib.rs", symbol="parse_enum!"), "invalid_input")
    assert match["loc"] in c.call("definitions", **point(source, "string_enum!()", "string_enum"))["data"]
    exact, = c.call("workspace_symbols", query="string_enum", kind="macro", detail="full")["data"]
    assert exact["kind"] == "macro" and exact["location"]["document_path"] == "src/lib.rs"
    first = c.call("workspace_symbols", kind="macro", limit=1)
    assert first["page"]["total"] == 2 and first["page"]["next_offset"] == 1, first
    last = c.call("workspace_symbols", kind="macro", offset=1)
    assert {s["name"] for s in first["data"] + last["data"]} == {"ignore", "string_enum"}
    for detail in ("compact", "full"):
        outline = c.call("document_symbols", loc="src/lib.rs", detail=detail)["data"]
        assert any(s["name"] == "string_enum" and s["kind"] == "macro" for s in outline)
    rejected(lambda: c.call("workspace_symbols"), "invalid_input")
    rejected(lambda: c.call("workspace_symbols", kind="nonsense"), "invalid_input")
    print("macro discovery, declaration locations and pages passed")


def macro_workspace(binary, root):
    # The consuming crate lives beside its local dependency. The definition
    # sorts after the analyzer's default 128-result cutoff.
    app = root / "app"
    shared = root / "shared"
    derive = app / "derive"
    for crate, extra in [
        (app, '[workspace]\nmembers=["derive"]\n[dependencies]\nfixture_shared={path="../shared"}\n'),
        (shared, ''),
        (derive, '[lib]\nproc-macro=true\n'),
    ]:
        (crate / "src").mkdir(parents=True)
        (crate / "Cargo.toml").write_text(
            f'[package]\nname="fixture_{crate.name}"\nversion="0.1.0"\nedition="2024"\n{extra}',
            encoding="utf-8",
        )
    (app / "src/lib.rs").write_text(
        "".join(f"fn enum_option_{i}() {{}}\n" for i in range(160))
        + "pub fn use_shared() { fixture_shared::string_enum!(); }\n", encoding="utf-8",
    )
    # A macro exported from a named submodule can be indexed twice at one
    # source location. Its same-name module is still a separate symbol.
    (shared / "src/lib.rs").write_text("#[macro_use]\nmod string_enum;\n", encoding="utf-8")
    (shared / "src/string_enum.rs").write_text(
        "/// Café names.\n#[macro_export]\nmacro_rules /* a */ ! string_enum { () => {} }\n",
        encoding="utf-8", newline="\r\n",
    )
    (derive / "src/lib.rs").write_text(
        "use proc_macro::TokenStream;\n#[proc_macro_derive(StableName)]\n"
        "pub fn derive_name(_: TokenStream) -> TokenStream { TokenStream::new() }\n",
        encoding="utf-8",
    )
    with Client(binary, app) as c:
        c.call("warm_workspace")
        matches = c.call("workspace_symbols", kind="macro", query="enum", limit=1, detail="full")
        assert matches["page"]["total"] == 1, matches
        hit, = c.call("workspace_symbols", query="string_enum!")["data"]
        assert hit["loc"].startswith("../shared/src/string_enum.rs>") and hit["doc"] == "Café names.", hit
        names = c.call("workspace_symbols", query="string_enum")["data"]
        assert sorted(s["kind"] for s in names if s["name"] == "string_enum") == ["macro", "mod"], names
        assert "string_enum" in c.call("read_symbol", loc=hit["loc"])["data"]["text"]
        found = c.call("workspace_symbols", kind="macro")
        assert not found.get("incomplete") and any(v["name"] == "string_enum" for v in found["data"]), found
        assert any(v["name"] == "StableName" for v in found["data"]), found
        print("cross-crate macros, derive names and broad search passed")


def fixture(binary, root):
    (root / "Cargo.toml").write_text(
        '[package]\nname="semantic_fixture"\nversion="0.1.0"\nedition="2024"\n[workspace]\n',
        encoding="utf-8",
    )
    (root / "src").mkdir()
    source = root / "src/lib.rs"
    other = root / "src/extra.rs"
    source.write_text(FIXTURE, encoding="utf-8")
    (root / "src/tests.rs").write_text(
        "#[test] fn cross_file() { assert_eq!(super::middle(), super::middle()); }\n"
        "#[test] fn unrelated() { assert!(true); }\n",
        encoding="utf-8",
    )
    documented = (
        "// Keep the two cases separate.\n"
        "/// Computes café.\n"
        "/* Adjacent block. */\n"
        "#[allow(dead_code)]\n"
        "fn more() -> i32 { super::leaf(3) }"
    )
    other.write_text("// Unrelated header.\n\n" + documented + "\n", encoding="utf-8", newline="\n")
    original = source.read_bytes(), other.read_bytes()
    doc = dict(document_path=str(source))
    provider = point(source, "trait Provider", "Provider")
    middle = point(source, "fn middle", "middle")
    local = point(source, "café.0", "café")
    with Client(binary, root) as c:
        assert "data" in c.call("warm_workspace")
        fast = c.call("implementations", **provider)
        extended = c.call("implementations", mode="extended", **provider)
        lines = [start_line(entry) for entry in extended["data"]]
        print("implementations", len(fast["data"]), lines, extended["limitations"])
        assert len(fast["data"]) == 5 and sorted(lines) == list(range(1, 9))
        assert extended["potentially_incomplete"]
        symbols = c.call("workspace_symbols", query="Provider")["data"]
        assert any(item["name"] == "Provider" for item in symbols)
        check_macro_search(c, source)
        tree = c.call("view_syntax_tree", limit=100, **doc)
        assert tree["data"]["tree"] and tree["page"]["next_offset"] == 100
        edges = c.call("call_hierarchy", detail="full", **middle)["data"]
        assert any(r["from"]["name"] == "top" for r in edges), edges
        assert any(r["to"]["name"] == "leaf" and len(r["from_ranges"]) == 2 for r in edges), edges
        assert all(isinstance(site, str) for edge in edges for site in edge["from_ranges"])
        group, = c.call("call_hierarchy", **middle)["data"]
        assert group["root"]["name"] == "middle" and group["root"]["kind"] == "fn"
        assert any(s["name"] == "top" for s in group["in"])
        assert any(s["name"] == "leaf" and len(s["sites"]) == 2 for s in group["out"])
        for side in ("in", "out"):
            single, = c.call("call_hierarchy", direction=side, loc=group["root"]["loc"])["data"]
            assert single == {"root":group["root"], side:group[side]}
        leaf = next(s["loc"] for s in group["out"] if s["name"] == "leaf")
        refs = c.call("references", loc=leaf)["data"]
        assert set(refs) == {"src/lib.rs", "src/extra.rs"}
        assert all(isinstance(r, str) for ranges in refs.values() for r in ranges)
        assert c.call("read_symbol", loc=leaf)["data"]["text"].startswith("fn leaf")
        assert c.call("document_symbols", limit=3, **doc)["page"]["next_offset"] == 3
        outline = c.call("document_symbols", document_path="src/extra.rs", detail="full")["data"]
        location = next(entry["location"] for entry in outline if entry["name"] == "more")
        read = c.call("read_symbol", document_path=location["document_path"], position=location["range"])
        assert read["data"]["text"] == documented and start_line(read["data"]) == 2
        short, = c.call("document_symbols", loc="src/extra.rs")["data"]
        assert short == dict(name="more", kind="fn", at=location["range"].split("-")[0])
        assert c.call("read_symbol", position=short["at"], loc="src/extra.rs") == read
        lookup = dict(document_path="src/extra.rs", symbol="more")
        signature = c.call("read_symbol", mode="signature", **lookup)
        assert signature["data"]["text"] == documented.split(" { super::")[0]
        assert signature["data"]["range"] == read["data"]["range"]
        assert "page" not in signature
        first = c.call("read_symbol", mode="signature", limit=40, **lookup)
        next_args = dict(offset=first["page"]["next_offset"], revision=first["data"]["revision"])
        last = c.call("read_symbol", mode="signature", detail="full", **lookup, **next_args)
        assert first["data"]["text"] + last["data"]["text"] == signature["data"]["text"]
        rejected(lambda: c.call("read_symbol", **lookup, **next_args), "invalid_input")
        first_page = c.call("read_symbol", limit=40, **lookup)
        assert first_page["data"]["text"] == documented.splitlines(keepends=True)[0], first_page
        continuation = dict(offset=first_page["page"]["next_offset"], revision=first_page["data"]["revision"])
        rest = c.call("read_symbol", **lookup, **continuation)
        assert first_page["data"]["text"] + rest["data"]["text"] == documented
        assert "document_path" not in rest["data"] and "page" not in rest
        assert "symbol" not in rest["data"] and "source" not in rest["data"]
        verbose = c.call("read_symbol", detail="full", **lookup, **continuation)
        assert verbose["data"]["document_path"] == "src/extra.rs" and not verbose["page"]["truncated"]
        assert c.call("read_symbol", **middle)["data"]["text"].startswith("pub fn middle")
        choices = rejected(lambda: c.call("read_symbol", symbol="Provider", **doc), "invalid_input")
        assert choices["total"] == 2 and not choices["truncated"], choices
        for candidate in choices["candidates"]:
            assert candidate["loc"].startswith("src/lib.rs>")
            assert "trait Provider" in c.call("read_symbol", loc=candidate["loc"])["data"]["text"]
        selection = dict(name="Provid", kind=["interface", "fn"], **doc)
        rows = c.call("document_symbols", limit=1, **selection)
        assert rows["page"]["next_offset"] == 1 and rows["page"]["total"] == 2, rows
        second = c.call("document_symbols", offset=1, limit=1, **selection)
        assert "page" not in second and second["data"][0]["parent"] == "other", second
        assert c.call("document_symbols", max_depth=0, **selection)["data"] == rows["data"]
        nested = c.call("document_symbols", depth=1, detail="full", **selection)
        assert nested["page"]["total"] == 1 and nested["data"][0]["name"] == "Provider"
        assert not c.call("document_symbols", name="string_enum", kind="function", **doc)["data"]
        assert c.call("document_symbols", kind="macro", name="string", **doc)["data"][0]["kind"] == "macro"
        rejected(lambda: c.call("document_symbols", kind=[], **doc), "invalid_input")
        rejected(lambda: c.call("document_symbols", kind="bogus", **doc), "invalid_input")
        rejected(lambda: c.call("document_symbols", depth=2, max_depth=1, **doc), "invalid_input")
        assert c.call("read_symbol", symbol="Provider", **provider)["data"]["text"].startswith("pub trait Provider")
        overlay = dict(document_path="src/extra.rs")
        changed = documented.replace("café", "changed") + "\nmacro_rules! overlay_enum { () => {} }\n"
        c.call("open_document", text=changed, **overlay)
        try:
            rejected(lambda: c.call("read_symbol", **lookup, **continuation), "invalid_input", "not_ready")
            assert "changed" in c.call("read_symbol", **lookup)["data"]["text"]
            found, = c.call("document_symbols", kind="macro", **overlay)["data"]
            assert found["name"] == "overlay_enum" and found["kind"] == "macro"
            assert c.call("workspace_symbols", query="overlay_enum!")["data"][0]["name"] == "overlay_enum"
        finally:
            c.call("close_document", **overlay)
        assert not c.call("workspace_symbols", query="overlay_enum!")["data"]
        print("symbol comments, attributes, ambiguity and stale pages passed")
        assert start_line(c.call("type_definitions", **local)["data"][0]) == 15
        start = position(source, "café.0", "café")
        line, col = map(int, start.split(":"))
        span = {"start": start, "end": f"{line}:{col+7}"}
        hover = c.call("hover", range=span, **doc)
        assert "i32" in hover["data"]["contents"]["value"], hover
        rejected(lambda: c.call("hover", range=dict(span, end=f"{line}:{col+4}"), **doc), "invalid_input")
        mixed = c.call("batch", items=[
            dict(method="hover", range=f"{start}-{line}:{col+7}", **doc),
            dict(method="definitions", loc=f"src/lib.rs>{start}"),
            dict(method="type_definitions", loc=f"src/lib.rs>{start}"),
        ])["data"]
        assert mixed[0]["data"] == hover["data"] and mixed[1]["data"] and mixed[2]["data"]
        assert start_line(mixed[2]["data"][0]) == 15
        assert all("execution" not in item and "page" not in item for item in mixed)
        rejected(lambda: c.call("batch", items=[dict(method="hover", **local)] * 33), "invalid_input")
        for method in ("view_hir", "view_mir"):
            result = c.call(method, **point(source, "leaf(1)", "leaf"))["data"]["text"]
            assert "leaf" in result, result[:250]
        related = c.call("related_tests", **middle)
        tests = related["data"]
        assert related["incomplete"] and "page" not in related
        assert sum("direct" in t["label"] and bool(t["loc"]) for t in tests) == 1, tests
        assert sum("cross_file" in t["label"] and t["loc"].startswith("src/tests.rs>") for t in tests) == 1, tests
        assert not any("unrelated" in t["label"] or "args" in t for t in tests), tests
        one = c.call("related_tests", limit=1, **middle)
        rest = c.call("related_tests", offset=one["page"]["next_offset"], **middle)
        assert one["incomplete"] and rest["incomplete"] and one["data"] + rest["data"] == tests
        assert "digraph" in c.call("view_crate_graph", format="dot")["data"]["dot"]
        print("navigation, UTF-8, related tests and IR passed")
        clean = c.call("diagnostics", **doc)
        assert clean["reliable"] and clean["errors"] == 0, clean
        assert c.call("diagnostics", loc="src/lib.rs", severity="error") == {"errors":0, "reliable":True}
        paths = ["src/lib.rs", "src/extra.rs"]
        batch = dict(document_paths=paths, severity="error")
        empty = {"checked": 2, "errors": 0, "reliable": True}
        assert c.call("diagnostics", **batch) == empty
        assert c.call("diagnostics", document_paths=paths + [str(other)], severity="error") == empty
        for invalid in [{}, {"document_paths":[]}, {"document_paths":paths * 17},
                        dict(batch, **doc), dict(batch, expected_version=0)]:
            rejected(lambda: c.call("diagnostics", **invalid), "invalid_input")
        overlay = dict(document_path=paths[1])
        broken_extra = "fn one() -> i32 { false }\nfn two() -> bool { 42 }\n"
        c.call("open_document", text=broken_extra, **overlay)
        mixed = c.call("diagnostics", **batch)
        assert mixed["checked"] == 2 and mixed["reliable"] and mixed["errors"] == 2, mixed
        assert [f["document_path"] for f in mixed["files"]] == [paths[1]], mixed
        problem = mixed["files"][0]
        assert problem["version"] == 0 and len(problem["items"]) == 2
        assert all("document_path" not in item and item["severity"] == "error" for item in problem["items"])
        first = c.call("diagnostics", limit=1, **batch)
        rest = c.call("diagnostics", offset=first["page"]["next_offset"], **batch)
        assert first["reliable"] and rest["reliable"] and "page" not in rest
        assert first["files"][0]["items"] + rest["files"][0]["items"] == problem["items"]
        assert first["errors"] == rest["errors"] == 2
        hidden = c.call("diagnostics", code="nonexistent", **batch)
        assert hidden == dict(empty, errors=2), hidden
        c.call("close_document", **overlay)
        assert c.call("diagnostics", **batch) == empty
        print("compact multi-file diagnostics, buffers, filters and pagination passed")
        rename = c.call("rename_symbol", new_name="renamed_middle", **middle)
        assert rename["workspace_edit"]["changes"]
        ssr = dict(query="leaf($x) ==>> leaf($x + 1)", **middle)
        assert not c.call("ssr", parse_only=True, **ssr)["data"]["items"]
        preview = c.call("ssr", **ssr)["data"]
        print("SSR", len(preview["items"]))
        assert preview["preview_only"] and len({e["document_path"] for e in preview["items"]}) == 2, preview
        first = c.call("ssr", limit=1, **ssr)
        rest = c.call("ssr", offset=first["page"]["next_offset"], **ssr)
        assert first["data"]["preview_id"] == rest["data"]["preview_id"] == preview["preview_id"]
        assert first["data"]["items"] + rest["data"]["items"] == preview["items"]
        selected_call = next(e for e in preview["items"] if e["document_path"] == "src/lib.rs")
        assert isinstance(selected_call["range"], str)
        one = c.call("ssr", selections=[selected_call["range"]], **ssr)
        assert one["data"]["items"] == [selected_call], one
        rejected(lambda: c.call("ssr", selections=[{"start":"1:0", "end":"1:0"}], **ssr), "invalid_input")
        assert c.call("open_document", text=BROKEN, **doc)["data"]["version"] == 0
        report = c.call("diagnostics", expected_version=0, severity="error", **doc)
        print("buffer", report["reliable"], [(i.get("code"), i["message"][:60]) for i in report["items"]])
        assert report["reliable"] and report["errors"] and report["version"] == 0, report
        assert all(isinstance(item["range"], str) for item in report["items"])
        code = next(i["code"] for i in report["items"] if i.get("code"))
        filtered = c.call("diagnostics", code=code, severity="error", **doc)["items"]
        assert filtered and all(i["code"] == code and i["severity"] == "error" for i in filtered)
        for line, token, title in [
            (1, "Needed", "Import"),
            (3, "match", "match"),
            (6, "Runner", "missing members"),
            (2, "Color", "explicit enum discriminants"),
        ]:
            cursor = f"{line}:{BROKEN.splitlines()[line].index(token)}"
            arguments = dict(range={"start":cursor, "end":cursor}, **doc)
            actions = c.call("code_actions", expected_version=0, loc=f"src/lib.rs>{cursor}")["data"]["items"]
            print(token, [a["title"] for a in actions][:15])
            selected = next(
                (a for a in actions if title.lower() in a["title"].lower() and "action_id" in a),
                None,
            )
            assert selected and selected["lazy"], actions
            resolve = dict(action_id=selected["action_id"], **arguments)
            edits = c.call("resolve_code_action", **resolve)["data"]
            assert edits["preview_only"] and edits["items"] and edits["version"] == 0, edits
        assert c.call("replace_document", text=FIXTURE, **doc)["data"]["version"] == 1
        rejected(lambda: c.call("resolve_code_action", **resolve), "invalid_input", "not_ready")
        rejected(lambda: c.call("diagnostics", expected_version=0, **doc), "invalid_input", "not_ready")
        fixed = c.call("diagnostics", expected_version=1, **doc)
        assert fixed["reliable"] and fixed["errors"] == 0, fixed
        changed = c.call("change_document", text=BROKEN, version=2, **doc)
        assert changed["data"]["version"] == 2
        assert c.call("diagnostics", expected_version=2, **doc)["errors"]
        c.call("close_document", **doc)
        assert c.call("diagnostics", detail="full", **doc)["data"]["source"] == "saved"
        assert c.call("rebuild_proc_macros")["data"] is None
        assert c.call("reload_workspace")["data"] is None
        assert original == (source.read_bytes(), other.read_bytes())
        print("diagnostics, stale checks and read-only previews passed")
    (root / "rust-analyzer.toml").write_text("[diagnostics]\nenable = false\n", encoding="utf-8")
    with Client(binary, root) as c:
        disabled = c.call("diagnostics", **doc)
        assert not disabled["reliable"] and disabled["incomplete_reason"], disabled
        disabled_batch = c.call("diagnostics", **batch)
        assert not disabled_batch["reliable"] and disabled_batch["checked"] == 2
        assert not c.call("diagnostics", code="nonexistent", **batch)["reliable"]
        assert all(f["incomplete_reason"] for f in disabled_batch["files"])
        assert [f["document_path"] for f in disabled_batch["files"]] == paths
        print("disabled diagnostics correctly reported incomplete")


if __name__ == "__main__":
    print(subprocess.check_output(["rust-analyzer", "--version"], text=True).strip())
    if "--fixture" in sys.argv:
        with tempfile.TemporaryDirectory(prefix="rust-lsp-macros-") as path:
            macro_workspace(sys.argv[1], Path(path))
        with tempfile.TemporaryDirectory(prefix="rust-lsp-real-") as path:
            fixture(sys.argv[1], Path(path))
    else:
        measure(sys.argv[1], "--baseline" in sys.argv)
