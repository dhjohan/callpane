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

use fd_analysis::projection::ProjectedNode;
use fd_analysis::{
    EngineCommand, EngineHandle, EngineUiEvent, FileImpact, FileImpactReport, FlowFailureReason,
    MAX_PARSER_FILE_BYTES, ProgressState, SideOutcome,
};
use fd_core::{DiffTarget, NoticeLevel, RevisionSuppression};
use fd_flow::{CallKind, CallableKind, NodeId, NodeKind, RevisionSide};
use fd_git::manifest::ChangeStatus;
use std::collections::BTreeSet;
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
fn a_submodule_entry_is_skipped_with_a_notice_and_never_read() {
    let fixture = Fixture::new();
    fixture.write("ok.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    // Commit a gitlink whose OID is not in this object database: a real
    // submodule's commit lives in the submodule's own ODB. Before the fix,
    // the flow read the gitlink as a blob and failed the WHOLE analysis.
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,0123456789abcdef0123456789abcdef01234567,vendor",
        ],
    );
    git(fixture.root(), &["commit", "-q", "-m", "submodule"]);
    // Modify ok.ts in the worktree so the local manifest also has a normal
    // entry; the submodule directory itself is never created.
    fixture.write("ok.ts", "export const a = 2;\n");

    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(
        flow_failed(&events).is_empty(),
        "a submodule is a per-file condition, not a whole-analysis failure: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let vendor = file_report(report, b"vendor");
    assert!(
        matches!(
            vendor.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "old side must be Skipped(UnsupportedTarget): {vendor:?}"
    );
    assert!(
        matches!(
            vendor.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "new side must be Skipped(UnsupportedTarget): {vendor:?}"
    );
    let notices: Vec<_> = report
        .notices
        .iter()
        .filter(|notice| notice.message.contains("vendor"))
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "exactly one notice for the submodule: {report:?}"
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
fn a_submodule_entry_in_a_range_is_skipped_without_blob_reads() {
    let fixture = Fixture::new();
    fixture.write("ok.ts", "export const a = 1;\n");
    let from = fixture.commit_all("c1");
    // Add a gitlink whose OID is absent from this object database.
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,0123456789abcdef0123456789abcdef01234567,vendor",
        ],
    );
    git(fixture.root(), &["commit", "-q", "-m", "submodule"]);
    let to = git_output(fixture.root(), &["rev-parse", "HEAD"]);

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range { from, to },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 4000);
    assert!(
        is_opened(&events),
        "the range session must open: {events:?}"
    );
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(
        flow_failed(&events).is_empty(),
        "a submodule in a range must not fail the whole analysis: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let vendor = file_report(report, b"vendor");
    assert!(
        matches!(
            vendor.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "old side must be Skipped(UnsupportedTarget): {vendor:?}"
    );
    assert!(
        matches!(
            vendor.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "new side must be Skipped(UnsupportedTarget): {vendor:?}"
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
fn a_coalesced_analyze_flow_burst_is_stamped_with_the_session_generation() {
    // Session generation vs request generation: `AnalyzeFlow { generation }`
    // carries the REQUEST's generation, but the delivered `FlowReady` is
    // always stamped with the active SESSION's generation (see the
    // `EngineCommand::AnalyzeFlow` / `EngineUiEvent::FlowReady` rustdoc and
    // `a_stale_analyze_flow_analyzes_the_current_session_under_its_generation`
    // below). This test drives a coalesced burst and pins that the single
    // result carries the SESSION's generation (1), never the latest request's
    // (2). The old name ("only the latest generation ... is delivered")
    // implied the request generation reached the report, which it does not.
    let fixture = modified_ts_fixture();
    let context = fd_git::RepoContext::discover(fixture.root()).expect("discover fixture");
    // The sink stalls on the session event, so both AnalyzeFlow commands are
    // queued before the worker drains them: one batch, coalesced to a single
    // analysis of the current session.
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
    let ready: Vec<&FileImpactReport> = events
        .iter()
        .filter_map(|event| match event {
            EngineUiEvent::FlowReady { report, .. } => Some(report.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ready.len(),
        1,
        "exactly one FlowReady must be delivered for a coalesced burst: {events:?}"
    );
    assert_eq!(
        ready[0].generation, 1,
        "the report is stamped with the session's generation (1), not the command's request"
    );
    handle.shutdown();
}

#[test]
fn a_stale_analyze_flow_analyzes_the_current_session_under_its_generation() {
    let fixture = modified_ts_fixture();
    let handle = spawn(fixture.root());
    // Open generation 2 so a queued AnalyzeFlow for generation 1 is stale.
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 2,
    });
    let events = drain_until(&handle, is_opened, 4000);
    assert!(is_opened(&events), "the session must open: {events:?}");

    // A stale AnalyzeFlow is not dropped: it analyzes the current session,
    // and the report is stamped with the session's own generation (2), never
    // with the stale request's generation (1).
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    settle();
    let events = [events, handle.try_recv_events()].concat();
    let ready = flow_ready(&events);
    assert_eq!(
        ready.len(),
        1,
        "a stale AnalyzeFlow still delivers a result for the current session: {events:?}"
    );
    let terminal = events
        .iter()
        .find_map(|event| match event {
            EngineUiEvent::FlowReady {
                generation, report, ..
            } => Some((*generation, report.generation)),
            _ => None,
        })
        .expect("a FlowReady event must be present");
    assert_eq!(
        terminal,
        (2, 2),
        "both the event and the report carry the session's generation: {events:?}"
    );
    assert!(flow_failed(&events).is_empty());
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

/// The expected wire shape of one projected node, computed from a raw NodeId.
/// Keeping the label tables in the test (rather than importing them) makes
/// this a check of the wire contract, not a tautology.
struct ExpectedNode {
    path: Vec<u8>,
    side: fd_core::RevisionSide,
    kind: &'static str,
    callable_kind: Option<&'static str>,
    call_kind: Option<&'static str>,
    start_byte: usize,
    end_byte: usize,
    ordinal: u32,
}

fn expected_node(id: &NodeId) -> ExpectedNode {
    let side = match id.side {
        RevisionSide::Old => fd_core::RevisionSide::Old,
        RevisionSide::New => fd_core::RevisionSide::New,
    };
    let (kind, callable_kind, call_kind) = match &id.kind {
        NodeKind::Module => ("module", None, None),
        NodeKind::Callable(kind) => (
            "callable",
            Some(match kind {
                CallableKind::Function => "function",
                CallableKind::Generator => "generator",
                CallableKind::Method => "method",
                CallableKind::Constructor => "constructor",
                CallableKind::Closure => "closure",
            }),
            None,
        ),
        NodeKind::Call(kind) => (
            "call",
            None,
            Some(match kind {
                CallKind::Direct => "direct",
                CallKind::ThisMethod => "thisMethod",
                CallKind::NoncomputedMember => "noncomputedMember",
                CallKind::ConstructorCall => "constructorCall",
                CallKind::Computed => "computed",
                CallKind::Unsupported => "unsupported",
            }),
        ),
    };
    ExpectedNode {
        path: id.path.clone(),
        side,
        kind,
        callable_kind,
        call_kind,
        start_byte: id.byte_range.start,
        end_byte: id.byte_range.end,
        ordinal: id.ordinal,
    }
}

fn assert_node_matches(expected: &ExpectedNode, node: &ProjectedNode) {
    assert_eq!(expected.path, node.path, "path mismatch: {node:?}");
    assert_eq!(expected.side, node.side, "side mismatch: {node:?}");
    assert_eq!(expected.kind, node.kind, "kind mismatch: {node:?}");
    assert_eq!(
        expected.callable_kind, node.callable_kind,
        "callable_kind mismatch: {node:?}"
    );
    assert_eq!(
        expected.call_kind, node.call_kind,
        "call_kind mismatch: {node:?}"
    );
    assert_eq!(
        expected.start_byte, node.start_byte,
        "start_byte mismatch: {node:?}"
    );
    assert_eq!(
        expected.end_byte, node.end_byte,
        "end_byte mismatch: {node:?}"
    );
    assert_eq!(expected.ordinal, node.ordinal, "ordinal mismatch: {node:?}");
}

fn truth_level_label(level: fd_analysis::flow::TruthLevel) -> &'static str {
    match level {
        fd_analysis::flow::TruthLevel::PossibleCall => "possibleCall",
        fd_analysis::flow::TruthLevel::Ambiguous => "ambiguous",
        fd_analysis::flow::TruthLevel::Unresolved => "unresolved",
    }
}

fn unresolved_reason_label(reason: fd_analysis::flow::UnresolvedReason) -> &'static str {
    match reason {
        fd_analysis::flow::UnresolvedReason::NoCandidateInFile => "noCandidateInFile",
        fd_analysis::flow::UnresolvedReason::AnonymousCallee => "anonymousCallee",
        fd_analysis::flow::UnresolvedReason::BoundaryShape => "boundaryShape",
        fd_analysis::flow::UnresolvedReason::ReceiverUntyped => "receiverUntyped",
        fd_analysis::flow::UnresolvedReason::ConstructorDeferred => "constructorDeferred",
    }
}

/// The projection must be exactly the raw evidence seen through an index map:
/// the node set is precisely the referenced set, NodeId-ordered, with every
/// index resolving to the raw id it came from.
fn assert_projection_matches_raw(
    changed: &[NodeId],
    impacted: &[fd_analysis::flow::Impacted],
    boundaries: &[fd_analysis::flow::ImpactBoundary],
    projection: &fd_analysis::projection::SideProjection,
) {
    assert_eq!(
        changed.len(),
        projection.changed.len(),
        "projected changed length must match the raw evidence"
    );
    assert_eq!(
        impacted.len(),
        projection.impacted.len(),
        "projected impacted length must match the raw evidence"
    );
    assert_eq!(
        boundaries.len(),
        projection.boundaries.len(),
        "projected boundaries length must match the raw evidence"
    );
    let referenced: BTreeSet<NodeId> = changed
        .iter()
        .cloned()
        .chain(impacted.iter().flat_map(|item| {
            std::iter::once(item.callable.clone()).chain(item.via.iter().cloned())
        }))
        .chain(boundaries.iter().map(|boundary| boundary.site.clone()))
        .collect();
    assert_eq!(
        referenced.len(),
        projection.nodes.len(),
        "the projection must carry exactly the referenced nodes"
    );
    // BTreeSet iterates in NodeId order, which is the projection's node order.
    for (expected_id, node) in referenced.iter().zip(&projection.nodes) {
        assert_node_matches(&expected_node(expected_id), node);
    }

    for (raw, index) in changed.iter().zip(&projection.changed) {
        assert_node_matches(&expected_node(raw), &projection.nodes[*index]);
    }
    for (raw, projected) in impacted.iter().zip(&projection.impacted) {
        assert_node_matches(
            &expected_node(&raw.callable),
            &projection.nodes[projected.callable],
        );
        assert_eq!(raw.via.len(), projected.via.len(), "via length mismatch");
        for (raw_via, index) in raw.via.iter().zip(&projected.via) {
            assert_node_matches(&expected_node(raw_via), &projection.nodes[*index]);
        }
    }
    for (raw, projected) in boundaries.iter().zip(&projection.boundaries) {
        assert_eq!(
            truth_level_label(raw.level),
            projected.level,
            "boundary level mismatch"
        );
        assert_eq!(
            raw.reason.map(unresolved_reason_label),
            projected.reason,
            "boundary reason mismatch"
        );
        assert_node_matches(&expected_node(&raw.site), &projection.nodes[projected.site]);
    }
}

#[test]
fn projection_indices_match_raw_evidence() {
    let fixture = Fixture::new();
    fixture.write(
        "main.ts",
        "function helper() {\n  return 1;\n}\nfunction caller() {\n  helper();\n}\n",
    );
    fixture.write("top.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.write(
        "main.ts",
        "function helper() {\n  return 2;\n}\nfunction caller() {\n  helper();\n}\n",
    );
    fixture.write("top.ts", "export const a = 2;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];

    let main = file_report(report, b"main.ts");
    for outcome in [&main.old, &main.new] {
        let SideOutcome::Analyzed {
            changed,
            impacted,
            boundaries,
            projection,
            ..
        } = outcome
        else {
            panic!("both sides of main.ts must be analyzed: {outcome:?}");
        };
        // The helper is a changed callable, so at least one node of kind
        // "callable" appears and the projection is non-trivial.
        assert!(
            projection.nodes.iter().any(|node| node.kind == "callable"),
            "expected a projected callable: {projection:?}"
        );
        assert_eq!(
            projection.parse_status, "clean",
            "both sides parse cleanly: {projection:?}"
        );
        // Node payloads travel with the nodes: the changed callable is
        // `helper`, the impacted caller is `caller`, and the first hop of
        // the impact chain is the call site into `helper`.
        for (raw, index) in changed.iter().zip(&projection.changed) {
            let node = &projection.nodes[*index];
            if matches!(raw.kind, NodeKind::Callable(_)) {
                assert_eq!(node.name.as_deref(), Some("helper"));
                assert_eq!(node.callable_kind, Some("function"));
            }
        }
        for projected in &projection.impacted {
            let caller = &projection.nodes[projected.callable];
            assert_eq!(caller.name.as_deref(), Some("caller"));
            let Some(site_index) = projected.via.first() else {
                panic!("an impact chain is never empty: {projected:?}");
            };
            let site = &projection.nodes[*site_index];
            assert_eq!(site.kind, "call");
            assert_eq!(site.call_kind, Some("direct"));
            assert_eq!(site.callee.as_deref(), Some("helper"));
        }
        assert!(
            projection.nodes.iter().all(|node| !node.partial),
            "a clean parse marks no node partial"
        );
        assert_projection_matches_raw(changed, impacted, boundaries, projection);
    }

    let top = file_report(report, b"top.ts");
    let SideOutcome::Analyzed { projection, .. } = &top.new else {
        panic!("the new side of top.ts must be analyzed: {top:?}");
    };
    // The module-level line changed, so the module container itself is a
    // projected node with callable_kind == None and no name.
    let module = projection
        .nodes
        .iter()
        .find(|node| node.kind == "module")
        .expect("the changed module container must appear");
    assert!(module.callable_kind.is_none());
    assert!(module.name.is_none());
    handle.shutdown();
}

#[test]
fn boundaries_are_projected_with_site_indices() {
    let fixture = Fixture::new();
    fixture.write("boundary.ts", "function helper() {\n  return 1;\n}\n");
    fixture.commit_all("c1");
    // The changed line now makes a member call whose receiver has no type;
    // the rail refuses to cross it, so it must surface as a boundary.
    fixture.write(
        "boundary.ts",
        "function helper() {\n  return receiver.m();\n}\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"boundary.ts");

    let SideOutcome::Analyzed {
        changed,
        impacted,
        boundaries,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "one unresolved site becomes one boundary: {boundaries:?}"
    );
    assert_projection_matches_raw(changed, impacted, boundaries, projection);
    let projected = &projection.boundaries[0];
    assert_eq!(projected.level, "unresolved");
    assert_eq!(projected.reason, Some("receiverUntyped"));
    let site = &projection.nodes[projected.site];
    assert_eq!(site.kind, "call");
    assert_eq!(site.call_kind, Some("noncomputedMember"));
    assert_eq!(site.callee.as_deref(), Some("m"));

    let SideOutcome::Analyzed {
        boundaries: old_boundaries,
        ..
    } = &file.old
    else {
        panic!("the old side must be analyzed: {file:?}");
    };
    assert!(
        old_boundaries.is_empty(),
        "the old side has no unresolved sites: {old_boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn absent_sides_are_analyzed_with_present_false() {
    let fixture = Fixture::new();
    fixture.write("gone.ts", "export const gone = 1;\n");
    fixture.commit_all("c1");
    fixture.write("added.ts", "export const added = 1;\n");
    git(fixture.root(), &["rm", "-q", "gone.ts"]);
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];

    let added = file_report(report, b"added.ts");
    let SideOutcome::Analyzed {
        present: added_old_present,
        changed: added_old_changed,
        impacted: added_old_impacted,
        boundaries: added_old_boundaries,
        projection: added_old_projection,
        ..
    } = &added.old
    else {
        panic!("an added file's old side must be analyzed: {added:?}");
    };
    assert!(
        !added_old_present,
        "the added file's old side is absent: {added:?}"
    );
    assert!(
        added_old_changed.is_empty()
            && added_old_impacted.is_empty()
            && added_old_boundaries.is_empty(),
        "an absent side carries no evidence at all: {added:?}"
    );
    assert!(
        added_old_projection.nodes.is_empty(),
        "an absent side projects no nodes: {added:?}"
    );
    assert!(matches!(
        &added.new,
        SideOutcome::Analyzed { present: true, .. }
    ));

    let gone = file_report(report, b"gone.ts");
    let SideOutcome::Analyzed {
        present: gone_new_present,
        changed: gone_new_changed,
        impacted: gone_new_impacted,
        boundaries: gone_new_boundaries,
        projection: gone_new_projection,
        ..
    } = &gone.new
    else {
        panic!("a deleted file's new side must be analyzed: {gone:?}");
    };
    assert!(
        !gone_new_present,
        "the deleted file's new side is absent: {gone:?}"
    );
    assert!(
        gone_new_changed.is_empty()
            && gone_new_impacted.is_empty()
            && gone_new_boundaries.is_empty(),
        "an absent side carries no evidence at all: {gone:?}"
    );
    assert!(
        gone_new_projection.nodes.is_empty(),
        "an absent side projects no nodes: {gone:?}"
    );
    assert!(matches!(
        &gone.old,
        SideOutcome::Analyzed { present: true, .. }
    ));
    handle.shutdown();
}

#[test]
fn an_exact_blob_rename_carries_old_path_and_no_flow_evidence() {
    let fixture = Fixture::new();
    fixture.write("old_name.ts", "export const keep = 1;\n");
    let from = fixture.commit_all("c1");
    git(fixture.root(), &["mv", "old_name.ts", "new_name.ts"]);
    let to = fixture.commit_all("c2");

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range { from, to },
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
    let file = file_report(report, b"new_name.ts");
    assert_eq!(file.status, ChangeStatus::Renamed);
    assert_eq!(file.old_path.as_deref(), Some(b"old_name.ts".as_slice()));

    // Rename detection is the exact-blob rule, so both sides hold identical
    // bytes: the changed ranges are empty, the seed is empty, and the
    // projection is empty on both sides. Pinning that is load-bearing - a
    // pure rename discloses no execution-flow change, and a projection with a
    // wrong side path could not be caught by iterating these empty tables.
    // The rename-source path on non-empty evidence is covered by
    // `projection_tests::a_renamed_old_side_projects_the_rename_source_path_and_node_order`
    // and, end to end, by
    // `a_partially_parsed_rename_names_the_rename_source_on_the_old_side`.
    for (outcome, side) in [(&file.old, "old"), (&file.new, "new")] {
        let SideOutcome::Analyzed {
            changed,
            impacted,
            boundaries,
            projection,
            ..
        } = outcome
        else {
            panic!("both sides of a rename must be analyzed: {file:?}");
        };
        assert!(changed.is_empty(), "{side} side changed nothing: {file:?}");
        assert!(
            impacted.is_empty(),
            "{side} side impacted nothing: {file:?}"
        );
        assert!(
            boundaries.is_empty(),
            "{side} side had no boundaries: {file:?}"
        );
        assert!(
            projection.nodes.is_empty(),
            "{side} side projected no nodes: {file:?}"
        );
    }
    handle.shutdown();
}

#[test]
fn a_local_rename_carries_old_path_and_analyzes_both_sides() {
    // Local rename detection is the exact-blob rule too: the new path's
    // worktree blob must equal the BASE's blob at the deleted path. So a
    // rename entry's two sides are always byte-identical, and the analysis
    // therefore finds nothing to report - documented here so the empty
    // evidence below reads as the invariant it is, not an accident.
    let fixture = Fixture::new();
    fixture.write("a.ts", "function f() {\n  return 1;\n}\n");
    let base = fixture.commit_all("c1");
    git(fixture.root(), &["mv", "a.ts", "b.ts"]);

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Local {
            base_commit: Some(base),
            include_untracked: true,
        },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 4000);
    assert!(
        is_opened(&events),
        "the local session must open: {events:?}"
    );
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"b.ts");
    assert_eq!(file.status, ChangeStatus::Renamed);
    assert_eq!(
        file.old_path.as_deref(),
        Some(b"a.ts".as_slice()),
        "the rename source survives into the analysis: {file:?}"
    );

    for (outcome, side) in [(&file.old, "old"), (&file.new, "new")] {
        let SideOutcome::Analyzed {
            present,
            changed,
            impacted,
            boundaries,
            projection,
            ..
        } = outcome
        else {
            panic!("both sides of a rename must be analyzed: {file:?}");
        };
        assert!(present, "{side} side is present: {file:?}");
        assert!(changed.is_empty(), "{side} side changed nothing: {file:?}");
        assert!(
            impacted.is_empty(),
            "{side} side impacted nothing: {file:?}"
        );
        assert!(
            boundaries.is_empty(),
            "{side} side had no boundaries: {file:?}"
        );
        assert!(
            projection.nodes.is_empty(),
            "{side} side projected no nodes: {file:?}"
        );
    }
    handle.shutdown();
}

#[test]
fn a_partially_parsed_rename_names_the_rename_source_on_the_old_side() {
    // A rename of content that does not parse is the one end-to-end shape
    // where a rename carries analyzable output: the exact-blob rule keeps
    // both sides identical (so the seed and the projections stay empty), but
    // BOTH sides parse partially, and each side's warning must name the bytes
    // that side actually parsed - the rename source on the old side and the
    // new path on the new side. That makes it the only end-to-end observable
    // of an old side's rename-source path, since an exact-blob rename can
    // never have non-empty projections.
    let fixture = Fixture::new();
    fixture.write("broken.ts", "const broken = ;\n");
    let from = fixture.commit_all("c1");
    git(fixture.root(), &["mv", "broken.ts", "gone.ts"]);
    let to = fixture.commit_all("c2");

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range { from, to },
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
    let file = file_report(report, b"gone.ts");
    assert_eq!(file.status, ChangeStatus::Renamed);
    assert_eq!(file.old_path.as_deref(), Some(b"broken.ts".as_slice()));

    for (outcome, side) in [(&file.old, "old"), (&file.new, "new")] {
        let SideOutcome::Analyzed {
            parse_status,
            changed,
            impacted,
            boundaries,
            projection,
            ..
        } = outcome
        else {
            panic!("a renamed broken file must still be analyzed: {file:?}");
        };
        assert_eq!(*parse_status, fd_flow::ParseStatus::PartialParse, "{side}");
        assert_eq!(projection.parse_status, "partialParse", "{side}");
        assert!(changed.is_empty(), "{side} side changed nothing: {file:?}");
        assert!(
            impacted.is_empty(),
            "{side} side impacted nothing: {file:?}"
        );
        assert!(
            boundaries.is_empty(),
            "{side} side had no boundaries: {file:?}"
        );
        assert!(
            projection.nodes.is_empty(),
            "{side} side projected no nodes: {file:?}"
        );
    }

    let partial_notices: Vec<&str> = report
        .notices
        .iter()
        .filter(|notice| notice.message.contains("parsed partially"))
        .map(|notice| notice.message.as_str())
        .collect();
    assert_eq!(
        partial_notices.len(),
        2,
        "one warning per analyzed side: {report:?}"
    );
    assert_eq!(
        partial_notices[0],
        "broken.ts (old): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted"
    );
    assert_eq!(
        partial_notices[1],
        "gone.ts (new): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted"
    );
    handle.shutdown();
}

#[test]
fn a_partial_parse_emits_one_warning_and_still_analyzes() {
    let fixture = Fixture::new();
    fixture.write("seed.ts", "export const seed = 1;\n");
    fixture.commit_all("c1");
    // Broken syntax: tree-sitter recovers with ERROR nodes.
    fixture.write("broken.ts", "export const = ;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"broken.ts");
    let SideOutcome::Analyzed {
        parse_status,
        projection,
        ..
    } = &file.new
    else {
        panic!("a partially parsed file must still be analyzed: {file:?}");
    };
    assert_eq!(*parse_status, fd_flow::ParseStatus::PartialParse);
    assert_eq!(projection.parse_status, "partialParse");
    let module = projection
        .nodes
        .iter()
        .find(|node| node.kind == "module")
        .expect("the changed module container must appear");
    assert!(
        module.partial,
        "an error-recovered module must be marked partial"
    );
    let partial_notices: Vec<_> = report
        .notices
        .iter()
        .filter(|notice| notice.message.contains("parsed partially"))
        .collect();
    assert_eq!(
        partial_notices.len(),
        1,
        "exactly one partial-parse notice: {report:?}"
    );
    assert_eq!(partial_notices[0].level, NoticeLevel::Warning);
    // The contract pins an exact string, not a substring.
    assert_eq!(
        partial_notices[0].message,
        "broken.ts (new): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted",
        "the notice text must match the contract verbatim: {partial_notices:?}"
    );
    handle.shutdown();
}

#[test]
fn partially_parsed_old_and_new_sides_each_emit_one_exact_warning() {
    let fixture = Fixture::new();
    // The committed content is itself broken, so BOTH sides of the diff
    // recover from ERROR nodes and both must disclose it, each with its own
    // side marker.
    fixture.write("broken.ts", "const broken = ;\n");
    fixture.commit_all("c1");
    fixture.write("broken.ts", "const broken2 = ;\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"broken.ts");
    for (outcome, side) in [(&file.old, "old"), (&file.new, "new")] {
        let SideOutcome::Analyzed {
            parse_status,
            projection,
            ..
        } = outcome
        else {
            panic!("a partially parsed side must still be analyzed: {file:?}");
        };
        assert_eq!(*parse_status, fd_flow::ParseStatus::PartialParse, "{side}");
        assert_eq!(projection.parse_status, "partialParse", "{side}");
    }

    let partial_notices: Vec<&str> = report
        .notices
        .iter()
        .filter(|notice| notice.message.contains("parsed partially"))
        .map(|notice| notice.message.as_str())
        .collect();
    assert_eq!(
        partial_notices.len(),
        2,
        "one warning per analyzed side, never one per file: {report:?}"
    );
    assert_eq!(
        partial_notices[0],
        "broken.ts (old): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted"
    );
    assert_eq!(
        partial_notices[1],
        "broken.ts (new): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted"
    );
    handle.shutdown();
}

#[test]
fn a_changed_dependency_impacts_its_importer_across_files() {
    // b.ts changes (g's body); a.ts changes only its module-level
    // tag line, so f is not itself changed: the rail must impact f through
    // the cross-file PossibleCall edge, and the projection must carry the
    // dependency node under its own path.
    let fixture = Fixture::new();
    fixture.write(
        "a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\nexport const tag = 1;\n",
    );
    fixture.write("b.ts", "export function g() { return 1; }\n");
    fixture.commit_all("c1");
    fixture.write("b.ts", "export function g() { return 2; }\n");
    fixture.write(
        "a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\nexport const tag = 2;\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed {
        changed,
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(impacted.len(), 1, "exactly f is impacted: {impacted:?}");
    let impacted = &impacted[0];
    assert_eq!(impacted.callable.path, b"a.ts".as_slice());
    assert!(
        !changed.contains(&impacted.callable),
        "f is impacted, not changed: {impacted:?}"
    );
    // The evidence chain ends at the changed g in the dependency file.
    let last = impacted.via.last().expect("chain ends at the seed");
    assert_eq!(last.path, b"b.ts".as_slice(), "seed path: {last:?}");
    assert!(last.side == RevisionSide::New);
    // The projection carries the external node under its own path.
    let projected = &projection.nodes[projection.impacted[0].via[1]];
    assert_eq!(projected.path, b"b.ts".as_slice());
    assert_eq!(projected.name.as_deref(), Some("g"));
    assert_eq!(projected.kind, "callable");
    // The call site hop is in the importer.
    let site = &projection.nodes[projection.impacted[0].via[0]];
    assert_eq!(site.path, b"a.ts".as_slice());
    assert_eq!(site.callee.as_deref(), Some("g"));
    handle.shutdown();
}

#[test]
fn a_missing_dependency_is_a_notice_and_a_boundary_not_a_failure() {
    let fixture = Fixture::new();
    fixture.write(
        "a.ts",
        "import { g } from \"./missing\";\nexport function f() { g(); return 1; }\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.ts",
        "import { g } from \"./missing\";\nexport function f() { g(); return 2; }\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(
        flow_failed(&events).is_empty(),
        "a missing dependency must not fail the analysis: {events:?}"
    );
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("could not be resolved")),
        "a notice must name the unresolved import: {report:?}"
    );
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    assert_eq!(
        boundaries[0].reason,
        Some(fd_analysis::flow::UnresolvedReason::NoCandidateInFile)
    );
    handle.shutdown();
}

#[test]
fn an_oversized_dependency_is_unavailable_with_a_notice() {
    let fixture = Fixture::new();
    // Over the 1 MB per-file parser budget, with the export at the end.
    let line = b"// pad pad pad pad pad pad pad pad pad pad\n";
    let mut big = Vec::new();
    while big.len() + line.len() <= MAX_PARSER_FILE_BYTES + 1 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"export function g() { return 1; }\n");
    assert!(big.len() > MAX_PARSER_FILE_BYTES);
    fixture.write("big.ts", &big);
    fixture.write(
        "a.ts",
        "import { g } from \"./big\";\nexport function f() { g(); return 1; }\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.ts",
        "import { g } from \"./big\";\nexport function f() { g(); return 2; }\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(
        !flow_ready(&events).is_empty(),
        "an oversized dependency must not fail the analysis: {events:?}"
    );
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("big.ts")
                && notice.message.contains("per-file parser budget")),
        "a notice must name the oversized dependency: {report:?}"
    );
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn first_hit_candidate_wins_over_a_later_extension_seed() {
    // b.ts (earlier extension) is unchanged; b.js (later extension) is a
    // changed seed already in the graph. `./b` must still probe in order
    // and win b.ts -- a changed seed must never shadow an existing
    // earlier candidate, so f is NOT impacted and no b.js node appears.
    let fixture = Fixture::new();
    fixture.write(
        "a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\nexport const tag = 1;\n",
    );
    fixture.write("b.ts", "export function g() { return 1; }\n");
    fixture.write("b.js", "export function g() { return 1; }\n");
    fixture.commit_all("c1");
    fixture.write("b.js", "export function g() { return 2; }\n");
    fixture.write(
        "a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\nexport const tag = 2;\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed {
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert!(
        impacted.is_empty(),
        "first-hit b.ts is unchanged, so f must not be impacted: {impacted:?}"
    );
    assert!(
        projection
            .nodes
            .iter()
            .all(|node| node.path != b"b.js".as_slice()),
        "no b.js node may appear in a.ts evidence: {projection:?}"
    );
    handle.shutdown();
}

#[test]
fn a_local_directory_import_falls_through_to_index() {
    // `./lib` is a directory: probing must fall through to lib/index.ts
    // (whose g calls the changed helper), exactly as on committed sides.
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("lib")).expect("create lib directory");
    fixture.write(
        "a.ts",
        "import { g } from \"./lib\";\nexport function f() { g(); }\nexport const tag = 1;\n",
    );
    fixture.write(
        "lib/index.ts",
        "import { h } from \"./helper\";\nexport function g() { h(); }\n",
    );
    fixture.write("lib/helper.ts", "export function h() { return 1; }\n");
    fixture.commit_all("c1");
    fixture.write("lib/helper.ts", "export function h() { return 2; }\n");
    fixture.write(
        "a.ts",
        "import { g } from \"./lib\";\nexport function f() { g(); }\nexport const tag = 2;\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed {
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        impacted.len(),
        1,
        "f impacted through lib/index.ts: {impacted:?}"
    );
    assert!(
        projection.nodes.iter().any(
            |node| node.path == b"lib/index.ts".as_slice() && node.name.as_deref() == Some("g")
        ),
        "the index module node must be projected: {projection:?}"
    );
    assert!(
        !report
            .notices
            .iter()
            .any(|notice| notice.message.contains("is not a file or symlink")),
        "a directory candidate is not a read failure: {report:?}"
    );
    handle.shutdown();
}

#[test]
fn a_committed_symlink_dependency_is_unavailable_not_a_phantom_module() {
    // link.ts is a git symlink (mode 120000) whose blob is a target path.
    // Importing it must be unavailable+incomplete (poisoning the nested
    // local g), never parsed as an empty phantom module.
    let fixture = Fixture::new();
    fixture.write("target.ts", "export function g() { return 9; }\n");
    fixture.write(
        "a.ts",
        concat!(
            "import { g } from \"./link\";\n",
            "export function f() { function g() { return 0; } g(); return 1; }\n",
        ),
    );
    fixture.write("link-target.txt", &b"target.ts"[..]);
    let blob = git_output(fixture.root(), &["hash-object", "-w", "link-target.txt"]);
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{blob},link.ts"),
        ],
    );
    git(fixture.root(), &["add", "a.ts", "target.ts"]);
    git(fixture.root(), &["commit", "-q", "-m", "c1"]);
    // Only the importer changes in c2; link.ts stays an unchanged symlink.
    fixture.write(
        "a.ts",
        concat!(
            "import { g } from \"./link\";\n",
            "export function f() { function g() { return 0; } g(); return 2; }\n",
        ),
    );
    git(fixture.root(), &["add", "a.ts"]);
    git(fixture.root(), &["commit", "-q", "-m", "c2"]);
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range {
            from: "HEAD~1".to_owned(),
            to: "HEAD".to_owned(),
        },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 8000);
    assert!(is_opened(&events), "range session must open: {events:?}");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("link.ts")
                && notice.message.contains("could not be read")),
        "the symlink target must be noticed unavailable: {report:?}"
    );
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the poisoned call stays a boundary, no phantom PossibleCall: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn a_non_ts_exact_dependency_target_stays_unresolved() {
    // `./b.py` exists and is analyzable Python, but the TS/JS graph slice
    // does not load it: the lookup is incomplete, so the nested local g
    // must not be claimed.
    let fixture = Fixture::new();
    fixture.write("b.py", "def g():\n    return 1\n");
    fixture.write(
        "a.ts",
        concat!(
            "import { g } from \"./b.py\";\n",
            "export function f() { function g() { return 0; } g(); return 1; }\n",
        ),
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.ts",
        concat!(
            "import { g } from \"./b.py\";\n",
            "export function f() { function g() { return 0; } g(); return 2; }\n",
        ),
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn a_changed_python_dependency_impacts_its_importer_across_files() {
    let fixture = Fixture::new();
    fixture.write("a.py", "from b import g\n\ndef f():\n    g()\n\nTAG = 1\n");
    fixture.write("b.py", "def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("b.py", "def g():\n    return 2\n");
    fixture.write("a.py", "from b import g\n\ndef f():\n    g()\n\nTAG = 2\n");
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        changed,
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(impacted.len(), 1, "exactly f is impacted: {impacted:?}");
    let impacted = &impacted[0];
    assert!(!changed.contains(&impacted.callable), "{impacted:?}");
    let last = impacted.via.last().expect("chain ends at the seed");
    assert_eq!(last.path, b"b.py".as_slice(), "seed path: {last:?}");
    let projected = &projection.nodes[projection.impacted[0].via[1]];
    assert_eq!(projected.path, b"b.py".as_slice());
    assert_eq!(projected.name.as_deref(), Some("g"));
    handle.shutdown();
}

#[test]
fn a_python_package_init_reexport_impacts_through_the_implementation() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "a.py",
        "from pkg import g\n\ndef f():\n    g()\n\nTAG = 1\n",
    );
    fixture.write("pkg/__init__.py", "from .impl import g\n");
    fixture.write("pkg/impl.py", "def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("pkg/impl.py", "def g():\n    return 2\n");
    fixture.write(
        "a.py",
        "from pkg import g\n\ndef f():\n    g()\n\nTAG = 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        impacted.len(),
        1,
        "f impacted via pkg/impl.py: {impacted:?}"
    );
    assert!(
        projection
            .nodes
            .iter()
            .any(|node| node.path == b"pkg/impl.py".as_slice() && node.name.as_deref() == Some("g")),
        "the implementation node must be projected: {projection:?}"
    );
    handle.shutdown();
}

#[test]
fn a_namespace_package_submodule_loads_without_an_init_file() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n\nTAG = 1\n",
    );
    fixture.write("pkg/sub.py", "def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("pkg/sub.py", "def g():\n    return 2\n");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n\nTAG = 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed { impacted, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(impacted.len(), 1, "f impacted via pkg/sub.py: {impacted:?}");
    handle.shutdown();
}

#[test]
fn a_missing_relative_python_import_notices_but_absolute_does_not() {
    // Relative specifiers name in-repo modules: a miss is a notice plus a
    // boundary, never a whole-analysis failure. (The importer sits in a
    // package directory so the relative specifier has candidates at all;
    // a root-level script's relative imports resolve nowhere by design.)
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "pkg/a.py",
        "from .missing import g\n\ndef f():\n    g()\n    return 1\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "pkg/a.py",
        "from .missing import g\n\ndef f():\n    g()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(!flow_ready(&events).is_empty(), "{events:?}");
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("could not be resolved")),
        "relative miss must notice: {report:?}"
    );
    handle.shutdown();

    // Absolute specifiers may be external (stdlib/site-packages): quiet.
    let fixture = Fixture::new();
    fixture.write(
        "a.py",
        "from os import getcwd\n\ndef f():\n    getcwd()\n    return 1\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.py",
        "from os import getcwd\n\ndef f():\n    getcwd()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    assert!(
        !report
            .notices
            .iter()
            .any(|notice| notice.message.contains("could not be resolved")),
        "absolute external miss must not notice: {report:?}"
    );
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn a_python_package_wins_over_a_same_named_module_file() {
    // pkg/__init__.py (unchanged) precedes pkg.py (changed seed) in probe
    // order, so `from pkg import g` binds the package's g: no impact.
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "a.py",
        "from pkg import g\n\ndef f():\n    g()\n\nTAG = 1\n",
    );
    fixture.write("pkg/__init__.py", "def g():\n    return 1\n");
    fixture.write("pkg.py", "def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("pkg.py", "def g():\n    return 2\n");
    fixture.write(
        "a.py",
        "from pkg import g\n\ndef f():\n    g()\n\nTAG = 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert!(
        impacted.is_empty(),
        "package-first probing must not impact via pkg.py: {impacted:?}"
    );
    assert!(
        projection
            .nodes
            .iter()
            .all(|node| node.path != b"pkg.py".as_slice()),
        "no pkg.py node may appear: {projection:?}"
    );
    handle.shutdown();
}

