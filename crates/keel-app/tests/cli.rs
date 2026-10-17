//! `keel <subcommand>` end to end (Task 37): the real binary, its library in temp folders
//! (`KEEL_CONFIG_DIR` / `KEEL_DATA_DIR`), a profile no daemon serves, so every command
//! takes the in-process path.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

struct Env {
    config: tempfile::TempDir,
    data: tempfile::TempDir,
    files: tempfile::TempDir,
    profile: String,
}

/// The real binary with `KEEL_HEADLESS=1`: it opens no window, app or browser.
fn keel_exe() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_keel"));
    c.env("KEEL_HEADLESS", "1");
    c
}

fn env() -> Env {
    let (config, data, files) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    std::fs::create_dir(files.path().join("docs")).unwrap();
    std::fs::write(files.path().join("docs/invoice-2026.pdf"), b"pdf bytes").unwrap();
    std::fs::write(files.path().join("notes.txt"), b"notes").unwrap();
    let mut r = [0u8; 4];
    getrandom::fill(&mut r).unwrap();
    let profile = format!("clitest-{}-{}", std::process::id(), u32::from_le_bytes(r));
    Env {
        config,
        data,
        files,
        profile,
    }
}

impl Env {
    fn keel(&self, args: &[&str]) -> Command {
        let mut c = keel_exe();
        c.env("KEEL_CONFIG_DIR", self.config.path())
            .env("KEEL_DATA_DIR", self.data.path())
            .args(["--profile", &self.profile])
            .args(args)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.keel(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "keel {args:?}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn file(&self, rel: &str) -> String {
        let path = rel
            .split('/')
            .fold(self.files.path().to_owned(), |p, c| p.join(c));
        path.display().to_string()
    }
}

fn s(p: &Path) -> String {
    p.display().to_string()
}

#[test]
fn search_against_a_fixture_library() {
    let env = env();
    let added = env.ok(&["sources", "add", &s(env.files.path()), "--json"]);
    assert!(added.contains("\"done\""), "{added}");
    let hits: Value = serde_json::from_str(&env.ok(&["search", "invoice", "--json"])).unwrap();
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0]["path"], env.file("docs/invoice-2026.pdf"));
    let text = env.ok(&["search", "invoice"]);
    assert!(text.contains("invoice-2026.pdf"), "{text}");
    assert_eq!(
        env.ok(&["search", "nothing-like-this", "--json"]).trim(),
        "[]"
    );
    // Tagging goes through its preview, then search finds the tag.
    env.ok(&["tag", "add", "receipts", &env.file("docs/invoice-2026.pdf")]);
    let tagged: Value =
        serde_json::from_str(&env.ok(&["search", "tag:receipts", "--json"])).unwrap();
    assert_eq!(tagged[0]["name"], "invoice-2026.pdf");
    // Operation errors exit 1, usage errors 2.
    assert_eq!(env.run(&["devices"]).status.code(), Some(1));
    assert_eq!(env.run(&["plan", "copy", "x"]).status.code(), Some(2));
    assert_eq!(env.run(&["execute"]).status.code(), Some(2));
}

