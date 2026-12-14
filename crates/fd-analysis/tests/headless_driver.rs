//! End-to-end tests for `analyze_flow_headless`: the headless driver against
//! real fixture repositories. The Git CLI is used only for fixture setup;
//! these test-only processes are not part of the shipped library.
//!
//! The driver contract (ADR 0009) is: spawn one worker, send
//! `Open { generation: 0 }`, take the snapshot from `SessionOpened`, send
//! `AnalyzeFlow { generation: 0 }`, take exactly one terminal event, ignore
//! progress, and always shut the worker down. Failures carry no snapshot and
//! no partial report.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fd_analysis::headless::{HeadlessFlowError, analyze_flow_headless};
use fd_analysis::{
    EngineCommand, EngineHandle, EngineUiEvent, FileImpactReport, FlowFailureReason, SideOutcome,
};
use fd_core::DiffTarget;
use fd_git::RepoContext;
use fd_git::manifest::SessionManifest;
use tempfile::TempDir;

/// One isolated fixture repository (never the development checkout).
struct Fixture {
    _temp: TempDir,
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

    fn write(&self, relative: &str, bytes: impl AsRef<[u8]>) {
        fs::write(self.root.join(relative), bytes.as_ref()).expect("write fixture file");
    }

    /// Stage everything and commit, returning the new commit OID.
    fn commit_all(&self, message: &str) -> String {
        git(&self.root, &["add", "."]);
        git(&self.root, &["commit", "-q", "-m", message]);
        git_output(&self.root, &["rev-parse", "HEAD"])
    }

    fn context(&self) -> RepoContext {
        RepoContext::discover(self.root()).expect("discover fixture repository")
    }
}

fn git(root: &Path, args: &[&str]) {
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
}

fn git_output(root: &Path, args: &[&str]) -> String {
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

fn local_target() -> DiffTarget {
    DiffTarget::Local {
        base_commit: None,
        include_untracked: true,
    }
}

/// A repo with one committed TS file that is then modified, plus an
/// untracked added file: the manifest has a modified and an added entry.
fn modified_ts_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("main.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.write("main.ts", "export const a = 2;\n");
    fixture.write("new.ts", "export const n = 1;\n");
    fixture
}

fn drain_until<F: Fn(&[EngineUiEvent]) -> bool>(
    handle: &EngineHandle,
    predicate: F,
    timeout_ms: u64,
) -> Vec<EngineUiEvent> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut seen = Vec::new();
    loop {
        seen.extend(handle.try_recv_events());
        if predicate(&seen) {
            return seen;
        }
        if Instant::now() > deadline {
            return seen;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Drive `Open { generation: 0 }` + `AnalyzeFlow { generation: 0 }` by hand on
/// one engine and return the report the engine delivered.
fn engine_session_report(repo: &Path, target: &DiffTarget) -> Arc<FileImpactReport> {
    let handle = EngineHandle::spawn(
        RepoContext::discover(repo).expect("discover fixture repo"),
        |_| {},
    );
    handle.send(EngineCommand::Open {
        target: target.clone(),
        generation: 0,
    });
    let events = drain_until(
        &handle,
        |events| {
            events
                .iter()
                .any(|event| matches!(event, EngineUiEvent::SessionOpened(_)))
        },
        30000,
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineUiEvent::SessionOpened(_))),
        "the manual session must open: {events:?}"
    );
    handle.send(EngineCommand::AnalyzeFlow { generation: 0 });
    let events = drain_until(
        &handle,
        |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    EngineUiEvent::FlowReady { .. } | EngineUiEvent::FlowFailed { .. }
                )
            })
        },
        60000,
    );
    let report = events
        .iter()
        .find_map(|event| match event {
            EngineUiEvent::FlowReady { report, .. } => Some(Arc::clone(report)),
            _ => None,
        })
        .expect("the manual session must produce a FlowReady report");
    handle.shutdown();
    report
}

#[test]
fn a_headless_read_returns_the_session_snapshot_and_the_report() {
    let fixture = modified_ts_fixture();
    let context = fixture.context();
    let target = local_target();

    let flow = analyze_flow_headless(&context, &target).expect("the headless read must succeed");

    // The snapshot is the one the engine delivered for the open: generation 0
    // for a headless read, echoing the target, and describing the same
    // manifest the one-shot open_snapshot path builds.
    assert_eq!(flow.snapshot.generation, 0);
    assert_eq!(flow.snapshot.target, target);
    let one_shot = fd_analysis::open_snapshot(&context, &target).expect("open_snapshot must build");
    assert_eq!(
        *flow.snapshot.manifest, *one_shot.manifest,
        "the headless snapshot and the one-shot snapshot must describe the same manifest"
    );

    // The report covers the manifest's entries: the modified file (both
    // sides analyzed) and the added untracked file (old side absent but
    // still analyzed with present = false).
    let paths: Vec<&[u8]> = flow
        .report
        .files
        .iter()
        .map(|file| file.path.as_slice())
        .collect();
    assert!(paths.contains(&b"main.ts".as_slice()), "report: {paths:?}");
    assert!(paths.contains(&b"new.ts".as_slice()), "report: {paths:?}");
    for file in &flow.report.files {
        match (&file.old, &file.new) {
            (
                SideOutcome::Analyzed {
                    present: old_present,
                    ..
                },
                SideOutcome::Analyzed {
                    present: new_present,
                    ..
                },
            ) => {
                if file.path == b"main.ts" {
                    assert!(
                        *old_present && *new_present,
                        "both sides of a modified file exist"
                    );
                } else {
                    assert_eq!(file.path, b"new.ts");
                    assert!(!old_present, "an added file has no old side bytes");
                    assert!(*new_present);
                }
            }
            other => panic!("both sides must be analyzed for the fixture: {other:?}"),
        }
    }
}

