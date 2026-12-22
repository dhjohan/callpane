//! Lifecycle and selection-correctness tests for the engine worker.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use fd_analysis::{EngineCommand, EngineHandle, EngineUiEvent, ProgressState};
use fd_core::DiffTarget;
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
        fs::write(root.join("a.ts"), "export const a = 1;\n").expect("write a.ts");
        fs::write(root.join("b.rs"), "pub fn b() {}\n").expect("write b.rs");
        fs::write(root.join("gone.ts"), "gone\n").expect("write gone.ts");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "initial commit"]);
        // Deleted from the worktree and staged as a deletion.
        git(&root, &["rm", "gone.ts"]);
        // One staged modification and one unstaged modification, plus untracked.
        fs::write(root.join("b.rs"), "pub fn b() { let x = 2; }\n").expect("edit b.rs");
        fs::write(root.join("a.ts"), "export const a = 2;\n").expect("edit a.ts");
        fs::write(root.join("c.py"), "c = 3\n").expect("write untracked c.py");
        Self { _temp: temp, root }
    }

    fn root(&self) -> &Path {
        &self.root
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

fn opened(events: &[EngineUiEvent]) -> Vec<&EngineUiEvent> {
    events
        .iter()
        .filter(|event| matches!(event, EngineUiEvent::SessionOpened(_)))
        .collect()
}

fn ready(events: &[EngineUiEvent]) -> Vec<&fd_analysis::SourceView> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineUiEvent::SourceViewReady(view) => Some(view),
            _ => None,
        })
        .collect()
}

#[test]
fn open_emits_progress_then_session_opened_with_manifest_content() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });

    let events = drain_until(&handle, |events| !opened(events).is_empty(), 4000);
    assert!(
        matches!(
            events.first(),
            Some(EngineUiEvent::ProgressChanged(ProgressState::ReadingGit))
        ),
        "progress must precede the session, got {events:?}"
    );
    let snapshot = opened(&events)[0];
    let EngineUiEvent::SessionOpened(snapshot) = snapshot else {
        unreachable!()
    };
    assert_eq!(snapshot.target, local_target());
    match &*snapshot.manifest {
        fd_git::manifest::SessionManifest::Local(manifest) => {
            assert!(manifest.entries.iter().any(|entry| entry.path == b"a.ts"));
            assert!(
                manifest
                    .entries
                    .iter()
                    .any(|entry| entry.path == b"gone.ts")
            );
        }
        other => panic!("expected a local manifest, got {other:?}"),
    }
    handle.shutdown();
}

#[test]
fn burst_of_opens_coalesces_to_the_latest_generation() {
    let fixture = Fixture::new();
    // Stall the worker inside the first event's sink until the rest of the
    // burst is queued, so the queued opens land in ONE batch and coalescing is
    // deterministic instead of racing the worker's 100 ms recv timeout (the
    // load-sensitive failure mode observed on starved machines).
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let stalled = AtomicBool::new(false);
    let context = fd_git::RepoContext::discover(fixture.root()).expect("discover fixture repo");
    let handle = EngineHandle::spawn(context, move |_event| {
        if !stalled.swap(true, Ordering::SeqCst) {
            let _ = entered_tx.send(());
            // Block until the test has queued the rest of the burst.
            let _ = release_rx.recv();
        }
    });

    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker must reach the event sink");
    // The worker is now stalled inside the first open's first event; the rest
    // of the burst queues behind it.
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 2,
    });
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 3,
    });
    drop(release_tx);

    let events = drain_until(&handle, |events| opened(events).len() >= 2, 4000);
    let opened = opened(&events);
    assert_eq!(
        opened.len(),
        2,
        "gen 1 was already being processed; the queued burst {{2,3}} must coalesce to one: {events:?}"
    );
    let generations: Vec<u64> = opened
        .iter()
        .map(|event| match event {
            EngineUiEvent::SessionOpened(snapshot) => snapshot.generation,
            _ => unreachable!("filtered to SessionOpened"),
        })
        .collect();
    assert_eq!(
        generations,
        [1, 3],
        "only the latest open of the queued burst survives: {events:?}"
    );
    handle.shutdown();
}

