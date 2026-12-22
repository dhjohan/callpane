//! Integration tests for `callpane flow`: the headless flow command against
//! isolated temporary repositories (the Git CLI is test-only fixture setup,
//! never in the shipped binary).
//!
//! The contract pinned here is ADR 0009's wire contract: numeric
//! `schemaVersion` 1, structured `target`, pinned hex OIDs, the path triple
//! (`path`/`pathHex`/`pathIsLossy`), analyzed sides with projection evidence
//! and skipped sides with only outcome + suppression, manifest-first notices,
//! CLI-computed counts, text/JSON agreement on every count, exit 0 on success
//! (including skipped/partial sides), exit 1 with empty stdout on failure, and
//! exit 2 on usage errors.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

    /// Stage everything and commit, returning the new commit OID.
    fn commit_all(&self, message: &str) -> String {
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-q", "-m", message]);
        git(&self.root, &["rev-parse", "HEAD"])
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }
}

// The Git CLI is used only for fixture setup. CI has Git installed, and these
// test-only processes are not part of the shipped library.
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

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(output)).expect("flow --format json must emit valid JSON")
}

/// A repo with one committed TS file (g called by f) modified in the worktree
/// plus one untracked added file: the manifest has a modified entry
/// (`main.ts`) and an added entry (`added.ts`).
fn modified_ts_fixture() -> (Fixture, String) {
    let fixture = Fixture::new();
    fixture.write(
        "main.ts",
        b"export function g() { return 1; }\nexport function f() { g(); }\n",
    );
    let base = fixture.commit_all("c1");
    fixture.write(
        "main.ts",
        b"export function g() { return 2; }\nexport function f() { g(); }\n",
    );
    fixture.write("added.ts", b"export const n = 1;\n");
    (fixture, base)
}

