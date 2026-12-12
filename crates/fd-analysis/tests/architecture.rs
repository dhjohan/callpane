//! Architectural tests for the engine: the invariants that are correctness
//! lies when they break, not bugs that merely look bad.
//!
//! Each test here corresponds to an error this project already made, or could
//! make again, and to a rule in `docs/guardrails.md`:
//!
//! 1. A session's revisions are pinned once. A ref that moves between opening
//!    a session and selecting a file must not change the bytes shown.
//! 2. Every semantic field of [`DiffTarget`] reaches the manifest. A field that
//!    reaches the identity key but not the analysis makes the identity a lie.
//! 3. Dropping a selection is data, never silence.
//! 4. `Shutdown` is a bounded operation for its caller.
//!
//! The Git CLI is used only for fixture setup; these test-only processes are
//! not part of the shipped library.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use fd_analysis::{EngineCommand, EngineHandle, EngineUiEvent, SourceView, open_snapshot};
use fd_core::DiffTarget;
use fd_git::RepoContext;
use fd_git::manifest::{EngineSessionSnapshot, SessionManifest};
use tempfile::TempDir;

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

    fn write(&self, relative: &str, bytes: &[u8]) {
        fs::write(self.root.join(relative), bytes).expect("write fixture file");
    }

    /// Stage everything and commit, returning the new commit OID.
    fn commit_all(&self, message: &str) -> String {
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-q", "-m", message]);
        git(&self.root, &["rev-parse", "HEAD"])
    }

    /// Point a ref at a commit without moving HEAD.
    fn update_ref(&self, reference: &str, commit: &str) {
        git(&self.root, &["update-ref", reference, commit]);
    }

    fn context(&self) -> RepoContext {
        RepoContext::discover(self.root()).expect("discover fixture repository")
    }
}

/// A local target with explicit semantic fields.
fn local_target(base_commit: Option<&str>, include_untracked: bool) -> DiffTarget {
    DiffTarget::Local {
        base_commit: base_commit.map(str::to_owned),
        include_untracked,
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

fn snapshots(events: &[EngineUiEvent]) -> Vec<&EngineSessionSnapshot> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineUiEvent::SessionOpened(snapshot) => Some(&**snapshot),
            _ => None,
        })
        .collect()
}

fn ready(events: &[EngineUiEvent]) -> Vec<&SourceView> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineUiEvent::SourceViewReady(view) => Some(view),
            _ => None,
        })
        .collect()
}

fn failures(events: &[EngineUiEvent]) -> Vec<&EngineUiEvent> {
    events
        .iter()
        .filter(|event| matches!(event, EngineUiEvent::SourceViewFailed { .. }))
        .collect()
}

/// One snapshot for a headless target, asserted to exist.
fn headless_snapshot(repo: &RepoContext, target: &DiffTarget) -> EngineSessionSnapshot {
    let snapshot = open_snapshot(repo, target).expect("the headless snapshot must build");
    assert_eq!(
        snapshot.target, *target,
        "the snapshot echoes its own target"
    );
    snapshot.as_ref().clone()
}

// A three-commit fixture: f.ts changes in every commit, so each commit has
// different bytes for it.
fn moving_refs_fixture() -> (Fixture, String, String, String) {
    let fixture = Fixture::new();
    fixture.write("f.ts", b"v1\n");
    let c1 = fixture.commit_all("c1");
    fixture.write("f.ts", b"v2\n");
    let c2 = fixture.commit_all("c2");
    fixture.write("f.ts", b"v3\n");
    let c3 = fixture.commit_all("c3");
    fixture.update_ref("refs/heads/left", &c1);
    fixture.update_ref("refs/heads/right", &c2);
    (fixture, c1, c2, c3)
}

