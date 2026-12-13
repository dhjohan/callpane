//! Flow-command tests for the engine worker: `EngineCommand::AnalyzeFlow`
//! runs the whole analysis for the active session -- per changed file, both
//! revision sides through the session's pinned OIDs, then the syntax,
//! resolution, and impact tiers -- behind the bounded command channel.
//!
//! The Git CLI is used only for fixture setup; these test-only processes are
//! not part of the shipped library.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use fd_analysis::{
    EngineCommand, EngineHandle, EngineUiEvent, FileImpact, FileImpactReport, FlowFailureReason,
    MAX_PARSER_FILE_BYTES, ProgressState, SideOutcome,
};
use fd_core::{DiffTarget, NoticeLevel, RevisionSuppression};
use fd_flow::{CallableKind, NodeId, NodeKind, RevisionSide};
use fd_git::manifest::ChangeStatus;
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

fn spawn(repo: &Path) -> EngineHandle {
    let context = fd_git::RepoContext::discover(repo).expect("discover fixture repo");
    EngineHandle::spawn(context, |_| {})
}

fn settle() {
    thread::sleep(Duration::from_millis(150));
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

fn is_opened(events: &[EngineUiEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, EngineUiEvent::SessionOpened(_)))
}

fn flow_ready(events: &[EngineUiEvent]) -> Vec<&FileImpactReport> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineUiEvent::FlowReady { report, .. } => Some(report.as_ref()),
            _ => None,
        })
        .collect()
}

fn flow_failed(events: &[EngineUiEvent]) -> Vec<&FlowFailureReason> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineUiEvent::FlowFailed { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

/// Open a local session (generation 1) and wait for it to open.
fn open_local(handle: &EngineHandle) {
    open_local_with_timeout(handle, 4000);
}

/// Same, with a custom timeout for fixtures whose manifest is slow to build.
fn open_local_with_timeout(handle: &EngineHandle, timeout_ms: u64) {
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    let events = drain_until(handle, is_opened, timeout_ms);
    assert!(is_opened(&events), "the session must open: {events:?}");
}

/// The report's entry for one path.
fn file_report<'a>(report: &'a FileImpactReport, path: &[u8]) -> &'a FileImpact {
    report
        .files
        .iter()
        .find(|file| file.path == path)
        .expect("the file must be listed in the report")
}

/// Every NodeId an outcome carries (changed, impacted callables and via
/// chains, boundaries).
fn node_ids(outcome: &SideOutcome) -> Vec<&NodeId> {
    match outcome {
        SideOutcome::Analyzed {
            changed,
            impacted,
            boundaries,
            ..
        } => changed
            .iter()
            .chain(impacted.iter().map(|impacted| &impacted.callable))
            .chain(impacted.iter().flat_map(|impacted| impacted.via.iter()))
            .chain(boundaries.iter().map(|boundary| &boundary.site))
            .collect(),
        SideOutcome::Skipped { .. } => Vec::new(),
    }
}

/// A repo with one committed TS file that is then modified in the worktree.
fn modified_ts_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("main.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.write("main.ts", "export const a = 2;\n");
    fixture
}

#[test]
fn flow_ready_for_a_local_session_reports_both_sides() {
    let fixture = modified_ts_fixture();
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let progress = events
        .iter()
        .position(|event| {
            matches!(
                event,
                EngineUiEvent::ProgressChanged(ProgressState::AnalyzingFlow)
            )
        })
        .expect("the AnalyzingFlow progress marker must be emitted");
    let ready = events
        .iter()
        .position(|event| matches!(event, EngineUiEvent::FlowReady { .. }))
        .expect("a FlowReady must be delivered");
    assert!(
        progress < ready,
        "the phase marker must precede the report: {events:?}"
    );

    let report = flow_ready(&events)[0];
    assert_eq!(report.generation, 1);
    let file = file_report(report, b"main.ts");
    assert_eq!(file.status, ChangeStatus::Modified);
    assert!(
        matches!(file.old, SideOutcome::Analyzed { .. }),
        "the old side must be analyzed: {file:?}"
    );
    assert!(
        matches!(file.new, SideOutcome::Analyzed { .. }),
        "the new side must be analyzed: {file:?}"
    );
    // Old and new never mix: side is part of every NodeId.
    let old_ids = node_ids(&file.old);
    let new_ids = node_ids(&file.new);
    assert!(!old_ids.is_empty() && !new_ids.is_empty());
    for id in &old_ids {
        assert_eq!(
            id.side,
            RevisionSide::Old,
            "old-side id must be Old: {id:?}"
        );
    }
    for id in &new_ids {
        assert_eq!(
            id.side,
            RevisionSide::New,
            "new-side id must be New: {id:?}"
        );
    }
    handle.shutdown();
}