#[test]
fn a_python_range_reads_pinned_dependency_bytes() {
    let fixture = Fixture::new();
    fixture.write("a.py", "from b import g\n\ndef f():\n    g()\n\nTAG = 1\n");
    fixture.write("b.py", "def g():\n    return 1\n");
    let c1 = fixture.commit_all("c1");
    fixture.write("b.py", "def g():\n    return 22\n");
    fixture.write("a.py", "from b import g\n\ndef f():\n    g()\n\nTAG = 2\n");
    let c2 = fixture.commit_all("c2");
    fixture.write("b.py", "def g():\n    return 333\n");
    let _c3 = fixture.commit_all("c3");

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range {
            from: c1.clone(),
            to: c2.clone(),
        },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 8000);
    assert!(is_opened(&events), "range session must open: {events:?}");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        impacted.len(),
        1,
        "f impacted via pinned b.py: {impacted:?}"
    );
    // The seed node's byte range comes from c2's b.py (return 22), never
    // c3/HEAD's (return 333).
    let seed_index = projection.impacted[0].via[1];
    let seed = &projection.nodes[seed_index];
    assert_eq!(seed.path, b"b.py".as_slice());
    assert_eq!(
        seed.end_byte, 22,
        "seed range must be c2's (return 22, no trailing newline), not HEAD's: {seed:?}"
    );
    handle.shutdown();
}