#[test]
fn local_target_base_commit_reaches_the_manifest() {
    let fixture = Fixture::new();
    fixture.write("a.ts", b"v1\n");
    let c1 = fixture.commit_all("c1");
    fixture.write("a.ts", b"v2\n");
    let c2 = fixture.commit_all("c2");
    fixture.write("untracked.txt", b"u\n");
    let context = fixture.context();

    // An explicit base must pin that commit, not the repository default.
    let snapshot = headless_snapshot(&context, &local_target(Some(&c1), true));
    let SessionManifest::Local(manifest) = &*snapshot.manifest else {
        panic!("a local target must build a local manifest: {:?}", snapshot);
    };
    assert_eq!(
        manifest.base.to_string(),
        c1,
        "base_commit must select the base revision the target names"
    );

    // The default base is HEAD, and it is a different question.
    let default = headless_snapshot(&context, &local_target(None, true));
    let SessionManifest::Local(default_manifest) = &*default.manifest else {
        panic!("a local target must build a local manifest: {default:?}");
    };
    assert_eq!(default_manifest.base.to_string(), c2);
    assert_ne!(
        snapshot.identity(),
        default.identity(),
        "targets that differ only in base_commit are different sessions"
    );
}

#[test]
fn include_untracked_reaches_the_manifest() {
    let fixture = Fixture::new();
    fixture.write("tracked.rs", b"fn main() {}\n");
    fixture.commit_all("c1");
    fixture.write("untracked.rs", b"fn untracked() {}\n");
    let context = fixture.context();

    let included = headless_snapshot(&context, &local_target(None, true));
    let SessionManifest::Local(manifest) = &*included.manifest else {
        panic!("a local target must build a local manifest: {included:?}");
    };
    assert!(
        manifest
            .entries
            .iter()
            .any(|entry| entry.path == b"untracked.rs"),
        "include_untracked = true must show the untracked file"
    );

    let excluded = headless_snapshot(&context, &local_target(None, false));
    let SessionManifest::Local(manifest) = &*excluded.manifest else {
        panic!("a local target must build a local manifest: {excluded:?}");
    };
    assert!(
        !manifest
            .entries
            .iter()
            .any(|entry| entry.path == b"untracked.rs"),
        "include_untracked = false must hide the untracked file"
    );
}