#[test]
fn flow_reports_the_impact_rail_end_to_end() {
    let fixture = Fixture::new();
    fixture.write(
        "main.ts",
        "function helper() {\n  return 1;\n}\nfunction caller() {\n  helper();\n}\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "main.ts",
        "function helper() {\n  return 2;\n}\nfunction caller() {\n  helper();\n}\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"main.ts");
    let SideOutcome::Analyzed {
        changed, impacted, ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    // helper's body line changed: helper (and the module) form the seed.
    let seed: Vec<&NodeId> = changed
        .iter()
        .filter(|id| id.kind == NodeKind::Callable(CallableKind::Function))
        .collect();
    assert_eq!(
        seed.len(),
        1,
        "only helper is a changed callable: {changed:?}"
    );
    // caller() calls helper(): the rail impacts the caller with a via-chain
    // that ends at the changed helper.
    assert_eq!(
        impacted.len(),
        1,
        "exactly the caller is impacted: {impacted:?}"
    );
    let impacted = &impacted[0];
    assert!(
        !changed.contains(&impacted.callable),
        "the impacted caller is not itself changed: {impacted:?}"
    );
    assert_eq!(
        impacted.via.last(),
        Some(seed[0]),
        "the evidence chain must end at the changed helper: {impacted:?}"
    );
    handle.shutdown();
}

#[test]
fn binary_files_are_skipped_with_a_notice() {
    let fixture = Fixture::new();
    fixture.write("ok.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    let mut binary = b"PK\x03\x04".to_vec();
    binary.extend([0u8; 64]);
    fixture.write("blob.ts", &binary);
    fixture.write("ok.ts", "export const a = 2;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(
        flow_failed(&events).is_empty(),
        "a binary file is a per-file condition, not a whole-analysis failure: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"blob.ts");
    assert!(
        matches!(
            file.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::Binary
            }
        ),
        "old side must be Skipped(Binary): {file:?}"
    );
    assert!(
        matches!(
            file.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::Binary
            }
        ),
        "new side must be Skipped(Binary): {file:?}"
    );
    let notices: Vec<_> = report
        .notices
        .iter()
        .filter(|notice| notice.message.contains("blob.ts"))
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "exactly one notice for the file: {report:?}"
    );
    assert_eq!(notices[0].level, NoticeLevel::Info);
    // The analysis as a whole still succeeds and analyzes the other file.
    let ok = file_report(report, b"ok.ts");
    assert!(
        matches!(ok.new, SideOutcome::Analyzed { .. }),
        "the text file must still be analyzed: {ok:?}"
    );
    handle.shutdown();
}

#[test]
fn unsupported_languages_are_skipped_with_a_notice() {
    let fixture = Fixture::new();
    fixture.write("ok.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.write("notes.txt", "just some notes\n");
    fixture.write("ok.ts", "export const a = 2;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"notes.txt");
    assert!(
        matches!(
            file.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "old side must be Skipped(UnsupportedTarget): {file:?}"
    );
    assert!(
        matches!(
            file.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "new side must be Skipped(UnsupportedTarget): {file:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("notes.txt")),
        "a notice must name the unsupported file: {report:?}"
    );
    let ok = file_report(report, b"ok.ts");
    assert!(
        matches!(ok.new, SideOutcome::Analyzed { .. }),
        "other files must still be analyzed: {ok:?}"
    );
    handle.shutdown();
}

#[test]
fn an_oversized_side_is_skipped_without_reading_it() {
    let fixture = Fixture::new();
    fixture.write("ok.ts", "export const a = 1;\n");
    // 1 MB + 1 byte of short lines: over the per-file parser budget.
    let line = b"// padding line padding line padding line\n";
    let mut big = Vec::new();
    while big.len() + line.len() <= MAX_PARSER_FILE_BYTES + 1 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"// x\n");
    assert!(big.len() > MAX_PARSER_FILE_BYTES);
    fixture.write("big.ts", &big);
    fixture.commit_all("c1");
    // Modify big.ts in the worktree (still over budget) and ok.ts.
    let mut modified = big.clone();
    modified[3] = b'X';
    fixture.write("big.ts", &modified);
    fixture.write("ok.ts", "export const a = 2;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    // Must complete without hanging.
    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(
        !flow_ready(&events).is_empty(),
        "the analysis must still succeed: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"big.ts");
    assert!(
        matches!(
            file.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::Oversized
            }
        ),
        "old side must be Skipped(Oversized): {file:?}"
    );
    assert!(
        matches!(
            file.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::Oversized
            }
        ),
        "new side must be Skipped(Oversized): {file:?}"
    );
    assert!(
        report.notices.iter().any(|notice| notice.message.contains("big.ts")
            && notice.message.contains("oversized")),
        "a notice must name the oversized file: {report:?}"
    );
    let ok = file_report(report, b"ok.ts");
    assert!(
        matches!(ok.new, SideOutcome::Analyzed { .. }),
        "other files must be unaffected: {ok:?}"
    );
    handle.shutdown();
}

#[test]
fn exceeding_the_manifest_revision_budget_fails_the_whole_analysis() {
    let started = Instant::now();
    let fixture = Fixture::new();
    // 18 files of ~950 KB each (under the 1 MB per-file budget), committed
    // once, then all modified in the worktree: the total bytes the analysis
    // reads exceeds the 16 MB manifest revision-byte budget.
    let line = b"// pad pad pad pad pad pad pad pad pad pad\n";
    let target = 950 * 1024;
    let mut big = Vec::new();
    while big.len() + line.len() <= target {
        big.extend_from_slice(line);
    }
    for index in 0..18 {
        fixture.write(&format!("f{index:02}.ts"), &big);
    }
    fixture.commit_all("c1");
    for index in 0..18 {
        let mut modified = big.clone();
        modified[3] = b'X';
        fixture.write(&format!("f{index:02}.ts"), &modified);
    }
    let handle = spawn(fixture.root());
    open_local_with_timeout(&handle, 60000);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 60000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    assert!(
        flow_ready(&events).is_empty(),
        "no FlowReady may ever be delivered for a truncated analysis: {events:?}"
    );
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert!(
        matches!(
            failures[0],
            FlowFailureReason::Truncated { reason }
                if reason.contains("manifest revision-byte budget")
        ),
        "the failure must name the manifest revision-byte budget: {failures:?}"
    );
    eprintln!(
        "exceeding_the_manifest_revision_budget_fails_the_whole_analysis wall clock: {:?}",
        started.elapsed()
    );
    handle.shutdown();
}

#[test]
fn an_impact_budget_exhaustion_fails_the_whole_analysis() {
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
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 60000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    assert!(
        flow_ready(&events).is_empty(),
        "no FlowReady may ever be delivered for a truncated analysis: {events:?}"
    );
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert!(
        matches!(
            failures[0],
            FlowFailureReason::Truncated { reason }
                if reason.contains("impact walk exceeded MAX_IMPACT_VISITS")
        ),
        "the failure must name the impact walk budget: {failures:?}"
    );
    handle.shutdown();
}

#[test]
fn only_the_latest_generation_flow_result_is_delivered() {
    let fixture = modified_ts_fixture();
    let context = fd_git::RepoContext::discover(fixture.root()).expect("discover fixture");
    // The sink stalls on the session event, so both AnalyzeFlow commands are
    // queued before the worker drains them: one batch, coalesced to the
    // latest generation.
    let (entered_tx, entered_rx) = channel::<()>();
    let handle = EngineHandle::spawn(context, move |event| {
        if matches!(event, EngineUiEvent::SessionOpened(_)) {
            let _ = entered_tx.send(());
            thread::sleep(Duration::from_millis(300));
        }
    });
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker must reach the event sink");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });
    handle.send(EngineCommand::AnalyzeFlow { generation: 2 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    let ready = flow_ready(&events);
    assert_eq!(
        ready.len(),
        1,
        "exactly one FlowReady must be delivered for a coalesced burst: {events:?}"
    );
    assert_eq!(ready[0].generation, 2, "the latest generation survives");
    handle.shutdown();
}

#[test]
fn flow_without_a_session_fails_with_a_typed_reason() {
    let fixture = Fixture::new();
    fixture.write("a.ts", b"export const a = 1;\n");
    fixture.commit_all("c1");
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::AnalyzeFlow { generation: 7 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 4000);
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert_eq!(
        failures[0],
        &FlowFailureReason::Read {
            path: Vec::new(),
            reason: "no session is open".to_owned(),
        }
    );
    assert!(flow_ready(&events).is_empty());
    handle.shutdown();
}

#[test]
fn a_local_file_changed_after_open_fails_as_stale() {
    let fixture = Fixture::new();
    fixture.write("main.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.write("main.ts", "export const a = 2;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);

    // Change the file's length after the manifest and its fingerprint were
    // captured. Flow must reject the mixed worktree state instead of analyzing
    // bytes the manifest never described.
    fixture.write("main.ts", "export const a = 222222;\n");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 8000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    assert!(
        flow_ready(&events).is_empty(),
        "a stale worktree must never publish a flow report: {events:?}"
    );
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert_eq!(
        failures[0],
        &FlowFailureReason::Stale {
            path: b"main.ts".to_vec(),
        }
    );
    handle.shutdown();
}

#[test]
fn an_mtime_only_touch_after_open_fails_as_stale() {
    let fixture = Fixture::new();
    fixture.write("main.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    // Same length as the committed line, so only the timestamp will move after
    // the manifest captures this worktree state.
    fixture.write("main.ts", "export const a = 2;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);

    let path = fixture.root().join("main.ts");
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open fixture file for timestamp change");
    file.set_times(fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(60)))
        .expect("set fixture modification time");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 8000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    assert!(
        flow_ready(&events).is_empty(),
        "an mtime-only change must never publish a flow report: {events:?}"
    );
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert_eq!(
        failures[0],
        &FlowFailureReason::Stale {
            path: b"main.ts".to_vec(),
        }
    );
    handle.shutdown();
}

#[test]
fn a_stale_binary_file_is_not_reported_from_the_old_manifest() {
    let fixture = Fixture::new();
    fixture.write("ok.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    let mut binary = b"PK\x03\x04".to_vec();
    binary.extend([0u8; 64]);
    fixture.write("blob.ts", &binary);
    let handle = spawn(fixture.root());
    open_local(&handle);

    // The manifest classified blob.ts as binary. It changed afterward, so the
    // binary shortcut must not describe it from the old manifest.
    binary.push(0);
    fixture.write("blob.ts", &binary);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 8000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    assert!(
        flow_ready(&events).is_empty(),
        "a stale binary side must never publish a flow report: {events:?}"
    );
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert_eq!(
        failures[0],
        &FlowFailureReason::Stale {
            path: b"blob.ts".to_vec(),
        }
    );
    handle.shutdown();
}

#[test]
fn a_deleted_local_file_that_reappears_after_open_fails_as_stale() {
    let fixture = Fixture::new();
    fixture.write("gone.ts", "export const gone = 1;\n");
    fixture.write("keep.ts", "export const keep = 1;\n");
    fixture.commit_all("c1");
    git(fixture.root(), &["rm", "-q", "gone.ts"]);
    let handle = spawn(fixture.root());
    open_local(&handle);

    // The manifest captured absence. Re-creating the file means the local
    // question changed and the deleted side cannot be analyzed from the old
    // manifest alone.
    fixture.write("gone.ts", "export const gone = 22;\n");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_failed(events).is_empty(), 8000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    assert!(
        flow_ready(&events).is_empty(),
        "a reappeared deleted file must never publish a flow report: {events:?}"
    );
    let failures = flow_failed(&events);
    assert_eq!(failures.len(), 1, "exactly one FlowFailed: {events:?}");
    assert_eq!(
        failures[0],
        &FlowFailureReason::Stale {
            path: b"gone.ts".to_vec(),
        }
    );
    handle.shutdown();
}

#[test]
fn the_same_analysis_is_deterministic() {
    let fixture = Fixture::new();
    fixture.write("main.ts", "function helper() {\n  return 1;\n}\n");
    fixture.write("util.py", "def helper():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("main.ts", "function helper() {\n  return 2;\n}\n");
    fixture.write("util.py", "def helper():\n    return 2\n");
    let handle = spawn(fixture.root());
    open_local(&handle);

    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });
    let first = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });
    let second = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);

    let first_ready = flow_ready(&first);
    let second_ready = flow_ready(&second);
    assert_eq!(
        first_ready.len(),
        1,
        "first run delivers one report: {first:?}"
    );
    assert_eq!(
        second_ready.len(),
        1,
        "second run delivers one report: {second:?}"
    );
    assert_eq!(
        first_ready[0], second_ready[0],
        "two identical analyses must produce equal reports"
    );
    handle.shutdown();
}

#[test]
fn a_failing_sink_stops_the_worker_during_flow() {
    let fixture = modified_ts_fixture();
    let context = fd_git::RepoContext::discover(fixture.root()).expect("discover fixture");
    let handle = EngineHandle::spawn(context, |event| {
        if matches!(
            event,
            EngineUiEvent::ProgressChanged(ProgressState::AnalyzingFlow)
                | EngineUiEvent::FlowReady { .. }
                | EngineUiEvent::FlowFailed { .. }
        ) {
            panic!("sink is gone");
        }
    });
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 4000);
    assert!(is_opened(&events), "the session must open: {events:?}");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let deadline = Instant::now() + Duration::from_millis(4000);
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        handle.is_finished(),
        "a sink that fails during the flow command must stop the worker"
    );
    handle.shutdown();
}

#[test]
fn a_range_session_reads_the_pinned_revisions() {
    // c1 has helper v1, c2 changes it, then main moves to c3 with another
    // helper. Analyzing c1..c2 must read c2's bytes for the new side, never
    // HEAD's (c3's).
    let fixture = Fixture::new();
    let c1_src = "function helper() {\n  return 1;\n}\n";
    let c2_src = "function helper() {\n  return 22;\n}\n";
    let c3_src = "function helper() {\n  return 333;\n}\n";
    fixture.write("main.ts", c1_src.as_bytes());
    let c1 = fixture.commit_all("c1");
    fixture.write("main.ts", c2_src.as_bytes());
    let c2 = fixture.commit_all("c2");
    fixture.write("main.ts", c3_src.as_bytes());
    let _c3 = fixture.commit_all("c3");

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range {
            from: c1.clone(),
            to: c2.clone(),
        },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 4000);
    assert!(
        is_opened(&events),
        "the range session must open: {events:?}"
    );
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });
    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"main.ts");

    let old_ids = node_ids(&file.old);
    let new_ids = node_ids(&file.new);
    assert!(
        old_ids
            .iter()
            .any(|id| id.side == RevisionSide::Old && id.byte_range.end == c1_src.len()),
        "the old side must carry c1's helper range (len {}): {old_ids:?}",
        c1_src.len()
    );
    assert!(
        new_ids
            .iter()
            .any(|id| id.side == RevisionSide::New && id.byte_range.end == c2_src.len()),
        "the new side must carry c2's helper range (len {}), not HEAD's: {new_ids:?}",
        c2_src.len()
    );
    assert!(
        !new_ids.iter().any(|id| id.byte_range.end == c3_src.len()),
        "c3's (HEAD's) helper must never appear on the new side: {new_ids:?}"
    );
    handle.shutdown();
}