#[test]
fn an_intermediate_plain_module_shadows_submodule_imports_end_to_end() {
    // pkg.py (unchanged) beside pkg/sub.py (changed): `from pkg.sub
    // import g` fails in CPython ('pkg' is not a package), so the caller
    // must not be impacted through sub.py.
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n    return 1\n",
    );
    fixture.write("pkg.py", "def g():\n    return 0\n");
    fixture.write("pkg/sub.py", "def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("pkg/sub.py", "def g():\n    return 2\n");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        impacted,
        boundaries,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert!(
        impacted.is_empty(),
        "shadowed submodule must not impact: {impacted:?}"
    );
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn duplicate_missing_import_notices_are_reported_once_per_side() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "pkg/a.py",
        "from .missing import g, h\n\ndef f():\n    g()\n    h()\n    return 1\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "pkg/a.py",
        "from .missing import g, h\n\ndef f():\n    g()\n    h()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let missing: Vec<&str> = report
        .notices
        .iter()
        .map(|notice| notice.message.as_str())
        .filter(|message| message.contains("could not be resolved"))
        .collect();
    assert_eq!(
        missing.len(),
        2,
        "one notice per side, not per imported name: {missing:?}"
    );
    handle.shutdown();
}

#[test]
fn an_oversized_fallback_submodule_still_notices() {
    // `from pkg import sub` combined-probes pkg/sub.py as the silent
    // fallback; when that existing file is oversized the per-target
    // warning must still fire (silence is only for missing candidates).
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    let line = b"# pad pad pad pad pad pad pad pad pad pad\n";
    let mut big = Vec::new();
    while big.len() + line.len() <= MAX_PARSER_FILE_BYTES + 1 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"def g():\n    return 1\n");
    assert!(big.len() > MAX_PARSER_FILE_BYTES);
    fixture.write("pkg/sub.py", &big);
    fixture.write(
        "a.py",
        "from pkg import sub\n\ndef f():\n    sub()\n    return 1\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.py",
        "from pkg import sub\n\ndef f():\n    sub()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(!flow_ready(&events).is_empty(), "{events:?}");
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("pkg/sub.py")
                && notice.message.contains("per-file parser budget")),
        "oversized fallback target must notice: {report:?}"
    );
    handle.shutdown();
}

