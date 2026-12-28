//! CLI query commands should reuse the MCP tool output path instead of drifting
//! into a second, weaker implementation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustcodegraph::{CodeGraph, IndexOptions};

const BIN: &str = env!("CARGO_BIN_EXE_rustcodegraph");
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    path: PathBuf,
    cg: CodeGraph,
}

impl Fixture {
    fn new() -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        let suffix = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rustcodegraph-cli-mcp-parity-{}-{unique}-{suffix}",
            std::process::id()
        ));
        fs::create_dir(&path)
            .unwrap_or_else(|err| panic!("failed to create temp dir {}: {err}", path.display()));
        fs::write(
            path.join("auth.ts"),
            "export function login(req: Request) {\n  return sessionMiddleware(req);\n}\n\n\
             export function sessionMiddleware(req: Request) {\n  return req.session.user;\n}\n",
        )
        .expect("auth fixture should be written");

        let mut cg = CodeGraph::init_sync(&path).expect("CodeGraph should initialize");
        let result = cg.index_all(IndexOptions::default());
        assert!(
            result.success,
            "index_all should succeed, errors: {:?}",
            result.errors
        );
        Self { path, cg }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.cg.close();
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_cli(fixture: &Fixture, args: &[&str]) -> String {
    let output = Command::new(BIN)
        .args(args)
        .arg("-p")
        .arg(fixture.path())
        .env("RUSTCODEGRAPH_NO_DAEMON", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|err| panic!("failed to run rustcodegraph {args:?}: {err}"));

    assert!(
        output.status.success(),
        "rustcodegraph {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8(output.stdout).expect("stdout should be UTF-8")
}

#[test]
fn explore_cli_uses_mcp_flow_output_for_sentence_queries() {
    let fixture = Fixture::new();
    let out = run_cli(
        &fixture,
        &["explore", "how does login reach sessionMiddleware?"],
    );

    assert!(out.contains("## Flow"), "{out}");
    assert!(
        out.contains("login (auth.ts:1) --calls--> sessionMiddleware (auth.ts:5)"),
        "{out}"
    );
    assert!(out.contains("### Source Code"), "{out}");
}

#[test]
fn graph_query_cli_uses_mcp_sectioned_output() {
    let fixture = Fixture::new();
    let out = run_cli(&fixture, &["callers", "sessionMiddleware"]);

    assert!(out.contains("## Callers for `sessionMiddleware`"), "{out}");
    assert!(
        out.contains("function `login` at auth.ts:1 via calls"),
        "{out}"
    );
}

#[test]
fn node_file_cli_uses_mcp_file_view_output() {
    let fixture = Fixture::new();
    let out = run_cli(&fixture, &["node", "--file", "auth.ts", "--limit", "3"]);

    assert!(out.contains("## auth.ts"), "{out}");
    assert!(out.contains("used by 0 files"), "{out}");
    assert!(out.contains("Showing lines 1-3 of"), "{out}");
    assert!(out.contains("1\texport function login"), "{out}");
}

#[test]
fn cli_query_commands_are_not_disabled_by_the_mcp_allowlist() {
    let fixture = Fixture::new();
    let output = Command::new(BIN)
        .args(["explore", "login sessionMiddleware", "-p"])
        .arg(fixture.path())
        .env("RUSTCODEGRAPH_NO_DAEMON", "1")
        .env("RUSTCODEGRAPH_MCP_TOOLS", "search")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("rustcodegraph should run");

    assert!(
        output.status.success(),
        "rustcodegraph explore failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(!stdout.contains("disabled via RUSTCODEGRAPH_MCP_TOOLS"));
    assert!(stdout.contains("## Flow"), "{stdout}");
}

fn disambiguation_fixture() -> Fixture {
    let mut fixture = Fixture::new();
    fs::write(fixture.path().join("auth.ts"),
        "export const ANSWER = 42;\nexport function auth_check() { return 1; }\nexport function entryA() { return auth_check(); }\nexport function empty() { return 1; }\nexport function logOnly() { return 'auth_check()'; }\nexport function commented() {\n // auth_check()\n return 10;\n}\n").unwrap();
    fs::write(fixture.path().join("oauth.ts"),
        "export function authXcheck() { return 2; }\nexport function empty() { return 2; }\nexport function another() { return empty(); }").unwrap();
    assert!(fixture.cg.index_all(Default::default()).success);
    fixture
}

#[test]
fn file_hints_match_whole_components_in_text_and_json() {
    let fixture = disambiguation_fixture();
    for hint in [
        "auth.ts",
        "./auth.ts",
        fixture.path().join("auth.ts").to_str().unwrap(),
    ] {
        let text = run_cli(&fixture, &["node", "empty", "--file", hint]);
        assert!(
            text.contains("return 1;") && !text.contains("oauth.ts"),
            "{text}"
        );
        let nodes = run_cli(&fixture, &["node", "--file", hint, "empty", "--json"]);
        let matches: serde_json::Value = serde_json::from_str(&nodes).unwrap();
        assert_eq!(matches.as_array().unwrap().len(), 1);
        assert_eq!(matches[0]["filePath"], "auth.ts");
        for command in ["callers", "impact"] {
            let json = run_cli(&fixture, &[command, "empty", "--file", hint, "--json"]);
            assert_eq!(json.trim(), "[]", "{command} {hint}");
        }
    }
}

#[test]
fn callers_ignore_comment_and_string_mentions_and_impact_excludes_the_seed() {
    let fixture = disambiguation_fixture();
    let callers = run_cli(&fixture, &["callers", "auth_check"]);
    assert!(
        callers.contains("entryA")
            && !callers.contains("logOnly")
            && !callers.contains("commented"),
        "{callers}"
    );
    let impact = run_cli(&fixture, &["impact", "empty", "--file", "auth.ts"]);
    assert!(impact.contains("affects 0 symbols"), "{impact}");
    let search = run_cli(
        &fixture,
        &["query", "auth_check", "--kind", "function", "--json"],
    );
    assert!(
        search.contains("auth_check") && !search.contains("authXcheck"),
        "{search}"
    );
}

#[test]
fn single_line_symbols_and_short_file_mode_respect_source_boundaries() {
    let fixture = disambiguation_fixture();
    let text = run_cli(&fixture, &["node", "ANSWER"]);
    assert!(
        text.contains("ANSWER = 42") && !text.contains("auth_check"),
        "{text}"
    );
    let short = run_cli(&fixture, &["node", "-f", "auth.ts", "--limit", "1"]);
    assert!(
        short.contains("Showing lines 1-1") && !short.contains("auth_check"),
        "{short}"
    );
    let huge = run_cli(
        &fixture,
        &[
            "node",
            "--file",
            "auth.ts",
            "--offset",
            "2",
            "--limit",
            "18446744073709551615",
        ],
    );
    assert!(huge.contains("Showing lines 2-9"), "{huge}");
}

#[test]
fn affected_uses_literal_paths_and_applies_globs_instead_of_default_test_selection() {
    let mut fixture = disambiguation_fixture();
    fs::create_dir(fixture.path().join("e2e")).unwrap();
    for (name, func, path) in [
        ("a.test.ts", "testA", "./auth"),
        ("e2e/smoke.ts", "smokeA", "../auth"),
        ("e2e/smoke.tsx", "smokeB", "../auth"),
    ] {
        fs::write(
            fixture.path().join(name),
            format!(
                "import {{ entryA }} from '{path}';\nexport function {func}() {{return entryA()}}"
            ),
        )
        .unwrap();
    }
    fs::write(
        fixture.path().join("b.test.ts"),
        "import { authXcheck } from './oauth';\nexport function testB(){return authXcheck()}",
    )
    .unwrap();
    assert!(fixture.cg.index_all(Default::default()).success);
    let output = run_cli(&fixture, &["affected", "auth.ts", "--quiet"]);
    assert_eq!(output.trim(), "a.test.ts");
    for flag in ["--filter", "-f"] {
        let output = run_cli(
            &fixture,
            &["affected", flag, "e2e/*.ts", "auth.ts", "--quiet"],
        );
        assert_eq!(output.trim(), "e2e/smoke.ts");
        let empty = run_cli(
            &fixture,
            &["affected", "auth.ts", flag, "nothing/**", "--json"],
        );
        assert_eq!(empty.trim(), "[]");
    }
    let listed = run_cli(&fixture, &["files", "--pattern", "**/auth.ts", "--json"]);
    let files: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(files.as_array().unwrap().len(), 1);
    assert_eq!(files[0]["path"], "auth.ts");
}
