//! Integration tests for the headless local-reader CLI.
//!
//! Every test runs the built binary in an ISOLATED temporary repository
//! created with `git init` + `git commit` fixtures (tempfile + the Git CLI,
//! which is test-only) — never in the development checkout.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// An isolated temporary Git repository fixture.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().to_path_buf();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        Self { _temp: temp, root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(path, bytes).expect("write fixture file");
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }

    /// Stage everything and commit, returning the new commit OID.
    fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }
}

// The Git CLI is used only for fixture setup. CI has Git installed, and these
// test-only processes are not part of the shipped binary.
fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run fixture Git command");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("fixture Git output is UTF-8")
        .trim()
        .to_owned()
}

/// Run the built callpane binary in `dir` with `args`.
fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_callpane"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("callpane should run")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Parse the JSON output of a command.
fn json(output: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(output)).expect("JSON output parses")
}

/// Extract the `entries: N` statistic from a text summary.
fn text_entry_count(stdout: &str) -> u64 {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("entries: "))
        .and_then(|count| count.parse::<u64>().ok())
        .expect("text summary carries an 'entries: N' line")
}

/// A dirty local fixture: HEAD with a.rs and b.rs committed; then a staged
/// edit of a.rs, an unstaged edit of b.rs, and one untracked file. The local
/// manifest (include_untracked) must report exactly 3 entries.
fn dirty_local_fixture() -> (Fixture, String) {
    let fixture = Fixture::new();
    fixture.write("a.rs", b"fn a() { 1 }\n");
    fixture.write("b.rs", b"fn b() { 1 }\n");
    let head = fixture.commit_all("base");
    fixture.write("a.rs", b"fn a() { 2 }\n");
    fixture.git(&["add", "a.rs"]);
    fixture.write("b.rs", b"fn b() { 2 }\n");
    fixture.write("untracked.txt", b"new\n");
    (fixture, head)
}

#[test]
fn bare_invocation_on_dirty_local_repo_prints_summary() {
    let (fixture, head) = dirty_local_fixture();

    let output = cli(fixture.root(), &[]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.contains("target: local changes (+untracked)"),
        "out: {out}"
    );
    assert!(out.contains(&format!("base: {head}")), "out: {out}");
    assert!(out.contains("entries: 3"), "out: {out}");
    assert!(out.contains("modified a.rs"), "out: {out}");
    assert!(out.contains("modified b.rs"), "out: {out}");
    assert!(out.contains("added untracked.txt"), "out: {out}");

    // `list` with default text format prints exactly the same summary.
    let list = cli(fixture.root(), &["list"]);
    assert_eq!(list.status.code(), Some(0), "stderr: {}", stderr(&list));
    assert_eq!(stdout(&list), out);
}

#[test]
fn range_shorthand_prints_the_range_manifest_summary() {
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn base() {}\n");
    let a = fixture.commit_all("first");
    fixture.write("new.rs", b"fn new() {}\n");
    fixture.write("base.rs", b"fn base() { 1 }\n");
    let b = fixture.commit_all("second");

    let spec = format!("{a}..{b}");
    let output = cli(fixture.root(), &[&spec]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains(&format!("target: {spec}")), "out: {out}");
    assert!(out.contains(&format!("from: {a}")), "out: {out}");
    assert!(out.contains(&format!("to: {b}")), "out: {out}");
    assert!(out.contains("entries: 2"), "out: {out}");
    assert!(out.contains("added new.rs"), "out: {out}");
    assert!(out.contains("modified base.rs"), "out: {out}");

    // `list --range A..B` selects the same range target.
    let list = cli(fixture.root(), &["list", "--range", &spec]);
    assert_eq!(list.status.code(), Some(0), "stderr: {}", stderr(&list));
    assert_eq!(stdout(&list), out);
}

#[test]
fn single_revision_means_head_dotdot_revision() {
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn base() {}\n");
    let a = fixture.commit_all("first");
    fixture.write("new.rs", b"fn new() {}\n");
    let b = fixture.commit_all("second");

    // HEAD is b, so `callpane <a>` means HEAD..a = b..a: new.rs is deleted.
    let output = cli(fixture.root(), &[&a]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains(&format!("from: {b}")), "out: {out}");
    assert!(out.contains(&format!("to: {a}")), "out: {out}");
    assert!(out.contains("entries: 1"), "out: {out}");
    assert!(out.contains("deleted new.rs"), "out: {out}");
}