#[test]
fn a_package_init_beside_a_plain_module_file_is_not_shadowed() {
    // C4: `pkg/__init__.py` exists next to `pkg.py`, so `pkg` is a package
    // and `from pkg.sub import g` resolves to pkg/sub.py -- the sibling
    // `pkg.py` is a different top-level module, not a shadow, and is never
    // probed or charged.
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n\nTAG = 1\n",
    );
    fixture.write("pkg.py", "def g():\n    return 0\n");
    fixture.write("pkg/__init__.py", "VALUE = 1\n");
    fixture.write("pkg/sub.py", "def g():\n    return 1\n");
    fixture.commit_all("c1");
    fixture.write("pkg/sub.py", "def g():\n    return 2\n");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n\nTAG = 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        impacted,
        projection,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        impacted.len(),
        1,
        "f must be impacted via pkg/sub.py, not rejected by the sibling pkg.py: {impacted:?}"
    );
    let last = impacted[0].via.last().expect("chain ends at the seed");
    assert_eq!(last.path, b"pkg/sub.py".as_slice(), "seed path: {last:?}");
    assert!(
        projection
            .nodes
            .iter()
            .all(|node| node.path != b"pkg.py".as_slice()),
        "the sibling pkg.py must never load: {projection:?}"
    );
    handle.shutdown();
}