#[test]
fn an_open_from_an_older_generation_is_not_applied_over_a_newer_session() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 2,
    });
    let events = drain_until(&handle, |events| !opened(events).is_empty(), 4000);
    let opened_event = opened(&events);
    let EngineUiEvent::SessionOpened(snapshot) = opened_event[0] else {
        unreachable!("filtered to SessionOpened")
    };
    assert_eq!(snapshot.generation, 2);

    // A stale open queued after the newer one must not replace the active
    // generation-2 session with an older snapshot.
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    settle();
    let events = handle.try_recv_events();
    assert!(
        opened(&events).is_empty(),
        "a stale open must not open another session: {events:?}"
    );

    // A stale reload is ignored the same way.
    handle.send(EngineCommand::Reload { generation: 1 });
    settle();
    let events = handle.try_recv_events();
    assert!(
        opened(&events).is_empty(),
        "a stale reload must not open another session: {events:?}"
    );

    // The active session remains generation 2: a selection answers with it.
    handle.send(EngineCommand::Select {
        path: b"a.ts".to_vec(),
        request_id: 1,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    assert_eq!(
        ready(&events)[0].generation,
        2,
        "the newer generation must remain active"
    );
    handle.shutdown();
}

#[test]
fn selection_response_is_accepted_only_for_a_current_request_and_path() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    settle();

    // A path outside the manifest fails explicitly.
    handle.send(EngineCommand::Select {
        path: b"missing.ts".to_vec(),
        request_id: 1,
    });
    let events = drain_until(
        &handle,
        |events| {
            events
                .iter()
                .any(|event| matches!(event, EngineUiEvent::SourceViewFailed { .. }))
        },
        4000,
    );
    assert!(events.iter().any(|event| matches!(
        event,
        EngineUiEvent::SourceViewFailed { path, .. } if path == b"missing.ts"
    )));

    // A valid request is accepted...
    handle.send(EngineCommand::Select {
        path: b"a.ts".to_vec(),
        request_id: 2,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    assert_eq!(ready(&events).len(), 1);
    assert_eq!(ready(&events)[0].request_id, 2);

    // ...but an older request id is not emitted as if current.
    handle.send(EngineCommand::Select {
        path: b"a.ts".to_vec(),
        request_id: 1,
    });
    settle();
    let events = handle.try_recv_events();
    assert!(
        ready(&events).is_empty(),
        "an older request id must not produce another ready event"
    );
    handle.shutdown();
}

#[test]
fn newer_generation_reload_preserves_the_accepted_selection_request() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    handle.send(EngineCommand::Select {
        path: b"a.ts".to_vec(),
        request_id: 7,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    assert_eq!(ready(&events)[0].generation, 1);
    assert_eq!(ready(&events)[0].request_id, 7);

    handle.send(EngineCommand::Reload { generation: 2 });
    let events = drain_until(
        &handle,
        |events| ready(events).iter().any(|view| view.generation == 2),
        4000,
    );
    let view = ready(&events)
        .into_iter()
        .find(|view| view.generation == 2)
        .expect("reload must re-emit the selected file with the same request id");
    assert_eq!(view.request_id, 7);
    assert_eq!(view.generation, 2);
    assert_eq!(view.bytes, b"export const a = 2;\n".to_vec());
    handle.shutdown();
}

#[test]
fn a_failing_sink_stops_the_worker() {
    let fixture = Fixture::new();
    let context = fd_git::RepoContext::discover(fixture.root()).expect("discover fixture");
    let handle = EngineHandle::spawn(context, |_| panic!("sink is gone"));
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    let deadline = Instant::now() + Duration::from_millis(4000);
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        handle.is_finished(),
        "a panicking sink must stop the worker"
    );
    handle.shutdown();
}

#[test]
fn sink_disconnection_stops_the_worker() {
    let fixture = Fixture::new();
    let context = fd_git::RepoContext::discover(fixture.root()).expect("discover fixture");
    let (tx, rx) = channel::<EngineUiEvent>();
    let handle = EngineHandle::spawn(context, move |event| {
        tx.send(event).expect("event channel is alive");
    });
    drop(rx);
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    let deadline = Instant::now() + Duration::from_millis(4000);
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        handle.is_finished(),
        "a closed event sink must stop the worker"
    );
    handle.shutdown();
}

#[test]
fn shutdown_during_work_exits_promptly() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    handle.send(EngineCommand::Select {
        path: b"a.ts".to_vec(),
        request_id: 1,
    });
    let started = Instant::now();
    handle.shutdown();
    assert!(
        started.elapsed() < Duration::from_millis(2000),
        "shutdown must not hang during in-flight work"
    );
}