#[test]
fn a_ref_moving_between_open_and_select_cannot_change_source_bytes() {
    let (fixture, _c1, _c2, c3) = moving_refs_fixture();
    let handle = EngineHandle::spawn(fixture.context(), |_| {});
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range {
            from: "left".to_owned(),
            to: "right".to_owned(),
        },
        generation: 1,
    });
    let events = drain_until(&handle, |events| !snapshots(events).is_empty(), 4000);
    assert!(
        !snapshots(&events).is_empty(),
        "the session must open: {events:?}"
    );

    // Both endpoints move after the session pinned them. The session must keep
    // answering from the OIDs its manifest was built from.
    fixture.update_ref("refs/heads/left", &c3);
    fixture.update_ref("refs/heads/right", &c3);
    handle.send(EngineCommand::Select {
        path: b"f.ts".to_vec(),
        request_id: 1,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    let view = ready(&events)
        .into_iter()
        .next()
        .expect("the selection must produce a source view");
    assert_eq!(view.side, fd_core::RevisionSide::New);
    assert_eq!(
        view.bytes, b"v2\n",
        "the new side must come from the pinned to commit, not the moved ref"
    );
    handle.shutdown();
}

#[test]
fn a_local_deleted_file_reads_the_pinned_base_when_head_moves() {
    let fixture = Fixture::new();
    fixture.write("gone.ts", b"v1\n");
    fixture.write("keep.ts", b"k\n");
    let c1 = fixture.commit_all("c1");
    git(fixture.root(), &["rm", "-q", "gone.ts"]);
    fixture.commit_all("c2");

    let handle = EngineHandle::spawn(fixture.context(), |_| {});
    handle.send(EngineCommand::Open {
        target: local_target(Some(&c1), true),
        generation: 1,
    });
    let events = drain_until(&handle, |events| !snapshots(events).is_empty(), 4000);
    assert!(
        !snapshots(&events).is_empty(),
        "the session must open: {events:?}"
    );

    // HEAD moves on and re-adds the file the session knows as deleted. The old
    // side must stay the pinned base commit.
    fixture.write("gone.ts", b"v3\n");
    fixture.commit_all("c3");
    handle.send(EngineCommand::Select {
        path: b"gone.ts".to_vec(),
        request_id: 1,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    let view = ready(&events)
        .into_iter()
        .next()
        .expect("the deleted file must produce a source view");
    assert_eq!(view.side, fd_core::RevisionSide::Old);
    assert_eq!(
        view.bytes, b"v1\n",
        "the old side must come from the pinned base, not the moved HEAD"
    );
    handle.shutdown();
}

#[test]
fn a_selection_that_leaves_the_manifest_is_reported_not_silently_dropped() {
    let fixture = Fixture::new();
    fixture.write("tracked.rs", b"fn main() {}\n");
    fixture.commit_all("c1");
    fixture.write("untracked.rs", b"fn untracked() {}\n");

    let handle = EngineHandle::spawn(fixture.context(), |_| {});
    handle.send(EngineCommand::Open {
        target: local_target(None, true),
        generation: 1,
    });
    handle.send(EngineCommand::Select {
        path: b"untracked.rs".to_vec(),
        request_id: 7,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    assert_eq!(ready(&events).len(), 1, "the untracked file must load");

    // The selected path stops being a change at all: no HEAD entry, no worktree
    // entry. The UI is told its selection is gone instead of keeping a view
    // for a file the active manifest no longer contains.
    fs::remove_file(fixture.root().join("untracked.rs")).expect("remove the selected file");
    handle.send(EngineCommand::Reload { generation: 2 });
    let events = drain_until(&handle, |events| !failures(events).is_empty(), 4000);
    let EngineUiEvent::SourceViewFailed { path, reason, .. } = failures(&events)[0] else {
        unreachable!("filtered to failures")
    };
    assert_eq!(path, b"untracked.rs");
    assert!(
        reason.contains("no longer part of the active manifest"),
        "the failure must say why the selection was dropped: {reason}"
    );
    handle.shutdown();
}

#[test]
fn an_open_failure_is_its_own_outcome_never_a_failed_selection() {
    // An unresolvable range endpoint must reach the UI as "this open failed",
    // not as a selection failure with an empty path (an earlier version reused
    // SourceViewFailed { path: [], request_id: 0 }, which made a repository or
    // revision error render as a file-selection error).
    let fixture = Fixture::new();
    fixture.write("f.ts", b"v1\n");
    fixture.commit_all("c1");

    let handle = EngineHandle::spawn(fixture.context(), |_| {});
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range {
            from: "definitely-not-a-revision".to_owned(),
            to: "HEAD".to_owned(),
        },
        generation: 5,
    });
    let events = drain_until(
        &handle,
        |events| {
            events
                .iter()
                .any(|event| matches!(event, EngineUiEvent::OpenFailed { .. }))
        },
        4000,
    );
    let Some(EngineUiEvent::OpenFailed { generation, reason }) = events
        .iter()
        .find(|event| matches!(event, EngineUiEvent::OpenFailed { .. }))
    else {
        panic!("an unresolvable range must produce an open failure, got {events:?}");
    };
    assert_eq!(
        *generation, 5,
        "the failure belongs to the open's generation"
    );
    assert!(!reason.is_empty(), "the failure must say why: {reason}");
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, EngineUiEvent::SourceViewFailed { path, .. } if path.is_empty())),
        "no empty-path selection failure may stand in for an open failure: {events:?}"
    );
    handle.shutdown();
}