#[test]
fn a_non_binding_package_init_still_probes_its_submodule_fallback() {
    // C5: `pkg/__init__.py` exists but does not bind `sub`, so CPython
    // falls back to importing `pkg/sub.py`. The loader must probe the
    // joined candidate: an oversized submodule behind a non-binding init
    // still earns its per-target notice. (The submodule-terminal lookup
    // itself is pinned by the hand-built graph tests in
    // `flow_cross_file.rs`; the report carries no resolution surface for a
    // module binding, so the probe -- and its notice -- is the end-to-end
    // observable.)
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    let line = b"# pad pad pad pad pad pad pad pad pad pad\n";
    let mut big = Vec::new();
    while big.len() + line.len() <= MAX_PARSER_FILE_BYTES + 1 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"X = 1\n");
    assert!(big.len() > MAX_PARSER_FILE_BYTES);
    fixture.write("pkg/sub.py", &big);
    fixture.write("pkg/__init__.py", "VALUE = 1\n");
    fixture.write(
        "a.py",
        "from pkg import sub\n\ndef f():\n    sub()\n    return 1\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.py",
        "from pkg import sub\n\ndef f():\n    sub()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(!flow_ready(&events).is_empty(), "{events:?}");
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("pkg/sub.py")
                && notice.message.contains("per-file parser budget")),
        "the fallback submodule behind a non-binding init must be probed and noticed: {report:?}"
    );
    handle.shutdown();
}