#[test]
fn flow_text_matches_the_golden_for_a_local_read() {
    let (fixture, base) = modified_ts_fixture();
    let output = cli(fixture.root(), &["flow"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let lines: Vec<String> = vec![
        "schemaVersion: 1".to_owned(),
        "target: local changes (+untracked)".to_owned(),
        format!("base: {base}"),
        "counts: fileCount=2 analyzedSides=4 presentSides=3 skippedSides=0 partialSides=0 changedCount=5 impactedCount=2 boundaryCount=0 noticeCount=0".to_owned(),
        "notices: none".to_owned(),
        "file: added.ts (added, typescript)".to_owned(),
        "  pathHex: 61646465642e7473 pathIsLossy: false".to_owned(),
        "  old:".to_owned(),
        "    outcome: analyzed".to_owned(),
        "    present: false".to_owned(),
        "    parseStatus: clean".to_owned(),
        "    nodes:".to_owned(),
        "    changed: none".to_owned(),
        "    impacted: none".to_owned(),
        "    boundaries: none".to_owned(),
        "  new:".to_owned(),
        "    outcome: analyzed".to_owned(),
        "    present: true".to_owned(),
        "    parseStatus: clean".to_owned(),
        "    nodes:".to_owned(),
        "      #0 new module <unknown> 0..20 ordinal=0 partial=false name=<module> callee=<unknown>".to_owned(),
        "    changed: #0".to_owned(),
        "    impacted: none".to_owned(),
        "    boundaries: none".to_owned(),
        "file: main.ts (modified, typescript)".to_owned(),
        "  pathHex: 6d61696e2e7473 pathIsLossy: false".to_owned(),
        "  old:".to_owned(),
        "    outcome: analyzed".to_owned(),
        "    present: true".to_owned(),
        "    parseStatus: clean".to_owned(),
        "    nodes:".to_owned(),
        "      #0 old module <unknown> 0..63 ordinal=0 partial=false name=<module> callee=<unknown>".to_owned(),
        "      #1 old callable function 7..33 ordinal=0 partial=false name=g callee=<unknown>".to_owned(),
        "      #2 old callable function 41..62 ordinal=0 partial=false name=f callee=<unknown>".to_owned(),
        "      #3 old call direct 56..59 ordinal=0 partial=false name=<unknown> callee=g".to_owned(),
        "    changed: #0 #1".to_owned(),
        "    impacted: #2 via [#3 #1]".to_owned(),
        "    boundaries: none".to_owned(),
        "  new:".to_owned(),
        "    outcome: analyzed".to_owned(),
        "    present: true".to_owned(),
        "    parseStatus: clean".to_owned(),
        "    nodes:".to_owned(),
        "      #0 new module <unknown> 0..63 ordinal=0 partial=false name=<module> callee=<unknown>".to_owned(),
        "      #1 new callable function 7..33 ordinal=0 partial=false name=g callee=<unknown>".to_owned(),
        "      #2 new callable function 41..62 ordinal=0 partial=false name=f callee=<unknown>".to_owned(),
        "      #3 new call direct 56..59 ordinal=0 partial=false name=<unknown> callee=g".to_owned(),
        "    changed: #0 #1".to_owned(),
        "    impacted: #2 via [#3 #1]".to_owned(),
        "    boundaries: none".to_owned(),
    ];
    let expected = lines.join("\n") + "\n";
    assert_eq!(stdout(&output), expected);
}

#[test]
fn flow_json_carries_the_wire_contract() {
    let (fixture, base) = modified_ts_fixture();
    let output = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let doc = json(&output);

    assert_eq!(doc["schemaVersion"], 1, "schemaVersion is numeric 1");
    assert_eq!(doc["target"]["kind"], "local");
    assert_eq!(doc["target"]["baseCommit"], serde_json::Value::Null);
    assert_eq!(doc["target"]["includeUntracked"], true);
    assert!(
        doc.get("generation").is_none(),
        "generation is not serialized"
    );
    assert_eq!(doc["base"], base, "base is the pinned OID, hex");
    assert!(doc.get("from").is_none() && doc.get("to").is_none());

    let files = doc["files"].as_array().expect("files array");
    assert_eq!(files.len(), 2);
    let added = &files[0];
    assert_eq!(added["path"], "added.ts");
    assert_eq!(added["pathHex"], "61646465642e7473");
    assert_eq!(added["pathIsLossy"], false);
    assert!(
        added.get("oldPath").is_none(),
        "no rename -> no oldPath triple"
    );
    // An absent side is analyzed with present=false, never skipped.
    assert_eq!(added["old"]["outcome"], "analyzed");
    assert_eq!(added["old"]["present"], false);
    assert_eq!(added["old"]["nodes"], serde_json::json!([]));
    let main = &files[1];
    assert_eq!(main["path"], "main.ts");
    assert_eq!(main["pathHex"], "6d61696e2e7473");
    assert_eq!(main["status"], "modified");
    assert_eq!(
        main["old"].as_object().map(|map| map.len()),
        Some(7),
        "an analyzed side carries exactly outcome/present/parseStatus/changed/impacted/boundaries/nodes"
    );
    assert_eq!(main["old"]["changed"], serde_json::json!([0, 1]));
    assert_eq!(main["old"]["impacted"][0]["callable"], 2);
    assert_eq!(main["old"]["impacted"][0]["via"], serde_json::json!([3, 1]));
    // Node fields are always present; inapplicable ones are explicit nulls.
    let module = &main["old"]["nodes"][0];
    assert_eq!(module["kind"], "module");
    assert_eq!(
        module.as_object().map(|map| map.len()),
        Some(13),
        "a node carries exactly the thirteen wire fields"
    );
    assert!(
        module.get("name").is_some_and(|v| v.is_null()),
        "name key present, null"
    );
    assert!(module.get("callee").is_some_and(|v| v.is_null()));
    assert!(module.get("callableKind").is_some_and(|v| v.is_null()));
    assert!(
        module.get("callKind").is_some_and(|v| v.is_null()),
        "callKind key present, null"
    );
    let call = &main["old"]["nodes"][3];
    assert_eq!(call["kind"], "call");
    assert_eq!(call["callKind"], "direct");
    assert_eq!(call["callee"], "g");
    assert!(call.get("callableKind").is_some_and(|v| v.is_null()));
    assert!(
        call.get("name").is_some_and(|v| v.is_null()),
        "name key present, null on calls"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["fileCount"], 2);
    assert_eq!(counts["analyzedSides"], 4);
    assert_eq!(counts["presentSides"], 3);
    assert_eq!(counts["skippedSides"], 0);
    assert_eq!(counts["partialSides"], 0);
    assert_eq!(counts["changedCount"], 5);
    assert_eq!(counts["impactedCount"], 2);
    assert_eq!(counts["boundaryCount"], 0);
    assert_eq!(counts["noticeCount"], 0);
    assert_eq!(doc["notices"], serde_json::json!([]));
}

#[test]
fn flow_text_and_json_agree_on_every_count() {
    let (fixture, _base) = modified_ts_fixture();
    let text = cli(fixture.root(), &["flow"]);
    let json_out = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(text.status.code(), Some(0));
    assert_eq!(json_out.status.code(), Some(0));
    let doc = json(&json_out);
    let text = stdout(&text);
    for (json_key, text_fragment) in [
        ("fileCount", "fileCount="),
        ("analyzedSides", "analyzedSides="),
        ("presentSides", "presentSides="),
        ("skippedSides", "skippedSides="),
        ("partialSides", "partialSides="),
        ("changedCount", "changedCount="),
        ("impactedCount", "impactedCount="),
        ("boundaryCount", "boundaryCount="),
        ("noticeCount", "noticeCount="),
    ] {
        let value = doc["counts"][json_key].as_u64().expect("count is a number");
        // Bound the match so the value 3 cannot false-match a count of 30:
        // every count on the text line is followed by a space or the line end.
        assert!(
            text.contains(&format!("{text_fragment}{value} "))
                || text.contains(&format!("{text_fragment}{value}\n")),
            "text must agree with JSON on {json_key}={value}: {text}"
        );
    }
}

#[test]
fn flow_is_deterministic_for_text_and_json() {
    let (fixture, _base) = modified_ts_fixture();
    for args in [&["flow"][..], &["flow", "--format", "json"][..]] {
        let first = cli(fixture.root(), args);
        let second = cli(fixture.root(), args);
        assert_eq!(
            stdout(&first),
            stdout(&second),
            "args {args:?} must be byte-identical"
        );
        assert_eq!(first.status.code(), second.status.code());
    }
}

#[test]
fn a_binary_file_is_skipped_with_its_reason_in_both_formats() {
    let fixture = Fixture::new();
    fixture.write("keep.ts", b"export const k = 1;\n");
    fixture.commit_all("c1");
    let mut binary = b"PK\x03\x04".to_vec();
    binary.extend([0u8; 64]);
    fixture.write("blob.ts", &binary);

    let json_out = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(
        json_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&json_out)
    );
    let doc = json(&json_out);
    let blob = doc["files"]
        .as_array()
        .expect("files array")
        .iter()
        .find(|file| file["path"] == "blob.ts")
        .expect("the binary file must be listed");
    for side in ["old", "new"] {
        let value = &blob[side];
        assert_eq!(value["outcome"], "skipped");
        assert_eq!(value["suppression"], "binary");
        assert_eq!(
            value.as_object().map(|map| map.len()),
            Some(2),
            "a skipped side serializes ONLY outcome and suppression: {value:?}"
        );
    }
    assert_eq!(doc["counts"]["skippedSides"], 2);
    assert!(
        doc["counts"]["noticeCount"].as_u64().expect("count") >= 1,
        "a binary skip is a visible notice, never silence: {doc:?}"
    );

    let text_out = cli(fixture.root(), &["flow"]);
    assert_eq!(text_out.status.code(), Some(0));
    let text = stdout(&text_out);
    assert!(
        text.contains("outcome: skipped (binary)"),
        "text must name the suppression: {text}"
    );
}

#[test]
fn a_partially_parsed_file_reports_partial_status_and_counts_it() {
    let fixture = Fixture::new();
    fixture.write("broken.ts", b"export const x = 1;\n");
    fixture.commit_all("c1");
    fixture.write("broken.ts", b"export const x = ;\n");

    let output = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let doc = json(&output);
    let broken = doc["files"]
        .as_array()
        .expect("files array")
        .iter()
        .find(|file| file["path"] == "broken.ts")
        .expect("the broken file must be listed");
    assert_eq!(broken["new"]["outcome"], "analyzed");
    assert_eq!(broken["new"]["parseStatus"], "partialParse");
    assert_eq!(doc["counts"]["partialSides"], 1);
    let notices = doc["notices"].as_array().expect("notices array");
    let partial_warnings: Vec<&serde_json::Value> = notices
        .iter()
        .filter(|notice| {
            notice["source"] == "flow"
                && notice["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("parsed partially"))
        })
        .collect();
    assert_eq!(
        partial_warnings.len(),
        1,
        "exactly one warning per partially parsed analyzed side: {notices:?}"
    );
}

#[test]
fn a_rename_carries_the_old_path_triple() {
    let fixture = Fixture::new();
    fixture.write("gone.ts", b"export const n = 1;\n");
    fixture.commit_all("c1");
    fixture.git(&["mv", "gone.ts", "moved.ts"]);

    let output = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let doc = json(&output);
    let renamed = doc["files"]
        .as_array()
        .expect("files array")
        .iter()
        .find(|file| file["path"] == "moved.ts")
        .expect("the renamed file must be listed");
    assert_eq!(renamed["status"], "renamed");
    assert_eq!(renamed["oldPath"], "gone.ts");
    assert_eq!(renamed["oldPathHex"], "676f6e652e7473");
    assert_eq!(renamed["oldPathIsLossy"], false);

    let text = stdout(&cli(fixture.root(), &["flow"]));
    assert!(
        text.contains("oldPath: gone.ts"),
        "text must show the rename source: {text}"
    );
}

#[test]
fn a_range_read_pins_oid_endpoints_not_revision_names() {
    let fixture = Fixture::new();
    fixture.write("main.ts", b"export const a = 1;\n");
    let c1 = fixture.commit_all("c1");
    fixture.write("main.ts", b"export const a = 2;\n");
    let c2 = fixture.commit_all("c2");

    let spec = format!("{c1}..HEAD");
    let output = cli(fixture.root(), &["flow", "--format", "json", &spec]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let doc = json(&output);
    assert_eq!(doc["target"]["kind"], "range");
    assert_eq!(doc["from"], c1, "from is the pinned OID, not the revspec");
    assert_eq!(doc["to"], c2, "to is the pinned OID, not HEAD");
    assert!(doc.get("base").is_none());
}

#[test]
fn an_unresolvable_endpoint_exits_1_with_empty_stdout() {
    let fixture = Fixture::new();
    fixture.write("f.ts", b"v1\n");
    fixture.commit_all("c1");

    let output = cli(fixture.root(), &["flow", "definitely-not-a-revision..HEAD"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        "",
        "the primary error path emits no stdout"
    );
    assert!(
        stderr(&output).contains("could not open the session"),
        "stderr must name the open failure: {}",
        stderr(&output)
    );
}

#[test]
fn an_impact_budget_exhaustion_exits_1_with_empty_stdout() {
    let fixture = Fixture::new();
    fixture.write("main.ts", b"const f = 1;\n");
    fixture.commit_all("c1");
    // The S9b budget fixture shape: 2000 nested arrow functions, far past
    // MAX_IMPACT_VISITS in a ~12 KB file.
    let src = format!("const f = {}1;\n", "() => ".repeat(2000));
    fixture.write("main.ts", src.as_bytes());

    let output = cli(fixture.root(), &["flow"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        "",
        "the primary error path emits no stdout"
    );
    assert!(
        stderr(&output).contains("MAX_IMPACT_VISITS"),
        "stderr must carry the flow failure reason: {}",
        stderr(&output)
    );
}

#[test]
fn flow_usage_errors_exit_2() {
    let fixture = Fixture::new();
    fixture.write("f.ts", b"v1\n");
    fixture.commit_all("c1");
    for args in [
        &["flow", "--format", "yaml"][..],
        &["flow", "--range"][..],
        &["flow", "--base"][..],
        &["flow", "a..b..c"][..],
    ] {
        let output = cli(fixture.root(), args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {args:?}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "usage errors emit no stdout: {args:?}");
        assert!(
            !stderr(&output).is_empty(),
            "usage errors explain themselves on stderr: {args:?}"
        );
    }
}

#[test]
fn the_cli_never_constructs_a_manifest_itself() {
    // The flow path must go through the engine's headless driver; neither it
    // nor the manifest path may build a manifest in the CLI (no second
    // analysis path). Builder calls are `.local_manifest(` / `.range_manifest(`
    // anywhere under bin/callpane/src.
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut combined = String::new();
    let mut stack = vec![src];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("read CLI sources") {
            let path = entry.expect("source dir entry").path();
            if path.is_dir() {
                // Recurse: a builder call hidden in a subdirectory must fail
                // this guardrail just like one at the top level.
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                combined.push_str(&fs::read_to_string(&path).expect("read CLI source"));
            }
        }
    }
    for forbidden in [".local_manifest(", ".range_manifest("] {
        assert!(
            !combined.contains(forbidden),
            "the CLI must not build manifests itself (found {forbidden}); it goes through the engine"
        );
    }
    assert!(
        combined.contains("analyze_flow_headless"),
        "the flow command must use the engine headless driver"
    );
}

#[test]
fn flow_json_carries_cross_file_evidence_at_schema_version_1() {
    // b.ts changes (g's body); a.ts changes only its module-level tag, so
    // f is impacted through a cross-file PossibleCall. The wire shape is
    // unchanged (schemaVersion 1, same fields); the dependency node simply
    // carries its own path.
    let fixture = Fixture::new();
    fixture.write(
        "a.ts",
        b"import { g } from \"./b\";\nexport function f() { g(); }\nexport const tag = 1;\n",
    );
    fixture.write("b.ts", b"export function g() { return 1; }\n");
    fixture.commit_all("c1");
    fixture.write("b.ts", b"export function g() { return 2; }\n");
    fixture.write(
        "a.ts",
        b"import { g } from \"./b\";\nexport function f() { g(); }\nexport const tag = 2;\n",
    );

    let output = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let doc = json(&output);
    assert_eq!(doc["schemaVersion"], 1, "cross-file evidence keeps wire v1");

    let files = doc["files"].as_array().expect("files array");
    let a = files
        .iter()
        .find(|file| file["path"] == "a.ts")
        .expect("a.ts entry present");
    let new_side = &a["new"];
    assert_eq!(
        new_side.as_object().map(|map| map.len()),
        Some(7),
        "an analyzed side still carries exactly the seven wire fields"
    );
    let nodes = new_side["nodes"].as_array().expect("nodes array");
    assert_eq!(new_side["impacted"].as_array().map(|v| v.len()), Some(1));
    let impacted = &new_side["impacted"][0];
    let caller = &nodes[impacted["callable"].as_u64().expect("index") as usize];
    assert_eq!(caller["path"], "a.ts");
    assert_eq!(caller["name"], "f");
    let via = impacted["via"].as_array().expect("via chain");
    assert_eq!(via.len(), 2, "site then external callee: {via:?}");
    let seed = &nodes[via[1].as_u64().expect("index") as usize];
    assert_eq!(seed["path"], "b.ts", "the seed node carries its own path");
    assert_eq!(seed["pathHex"], "622e7473");
    assert_eq!(seed["pathIsLossy"], false);
    assert_eq!(seed["kind"], "callable");
    assert_eq!(seed["name"], "g");
    let site = &nodes[via[0].as_u64().expect("index") as usize];
    assert_eq!(site["path"], "a.ts");
    assert_eq!(site["callee"], "g");

    // Text rendering of the same read carries the dependency path too.
    let text_out = cli(fixture.root(), &["flow"]);
    assert_eq!(text_out.status.code(), Some(0));
    let text = stdout(&text_out);
    assert!(
        text.contains("name=g"),
        "text output must carry the cross-file node: {text}"
    );
    assert!(
        doc["counts"]["impactedCount"].as_u64().expect("count") >= 1,
        "counts include the cross-file impact"
    );
}

#[test]
fn flow_json_carries_python_cross_file_evidence_at_schema_version_1() {
    let fixture = Fixture::new();
    fixture.write("a.py", b"from b import g\n\ndef f():\n    g()\n\nTAG = 1\n");
    fixture.write("b.py", b"def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("b.py", b"def g():\n    return 2\n");
    fixture.write("a.py", b"from b import g\n\ndef f():\n    g()\n\nTAG = 2\n");

    let output = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let doc = json(&output);
    assert_eq!(
        doc["schemaVersion"], 1,
        "Python cross-file evidence keeps wire v1"
    );

    let files = doc["files"].as_array().expect("files array");
    let a = files
        .iter()
        .find(|file| file["path"] == "a.py")
        .expect("a.py entry present");
    let new_side = &a["new"];
    assert_eq!(new_side["impacted"].as_array().map(|v| v.len()), Some(1));
    let nodes = new_side["nodes"].as_array().expect("nodes array");
    let impacted = &new_side["impacted"][0];
    let via = impacted["via"].as_array().expect("via chain");
    assert_eq!(via.len(), 2, "site then external callee: {via:?}");
    let seed = &nodes[via[1].as_u64().expect("index") as usize];
    assert_eq!(seed["path"], "b.py", "the seed node carries its own path");
    assert_eq!(seed["pathHex"], "622e7079");
    assert_eq!(seed["kind"], "callable");
    assert_eq!(seed["name"], "g");
    let caller = &nodes[impacted["callable"].as_u64().expect("index") as usize];
    assert_eq!(caller["path"], "a.py");
    assert_eq!(caller["name"], "f");
}

#[test]
fn flow_exits_zero_on_a_repository_containing_a_submodule() {
    // Acceptance for the submodule fix: a repo with a committed gitlink whose
    // commit object is absent from the parent's object database must NOT fail
    // `callpane flow` (before the fix this exited 1 with "An object with id
    // ... could not be found"). The gitlink is reported as a skipped side.
    let fixture = Fixture::new();
    fixture.write("ok.ts", b"export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,0123456789abcdef0123456789abcdef01234567,vendor",
    ]);
    fixture.git(&["commit", "-q", "-m", "submodule"]);

    let output = cli(fixture.root(), &["flow", "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "a submodule must not fail the flow command: {}",
        stderr(&output)
    );
    let doc = json(&output);
    let files = doc["files"].as_array().expect("files array");
    let vendor = files
        .iter()
        .find(|file| file["path"] == "vendor")
        .expect("the submodule entry is listed");
    assert_eq!(vendor["old"]["outcome"], "skipped");
    assert_eq!(vendor["old"]["suppression"], "unsupportedTarget");
    assert_eq!(vendor["new"]["outcome"], "skipped");
    assert_eq!(vendor["new"]["suppression"], "unsupportedTarget");

    // The text rendering agrees and also exits 0.
    let text_out = cli(fixture.root(), &["flow"]);
    assert_eq!(
        text_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr(&text_out)
    );
    let text = stdout(&text_out);
    assert!(
        text.contains("vendor"),
        "text output names the submodule: {text}"
    );
    assert!(
        text.contains("unsupportedTarget"),
        "text output states the suppression: {text}"
    );
}