#[test]
fn empty_range_endpoints_exit_two_with_usage() {
    let fixture = Fixture::new();
    fixture.write("f.rs", b"fn f() {}\n");
    let a = fixture.commit_all("base");
    fixture.write("g.rs", b"fn g() {}\n");
    let b = fixture.commit_all("second");

    for spec in [format!("..{b}"), format!("{a}.."), "..".to_owned()] {
        let output = cli(fixture.root(), &[&spec]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "spec {spec} should exit 2, stderr: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("Usage: callpane"),
            "spec {spec} should print usage, stderr: {}",
            stderr(&output)
        );
    }
}

#[test]
fn three_dot_range_is_explicitly_rejected_with_exit_two() {
    let fixture = Fixture::new();
    fixture.write("f.rs", b"fn f() {}\n");
    let a = fixture.commit_all("base");
    fixture.write("g.rs", b"fn g() {}\n");
    let b = fixture.commit_all("second");

    let spec = format!("{a}...{b}");
    let output = cli(fixture.root(), &[&spec]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("three-dot"),
        "stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("Usage: callpane"));
}

#[test]
fn base_flag_diffs_local_changes_against_an_explicit_base() {
    // c1: a.rs = "1". c2 (HEAD): a.rs unchanged, b.rs added. Then a.rs is
    // edited in the worktree and one untracked file appears.
    //
    // Against HEAD the manifest holds a.rs (worktree edit) plus the untracked
    // file. Against c1 it must also hold b.rs, because c1 does not have it.
    let fixture = Fixture::new();
    fixture.write("a.rs", b"fn a() { 1 }\n");
    let c1 = fixture.commit_all("first");
    fixture.write("b.rs", b"fn b() { 1 }\n");
    fixture.commit_all("second");
    fixture.write("a.rs", b"fn a() { 2 }\n");
    fixture.write("untracked.rs", b"fn u() {}\n");

    let default = cli(fixture.root(), &["list", "--format", "json"]);
    assert_eq!(
        default.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&default)
    );
    let default_value = json(&default);
    assert_eq!(default_value["entries"].as_array().map(Vec::len), Some(2));

    let based = cli(fixture.root(), &["list", "--base", &c1, "--format", "json"]);
    assert_eq!(based.status.code(), Some(0), "stderr: {}", stderr(&based));
    let based_value = json(&based);
    assert_eq!(
        based_value["base"].as_str(),
        Some(c1.as_str()),
        "the manifest must be built against the base the flag names"
    );
    assert_eq!(based_value["entries"].as_array().map(Vec::len), Some(3));
    let paths: Vec<&str> = based_value["entries"]
        .as_array()
        .expect("entries is an array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("path is a string"))
        .collect();
    assert!(paths.contains(&"b.rs"), "paths: {paths:?}");
    assert!(paths.contains(&"a.rs"), "paths: {paths:?}");
    assert!(paths.contains(&"untracked.rs"), "paths: {paths:?}");
}

#[test]
fn no_untracked_flag_hides_untracked_files() {
    let (fixture, _head) = dirty_local_fixture();

    let default = cli(fixture.root(), &["list"]);
    assert_eq!(text_entry_count(&stdout(&default)), 3);

    let without_untracked = cli(fixture.root(), &["list", "--no-untracked"]);
    assert_eq!(
        without_untracked.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&without_untracked)
    );
    let out = stdout(&without_untracked);
    assert_eq!(text_entry_count(&out), 2, "out: {out}");
    assert!(!out.contains("untracked.txt"), "out: {out}");
    assert!(out.contains("modified a.rs"), "out: {out}");
    assert!(out.contains("modified b.rs"), "out: {out}");
    // The label names the reduced target, so it can never be mistaken for the
    // default one that includes untracked files.
    assert!(out.contains("target: local changes\n"), "out: {out}");
    assert!(!out.contains("(+untracked)"), "out: {out}");
}

#[test]
fn local_only_flags_are_rejected_for_doctor_and_range_targets() {
    let fixture = Fixture::new();
    fixture.write("f.rs", b"fn f() {}\n");
    let a = fixture.commit_all("first");
    fixture.write("g.rs", b"fn g() {}\n");
    let b = fixture.commit_all("second");
    let range = format!("{a}..{b}");

    for list in [
        vec!["doctor", "--base", "HEAD"],
        vec!["doctor", "--no-untracked"],
        vec!["--base", "HEAD", &range],
        vec!["--no-untracked", &range],
        vec!["list", "--base", "HEAD", "--range", &range],
        vec!["--base"],
        vec!["--base", "HEAD", "--base", "main"],
        vec!["--no-untracked", "--no-untracked"],
    ] {
        let output = cli(fixture.root(), &list);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{list:?} should exit 2, stderr: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("Usage: callpane"),
            "{list:?} should print usage, stderr: {}",
            stderr(&output)
        );
    }
}