#[test]
fn search_device_without_a_paired_device_fails() {
    let env = env();
    let out = env.run(&["search", "x", "--device", "nobody"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(!err.trim().is_empty() && !err.contains("panicked"), "{err}");
}

#[test]
fn search_device_refuses_empty_text() {
    let env = env();
    let out = env.run(&["search", "", "--device", "nobody"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("the search text is empty"));
}

#[test]
fn json_output_is_one_document() {
    let env = env();
    let doc = |args: &[&str]| -> Value {
        let out = env.run(args);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "keel {args:?}: not one JSON document ({e}):\n{}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    };
    // The added source with its index job.
    let added = doc(&["sources", "add", &s(env.files.path()), "--json"]);
    assert!(added["id"].is_string(), "{added}");
    assert_eq!(added["job"]["status"], "done", "{added}");
    // `keel sources` carries each source's counts.
    let listed = doc(&["sources", "--json"]);
    let one = &listed[0];
    assert_eq!(one["id"], added["id"], "{listed}");
    assert_eq!(
        (one["files"].as_u64(), one["folders"].as_u64()),
        (Some(2), Some(1)),
        "{listed}"
    );
    assert!(
        one["last_walk"].is_i64() && one["hashed_files"].is_u64(),
        "{listed}"
    );
    let text = env.ok(&["sources"]);
    assert!(text.contains("files 2, folders 1, size "), "{text}");
    let tagged = doc(&["tag", "add", "receipts", &env.file("notes.txt"), "--json"]);
    assert_eq!(tagged["records"], 1, "{tagged}");
    let dst = tempfile::tempdir().unwrap();
    let preview = doc(&[
        "plan",
        "copy",
        &env.file("notes.txt"),
        "--to",
        &s(dst.path()),
        "--json",
    ]);
    let id = preview["plan_id"].as_str().unwrap();
    let hash = preview["input_hash"].as_str().unwrap();
    let done = doc(&["execute", id, "--hash", hash, "--json"]);
    assert_eq!(done["status"], "done", "{done}");
    // A failure is one `{"error": ...}` document too.
    let failed = doc(&["devices", "--json"]);
    assert!(failed["error"]["code"].is_i64(), "{failed}");
    let failed = doc(&["execute", id, "--hash", hash, "--json"]);
    assert!(
        failed["error"]["code"].is_i64(),
        "already executed: {failed}"
    );
}

/// `keel daemon stop` says "stopped" once the daemon has closed its library, not when it
/// lets go of its socket (it does that first): the library is free the moment the command
/// ends, so a `daemon start` right after never meets the old daemon. Needs keel-daemon next
/// to keel (`cargo build -p keel-daemon`); skipped without it.
#[test]
fn daemon_stop_waits_until_the_library_is_closed() {
    let exe = Path::new(env!("CARGO_BIN_EXE_keel"));
    let daemon = exe.with_file_name(format!("keel-daemon{}", std::env::consts::EXE_SUFFIX));
    if !daemon.is_file() {
        eprintln!("skipped: no keel-daemon next to keel (cargo build -p keel-daemon)");
        return;
    }
    let env = env();
    struct Stop<'a>(&'a Env);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = self.0.run(&["daemon", "stop"]);
        }
    }
    let _stop = Stop(&env);
    for _ in 0..3 {
        env.ok(&["daemon", "start"]);
        let status: Value = serde_json::from_str(&env.ok(&["daemon", "status", "--json"])).unwrap();
        let library = status["version"]["library"].as_str().unwrap().to_owned();
        env.ok(&["daemon", "stop"]);
        let lock = env
            .data
            .path()
            .join("library")
            .join(&library)
            .join("library.lock");
        let file = std::fs::OpenOptions::new().write(true).open(&lock).unwrap();
        assert!(
            file.try_lock().is_ok(),
            "the library is still held after `daemon stop`"
        );
    }
}

/// Mounts belong to keel-daemon: without one, `keel mounts` lists none and `keel mount`
/// fails (exit 1, one JSON error document) with what to do.
#[test]
fn mounts_need_the_daemon() {
    let env = env();
    env.ok(&["sources", "add", &s(env.files.path()), "--label", "Files"]);
    assert_eq!(env.ok(&["mounts", "--json"]).trim(), "[]");
    let target = if cfg!(windows) {
        "Q:"
    } else {
        "/nonexistent-keel-mount"
    };
    for args in [
        &["mount", "Files", target, "--json"][..],
        &["mount", "files", target, "--subtree", "docs", "--json"],
        &["mount", "no-such-source", target, "--json"],
        &["unmount", target, "--json"],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(1), "keel {args:?}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(doc["error"]["code"].is_i64(), "keel {args:?}: {doc}");
        if args[0] == "mount" {
            assert_eq!(doc["error"]["code"], -32008, "keel {args:?}: {doc}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("keel daemon start"),
                "keel {args:?}"
            );
        }
    }
    assert_eq!(env.run(&["mount", "Files"]).status.code(), Some(2));
}

#[test]
fn plan_piped_into_execute() {
    let env = env();
    let dst = tempfile::tempdir().unwrap();
    for json in [false, true] {
        let mut args = vec!["plan", "copy"];
        let src = env.file("notes.txt");
        let to = s(dst.path());
        args.extend([src.as_str(), "--to", to.as_str(), "--on-conflict", "rename"]);
        if json {
            args.push("--json");
        }
        let mut plan = env.keel(&args).stdout(Stdio::piped()).spawn().unwrap();
        let exec = env
            .keel(&["execute"])
            .stdin(plan.stdout.take().unwrap())
            .output()
            .unwrap();
        assert!(plan.wait().unwrap().success());
        assert!(
            exec.status.success(),
            "{}",
            String::from_utf8_lossy(&exec.stderr)
        );
        assert!(String::from_utf8_lossy(&exec.stdout).contains("done"));
    }
    assert!(dst.path().join("notes.txt").exists());
    assert!(
        dst.path().join("notes (2).txt").exists(),
        "the second copy kept both"
    );
    // A preview alone changes nothing; a wrong hash is refused (exit 1).
    let preview: Value = serde_json::from_str(&env.ok(&[
        "plan",
        "delete",
        &s(&dst.path().join("notes.txt")),
        "--json",
    ]))
    .unwrap();
    let id = preview["plan_id"].as_str().unwrap();
    let bad = env.run(&["execute", id, "--hash", &"0".repeat(64)]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(dst.path().join("notes.txt").exists());
}

/// Task 60: `keel plan flatten|organize|merge|attrs|link`, each piped into `keel execute`.
#[test]
fn folder_operations_from_the_command_line() {
    let env = env();
    let root = env.files.path();
    std::fs::create_dir_all(root.join("box/inner")).unwrap();
    std::fs::write(root.join("box/inner/deep.txt"), b"deep").unwrap();
    std::fs::write(root.join("box/photo.jpg"), b"jpg").unwrap();
    let run = |args: &[&str]| {
        let mut plan = env.keel(args).stdout(Stdio::piped()).spawn().unwrap();
        let exec = env
            .keel(&["execute"])
            .stdin(plan.stdout.take().unwrap())
            .output()
            .unwrap();
        assert!(plan.wait().unwrap().success(), "{args:?}");
        assert!(
            exec.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&exec.stderr)
        );
    };
    let boxed = s(&root.join("box"));
    let preview = env.ok(&["plan", "flatten", &boxed]);
    assert!(preview.contains("Flatten"), "{preview}");
    assert!(
        root.join("box/inner/deep.txt").exists(),
        "a preview moves nothing"
    );
    run(&["plan", "flatten", &boxed]);
    assert!(root.join("box/deep.txt").exists() && !root.join("box/inner").exists());
    run(&["plan", "organize", &boxed, "--by", "type"]);
    assert!(root.join("box/Images/photo.jpg").exists());
    assert!(root.join("box/Documents/deep.txt").exists());
    run(&[
        "plan",
        "merge",
        &s(&root.join("box/Images")),
        &s(&root.join("box/Documents")),
        "--into",
        &s(&root.join("box/Documents")),
    ]);
    assert!(root.join("box/Documents/photo.jpg").exists() && !root.join("box/Images").exists());
    let notes = env.file("notes.txt");
    run(&["plan", "attrs", &notes, "--readonly", "true"]);
    assert!(std::fs::metadata(&notes).unwrap().permissions().readonly());
    run(&["plan", "attrs", &notes, "--readonly", "false"]);
    run(&[
        "plan",
        "link",
        &notes,
        &s(&root.join("notes-link.txt")),
        "--kind",
        "hardlink",
    ]);
    assert_eq!(
        std::fs::read(root.join("notes-link.txt")).unwrap(),
        b"notes"
    );
    // Nothing to organize: exit 1 with the reason.
    let empty = tempfile::tempdir().unwrap();
    let out = env.run(&["plan", "organize", &s(empty.path()), "--by", "year"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing to organize"));
    // Task 85: folder dates to the newest file below.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_300_000_000);
    let deep = root.join("box/Documents/deep.txt");
    std::fs::File::options()
        .write(true)
        .open(&deep)
        .unwrap()
        .set_modified(old)
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(root.join("box/Documents/photo.jpg"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let preview = env.ok(&["plan", "folder-dates", &boxed]);
    assert!(preview.contains("set_folder_date"), "{preview}");
    run(&["plan", "folder-dates", &boxed]);
    let when = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
    assert_eq!(when(&root.join("box/Documents")), old);
    assert_eq!(when(&root.join("box")), old);
}

struct Mcp {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
    next: i64,
}

impl Mcp {
    fn send(&mut self, msg: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], id, "{v}");
        v
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        let v = self.call("tools/call", json!({"name": name, "arguments": args}));
        assert_eq!(v["result"]["isError"], false, "{v}");
        v["result"]["structuredContent"].clone()
    }

    fn line(&mut self) -> Value {
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// `execute` through the user's confirmation: answers the server's elicitation with
    /// `action` and returns the tool result.
    fn execute_confirmed(&mut self, preview: &Value, action: &str) -> Value {
        self.next += 1;
        let id = self.next;
        let args = json!({"plan_id": preview["plan_id"], "input_hash": preview["input_hash"]});
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "execute", "arguments": args}}));
        let ask = self.line();
        assert_eq!(ask["method"], "elicitation/create", "{ask}");
        let message = ask["params"]["message"].as_str().unwrap();
        assert!(
            message.contains(preview["summary"].as_str().unwrap()),
            "{message}"
        );
        let content = match action {
            "accept" => json!({"confirm": true}),
            _ => json!({}),
        };
        self.send(json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"action": action, "content": content}}));
        let v = self.line();
        assert_eq!(v["id"], id, "{v}");
        v["result"].clone()
    }
}