#[test]
fn a_shadowed_submodule_is_neither_charged_nor_noticed() {
    // M4: `pkg.py` exists without `pkg/__init__.py`, so `from pkg.sub
    // import g` fails in CPython and `pkg/sub.py` is unreachable: the
    // loader must not probe it -- and must not notice it -- even when it
    // is oversized.
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root().join("pkg")).expect("create pkg directory");
    let line = b"# pad pad pad pad pad pad pad pad pad pad\n";
    let mut big = Vec::new();
    while big.len() + line.len() <= MAX_PARSER_FILE_BYTES + 1 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"def g():\n    return 1\n");
    assert!(big.len() > MAX_PARSER_FILE_BYTES);
    fixture.write("pkg.py", "def g():\n    return 0\n");
    fixture.write("pkg/sub.py", &big);
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n    return 1\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.py",
        "from pkg.sub import g\n\ndef f():\n    g()\n    return 2\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(!flow_ready(&events).is_empty(), "{events:?}");
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .all(|notice| !notice.message.contains("pkg/sub.py")),
        "the unreachable submodule must stay uncharged and un-noticed: {report:?}"
    );
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed {
        impacted,
        boundaries,
        ..
    } = &file.new
    else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert!(
        impacted.is_empty(),
        "the shadowed specifier must not impact: {impacted:?}"
    );
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn a_gitlink_import_target_falls_through_like_a_directory() {
    // M3: a committed gitlink (mode 160000) at an import target names a
    // commit in another repository whose object may not exist here. The
    // gitlink is unchanged between the two revisions (so it is not a
    // changed entry and the manifest skip never fires), which puts the
    // dependency probe in front of it: the probe must treat the gitlink as
    // a directory and fall through to later candidates instead of failing
    // on the absent commit object.
    let fixture = Fixture::new();
    fixture.write(
        "a.ts",
        "import { x } from \"./vendor\";\nexport function f() { function x() { return 0; } x(); return 1; }\n",
    );
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,0123456789abcdef0123456789abcdef01234567,vendor",
        ],
    );
    git(fixture.root(), &["add", "a.ts"]);
    git(fixture.root(), &["commit", "-q", "-m", "c1"]);
    let from = git_output(fixture.root(), &["rev-parse", "HEAD"]);
    fixture.write(
        "a.ts",
        "import { x } from \"./vendor\";\nexport function f() { function x() { return 0; } x(); return 2; }\n",
    );
    git(fixture.root(), &["add", "a.ts"]);
    git(fixture.root(), &["commit", "-q", "-m", "c2"]);
    let to = git_output(fixture.root(), &["rev-parse", "HEAD"]);

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range { from, to },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 8000);
    assert!(is_opened(&events), "range session must open: {events:?}");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(flow_failed(&events).is_empty(), "{events:?}");
    let report = flow_ready(&events)[0];
    assert!(
        report
            .notices
            .iter()
            .all(|notice| !notice.message.contains("could not be read")),
        "a gitlink target must not fail on the absent commit object: {report:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("could not be resolved")),
        "the specifier falls through to a visible miss: {report:?}"
    );
    let file = file_report(report, b"a.ts");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn a_changed_symlink_is_not_parsed_as_source() {
    // C8: the new side of `link.ts` is a symlink (mode 120000) whose blob
    // is a target path. Its bytes must never be parsed as source: both
    // sides are skipped with a stated reason.
    let fixture = Fixture::new();
    fixture.write("link.ts", "export function g() { return 1; }\n");
    let from = fixture.commit_all("c1");
    fixture.write("link-target.txt", &b"target.ts"[..]);
    let blob = git_output(fixture.root(), &["hash-object", "-w", "link-target.txt"]);
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{blob},link.ts"),
        ],
    );
    git(fixture.root(), &["commit", "-q", "-m", "c2"]);
    let to = git_output(fixture.root(), &["rev-parse", "HEAD"]);

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range { from, to },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 8000);
    assert!(is_opened(&events), "range session must open: {events:?}");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(flow_failed(&events).is_empty(), "{events:?}");
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"link.ts");
    assert!(
        matches!(
            file.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "the symlink side must be skipped, never parsed: {file:?}"
    );
    assert!(
        matches!(
            file.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "a suppressed side suppresses both sides: {file:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("link.ts") && notice.message.contains("symlink")),
        "the symlink skip must state its reason: {report:?}"
    );
    handle.shutdown();
}

#[cfg(unix)]
#[test]
fn a_local_symlink_is_not_parsed_as_source() {
    // C8 (worktree side): a committed regular file replaced in the
    // worktree by a real symlink. The symlink's target bytes are a path,
    // not source: the side is skipped with a stated reason instead of
    // parsed.
    let fixture = Fixture::new();
    fixture.write("target.ts", "export function g() { return 1; }\n");
    fixture.write("link.ts", "export function h() { return 2; }\n");
    fixture.commit_all("c1");
    fs::remove_file(fixture.root().join("link.ts")).expect("remove link.ts");
    // Unix has one `symlink` (the kernel does not distinguish file from
    // directory targets); `symlink_file`/`symlink_dir` are Windows-only.
    std::os::unix::fs::symlink(
        fixture.root().join("target.ts"),
        fixture.root().join("link.ts"),
    )
    .expect("create symlink");

    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    assert!(
        flow_failed(&events).is_empty(),
        "a symlink is a per-file condition: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"link.ts");
    assert!(
        matches!(
            file.new,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "the symlink side must be skipped, never parsed: {file:?}"
    );
    assert!(
        matches!(
            file.old,
            SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget
            }
        ),
        "a suppressed side suppresses both sides: {file:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|notice| notice.message.contains("link.ts") && notice.message.contains("symlink")),
        "the symlink skip must state its reason: {report:?}"
    );
    handle.shutdown();
}

/// The dependency notices for one target and reason, in report order.
fn dependency_notices<'a>(
    report: &'a FileImpactReport,
    target: &str,
    reason: &str,
) -> Vec<&'a fd_core::Notice> {
    report
        .notices
        .iter()
        .filter(|notice| notice.message.contains(target) && notice.message.contains(reason))
        .collect()
}