#[test]
fn invalid_flags_exit_two_with_usage() {
    let fixture = Fixture::new();
    fixture.write("f.rs", b"fn f() {}\n");
    let a = fixture.commit_all("base");
    fixture.write("g.rs", b"fn g() {}\n");
    let b = fixture.commit_all("second");
    let range = format!("{a}..{b}");

    // `--range` for doctor is rejected.
    let output = cli(fixture.root(), &["doctor", "--range", &range]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("Usage: callpane"));

    // `--metrics-file` is desktop-only and rejected for every text command.
    for command in ["list", "print", "doctor"] {
        let output = cli(fixture.root(), &[command, "--metrics-file", "metrics.json"]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{command} --metrics-file should exit 2, stderr: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("--metrics-file"),
            "stderr: {}",
            stderr(&output)
        );
    }

    // `--format json` for a bare launch (no subcommand) is rejected.
    let output = cli(fixture.root(), &["--format", "json"]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("Usage: callpane"));

    // Any other unrecognized argument is a usage error.
    let output = cli(fixture.root(), &["--definitely-not-a-flag"]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("Usage: callpane"));
}

#[test]
fn doctor_reports_repository_detection_without_range() {
    let fixture = Fixture::new();
    fixture.write("f.rs", b"fn f() {}\n");
    let head = fixture.commit_all("base");

    let output = cli(fixture.root(), &["doctor"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("repository: "), "out: {out}");
    assert!(out.contains("git dir: "), "out: {out}");
    assert!(out.contains(".git"), "out: {out}");
    assert!(out.contains(&format!("head: {head}")), "out: {out}");
    assert!(out.contains("gh: "), "out: {out}");

    // JSON format reports the same facts.
    let output = cli(fixture.root(), &["doctor", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let value: serde_json::Value =
        serde_json::from_str(&stdout(&output)).expect("doctor --format json prints valid JSON");
    assert_eq!(value["head"], head);
    assert!(
        value["repository"]["path"]
            .as_str()
            .is_some_and(|p| !p.is_empty())
    );
    assert!(
        value["repository"]["gitDir"]
            .as_str()
            .is_some_and(|p| p.contains(".git"))
    );
    assert!(value["gh"]["found"].is_boolean());
}

#[test]
fn pr_mode_is_an_explicit_unimplemented_error() {
    let fixture = Fixture::new();
    fixture.write("f.rs", b"fn f() {}\n");
    fixture.commit_all("base");

    let output = cli(fixture.root(), &["pr", "7"]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("pr mode is not implemented yet (planned slice S6b)"),
        "stderr: {}",
        stderr(&output)
    );
}

#[test]
fn outside_a_repository_exits_one_with_a_typed_error() {
    // A plain temporary directory is not a Git repository (never the
    // development checkout).
    let temp = tempfile::tempdir().expect("create non-repository directory");

    let output = cli(temp.path(), &[]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("no Git repository found"),
        "stderr: {}",
        stderr(&output)
    );

    let output = cli(temp.path(), &["doctor"]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("no Git repository found"));
}

#[test]
fn json_and_text_entry_counts_agree_for_the_same_fixture() {
    let (fixture, _head) = dirty_local_fixture();

    let text = cli(fixture.root(), &[]);
    assert_eq!(text.status.code(), Some(0), "stderr: {}", stderr(&text));
    let count = text_entry_count(&stdout(&text));
    assert_eq!(count, 3);

    let json = cli(fixture.root(), &["list", "--format", "json"]);
    assert_eq!(json.status.code(), Some(0), "stderr: {}", stderr(&json));
    let value: serde_json::Value =
        serde_json::from_str(&stdout(&json)).expect("list --format json prints valid JSON");
    assert_eq!(value["entryCount"], 3);
    let entries = value["entries"].as_array().expect("entries is an array");
    assert_eq!(entries.len(), 3);
    assert_eq!(u64::try_from(entries.len()).expect("small count"), count);

    // `print` is an alias of `list` and prints byte-identical JSON.
    let print = cli(fixture.root(), &["print", "--format", "json"]);
    assert_eq!(print.status.code(), Some(0), "stderr: {}", stderr(&print));
    assert_eq!(stdout(&print), stdout(&json));

    // Per-entry shape: path (lossy display string), camelCase status, lowercase
    // language, binary flag, and the local-only staged/worktree statuses.
    let by_path = |path: &str| {
        entries
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap_or_else(|| panic!("entry {path} present"))
    };
    let a = by_path("a.rs");
    assert_eq!(a["status"], "modified");
    assert_eq!(a["stagedStatus"], "modified");
    assert_eq!(a["language"], "rust");
    assert_eq!(a["binary"], false);
    let b = by_path("b.rs");
    assert_eq!(b["status"], "modified");
    assert_eq!(b["worktreeStatus"], "modified");
    assert!(b.get("stagedStatus").is_none());
    let untracked = by_path("untracked.txt");
    assert_eq!(untracked["status"], "added");
    assert_eq!(untracked["worktreeStatus"], "added");
    assert_eq!(untracked["language"], "unknown");

    // Range JSON carries from/to and no local-only status fields.
    let fixture2 = Fixture::new();
    fixture2.write("base.rs", b"fn base() {}\n");
    let a = fixture2.commit_all("first");
    fixture2.write("new.rs", b"fn new() {}\n");
    let b = fixture2.commit_all("second");
    let range = cli(
        fixture2.root(),
        &["list", "--format", "json", "--range", &format!("{a}..{b}")],
    );
    assert_eq!(range.status.code(), Some(0), "stderr: {}", stderr(&range));
    let value: serde_json::Value =
        serde_json::from_str(&stdout(&range)).expect("range JSON parses");
    assert_eq!(value["from"], a);
    assert_eq!(value["to"], b);
    assert_eq!(value["entryCount"], 1);
    assert_eq!(value["entries"][0]["path"], "new.rs");
    assert_eq!(value["entries"][0]["status"], "added");
    assert!(value["entries"][0].get("stagedStatus").is_none());
    assert!(value["entries"][0].get("worktreeStatus").is_none());
    assert!(value.get("base").is_none());
    // The same range in text form agrees on the entry count.
    let range_text = cli(fixture2.root(), &[&format!("{a}..{b}")]);
    assert_eq!(range_text.status.code(), Some(0));
    assert_eq!(text_entry_count(&stdout(&range_text)), 1);
}

#[test]
fn version_and_help_keep_working() {
    let temp = tempfile::tempdir().expect("create scratch directory");
    let output = cli(temp.path(), &["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout(&output).starts_with("callpane 0.1.0"));
    let output = cli(temp.path(), &["--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout(&output).contains("Usage: callpane"));
}

#[test]
fn manifest_text_and_json_carry_notices_and_path_identity_fields() {
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn base() {}\n");
    fixture.commit_all("base");
    // A worktree file over the 4 MB content-hash budget makes fd-git record a
    // manifest notice instead of silently dropping the hash.
    let oversized = vec![b'x'; 4 * 1024 * 1024 + 1];
    fixture.write("big.txt", &oversized);

    let text_out = cli(fixture.root(), &["list"]);
    assert_eq!(
        text_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&text_out)
    );
    let text = stdout(&text_out);
    assert!(
        text.contains("notices:\n  [manifest] warning: "),
        "the manifest text must render recorded notices: {text}"
    );
    assert!(
        text.contains("big.txt exceeds the 4194304 byte budget"),
        "the notice must name the oversized file: {text}"
    );
    assert!(
        text.contains("added big.txt\n  pathHex: 6269672e747874 pathIsLossy: false\n"),
        "each text entry carries its exact hex path and lossiness: {text}"
    );

    let json_out = cli(fixture.root(), &["list", "--format", "json"]);
    assert_eq!(
        json_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&json_out)
    );
    let doc = json(&json_out);
    let entry = doc["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .find(|entry| entry["path"] == "big.txt")
        .expect("the oversized untracked file is listed");
    assert_eq!(entry["pathHex"], "6269672e747874");
    assert_eq!(entry["pathIsLossy"], false);
    let notices = doc["notices"].as_array().expect("notices array");
    assert!(
        notices.iter().any(|notice| {
            notice["level"] == "warning"
                && notice["message"].as_str().is_some_and(|message| {
                    message.contains("big.txt exceeds the 4194304 byte budget")
                })
        }),
        "the same manifest notice is present in JSON: {doc}"
    );
}

#[test]
fn a_closed_stdout_pipe_is_a_reported_error_not_a_panic() {
    let fixture = Fixture::new();
    fixture.write("base.txt", b"base\n");
    fixture.commit_all("base");
    // Enough entries that the document exceeds any pipe buffer: the child
    // cannot finish writing into the pipe before the read end is dropped.
    for index in 0..1000 {
        fixture.write(&format!("f{index:04}.txt"), b"x\n");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_callpane"))
        .current_dir(fixture.root())
        .args(["list", "--format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn callpane");
    // Close the read end immediately: stdout now fails with a broken pipe.
    drop(child.stdout.take());
    let output = child.wait_with_output().expect("wait for callpane");
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code(),
        Some(1),
        "a broken stdout pipe is a normal CLI error, not a panic: stderr={err}"
    );
    assert!(
        err.contains("writing output failed") || err.contains("flushing output failed"),
        "the failure must be reported as a typed write error: {err}"
    );
    assert!(
        !err.contains("panicked"),
        "the CLI must never panic on a closed stdout: {err}"
    );
}