fn mcp_session(env: &Env, args: &[&str], elicitation: bool) -> Mcp {
    let mut child = env
        .keel(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    let mut mcp = Mcp {
        child,
        out,
        next: 0,
    };
    let caps = if elicitation {
        json!({"elicitation": {}})
    } else {
        json!({})
    };
    let init = mcp.call(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": caps, "clientInfo": {"name": "test", "version": "1"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "keel");
    mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    mcp
}

#[test]
fn mcp_over_stdio() {
    let env = env();
    let dst = tempfile::tempdir().unwrap();
    let mut mcp = mcp_session(&env, &["mcp"], true);
    let tools = mcp.call("tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for want in [
        "search",
        "plan",
        "execute",
        "sources_add",
        "tags_add",
        "shares_revoke",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    let plan_tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "plan")
        .unwrap();
    assert_eq!(plan_tool["inputSchema"]["type"], "object");
    assert_eq!(plan_tool["annotations"]["readOnlyHint"], false);

    // A plan call returns a preview and touches nothing.
    let src = env.file("notes.txt");
    let preview = mcp.tool(
        "plan",
        json!({"op": "copy", "paths": [src], "to": s(dst.path())}),
    );
    assert_eq!(preview["changes"][0]["action"], "copy", "{preview}");
    assert!(preview["plan_id"].is_string());
    assert!(!dst.path().join("notes.txt").exists());
    // So does a mutating tool called directly.
    let add = mcp.tool("sources_add", json!({"root": s(env.files.path())}));
    assert_eq!(add["operation"], "sources.add");
    assert!(
        mcp.tool("sources_list", json!({})).is_null(),
        "arrays are text only"
    );
    // Execute asks the user; declined, nothing happens.
    let declined = mcp.execute_confirmed(&preview, "decline");
    assert_eq!(declined["isError"], true, "{declined}");
    assert!(!dst.path().join("notes.txt").exists());
    // Accepted, it applies the exact preview; its job finishes.
    let done = mcp.execute_confirmed(&preview, "accept");
    assert_eq!(done["isError"], false, "{done}");
    let job = done["structuredContent"]["job"].as_i64().unwrap();
    for _ in 0..200 {
        let info = mcp.tool("jobs_info", json!({"id": job}));
        if info["status"] == "done" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(dst.path().join("notes.txt").exists());
    // Errors are tool results with isError.
    let bad = mcp.call(
        "tools/call",
        json!({"name": "execute", "arguments": {"plan_id": "x", "input_hash": "y"}}),
    );
    assert_eq!(bad["result"]["isError"], true);
    drop(mcp.child.stdin.take());
    assert!(mcp.child.wait().unwrap().success());
}

#[test]
fn mcp_without_elicitation() {
    let env = env();
    let dst = tempfile::tempdir().unwrap();
    let src = env.file("notes.txt");
    let plan = json!({"op": "copy", "paths": [src], "to": s(dst.path())});
    // Refused outright.
    let mut mcp = mcp_session(&env, &["mcp"], false);
    let preview = mcp.tool("plan", plan.clone());
    let args = json!({"plan_id": preview["plan_id"], "input_hash": preview["input_hash"], "summary": preview["summary"]});
    let refused = mcp.call("tools/call", json!({"name": "execute", "arguments": args}));
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    drop(mcp.child.stdin.take());
    assert!(mcp.child.wait().unwrap().success());
    assert!(!dst.path().join("notes.txt").exists());
    // --allow-execute: with the preview's summary.
    let mut mcp = mcp_session(&env, &["mcp", "--allow-execute"], false);
    let preview = mcp.tool("plan", plan);
    let mut args = json!({"plan_id": preview["plan_id"], "input_hash": preview["input_hash"]});
    let no_summary = mcp.call("tools/call", json!({"name": "execute", "arguments": args}));
    assert_eq!(no_summary["result"]["isError"], true, "{no_summary}");
    args["summary"] = preview["summary"].clone();
    let done = mcp.tool("execute", args);
    assert!(done["job"].is_i64(), "{done}");
    drop(mcp.child.stdin.take());
    assert!(mcp.child.wait().unwrap().success());
}

/// `keel --version` names the version and whether the binary is signed (a test build is
/// not), for bug reports.
#[test]
fn version_says_whether_signed() {
    let out = keel_exe()
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some(concat!("keel ", env!("CARGO_PKG_VERSION")))
    );
    let sig = lines.next().unwrap_or_default();
    assert!(
        ["signature: unsigned", "signature: not signed (Linux)"]
            .iter()
            .any(|s| sig.starts_with(s)),
        "{text}"
    );
}

/// `keel --version | head -1`: a reader that closes the pipe early ends the output quietly,
/// exit 0 and no panic, and so does a subcommand's output.
#[test]
fn a_closed_pipe_ends_the_output_quietly() {
    let env = env();
    let quiet = |args: &[&str], child: std::process::Child| {
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "keel {args:?}: {err}");
        assert!(!err.contains("panicked"), "keel {args:?}: {err}");
    };
    // The reader is gone before keel writes anything: every write meets a closed pipe.
    for args in [
        &["--version"][..],
        &["op", "list"],
        &["op", "list", "--json"],
    ] {
        let mut child = env
            .keel(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        quiet(args, child);
    }
    // As `head -1` reads: one line, then the pipe closes.
    let mut child = env
        .keel(&["--version"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with("keel "), "{line}");
    quiet(&["--version"], child);
}

/// Process start to exit of `keel --version` (median of 20): `cargo test -p keel-app
/// --release --test cli -- --ignored --nocapture perf_version`.
#[test]
#[ignore = "release measurement: process startup"]
fn perf_version_startup() {
    let mut runs: Vec<std::time::Duration> = (0..20)
        .map(|_| {
            let t = std::time::Instant::now();
            let out = keel_exe()
                .arg("--version")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(out.status.success());
            t.elapsed()
        })
        .collect();
    runs.sort();
    let median = runs[runs.len() / 2];
    eprintln!(
        "PERF version_startup: median {median:?}, max {:?}",
        runs[runs.len() - 1]
    );
    assert!(median < std::time::Duration::from_millis(500), "{median:?}");
}

/// Task 46: `keel du` reads folder sizes from the index, and walks a folder outside the
/// library; biggest first either way.
#[test]
fn du_from_the_index_and_by_walking() {
    let env = env();
    let outside: Value =
        serde_json::from_str(&env.ok(&["du", &s(env.files.path()), "--json"])).unwrap();
    // "pdf bytes" (9) in docs, "notes" (5)
    assert_eq!(outside["bytes"], 14, "{outside}");
    assert_eq!(outside["children"][0]["name"], "docs", "{outside}");
    assert_eq!(outside["children"][0]["files"], 1, "{outside}");
    env.ok(&["sources", "add", &s(env.files.path()), "--json"]);
    let indexed: Value =
        serde_json::from_str(&env.ok(&["du", &s(env.files.path()), "--json"])).unwrap();
    assert_eq!(indexed, outside, "the index agrees with the walk");
    let text = env.ok(&["du", &env.file("docs")]);
    assert!(
        text.lines().next().unwrap().ends_with("invoice-2026.pdf"),
        "{text}"
    );
    assert!(text.contains(" 1 file "), "{text}");
}

/// Task 46: one child folder that cannot be listed leaves `keel du` working: that child is
/// unknown (no `bytes`), the rest is counted. Windows: a deny-list ACE on a temp folder,
/// removed again; elsewhere mode 000 (skipped as root, who reads it anyway).
#[test]
fn du_reports_an_unreadable_folder_as_unknown() {
    let env = env();
    let locked = env.files.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("secret.bin"), b"0123456789").unwrap();
    #[cfg(windows)]
    let lock = |on: bool| {
        let arg: &[&str] = if on {
            &["/deny", "*S-1-1-0:(RD)"]
        } else {
            &["/remove:d", "*S-1-1-0"]
        };
        Command::new("icacls")
            .arg(&locked)
            .args(arg)
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    #[cfg(unix)]
    let lock = |on: bool| {
        use std::os::unix::fs::PermissionsExt;
        let mode = if on { 0o000 } else { 0o755 };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).is_ok()
    };
    if !lock(true) {
        return eprintln!("skipped: cannot lock a folder here");
    }
    if std::fs::read_dir(&locked).is_ok() {
        lock(false);
        return eprintln!("skipped: the locked folder is still readable");
    }
    let out = env.run(&["du", &s(env.files.path()), "--json"]);
    lock(false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let child = |name: &str| {
        (v["children"].as_array().unwrap().iter())
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap()
    };
    assert!(child("locked").get("bytes").is_none(), "{v}");
    assert_eq!(child("docs")["bytes"], 9, "{v}");
    assert_eq!(v["bytes"], 14, "the readable part: {v}");
}

/// Task 81: `keel du --scan` walks several roots into one result without the library,
/// saves the scan, and `--load` shows the same again; `--exclude` leaves names out.
#[test]
fn du_scan_several_roots_save_and_load() {
    let env = env();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("big.bin"), vec![0u8; 3000]).unwrap();
    let saved = tempfile::tempdir().unwrap();
    let file = saved.path().join("scan.keeldu");
    let (a, b, f) = (s(env.files.path()), s(other.path()), s(&file));
    let args = ["du", "--scan", &a, &b, "--top", "1", "--save", &f, "--json"];
    let v: Value = serde_json::from_str(&env.ok(&args)).unwrap();
    assert_eq!(v["bytes"], 3014, "{v}");
    assert_eq!(v["files"], 3, "{v}");
    assert_eq!(v["complete"], true, "{v}");
    let roots = v["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 2, "{v}");
    assert_eq!(roots[0]["children"][0]["name"], "docs", "{v}");
    assert_eq!(roots[0]["children"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(roots[0]["truncated"], true, "{v}");
    assert_eq!(roots[1]["bytes"], 3000, "{v}");
    assert!(roots[1]["allocated"].as_u64().unwrap() > 0, "{v}");
    let loaded: Value =
        serde_json::from_str(&env.ok(&["du", "--load", &f, "--top", "1", "--json"])).unwrap();
    assert_eq!(loaded["roots"], v["roots"]);
    let text = env.ok(&[
        "du",
        "--scan",
        &b,
        &a,
        "--exclude",
        "*.BIN",
        "--exclude",
        "*.bin",
    ]);
    assert!(!text.contains("big.bin"), "{text}");
    assert!(
        text.contains("invoice-2026.pdf") || text.contains("docs"),
        "{text}"
    );
    assert!(text.contains("(all roots)"), "{text}");
    assert_eq!(
        env.run(&["du"]).status.code(),
        Some(2),
        "a folder or a scan"
    );
}

/// Task 86: unattended `keel du`: every export and the report written in one run, nothing
/// printed with --quiet; the JSON tree loads again with --load-from; bad outputs and
/// filters are usage errors (exit 2) before anything is scanned or written; an output that
/// cannot be written fails the run (exit 1) without stopping the others.
#[test]
fn du_exports_and_report_unattended() {
    let env = env();
    let out = tempfile::tempdir().unwrap();
    let o = |name: &str| s(&out.path().join(name));
    let root = s(env.files.path());
    let (tree, types, big, report) = (o("tree.csv"), o("types.json"), o("big.csv"), o("r.html"));
    let run = env.run(&[
        "du",
        "--scan",
        &root,
        "--save-to",
        &tree,
        "--save-types-to",
        &types,
        "--save-largest-to",
        &big,
        "--report",
        &report,
        "--bom",
        "--top",
        "1",
        "--quiet",
    ]);
    assert_eq!(
        run.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        run.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    let csv = std::fs::read_to_string(&tree).unwrap();
    assert!(
        csv.starts_with("\u{feff}\"id\",\"parent\",\"path\""),
        "{csv}"
    );
    assert!(csv.contains("\"invoice-2026.pdf\""), "{csv}");
    assert!(csv.contains("\r\n"));
    let types: Value = serde_json::from_str(&std::fs::read_to_string(&types).unwrap()).unwrap();
    let ext = |e: &str| {
        (types.as_array().unwrap().iter())
            .find(|t| t["extension"] == e)
            .cloned()
            .unwrap_or_else(|| panic!("{e}: {types}"))
    };
    assert_eq!(ext("pdf")["bytes"], 9);
    assert_eq!(ext("txt")["files"], 1);
    let big = std::fs::read_to_string(&big).unwrap();
    assert_eq!(big.lines().count(), 2, "--top 1: {big}");
    assert!(big.contains("invoice-2026.pdf"), "{big}");
    let html = std::fs::read_to_string(&report).unwrap();
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(
        html.contains("Largest files") && html.contains("<svg"),
        "{html}"
    );

    // The tree as JSON is a scan file; --load-from shows it again.
    let json_tree = o("tree.json");
    env.ok(&["du", "--scan", &root, "--save-to", &json_tree, "--quiet"]);
    let again = o("again.csv");
    let args = [
        "du",
        "--load-from",
        &json_tree,
        "--json",
        "--save-types-to",
        &again,
    ];
    let v: Value = serde_json::from_str(&env.ok(&args)).unwrap();
    assert_eq!(v["bytes"], 14, "{v}");
    assert_eq!(v["written"][0]["what"], "file types", "{v}");
    let text = env.ok(&[
        "du",
        "--load-from",
        &json_tree,
        "--report",
        &o("again.html"),
    ]);
    assert!(text.contains("Wrote the report to "), "{text}");

    // Usage errors: nothing is written.
    let code = |args: &[&str]| env.run(args).status.code();
    let (bad, x, same) = (o("bad.txt"), o("x.csv"), o("same.csv"));
    assert_eq!(code(&["du", "--scan", &root, "--save-to", &bad]), Some(2));
    let pdf = o("r.pdf");
    assert_eq!(code(&["du", "--scan", &root, "--report", &pdf]), Some(2));
    let regex = [
        "du",
        "--scan",
        &root,
        "--exclude-regex",
        "(",
        "--save-to",
        &x,
    ];
    assert_eq!(code(&regex), Some(2));
    let twice = [
        "du",
        "--scan",
        &root,
        "--save-to",
        &same,
        "--save-types-to",
        &same,
    ];
    assert_eq!(code(&twice), Some(2));
    let loaded = ["du", "--load-from", &json_tree, "--exclude", "*.pdf"];
    assert_eq!(code(&loaded), Some(2));
    assert_eq!(
        code(&["du", "--scan", &root, "--min-size", "lots"]),
        Some(2)
    );
    for f in ["bad.txt", "r.pdf", "x.csv", "same.csv"] {
        assert!(!out.path().join(f).exists(), "{f}");
    }
    // A folder that does not exist: the other outputs are still written.
    let missing = s(&out.path().join("no/such/folder/t.csv"));
    let ok = o("ok.csv");
    let run = env.run(&[
        "du",
        "--scan",
        &root,
        "--save-to",
        &missing,
        "--save-types-to",
        &ok,
        "-q",
    ]);
    assert_eq!(run.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run.stderr).contains("t.csv"));
    assert!(out.path().join("ok.csv").exists());
    // Filters on the command line.
    let filtered = ["du", "--scan", &root, "--min-size", "6", "--json"];
    let v: Value = serde_json::from_str(&env.ok(&filtered)).unwrap();
    assert_eq!(v["files"], 1, "{v}");
    assert_eq!(v["excluded"], 1, "{v}");
}

/// `--save-duplicates-to` and `--save-permissions-to` export the duplicate files and the
/// permissions of a scan.
#[test]
fn du_exports_duplicates_and_permissions() {
    let env = env();
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, body: &[u8]| std::fs::write(dir.path().join(name), body).unwrap();
    file("copy-a.txt", b"the same bytes");
    file("copy-b.txt", b"the same bytes");
    file("unique.txt", b"different bytes");
    let out = tempfile::tempdir().unwrap();
    let o = |name: &str| s(&out.path().join(name));
    let root = s(dir.path());
    let (dups, perms) = (o("d.csv"), o("p.csv"));
    let run = env.run(&[
        "du",
        "--scan",
        &root,
        "--save-duplicates-to",
        &dups,
        "--save-permissions-to",
        &perms,
        "--quiet",
    ]);
    assert_eq!(
        run.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(run.stdout.is_empty());
    let csv = std::fs::read_to_string(&dups).unwrap();
    assert!(csv.starts_with("group,status,"), "{csv}");
    assert!(
        csv.contains("copy-a.txt") && csv.contains("copy-b.txt"),
        "{csv}"
    );
    assert!(!csv.contains("unique.txt"), "{csv}");
    let csv = std::fs::read_to_string(&perms).unwrap();
    assert!(csv.starts_with("path,owner,"), "{csv}");
    for name in ["copy-a.txt", "copy-b.txt", "unique.txt"] {
        assert!(csv.lines().any(|l| l.contains(name)), "{name}: {csv}");
    }

    // JSON duplicates, and --bom on the permissions CSV.
    let (json, bom) = (o("d.json"), o("bom.csv"));
    let args = [
        "du",
        "--scan",
        &root,
        "--save-duplicates-to",
        &json,
        "--save-permissions-to",
        &bom,
        "--bom",
        "-q",
    ];
    env.ok(&args);
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    assert!(v.to_string().contains("copy-b.txt"), "{v}");
    assert!(!v.to_string().contains("unique.txt"), "{v}");
    let csv = std::fs::read_to_string(&bom).unwrap();
    assert!(csv.starts_with("\u{feff}path,owner,"), "{csv}");

    // Usage errors: nothing is written.
    let code = |args: &[&str]| env.run(args).status.code();
    let pt = o("p.txt");
    let run = env.run(&["du", "--scan", &root, "--save-permissions-to", &pt]);
    assert_eq!(run.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("ends in .csv or .json"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let dt = o("d.txt");
    assert_eq!(
        code(&["du", "--scan", &root, "--save-duplicates-to", &dt]),
        Some(2)
    );
    let same = o("same.csv");
    let twice = [
        "du",
        "--scan",
        &root,
        "--save-duplicates-to",
        &same,
        "--save-permissions-to",
        &same,
    ];
    assert_eq!(code(&twice), Some(2));
    for f in ["p.txt", "d.txt", "same.csv"] {
        assert!(!out.path().join(f).exists(), "{f}");
    }
}

/// A file that changed since the scan is left out of the duplicates, and the run says so;
/// `--strict` exits 3 for it.
#[test]
fn du_duplicates_reports_files_it_could_not_check() {
    let env = env();
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("copy-a.txt"), dir.path().join("copy-b.txt"));
    std::fs::write(&a, b"the same bytes").unwrap();
    std::fs::write(&b, b"the same bytes").unwrap();
    let out = tempfile::tempdir().unwrap();
    let (scan, dups) = (
        s(&out.path().join("scan.json")),
        s(&out.path().join("d.csv")),
    );
    env.ok(&["du", "--scan", &s(dir.path()), "--save", &scan, "-q"]);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    (std::fs::File::options().write(true).open(&b).unwrap())
        .set_modified(later)
        .unwrap();
    let args = ["du", "--load", &scan, "--save-duplicates-to", &dups, "-q"];
    let run = env.run(&args);
    let err = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{err}");
    assert!(err.contains("could not be checked"), "{err}");
    assert!(err.contains("copy-b.txt"), "{err}");
    assert!(std::path::Path::new(&dups).exists());
    let run = env.run(&[&args[..], &["--strict"]].concat());
    assert_eq!(run.status.code(), Some(3));
}

/// `x.csv` and `sub/../x.csv` are one file, so two outputs naming them are refused.
#[test]
fn du_refuses_two_outputs_that_differ_only_by_dot_dot() {
    let env = env();
    let out = tempfile::tempdir().unwrap();
    std::fs::create_dir(out.path().join("sub")).unwrap();
    let (x, y) = (
        s(&out.path().join("x.csv")),
        s(&out.path().join("sub").join("..").join("x.csv")),
    );
    let root = s(env.files.path());
    let run = env.run(&[
        "du",
        "--scan",
        &root,
        "--save-to",
        &x,
        "--save-types-to",
        &y,
    ]);
    let err = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(2), "{err}");
    assert!(err.contains("two outputs name the same file"), "{err}");
    assert!(!out.path().join("x.csv").exists());
}

/// On macOS `café.csv` spelled NFC and NFD is one file: refused up front when it exists,
/// and the second write is refused (not a silent overwrite) when the first one made it.
#[cfg(target_os = "macos")]
#[test]
fn du_refuses_two_outputs_that_differ_only_by_unicode_form() {
    let env = env();
    let out = tempfile::tempdir().unwrap();
    let (nfc, nfd) = (
        out.path().join("caf\u{e9}.csv"),
        out.path().join("cafe\u{301}.csv"),
    );
    let root = s(env.files.path());
    let (x, y) = (s(&nfc), s(&nfd));
    let args = [
        "du",
        "--scan",
        &root,
        "--save-to",
        &x,
        "--save-types-to",
        &y,
    ];
    let run = env.run(&args);
    let err = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "{err}");
    assert!(err.contains("is the same file as"), "{err}");
    let names = std::fs::read_dir(out.path()).unwrap().count();
    assert_eq!(names, 1);
    let first = std::fs::read_to_string(&nfc).unwrap();
    // Now it exists: both names resolve to it, so nothing is written at all.
    let run = env.run(&args);
    let err = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(2), "{err}");
    assert!(err.contains("two outputs name the same file"), "{err}");
    assert_eq!(std::fs::read_to_string(&nfc).unwrap(), first);
}

#[test]
fn du_saves_permissions_as_json() {
    let env = env();
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, body: &[u8]| std::fs::write(dir.path().join(name), body).unwrap();
    file("copy-a.txt", b"the same bytes");
    file("copy-b.txt", b"the same bytes");
    file("unique.txt", b"different bytes");
    let out = tempfile::tempdir().unwrap();
    let (perms, dups) = (out.path().join("p.json"), out.path().join("d.csv"));
    let (perms, dups) = (s(&perms), s(&dups));
    let root = s(dir.path());
    let args = [
        "du",
        "--scan",
        &root,
        "--save-permissions-to",
        &perms,
        "--save-duplicates-to",
        &dups,
        "--json",
    ];
    let summary: Value = serde_json::from_str(&env.ok(&args)).unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&perms).unwrap()).unwrap();
    let rows = v["rows"].as_array().unwrap();
    assert!(!rows.is_empty(), "{v}");
    for name in ["copy-a.txt", "copy-b.txt", "unique.txt"] {
        let has = |r: &Value| r["path"].as_str().is_some_and(|p| p.ends_with(name));
        assert!(rows.iter().any(has), "{name}: {v}");
    }
    // The summary counts the duplicates exported.
    assert_eq!(summary["duplicates"]["groups"], 1, "{summary}");
    assert_eq!(
        summary["duplicates"]["reclaimable"],
        b"the same bytes".len(),
        "{summary}"
    );
}

/// Task 86: `--strict` exits 3 when a folder could not be read (0 without it).
#[test]
fn du_strict_exits_3_for_a_partial_scan() {
    let env = env();
    let locked = env.files.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("secret.bin"), b"0123456789").unwrap();
    #[cfg(windows)]
    let lock = |on: bool| {
        let arg: &[&str] = if on {
            &["/deny", "*S-1-1-0:(RD)"]
        } else {
            &["/remove:d", "*S-1-1-0"]
        };
        Command::new("icacls")
            .arg(&locked)
            .args(arg)
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    #[cfg(unix)]
    let lock = |on: bool| {
        use std::os::unix::fs::PermissionsExt;
        let mode = if on { 0o000 } else { 0o755 };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).is_ok()
    };
    if !lock(true) {
        return eprintln!("skipped: cannot lock a folder here");
    }
    if std::fs::read_dir(&locked).is_ok() {
        lock(false);
        return eprintln!("skipped: the locked folder is still readable");
    }
    let root = s(env.files.path());
    let lenient = env.run(&["du", "--scan", &root, "-q"]).status.code();
    let strict = env.run(&["du", "--scan", &root, "--strict", "-q"]);
    lock(false);
    assert_eq!(lenient, Some(0));
    assert_eq!(strict.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&strict.stderr).contains("partial"));
}