#[test]
fn an_oversized_dependency_notices_once_per_side() {
    // C6: the oversized-target notice carries the side marker, so the same
    // problem on the old and new sides is two notices instead of one
    // collapsed entry (ADR 0010: one warning per target per side).
    let fixture = Fixture::new();
    let line = b"// pad pad pad pad pad pad pad pad pad pad\n";
    let mut big = Vec::new();
    while big.len() + line.len() <= MAX_PARSER_FILE_BYTES + 1 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"export function g() { return 1; }\n");
    assert!(big.len() > MAX_PARSER_FILE_BYTES);
    fixture.write("big.ts", &big);
    fixture.write(
        "a.ts",
        "import { g } from \"./big\";\nexport function f() { g(); return 1; }\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.ts",
        "import { g } from \"./big\";\nexport function f() { g(); return 2; }\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    let report = flow_ready(&events)[0];
    let notices = dependency_notices(report, "big.ts", "per-file parser budget");
    assert_eq!(
        notices.len(),
        2,
        "one oversized notice per side: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(old)")),
        "the old side must be marked: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(new)")),
        "the new side must be marked: {notices:?}"
    );
    handle.shutdown();
}

#[test]
fn a_binary_dependency_notices_once_per_side() {
    let fixture = Fixture::new();
    fixture.write("bin.ts", b"export const x = 1;\x00\x01\x02\n");
    fixture.write(
        "a.ts",
        "import { x } from \"./bin\";\nexport function f() { x(); return 1; }\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.ts",
        "import { x } from \"./bin\";\nexport function f() { x(); return 2; }\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let notices = dependency_notices(report, "bin.ts", "binary");
    assert_eq!(notices.len(), 2, "one binary notice per side: {notices:?}");
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(old)")),
        "the old side must be marked: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(new)")),
        "the new side must be marked: {notices:?}"
    );
    handle.shutdown();
}