#[test]
fn the_headless_report_matches_the_engine_session_report() {
    let fixture = modified_ts_fixture();
    let target = local_target();

    let headless =
        analyze_flow_headless(&fixture.context(), &target).expect("the headless read must succeed");
    let session = engine_session_report(fixture.root(), &target);

    assert_eq!(
        *headless.report, *session,
        "the headless driver and the engine session must run the identical analysis"
    );
}

#[test]
fn a_headless_read_is_deterministic() {
    let fixture = modified_ts_fixture();
    let context = fixture.context();
    let target = local_target();

    let first = analyze_flow_headless(&context, &target).expect("first read");
    let second = analyze_flow_headless(&context, &target).expect("second read");
    assert_eq!(
        *first.report, *second.report,
        "two reads of one target must agree"
    );
    assert_eq!(
        *first.snapshot.manifest, *second.snapshot.manifest,
        "two reads of one target must pin the same manifest"
    );
}

#[test]
fn an_unresolvable_range_endpoint_maps_to_the_open_error() {
    let fixture = Fixture::new();
    fixture.write("f.ts", b"v1\n");
    fixture.commit_all("c1");
    let context = fixture.context();
    let target = DiffTarget::Range {
        from: "definitely-not-a-revision".to_owned(),
        to: "HEAD".to_owned(),
    };

    match analyze_flow_headless(&context, &target) {
        Err(HeadlessFlowError::Open { reason }) => {
            assert!(!reason.is_empty(), "the open failure must say why");
            assert_eq!(
                HeadlessFlowError::Open {
                    reason: reason.clone()
                }
                .to_string(),
                format!("could not open the session: {reason}")
            );
        }
        other => panic!("an unresolvable range must map to Open, got {other:?}"),
    }
}

#[test]
fn an_impact_budget_exhaustion_maps_to_the_flow_error_with_the_reason_preserved() {
    let fixture = Fixture::new();
    fixture.write("main.ts", "const f = 1;\n");
    fixture.commit_all("c1");
    // The S9b budget fixture shape: 2000 nested arrow functions on one line,
    // so the changed seed performs 2000*1999/2 containment hops, far past
    // MAX_IMPACT_VISITS, in a ~12 KB file.
    let depth = 2000;
    let src = format!("const f = {}1;\n", "() => ".repeat(depth));
    assert!(src.len() < 100 * 1024);
    fixture.write("main.ts", &src);
    let context = fixture.context();

    match analyze_flow_headless(&context, &local_target()) {
        Err(HeadlessFlowError::Flow(reason)) => {
            assert!(
                matches!(&reason, FlowFailureReason::Truncated { reason } if reason.contains("impact walk exceeded MAX_IMPACT_VISITS")),
                "the engine's reason must be preserved: {reason:?}"
            );
            // The Flow variant keeps the typed reason as its error source.
            let err = HeadlessFlowError::Flow(reason.clone());
            let source = std::error::Error::source(&err).expect("a Flow error carries its source");
            assert_eq!(source.to_string(), reason.to_string());
        }
        other => panic!("a budget exhaustion must map to Flow, got {other:?}"),
    }
}

#[test]
fn a_range_headless_read_analyzes_both_pinned_sides() {
    let fixture = Fixture::new();
    fixture.write("main.ts", "export const a = 1;\n");
    let c1 = fixture.commit_all("c1");
    fixture.write("main.ts", "export const a = 2;\n");
    fixture.commit_all("c2");
    let context = fixture.context();
    let target = DiffTarget::Range {
        from: c1,
        to: "HEAD".to_owned(),
    };

    let flow = analyze_flow_headless(&context, &target).expect("the range read must succeed");
    let SessionManifest::Range(manifest) = &*flow.snapshot.manifest else {
        panic!("a range target must build a range manifest");
    };
    assert_eq!(manifest.from.to_string(), target_from(&target));
    let main = flow
        .report
        .files
        .iter()
        .find(|file| file.path == b"main.ts")
        .expect("the changed file must be in the report");
    assert!(
        matches!(&main.old, SideOutcome::Analyzed { present: true, .. })
            && matches!(&main.new, SideOutcome::Analyzed { present: true, .. }),
        "a range diff must analyze both pinned sides: {main:?}"
    );
}

fn target_from(target: &DiffTarget) -> String {
    match target {
        DiffTarget::Range { from, .. } => from.clone(),
        DiffTarget::Local { .. } => String::new(),
    }
}