/// Task 53: `keel library backup` and `keel library restore`, in-process: a restore never
/// replaces a library (`--as` names another), and on a fresh data folder (another machine)
/// it needs no `--as`; the tags come back.
#[test]
fn library_backup_and_restore_round_trip() {
    let env = env();
    env.ok(&["sources", "add", &s(env.files.path())]);
    env.ok(&["tag", "add", "receipts", &env.file("docs/invoice-2026.pdf")]);
    let out = tempfile::tempdir().unwrap();
    let text = env.ok(&["library", "backup", &s(out.path())]);
    assert!(text.contains("backed up to "), "{text}");
    let file = std::fs::read_dir(out.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(
        file.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("main-"),
        "{file:?}"
    );
    assert_eq!(file.extension().unwrap(), "keelbackup");
    // The same library: refused (exit 1), with the way out in the message.
    let refused = env.run(&["library", "restore", &s(&file)]);
    assert_eq!(refused.status.code(), Some(1));
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("a library named main exists"), "{err}");
    let copy: Value =
        serde_json::from_str(&env.ok(&["library", "restore", &s(&file), "--as", "copy", "--json"]))
            .unwrap();
    assert_eq!(copy["name"], "copy", "{copy}");
    assert_eq!(copy["sources"][0]["online"], true, "{copy}");
    // Another machine: a fresh data folder, no library yet.
    let other = crate::env();
    let text = other.ok(&["library", "restore", &s(&file)]);
    assert!(text.contains("restored library main"), "{text}");
    let tagged: Value =
        serde_json::from_str(&other.ok(&["search", "tag:receipts", "--json"])).unwrap();
    assert_eq!(tagged[0]["name"], "invoice-2026.pdf", "{tagged}");
    // Not a backup: exit 1, a message and no crash report.
    let junk = out.path().join("junk.keelbackup");
    std::fs::write(&junk, b"junk").unwrap();
    let bad = other.run(&["library", "restore", &s(&junk), "--as", "x"]);
    assert_eq!(bad.status.code(), Some(1));
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(err.contains("not a Keel backup"), "{err}");
}