#[test]
fn an_invalid_utf8_dependency_notices_once_per_side() {
    let fixture = Fixture::new();
    // Invalid UTF-8 without a NUL byte: not binary, but unparseable.
    fixture.write("bad.ts", b"export function g() { return \xff\xfe; }\n");
    fixture.write(
        "a.ts",
        "import { g } from \"./bad\";\nexport function f() { g(); return 1; }\n",
    );
    fixture.commit_all("c1");
    fixture.write(
        "a.ts",
        "import { g } from \"./bad\";\nexport function f() { g(); return 2; }\n",
    );
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let notices = dependency_notices(report, "bad.ts", "not valid UTF-8");
    assert_eq!(
        notices.len(),
        2,
        "one invalid-UTF-8 notice per side: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(old)")),
        "the old side must be marked: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(new)")),
        "the new side must be marked: {notices:?}"
    );
    handle.shutdown();
}

#[test]
fn an_unreadable_symlink_dependency_notices_once_per_side() {
    // The unreadable case: a committed symlink target is refused by the
    // probe on both sides of a range, and each side's refusal is its own
    // marked notice.
    let fixture = Fixture::new();
    fixture.write(
        "a.ts",
        "import { g } from \"./link\";\nexport function f() { g(); return 1; }\n",
    );
    fixture.write("link-target.txt", &b"target.ts"[..]);
    let blob = git_output(fixture.root(), &["hash-object", "-w", "link-target.txt"]);
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{blob},link.ts"),
        ],
    );
    git(fixture.root(), &["add", "a.ts"]);
    git(fixture.root(), &["commit", "-q", "-m", "c1"]);
    let from = git_output(fixture.root(), &["rev-parse", "HEAD"]);
    fixture.write(
        "a.ts",
        "import { g } from \"./link\";\nexport function f() { g(); return 2; }\n",
    );
    git(fixture.root(), &["add", "a.ts"]);
    git(fixture.root(), &["commit", "-q", "-m", "c2"]);
    let to = git_output(fixture.root(), &["rev-parse", "HEAD"]);

    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range { from, to },
        generation: 1,
    });
    let events = drain_until(&handle, is_opened, 8000);
    assert!(is_opened(&events), "range session must open: {events:?}");
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 8000);
    let report = flow_ready(&events)[0];
    let notices = dependency_notices(report, "link.ts", "could not be read");
    assert_eq!(
        notices.len(),
        2,
        "one unreadable notice per side: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(old)")),
        "the old side must be marked: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.message.contains("(new)")),
        "the new side must be marked: {notices:?}"
    );
    handle.shutdown();
}

#[test]
fn a_pathologically_long_python_specifier_does_not_exhaust_memory() {
    // C7: a sub-1 MB Python file importing a 50,000-segment specifier must
    // complete -- the segment cap refuses it as unavailable before any
    // O(k^2) intermediate path is built -- and the call stays a boundary.
    // Before the cap the loader built ~1.25 GB of path bytes and died; this
    // test is fast on the fixed code and is the safety net for that.
    let fixture = Fixture::new();
    let segments = "a.".repeat(50_000);
    let segments = segments.trim_end_matches('.');
    let source = format!("from {segments} import x\n\ndef f():\n    x()\n    return 1\n");
    assert!(
        source.len() < MAX_PARSER_FILE_BYTES,
        "the fixture must stay under the per-file parser budget: {}",
        source.len()
    );
    fixture.write("a.py", &source);
    fixture.commit_all("c1");
    let changed = source.replace("return 1", "return 2");
    fixture.write("a.py", &changed);
    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(
        !flow_ready(&events).is_empty(),
        "the analysis must complete, not hang or exhaust memory: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"a.py");
    let SideOutcome::Analyzed { boundaries, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        boundaries.len(),
        1,
        "the call stays a boundary: {boundaries:?}"
    );
    handle.shutdown();
}

#[test]
fn a_depth_budget_file_completes_on_the_engine_worker() {
    // The engine worker runs on a 16 MiB stack (WORKER_STACK_SIZE): flow
    // analysis recurses to the workspace depth budget (2048) and a debug
    // build's frames are large, so the platform default (2 MiB) would turn a
    // deep-but-legal file into a stack overflow. This drives a file nested
    // far past the budget through the real worker: the extractor stops at the
    // depth cap (PartialParse) and the worker must complete, not overflow.
    // The nested-bracket shape is the one fd-flow's own depth test proves
    // parses within 4 MiB, so the 16 MiB worker has ample headroom.
    let fixture = Fixture::new();
    let source = format!(
        "export const {}1{} = y;\n",
        "[".repeat(65_536),
        "]".repeat(65_536)
    );
    assert!(
        source.len() < MAX_PARSER_FILE_BYTES,
        "the fixture must stay under the per-file parser budget: {}",
        source.len()
    );
    fixture.write("main.ts", "export const a = 1;\n");
    fixture.commit_all("c1");
    fixture.write("main.ts", &source);

    let handle = spawn(fixture.root());
    open_local(&handle);
    handle.send(EngineCommand::AnalyzeFlow { generation: 1 });

    let events = drain_until(&handle, |events| !flow_ready(events).is_empty(), 30000);
    assert!(
        !flow_ready(&events).is_empty(),
        "the worker must complete a depth-budget file, not overflow: {events:?}"
    );
    let report = flow_ready(&events)[0];
    let file = file_report(report, b"main.ts");
    let SideOutcome::Analyzed { parse_status, .. } = &file.new else {
        panic!("the new side must be analyzed: {file:?}");
    };
    assert_eq!(
        *parse_status,
        fd_flow::ParseStatus::PartialParse,
        "the depth cap makes the file a partial parse"
    );
    handle.shutdown();
}