#[test]
fn sending_shutdown_never_blocks_the_caller() {
    // How long the sink stalls the worker, which keeps the bounded command
    // queue full. Bounded on purpose: a regression here must fail the test,
    // never hang it.
    const SINK_STALL: Duration = Duration::from_secs(3);
    let fixture = Fixture::new();
    fixture.write("a.ts", b"export const a = 1;\n");
    fixture.commit_all("c1");
    let context = fixture.context();

    // The first event stalls the worker inside the sink, so nothing drains the
    // bounded command queue for SINK_STALL.
    let (entered_tx, entered_rx) = channel::<()>();
    let stalled = AtomicBool::new(false);
    let handle = EngineHandle::spawn(context, move |_event| {
        if !stalled.swap(true, Ordering::SeqCst) {
            let _ = entered_tx.send(());
            thread::sleep(SINK_STALL);
        }
    });

    handle.send(EngineCommand::Open {
        target: local_target(None, true),
        generation: 1,
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker must reach the event sink");

    // Fill the bounded queue while the worker cannot drain it.
    let mut queued = 0;
    for _ in 0..200 {
        if !handle.send(EngineCommand::Select {
            path: b"a.ts".to_vec(),
            request_id: 1,
        }) {
            break;
        }
        queued += 1;
    }
    assert!(
        queued > 0,
        "the queue must accept commands while the worker is stalled (queued {queued})"
    );

    // A blocked caller is the bug: the command is dropped with a bounded wait,
    // and `shutdown` still terminates the worker through the stop flag. The
    // reported outcome is what a UI would act on, so it is part of the contract.
    let started = Instant::now();
    let accepted = handle.send(EngineCommand::Shutdown);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "Shutdown must never block the caller, even on a full command queue \
         (took {elapsed:?}); the worker was stalled for {SINK_STALL:?}"
    );
    assert!(
        !accepted,
        "a full command queue must report the dropped Shutdown, not claim success"
    );
    handle.shutdown();
}

#[test]
fn headless_and_session_reads_agree_on_a_target() {
    let fixture = Fixture::new();
    fixture.write("f.ts", b"v1\n");
    fixture.commit_all("c1");
    fixture.write("f.ts", b"v2\n");
    fixture.commit_all("c2");
    fixture.write("untracked.ts", b"u\n");
    let context = fixture.context();
    let target = DiffTarget::Range {
        from: "HEAD~1".to_owned(),
        to: "HEAD".to_owned(),
    };

    let headless = open_snapshot(&context, &target).expect("the headless snapshot must build");
    let handle = EngineHandle::spawn(context.clone(), |_| {});
    handle.send(EngineCommand::Open {
        target: target.clone(),
        generation: 1,
    });
    let events = drain_until(&handle, |events| !snapshots(events).is_empty(), 4000);
    let session = snapshots(&events)
        .into_iter()
        .next()
        .expect("the session must open");
    assert_eq!(
        &*headless.manifest, &*session.manifest,
        "the headless read and the session must analyze the target identically"
    );
    assert_eq!(headless.target, session.target);
    assert_eq!(session.generation, 1);
    handle.shutdown();
}

#[test]
fn headless_snapshot_identity_names_the_pinned_oids_not_the_mutable_revision_names() {
    let (fixture, c1, c2, c3) = moving_refs_fixture();
    let context = fixture.context();
    let range = DiffTarget::Range {
        from: "left".to_owned(),
        to: "right".to_owned(),
    };

    let before = open_snapshot(&context, &range).expect("the headless snapshot must build");
    assert!(
        before.identity().contains(&c1),
        "identity: {}",
        before.identity()
    );
    assert!(
        before.identity().contains(&c2),
        "identity: {}",
        before.identity()
    );

    // The same names resolve to different OIDs after both endpoints move. A
    // headless read has no generation to distinguish the two reads, so the
    // pinned OIDs must be part of the identity.
    fixture.update_ref("refs/heads/left", &c3);
    fixture.update_ref("refs/heads/right", &c3);
    let after = open_snapshot(&context, &range).expect("the headless snapshot must build");
    assert_ne!(
        before.identity(),
        after.identity(),
        "the same revision names moving to other OIDs must not share identity"
    );
    assert!(
        after.identity().contains(&c3),
        "identity: {}",
        after.identity()
    );

    // A local base commit behaves the same way: the default base is HEAD, so
    // moving HEAD moves the pinned base the identity names.
    let local = local_target(None, true);
    let local_before = open_snapshot(&context, &local).expect("the local snapshot must build");
    fixture.write("g.ts", b"g\n");
    let c4 = fixture.commit_all("c4");
    let local_after = open_snapshot(&context, &local).expect("the local snapshot must build");
    assert_ne!(
        local_before.identity(),
        local_after.identity(),
        "a moved default base must not share identity across reads"
    );
    assert!(
        local_after.identity().contains(&c4),
        "identity: {}",
        local_after.identity()
    );
}