/// Task 58: `keel op` runs any operation by name; one that previews only prints its preview
/// unless `--execute`; usage mistakes exit 2, a refused operation 1 (naming the field).
#[test]
fn op_runs_any_operation_with_preview_then_execute() {
    let env = env();
    env.ok(&["sources", "add", &s(env.files.path())]);
    let doc = |args: &[&str]| -> Value { serde_json::from_str(&env.ok(args)).unwrap() };
    // Without a terminal the output is JSON, `--json` or not.
    let list = doc(&["op", "list"]);
    let list = list.as_array().unwrap();
    let find = |name: &str| list.iter().find(|o| o["name"] == name).unwrap().clone();
    assert_eq!(find("library.stats")["previews"], false);
    assert_eq!(find("tags.set")["previews"], true);
    assert_eq!(find("plan")["previews"], true);
    assert!(find("tags.set")["params"]["properties"]["tags"].is_object());
    assert!(find("search")["example"]["query"].is_string());
    assert_eq!(
        doc(&["op"]),
        Value::Array(list.clone()),
        "`keel op` lists too"
    );
    // A read prints its result.
    let stats = doc(&["op", "library.stats"]);
    assert_eq!(stats["files"], 2, "{stats}");
    let hits = doc(&["op", "search", "--params", r#"{"query": "invoice"}"#]);
    assert_eq!(hits[0]["name"], "invoice-2026.pdf", "{hits}");
    // A previewed operation: the preview only; nothing is tagged.
    let notes = env.file("notes.txt");
    let params = json!({"paths": [notes], "tags": ["receipts"]}).to_string();
    let preview = doc(&["op", "tags.set", "--params", &params]);
    assert_eq!(preview["operation"], "tags.set", "{preview}");
    assert!(preview["plan_id"].is_string() && preview["input_hash"].is_string());
    let tagged = |env: &Env| doc_of(&env.ok(&["search", "tag:receipts", "--json"]));
    assert_eq!(tagged(&env), json!([]), "a preview changes nothing");
    // The agent's second step: `execute` with that preview's plan id and input hash.
    let ids = json!({"plan_id": preview["plan_id"], "input_hash": preview["input_hash"]});
    let done = doc(&["op", "execute", "--params", &ids.to_string()]);
    assert_eq!(done["result"]["records"], 1, "{done}");
    assert_eq!(tagged(&env)[0]["name"], "notes.txt");
    // `--execute` previews and applies at once (parameters from a file here).
    let file = env.files.path().join("params.json");
    let params = json!({"paths": [env.file("docs/invoice-2026.pdf")], "tags": ["receipts"]});
    std::fs::write(&file, params.to_string()).unwrap();
    let done = doc(&["op", "tags.set", "--params-file", &s(&file), "--execute"]);
    assert_eq!(done["preview"]["operation"], "tags.set", "{done}");
    assert_eq!(done["executed"]["result"]["records"], 1, "{done}");
    assert_eq!(tagged(&env).as_array().unwrap().len(), 2);
    // `plan` previews too, and `execute` waits for the copy's job.
    let dst = tempfile::tempdir().unwrap();
    let params = json!({"op": "copy", "paths": [notes], "to": s(dst.path())}).to_string();
    let preview = doc(&["op", "plan", "--params", &params]);
    assert!(
        !dst.path().join("notes.txt").exists(),
        "a preview copies nothing"
    );
    let ids = json!({"plan_id": preview["plan_id"], "input_hash": preview["input_hash"]});
    let job = doc(&["op", "execute", "--params", &ids.to_string()]);
    assert_eq!(job["status"], "done", "{job}");
    assert!(dst.path().join("notes.txt").exists());
    // The folder operations preview too: `--execute` applies the flatten.
    assert_eq!(find("plan.flatten")["previews"], true);
    let flat = tempfile::tempdir().unwrap();
    std::fs::create_dir(flat.path().join("sub")).unwrap();
    std::fs::write(flat.path().join("sub").join("a.txt"), b"a").unwrap();
    let params = json!({"path": s(flat.path()), "on_conflict": "skip"}).to_string();
    let done = doc(&["op", "plan.flatten", "--params", &params, "--execute"]);
    assert_eq!(done["preview"]["operation"], "plan", "{done}");
    assert_eq!(done["executed"]["status"], "done", "{done}");
    assert!(flat.path().join("a.txt").exists(), "{done}");
    // Usage: an unknown name, JSON that does not parse or is no object, --execute on a
    // read, both --params and --params-file.
    for args in [
        &["op", "no.such.op"][..],
        &["op", "search", "--params", "{query"],
        &["op", "search", "--params", "[1]"],
        &["op", "library.stats", "--execute"],
        &["op", "search", "--params", "{}", "--params-file", "p.json"],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(2), "keel {args:?}");
        assert!(out.stdout.is_empty(), "keel {args:?}");
    }
    let wrong = env.run(&["op", "no.such.op"]);
    let err = String::from_utf8_lossy(&wrong.stderr);
    assert!(err.contains("no operation no.such.op"), "{err}");
    // Parameters the operation refuses: exit 1, the error names the field.
    let params = json!({ "paths": [notes] }).to_string();
    let out = env.run(&["op", "tags.set", "--params", &params]);
    assert_eq!(out.status.code(), Some(1));
    let failed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let message = failed["error"]["message"].as_str().unwrap();
    assert!(message.contains("`tags`"), "{failed}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("`tags`"));
}

fn doc_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// Review of 0.22.0, minor 9: without a daemon the command ends when its walk does; the
/// text job the walk started stops with it, and the command says it resumes later.
#[test]
fn a_job_cut_short_by_the_command_ending_is_named() {
    let env = env();
    for i in 0..1_500 {
        std::fs::write(
            env.files.path().join(format!("n{i:04}.txt")),
            "harbour pilot",
        )
        .unwrap();
    }
    let out = env.run(&["sources", "add", &s(env.files.path())]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("text") && err.contains("was still running; it resumes"),
        "{err}"
    );
}

/// Review 1 blocker: the `keel:` handler (`"keel.exe" --url-handler -- "%1"`) given a link
/// with a `"` in it, as a `.url` file or `start` passes it, must not run `keel es` (which
/// would truncate the file) or anything else: the real binary refuses the command line.
#[test]
fn a_keel_link_with_quotes_cannot_run_a_subcommand() {
    let env = env();
    let victim = env.files.path().join("notes.txt");
    let shown = victim.display().to_string();
    assert!(!shown.contains(' ') && !shown.contains('"'), "{shown}");
    let mut c = keel_exe();
    c.env("KEEL_CONFIG_DIR", env.config.path())
        .env("KEEL_DATA_DIR", env.data.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The link `keel:search?q=a" es -export-txt <victim> -n 0 x` put into `"%1"`.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.raw_arg(format!(
            "--url-handler -- \"keel:search?q=a\" es -export-txt {shown} -n 0 x\""
        ));
    }
    // Elsewhere: the arguments Windows would make of it.
    #[cfg(not(windows))]
    c.args([
        "--url-handler",
        "--",
        "keel:search?q=a",
        "es",
        "-export-txt",
        &shown,
        "-n",
        "0",
        "x",
    ]);
    let mut child = c.spawn().unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > std::time::Duration::from_secs(60) {
            let _ = child.kill();
            panic!("keel kept running (it took the command line)");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--url takes one keel: link"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"notes");
}

#[test]
fn folder_sync_preview_prints_the_plan_and_writes_nothing() {
    let env = env();
    let dst = tempfile::tempdir().unwrap();
    std::fs::write(dst.path().join("stale.txt"), b"old").unwrap();
    let listing = |p: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(p)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = listing(dst.path());
    let (src, d) = (s(env.files.path()), s(dst.path()));
    let text = env.ok(&["folder-sync", "preview", &src, &d, "--mirror"]);
    assert!(
        text.lines()
            .any(|l| l.starts_with("copy") && l.contains("notes.txt")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("delete") && l.contains("stale.txt")),
        "{text}"
    );
    assert!(text.contains("2 to copy"), "{text}");
    let doc: Value =
        serde_json::from_str(&env.ok(&["folder-sync", "preview", &src, &d, "--json"])).unwrap();
    assert_eq!(doc["steps"].as_array().unwrap().len(), 3, "{doc}");
    assert_eq!(listing(dst.path()), before);
    // Nested folders are a usage error.
    let docs = env.file("docs");
    let out = env.run(&["folder-sync", "preview", &src, &docs]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn folder_sync_run_copies_and_reports() {
    let env = env();
    let dst = tempfile::tempdir().unwrap();
    std::fs::write(dst.path().join("stale.txt"), b"old").unwrap();
    let (src, d) = (s(env.files.path()), s(dst.path()));
    let text = env.ok(&["folder-sync", "run", &src, &d]);
    for want in [
        "mkdir   docs",
        "copied  notes.txt",
        "2 copied, 0 updated (14 B written), 0 failed",
    ] {
        assert!(text.lines().any(|l| l.starts_with(want)), "{text}");
    }
    assert_eq!(
        std::fs::read(dst.path().join("docs/invoice-2026.pdf")).unwrap(),
        b"pdf bytes"
    );
    // Copy mode never deletes.
    assert!(dst.path().join("stale.txt").exists());
    let again = env.ok(&["folder-sync", "preview", &src, &d]);
    assert!(again.starts_with("0 to copy, 0 to update"), "{again}");
    let doc: Value =
        serde_json::from_str(&env.ok(&["folder-sync", "run", &src, &d, "--json"])).unwrap();
    assert_eq!(doc["copied"], 0, "{doc}");
    // Nested folders are a usage error.
    let out = env.run(&["folder-sync", "run", &src, &env.file("docs")]);
    assert_eq!(out.status.code(), Some(2));
}

// A run would move the user's real files to the real Trash, so only the preview is run here.
#[test]
fn folder_sync_preview_archive_lists_source_files_for_the_trash() {
    let env = env();
    let dst = tempfile::tempdir().unwrap();
    let (src, d) = (s(env.files.path()), s(dst.path()));
    let text = env.ok(&["folder-sync", "preview", &src, &d, "--archive"]);
    assert!(
        text.lines()
            .any(|l| l.starts_with("to Trash") && l.contains("notes.txt")),
        "{text}"
    );
    assert!(text.contains("2 source files to the Trash"), "{text}");
    let doc: Value =
        serde_json::from_str(&env.ok(&["folder-sync", "preview", &src, &d, "--archive", "--json"]))
            .unwrap();
    let kinds: Vec<&str> = doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["step"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "archive").count(),
        2,
        "{doc}"
    );
    assert_eq!(kinds.last(), Some(&"archive"), "{doc}");
    // Nothing moved, nothing written.
    assert!(env.files.path().join("notes.txt").exists());
    assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 0);
    let out = env.run(&["folder-sync", "preview", &src, &d, "--archive", "--mirror"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn folder_sync_exclude_leaves_names_out() {
    let env = env();
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let src = s(env.files.path());
    let text = env.ok(&[
        "folder-sync",
        "run",
        &src,
        &s(one.path()),
        "--exclude",
        "*.pdf",
    ]);
    assert!(text.contains("1 copied"), "{text}");
    assert!(one.path().join("notes.txt").exists());
    assert!(!one.path().join("docs/invoice-2026.pdf").exists());
    env.ok(&[
        "folder-sync",
        "run",
        &src,
        &s(two.path()),
        "--exclude",
        "docs",
    ]);
    assert!(!two.path().join("docs").exists());
    let out = env.run(&[
        "folder-sync",
        "preview",
        &src,
        &s(two.path()),
        "--exclude",
        "docs/x",
    ]);
    assert_eq!(out.status.code(), Some(2));
}

/// Ctrl-C (SIGINT to keel's whole process group) during `keel pdf text`, at several moments:
/// the child, in a group of its own, removes its partial once keel is gone, so a rerun with
/// the same `-o` is never refused.
#[cfg(unix)]
#[test]
fn an_interrupted_keel_pdf_leaves_no_partial_file() {
    use std::os::unix::process::CommandExt;
    let exe = Path::new(env!("CARGO_BIN_EXE_keel"));
    let lib = ["libpdfium.dylib", "libpdfium.so", "pdfium.dll"];
    if !lib.iter().any(|l| exe.with_file_name(l).exists()) {
        return eprintln!("skipped: no pdfium next to keel (run scripts/fetch-deps)");
    }
    let env = env();
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf");
    // A complete run first: the text an interrupted run may only ever leave whole.
    let full = env.files.path().join("full.txt");
    env.ok(&["pdf", "text", &s(&sample), "-o", &s(&full)]);
    let full = std::fs::read_to_string(&full).unwrap();
    assert!(full.ends_with('\x0c'), "{full:?}");
    for delay in [0, 10, 25, 50, 75, 100, 150] {
        let dir = env.files.path().join(format!("run-{delay}"));
        std::fs::create_dir(&dir).unwrap();
        let out = dir.join("out.txt");
        let mut keel = env.keel(&["pdf", "text", &s(&sample), "-o", &s(&out)]);
        let mut keel = keel
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(delay));
        let group = format!("-{}", keel.id());
        let _ = Command::new("kill").args(["-INT", &group]).status();
        keel.wait().unwrap();
        let partial_left = || {
            std::fs::read_dir(&dir).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".keel-partial")
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while partial_left() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!partial_left(), "a partial file is left after {delay} ms");
        if let Ok(text) = std::fs::read_to_string(&out) {
            assert_eq!(text, full, "out.txt is not whole after {delay} ms");
        }
    }
}

#[test]
fn keel_pdf_extract_writes_the_pages() {
    let exe = Path::new(env!("CARGO_BIN_EXE_keel"));
    let lib = ["libpdfium.dylib", "libpdfium.so", "pdfium.dll"];
    if !lib.iter().any(|l| exe.with_file_name(l).exists()) {
        return eprintln!("skipped: no pdfium next to keel (run scripts/fetch-deps)");
    }
    let env = env();
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf");
    let out = env.files.path().join("twice.pdf");
    let text = env.ok(&[
        "pdf",
        "extract",
        &s(&sample),
        "--pages",
        "1,1",
        "-o",
        &s(&out),
    ]);
    assert_eq!(text.trim(), format!("{} (2 pages)", out.display()));
    assert!(std::fs::read(&out).unwrap().starts_with(b"%PDF"));
    // A page past the end fails and writes nothing.
    let bad = env.files.path().join("bad.pdf");
    let failed = env.run(&[
        "pdf",
        "extract",
        &s(&sample),
        "--pages",
        "2",
        "-o",
        &s(&bad),
    ]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("past the end"));
    assert!(!bad.exists());
}

#[test]
fn keel_pdf_insert_runs_in_the_child() {
    let exe = Path::new(env!("CARGO_BIN_EXE_keel"));
    let lib = ["libpdfium.dylib", "libpdfium.so", "pdfium.dll"];
    if !lib.iter().any(|l| exe.with_file_name(l).exists()) {
        return eprintln!("skipped: no pdfium next to keel (run scripts/fetch-deps)");
    }
    let env = env();
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf");
    let out = env.files.path().join("three.pdf");
    let text = env.ok(&[
        "pdf",
        "insert",
        &s(&sample),
        "--from",
        &s(&sample),
        "--at",
        "1",
        "--pages",
        "1,1",
        "-o",
        &s(&out),
    ]);
    assert_eq!(text.trim(), format!("{} (3 pages)", out.display()));
    assert!(std::fs::read(&out).unwrap().starts_with(b"%PDF"));
    // A position past the end fails and writes nothing.
    let bad = env.files.path().join("bad.pdf");
    let failed = env.run(&[
        "pdf",
        "insert",
        &s(&sample),
        "--from",
        &s(&sample),
        "--at",
        "2",
        "-o",
        &s(&bad),
    ]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("past the end"));
    assert!(!bad.exists());
}

#[test]
fn keel_pdf_stamp_runs_in_the_child() {
    let exe = Path::new(env!("CARGO_BIN_EXE_keel"));
    let lib = ["libpdfium.dylib", "libpdfium.so", "pdfium.dll"];
    if !lib.iter().any(|l| exe.with_file_name(l).exists()) {
        return eprintln!("skipped: no pdfium next to keel (run scripts/fetch-deps)");
    }
    let env = env();
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf");
    let out = env.files.path().join("stamped.pdf");
    let args = [
        "pdf",
        "stamp",
        &s(&sample),
        "--text",
        "Café “draft” €5",
        "--at",
        "top",
    ];
    let text = env.ok(&[&args[..], &["-o", &s(&out)]].concat());
    assert_eq!(text.trim(), format!("{} (1 pages stamped)", out.display()));
    assert!(std::fs::read(&out).unwrap().starts_with(b"%PDF"));
    // Text the built-in font cannot draw fails and writes nothing.
    let bad = env.files.path().join("bad.pdf");
    let failed = env.run(&[
        "pdf",
        "stamp",
        &s(&sample),
        "--text",
        "日本",
        "-o",
        &s(&bad),
    ]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("--text"));
    assert!(!bad.exists());
}

#[test]
fn keel_pdf_number_runs_in_the_child() {
    let exe = Path::new(env!("CARGO_BIN_EXE_keel"));
    let lib = ["libpdfium.dylib", "libpdfium.so", "pdfium.dll"];
    if !lib.iter().any(|l| exe.with_file_name(l).exists()) {
        return eprintln!("skipped: no pdfium next to keel (run scripts/fetch-deps)");
    }
    let env = env();
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf");
    let out = env.files.path().join("numbered.pdf");
    let text = env.ok(&["pdf", "number", &s(&sample), "-o", &s(&out)]);
    assert_eq!(text.trim(), format!("{} (1 pages numbered)", out.display()));
    assert!(std::fs::read(&out).unwrap().starts_with(b"%PDF"));
    // A page past the end fails and writes nothing.
    let bad = env.files.path().join("bad.pdf");
    let failed = env.run(&["pdf", "number", &s(&sample), "--pages", "2", "-o", &s(&bad)]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("past the end"));
    assert!(!bad.exists());
}

#[test]
fn keel_image_convert_writes_beside_the_source() {
    let env = env();
    let dir = env.files.path();
    let png = dir.join("a.png");
    image::RgbImage::from_pixel(32, 16, image::Rgb([200, 30, 30]))
        .save(&png)
        .unwrap();
    let jpg = dir.join("a.jpg");
    let text = env.ok(&["image", "convert", &s(&png), "--to", "jpeg", "--max", "8"]);
    assert_eq!(text.trim(), format!("Wrote {}", jpg.display()));
    let made = image::open(&jpg).unwrap();
    assert!(made.width() <= 8 && made.height() <= 8, "{made:?}");
    // Again: a new name, the first copy untouched.
    let before = std::fs::read(&jpg).unwrap();
    let again = env.run(&["image", "convert", &s(&png), "--to", "jpg", "--json"]);
    assert!(again.status.success(), "{again:?}");
    let doc: Value = serde_json::from_slice(&again.stdout).unwrap();
    let second = dir.join("a - converted 1.jpg");
    assert_eq!(doc, json!({ "written": [s(&second)], "failed": [] }));
    assert_eq!(image::open(&second).unwrap().width(), 32);
    assert_eq!(std::fs::read(&jpg).unwrap(), before);
    // A file that is not a picture fails and is named; the picture after it still converts.
    let notes = dir.join("notes.txt");
    let failed = env.run(&["image", "convert", &s(&notes), &s(&png), "--to", "png"]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stderr).contains(&s(&notes)));
    assert!(String::from_utf8_lossy(&failed.stdout).contains("a - converted 1.png"));
    // --max 0 is a usage error.
    let usage = env.run(&["image", "convert", &s(&png), "--to", "png", "--max", "0"]);
    assert_eq!(usage.status.code(), Some(2));
}

#[test]
fn video_convert_refuses_options_the_format_ignores() {
    let env = env();
    let clip = env.files.path().join("clip.mp4");
    std::fs::write(&clip, b"not checked: refused first").unwrap();
    for args in [
        &["--to", "mp3", "--crop", "square"][..],
        &["--to", "mkv", "--even-volume"],
        &["--to", "m4a", "--mute"],
        &["--to", "mkv", "--turn", "right"],
        &["--to", "png", "--size", "480"],
        &["--to", "png", "--end", "2"],
        &["--to", "mp4", "--start", "5", "--end", "2"],
        &["--to", "mp4", "--start", "soon"],
        &["--to", "mp4", "--mute", "--even-volume"],
    ] {
        let mut all = vec!["video", "convert"];
        let path = s(&clip);
        all.push(&path);
        all.extend_from_slice(args);
        let out = env.run(&all);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(!out.stderr.is_empty(), "{args:?}");
    }
    let mut left: Vec<_> = std::fs::read_dir(env.files.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["clip.mp4", "docs", "notes.txt"]);
}

#[test]
fn video_convert_writes_beside_each_file() {
    let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
        eprintln!("skipped: ffmpeg is not installed");
        return;
    };
    let env = env();
    let dir = env.files.path();
    let clip = dir.join("clip.mkv");
    let status = Command::new(ffmpeg)
        .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=duration=1:size=1280x720:rate=25")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
        .args(["-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg could not make the test clip");
    let m4a = dir.join("clip.m4a");
    let text = env.ok(&["video", "convert", &s(&clip), "--to", "m4a"]);
    assert_eq!(text.trim(), format!("Wrote {}", m4a.display()));
    assert!(std::fs::metadata(&m4a).unwrap().len() > 0);
    // A file that is not media fails and is named; the clip after it still converts.
    let notes = dir.join("notes.txt");
    let mp4 = dir.join("clip.mp4");
    let out = env.run(&[
        "video",
        "convert",
        &s(&notes),
        &s(&clip),
        "--to",
        "mp4",
        "--size",
        "480",
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("Wrote {}", mp4.display())
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains(&s(&notes)));
    assert!(std::fs::metadata(&mp4).unwrap().len() > 0);
}

#[test]
fn video_join_refuses_a_missing_file() {
    let env = env();
    let notes = env.files.path().join("notes.txt");
    let gone = env.files.path().join("gone.mp4");
    let out = env.run(&["video", "join", &s(&notes), &s(&gone)]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("{}: not a file", gone.display())),
        "{err}"
    );
    // A folder is not a file either.
    let docs = env.files.path().join("docs");
    let out = env.run(&["video", "join", &s(&docs), &s(&notes)]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn video_join_writes_beside_the_first_file() {
    let (Some(ffmpeg), Some(_)) = (
        keel_core::find_tool("ffmpeg"),
        keel_core::find_tool("ffprobe"),
    ) else {
        eprintln!("skipped: ffmpeg or ffprobe is not installed");
        return;
    };
    let env = env();
    let dir = env.files.path();
    let (a, b) = (dir.join("a.mp4"), dir.join("b.mp4"));
    for clip in [&a, &b] {
        let status = Command::new(&ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=1:size=64x48:rate=10")
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .args(["-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(clip)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the test clip");
    }
    for name in ["a - joined.mp4", "a - joined 2.mp4"] {
        let joined = dir.join(name);
        let text = env.ok(&["video", "join", &s(&a), &s(&b)]);
        assert_eq!(text.trim(), format!("Wrote {}", joined.display()));
        assert!(std::fs::metadata(&joined).unwrap().len() > 0);
    }
}