#[test]
fn poisoned_event_lock_does_not_block_shutdown_or_draining() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    let events = handle.events_handle();
    thread::spawn(move || {
        let _guard = events.lock();
        panic!("poison the event lock on purpose");
    });
    settle();
    // After the lock is poisoned, a real session still opens and its snapshot
    // drains normally (both the worker's emit path and the drain recover the
    // lock instead of propagating the poison).
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    let events = drain_until(&handle, |events| !opened(events).is_empty(), 4000);
    assert!(
        !opened(&events).is_empty(),
        "a real session must open and drain after the event lock was poisoned"
    );
    handle.shutdown();
}

#[test]
fn deleted_file_selection_uses_the_old_side_bytes() {
    let fixture = Fixture::new();
    let handle = spawn(fixture.root());
    handle.send(EngineCommand::Open {
        target: local_target(),
        generation: 1,
    });
    handle.send(EngineCommand::Select {
        path: b"gone.ts".to_vec(),
        request_id: 1,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    let view = ready(&events)[0];
    assert_eq!(view.side, fd_core::RevisionSide::Old);
    assert_eq!(view.bytes, b"gone\n".to_vec());
    handle.shutdown();
}

#[test]
fn range_target_deleted_file_uses_the_pinned_from_side_not_head() {
    // c1 has gone.ts = "v1"; c2 deletes it; HEAD re-adds it with "v3".
    // A range from=c1 to=c2 must display c1's bytes, never HEAD's.
    let temp = tempfile::tempdir().expect("create fixture directory");
    let root = temp.path().to_path_buf();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(
        root.join("gone.ts"),
        "v1
",
    )
    .expect("write v1");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "c1"]);
    let c1 = git_output(&root, &["rev-parse", "HEAD"]);
    git(&root, &["rm", "gone.ts"]);
    git(&root, &["commit", "-q", "-m", "c2"]);
    let c2 = git_output(&root, &["rev-parse", "HEAD"]);
    fs::write(
        root.join("gone.ts"),
        "v3
",
    )
    .expect("write v3");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "c3"]);

    let context = fd_git::RepoContext::discover(&root).expect("discover fixture");
    let handle = EngineHandle::spawn(context, |_| {});
    handle.send(EngineCommand::Open {
        target: DiffTarget::Range {
            from: c1.clone(),
            to: c2.clone(),
        },
        generation: 1,
    });
    handle.send(EngineCommand::Select {
        path: b"gone.ts".to_vec(),
        request_id: 1,
    });
    let events = drain_until(&handle, |events| !ready(events).is_empty(), 4000);
    let view = ready(&events)[0];
    assert_eq!(view.side, fd_core::RevisionSide::Old);
    assert_eq!(
        view.bytes,
        b"v1
"
        .to_vec(),
        "old side must be the pinned from"
    );
    handle.shutdown();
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
