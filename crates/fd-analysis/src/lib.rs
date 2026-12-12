//! The engine core: one worker for Git, manifest, and selection work behind a
//! bounded command channel, generation-scoped events, and explicit shutdown.
//!
//! `EngineUiEvent` lives here (never in fd-core): it carries manifest and
//! source-view types from fd-git, and putting it in fd-core would create a
//! forbidden dependency cycle. Events are immutable snapshots; no live handles
//! cross the boundary.
//!
//! Two invariants are structural here, not merely documented:
//!
//! 1. A session's revisions are pinned ONCE by its manifest. Source views read
//!    the manifest's own OIDs ([`PinnedSides`]), so a ref moving mid-session
//!    cannot change the bytes a user is shown. [`read_revision_bytes`] takes an
//!    OID and has no way to re-resolve a name.
//! 2. Every semantic field of [`DiffTarget`] reaches fd-git. [`build_snapshot`]
//!    forwards `base_commit` and `include_untracked` verbatim, so a target's
//!    identity and the analysis it produces can never disagree.

#![deny(missing_docs)]
// Repository restriction lints: production code here may never crash or swallow
// a failure. `clippy.toml` relaxes them for `#[cfg(test)]` code, and the lints
// are crate-level attributes so integration tests stay free to panic.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::dbg_macro,
    clippy::let_underscore_untyped,
    clippy::let_underscore_must_use
)]

pub mod flow;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use fd_core::{DiffTarget, Language, RevisionSide};
use fd_git::manifest::{
    ChangeStatus, EngineSessionSnapshot, SessionManifest, language_for_path_bytes,
};
use fd_git::{GitError, RepoContext, WorktreeContent};
use gix::odb::HeaderExt as _;

/// How long [`EngineHandle::send`] waits for the queue to accept a `Shutdown`
/// before dropping it. A command is never worth an unbounded block: the stop
/// flag and the closed channel in [`EngineHandle::shutdown`] guarantee
/// termination even when this send gives up.
const SHUTDOWN_SEND_TIMEOUT: Duration = Duration::from_millis(50);

/// A user request to the engine worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineCommand {
    /// Open a target (generation-scoped; a new generation invalidates older ones).
    Open {
        /// The diff target to open.
        target: DiffTarget,
        /// The generation this open belongs to.
        generation: u64,
    },
    /// Reload the active session with a new generation.
    Reload {
        /// The new generation.
        generation: u64,
    },
    /// Select a file for a source view; request_id is monotonic per session.
    Select {
        /// Canonical Git path bytes of the selected file.
        path: Vec<u8>,
        /// Monotonic selection request id within the session.
        request_id: u64,
    },
    /// Stop the engine. Highest priority: never reordered behind other commands.
    Shutdown,
}

/// Progress phases the UI renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    /// Nothing is happening.
    Idle,
    /// The engine is reading Git state and building a manifest.
    ReadingGit,
    /// Flow analysis is running (a later slice; the variant exists now).
    AnalyzingFlow,
}

/// A source view for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceView {
    /// Canonical Git path bytes.
    pub path: Vec<u8>,
    /// The side this view comes from (new preferred; deleted files use old).
    pub side: RevisionSide,
    /// Exact bytes (never lossy-converted).
    pub bytes: Vec<u8>,
    /// Language classification from fd-core.
    pub language: Language,
    /// The generation this view belongs to.
    pub generation: u64,
    /// The selection request this view answers to.
    pub request_id: u64,
}

/// What the engine produces for the UI (immutable snapshots, no live handles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineUiEvent {
    /// Progress changed; coalesced under backpressure.
    ProgressChanged(ProgressState),
    /// A manifest is available for this generation.
    SessionOpened(Arc<EngineSessionSnapshot>),
    /// A source view for the selected file is ready (new side preferred;
    /// deleted files use the old side).
    SourceViewReady(SourceView),
    /// The requested session could not be opened at all: the repository, a
    /// revision endpoint, or the manifest itself failed.
    ///
    /// Deliberately distinct from [`EngineUiEvent::SourceViewFailed`]: an open
    /// failure is not a failed selection, so a UI must never render it as one
    /// (an earlier version reused `SourceViewFailed { path: [], request_id: 0 }`,
    /// which made a repository error look like a selection error).
    OpenFailed {
        /// The generation this open belonged to.
        generation: u64,
        /// Why the open failed.
        reason: String,
    },
    /// The selected file could not be loaded.
    SourceViewFailed {
        /// Canonical Git path bytes of the failed selection.
        path: Vec<u8>,
        /// The selection request this failure answers to.
        request_id: u64,
        /// The generation this failure belongs to.
        generation: u64,
        /// Why the load failed.
        reason: String,
    },
    /// The engine has fully stopped.
    ShutdownComplete,
}

/// Spawn the engine. `event_sink` receives `EngineUiEvent` values; when it is
/// dropped (the UI disconnects), the engine stops.
pub struct EngineHandle {
    sender: Option<crossbeam_channel::Sender<EngineCommand>>,
    events: Arc<Mutex<Vec<EngineUiEvent>>>,
    stop: std::sync::Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl EngineHandle {
    /// Spawn the worker with the given event sink. Bounded command channel (64).
    pub fn spawn(
        repo: RepoContext,
        event_sink: impl FnMut(EngineUiEvent) + Send + 'static,
    ) -> Self {
        let (sender, receiver) = crossbeam_channel::bounded(64);
        let events = Arc::new(Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let worker_events = Arc::clone(&events);
        let worker_stop = std::sync::Arc::clone(&stop);
        let worker = thread::spawn(move || {
            run_worker(repo, receiver, worker_events, worker_stop, event_sink);
        });
        Self {
            sender: Some(sender),
            events,
            stop,
            worker: Some(worker),
        }
    }

    /// Send a command and report whether it was enqueued.
    ///
    /// Non-shutdown commands use `try_send`: on a full queue the command is
    /// dropped, which is exactly the coalescing the engine performs — a newer
    /// command of the same kind supersedes it. Shutdown is sent with a short
    /// bounded wait ([`SHUTDOWN_SEND_TIMEOUT`]), so a full queue can never block
    /// the caller forever; `false` reports the drop, and
    /// [`EngineHandle::shutdown`] still terminates the worker through the stop
    /// flag and the closed channel.
    pub fn send(&self, command: EngineCommand) -> bool {
        let Some(sender) = &self.sender else {
            return false;
        };
        match command {
            EngineCommand::Shutdown => sender.send_timeout(command, SHUTDOWN_SEND_TIMEOUT).is_ok(),
            _ => sender.try_send(command).is_ok(),
        }
    }

    /// Nonblocking drain: returns all currently available events.
    ///
    /// A poisoned event lock is recovered with `into_inner`, so a worker panic
    /// cannot make event delivery (or shutdown) impossible.
    pub fn try_recv_events(&self) -> Vec<EngineUiEvent> {
        let mut guard = self
            .events
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        std::mem::take(&mut *guard)
    }

    /// Whether the worker thread has finished (joined, disconnected, or failed).
    ///
    /// Exposed for lifecycle tests and shutdown verification, not for polling
    /// the engine: a finished worker still has events to drain.
    pub fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
    }

    /// The shared event queue handle. Hidden from the public docs: this is a
    /// lifecycle test hook for poisoning the lock and for asserting shutdown.
    #[doc(hidden)]
    pub fn events_handle(&self) -> Arc<Mutex<Vec<EngineUiEvent>>> {
        Arc::clone(&self.events)
    }

    /// Shut the engine down and join the worker. Also safe when the event sink
    /// was already dropped, and when internal locks are poisoned.
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Drop the sender first: closing the command channel wakes the worker
        // out of recv_timeout, then join it.
        self.sender.take();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            // A panicked worker is still shut down; joining is best-effort
            // and must never propagate a panic into shutdown.
        }
    }
}

/// The revisions one session is allowed to read: the OIDs its manifest was
/// built from, captured at open time.
///
/// A source view NEVER re-resolves a revision name. Resolving `HEAD`, a branch,
/// or a range endpoint again mid-session would let a ref moving between two
/// reads change the bytes shown for the same target, which the repository
/// invariants call a bug rather than a race.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinnedSides {
    /// Old side: `from` for a committed range, the base commit for local.
    old: gix::ObjectId,
    /// New side: `to` for a committed range. `None` for local, whose new side
    /// is the worktree rather than a committed blob.
    new: Option<gix::ObjectId>,
}

/// The pinned revisions a manifest was built from.
fn pinned_sides(manifest: &SessionManifest) -> PinnedSides {
    match manifest {
        SessionManifest::Range(manifest) => PinnedSides {
            old: manifest.from,
            new: Some(manifest.to),
        },
        SessionManifest::Local(manifest) => PinnedSides {
            old: manifest.base,
            new: None,
        },
    }
}

/// The engine's view of the active session.
struct Session {
    generation: u64,
    target: DiffTarget,
    snapshot: Option<Arc<EngineSessionSnapshot>>,
    /// The OIDs this session's manifest pinned; `None` before the first open.
    pinned: Option<PinnedSides>,
    accepted_request: u64,
    selected_path: Option<Vec<u8>>,
}

impl Session {
    fn new() -> Self {
        Self {
            generation: 0,
            target: DiffTarget::Local {
                base_commit: None,
                include_untracked: true,
            },
            snapshot: None,
            pinned: None,
            accepted_request: 0,
            selected_path: None,
        }
    }
}

/// The worker loop: receive batches, coalesce, process, and stop when the
/// command channel disconnects, the stop flag is set, or the sink fails.
fn run_worker(
    repo: RepoContext,
    receiver: crossbeam_channel::Receiver<EngineCommand>,
    events: Arc<Mutex<Vec<EngineUiEvent>>>,
    stop: std::sync::Arc<AtomicBool>,
    mut sink: impl FnMut(EngineUiEvent),
) {
    let mut session = Session::new();
    let mut emit = |event: EngineUiEvent, events: &Arc<Mutex<Vec<EngineUiEvent>>>| -> bool {
        // A sink that panics or disconnects stops the engine, never the worker
        // itself. Best-effort: the event is queued for drainers either way.
        let delivered = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = events.lock().unwrap_or_else(|poison| poison.into_inner());
            guard.push(event.clone());
        }))
        .is_ok();
        if !delivered {
            return false;
        }
        catch_unwind(AssertUnwindSafe(|| sink(event))).is_ok()
    };

    'outer: loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let first = match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(command) => command,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        // Drain everything currently available, then coalesce the batch.
        let mut batch = vec![first];
        while let Ok(command) = receiver.try_recv() {
            batch.push(command);
        }

        // Shutdown is highest priority: handle it before anything else in the
        // batch and never reorder it behind other commands.
        if batch
            .iter()
            .any(|command| matches!(command, EngineCommand::Shutdown))
        {
            break;
        }

        for command in coalesce(batch) {
            if !process_command(&repo, &mut session, command, &mut emit, &events) {
                break 'outer;
            }
        }
    }

    // Best-effort terminal event: the sink may already be gone, and shutdown
    // still completes. `drop` is explicit, not a silent `let _ =`.
    emit(EngineUiEvent::ShutdownComplete, &events);
}

/// Coalesce only replaceable bursts: the latest Open, the latest Reload, and
/// the latest Select in a batch. Other commands keep their order.
fn coalesce(batch: Vec<EngineCommand>) -> Vec<EngineCommand> {
    let mut out: Vec<EngineCommand> = Vec::new();
    for command in batch {
        match command {
            EngineCommand::Open { .. } => {
                if let Some(existing) = out
                    .iter_mut()
                    .find(|c| matches!(c, EngineCommand::Open { .. }))
                {
                    *existing = command;
                } else {
                    out.push(command);
                }
            }
            EngineCommand::Reload { .. } => {
                if let Some(existing) = out
                    .iter_mut()
                    .find(|c| matches!(c, EngineCommand::Reload { .. }))
                {
                    *existing = command;
                } else {
                    out.push(command);
                }
            }
            EngineCommand::Select { .. } => {
                if let Some(existing) = out
                    .iter_mut()
                    .find(|c| matches!(c, EngineCommand::Select { .. }))
                {
                    *existing = command;
                } else {
                    out.push(command);
                }
            }
            EngineCommand::Shutdown => out.push(command),
        }
    }
    out
}

/// Process one command. Returns false when the engine must stop (sink lost).
fn process_command(
    repo: &RepoContext,
    session: &mut Session,
    command: EngineCommand,
    emit: &mut impl FnMut(EngineUiEvent, &Arc<Mutex<Vec<EngineUiEvent>>>) -> bool,
    events: &Arc<Mutex<Vec<EngineUiEvent>>>,
) -> bool {
    match command {
        EngineCommand::Shutdown => false,
        EngineCommand::Open { target, generation } => {
            open_session(repo, session, target, generation, emit, events)
        }
        EngineCommand::Reload { generation } => {
            let target = session.target.clone();
            open_session(repo, session, target, generation, emit, events)
        }
        EngineCommand::Select { path, request_id } => {
            select_path(repo, session, path, request_id, emit, events)
        }
    }
}

/// Open (or reload) a session: emit progress, build the manifest, emit the
/// snapshot, and re-answer the accepted selection if its path still exists.
fn open_session(
    repo: &RepoContext,
    session: &mut Session,
    target: DiffTarget,
    generation: u64,
    emit: &mut impl FnMut(EngineUiEvent, &Arc<Mutex<Vec<EngineUiEvent>>>) -> bool,
    events: &Arc<Mutex<Vec<EngineUiEvent>>>,
) -> bool {
    if !emit(
        EngineUiEvent::ProgressChanged(ProgressState::ReadingGit),
        events,
    ) {
        return false;
    }
    let snapshot = match build_snapshot(repo, &target, generation) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            // An open failure is its own outcome: never a failed selection.
            return emit(
                EngineUiEvent::OpenFailed {
                    generation,
                    reason: error.to_string(),
                },
                events,
            );
        }
    };
    session.generation = generation;
    session.target = target.clone();
    session.pinned = Some(pinned_sides(&snapshot.manifest));
    session.snapshot = Some(snapshot.clone());
    if !emit(EngineUiEvent::SessionOpened(snapshot), events) {
        return false;
    }

    // A newer generation may reload the currently selected file and preserve
    // its accepted selection request id (Select with the same path and a new
    // request id is not stale merely because the generation changed).
    if let Some(path) = session.selected_path.clone() {
        if manifest_contains(&session.snapshot, &path) {
            let request_id = session.accepted_request;
            return select_path(repo, session, path, request_id, emit, events);
        }
        // The selected path left the manifest. The selection is dropped as
        // data, never as silence: the UI is told the view it holds is no
        // longer current instead of keeping a stale one.
        session.selected_path = None;
        return emit(
            EngineUiEvent::SourceViewFailed {
                path,
                request_id: session.accepted_request,
                generation,
                reason: "the selected path is no longer part of the active manifest".to_owned(),
            },
            events,
        );
    }
    true
}

/// Build the immutable session snapshot for a target.
///
/// Every semantic field of `target` is forwarded: `base_commit` selects the
/// local base revision (an explicit value resolves through
/// [`RepoContext::pinned_commit`], `None` means the documented default HEAD),
/// `include_untracked` decides whether untracked files participate, and range
/// endpoints are pinned once each. A field that reached the identity key but
/// not this function would make the target's identity a lie.
fn build_snapshot(
    repo: &RepoContext,
    target: &DiffTarget,
    generation: u64,
) -> Result<Arc<EngineSessionSnapshot>, GitError> {
    let manifest = match target {
        DiffTarget::Range { from, to } => SessionManifest::Range(repo.range_manifest(from, to)?),
        DiffTarget::Local {
            base_commit,
            include_untracked,
        } => {
            SessionManifest::Local(repo.local_manifest(base_commit.as_deref(), *include_untracked)?)
        }
    };
    Ok(Arc::new(EngineSessionSnapshot {
        repo_path: repo.path().to_path_buf(),
        target: target.clone(),
        generation,
        manifest: Arc::new(manifest),
    }))
}

/// Build an immutable session snapshot for `target` without a worker thread.
///
/// The headless entry point every caller shares, so a one-shot read (the CLI)
/// and an interactive session can never disagree about what a target means:
/// both run this same [`build_snapshot`] path. `generation` is 0 because a
/// headless read has no session generation; a session-owned snapshot carries
/// its own monotonic one.
pub fn open_snapshot(
    repo: &RepoContext,
    target: &DiffTarget,
) -> Result<Arc<EngineSessionSnapshot>, GitError> {
    build_snapshot(repo, target, 0)
}

/// Whether the active manifest contains a path.
fn manifest_contains(snapshot: &Option<Arc<EngineSessionSnapshot>>, path: &[u8]) -> bool {
    let Some(snapshot) = snapshot else {
        return false;
    };
    match &*snapshot.manifest {
        SessionManifest::Range(manifest) => manifest.entries.iter().any(|entry| entry.path == path),
        SessionManifest::Local(manifest) => manifest.entries.iter().any(|entry| entry.path == path),
    }
}

/// Whether a path is deleted in the active manifest (its old side is displayed).
fn manifest_is_deleted(snapshot: &Option<Arc<EngineSessionSnapshot>>, path: &[u8]) -> bool {
    let Some(snapshot) = snapshot else {
        return false;
    };
    match &*snapshot.manifest {
        SessionManifest::Range(manifest) => manifest
            .entries
            .iter()
            .any(|entry| entry.path == path && entry.status == ChangeStatus::Deleted),
        SessionManifest::Local(manifest) => manifest
            .entries
            .iter()
            .any(|entry| entry.path == path && entry.status == ChangeStatus::Deleted),
    }
}

/// Select a file and emit a source view (or a failure), honoring generation,
/// request-id monotonicity, and path membership.
fn select_path(
    repo: &RepoContext,
    session: &mut Session,
    path: Vec<u8>,
    request_id: u64,
    emit: &mut impl FnMut(EngineUiEvent, &Arc<Mutex<Vec<EngineUiEvent>>>) -> bool,
    events: &Arc<Mutex<Vec<EngineUiEvent>>>,
) -> bool {
    let generation = session.generation;
    if request_id < session.accepted_request {
        // An older selection request is never accepted as if current.
        return true;
    }
    if !manifest_contains(&session.snapshot, &path) {
        return emit(
            EngineUiEvent::SourceViewFailed {
                path,
                request_id,
                generation,
                reason: "path is not part of the active manifest".to_owned(),
            },
            events,
        );
    }

    match load_source_view(repo, session, &path, request_id, generation) {
        Ok(view) => {
            session.accepted_request = request_id;
            session.selected_path = Some(path.clone());
            emit(EngineUiEvent::SourceViewReady(view), events)
        }
        Err(reason) => emit(
            EngineUiEvent::SourceViewFailed {
                path,
                request_id,
                generation,
                reason,
            },
            events,
        ),
    }
}

/// Load exact source bytes for a selection: new side preferred, old side for
/// deleted files, with a size-budget failure instead of an unbounded read.
///
/// Every byte comes from one of two places: the worktree (the local new side)
/// or the session's PINNED OIDs. No revision name is resolved here, so a ref
/// moving between open and select cannot change what this returns.
fn load_source_view(
    repo: &RepoContext,
    session: &Session,
    path: &[u8],
    request_id: u64,
    generation: u64,
) -> Result<SourceView, String> {
    let Some(pinned) = session.pinned else {
        return Err("no session is open".to_owned());
    };
    let deleted = manifest_is_deleted(&session.snapshot, path);
    let relative = gix::path::from_byte_slice(path).map_err(|error| format!("{error:#}"))?;
    let language = language_for_path_bytes(path);

    let bytes = if deleted {
        // A deleted file is read from the pinned OLD side: the range's `from`
        // or the local base commit, never a re-resolved HEAD.
        read_revision_bytes(repo, pinned.old, relative)?
    } else {
        match (&session.target, pinned.new) {
            (DiffTarget::Local { .. }, _) => {
                match repo
                    .read_worktree_entry(relative, fd_git::MAX_WORKTREE_FILE_BYTES)
                    .map_err(|error| error.to_string())?
                {
                    WorktreeContent::File(bytes) => bytes,
                    WorktreeContent::Symlink(bytes) => bytes,
                    // The path vanished from the worktree after the manifest
                    // was built: fall back to the pinned base, not to HEAD.
                    WorktreeContent::Missing => read_revision_bytes(repo, pinned.old, relative)?,
                    WorktreeContent::TooLarge => {
                        return Err("file exceeds the worktree budget".to_owned());
                    }
                }
            }
            (DiffTarget::Range { .. }, Some(new)) => read_revision_bytes(repo, new, relative)?,
            // Unreachable for a range manifest (it always carries both OIDs);
            // it stays a visible failure instead of a panic.
            (DiffTarget::Range { .. }, None) => {
                return Err("range session has no pinned new revision".to_owned());
            }
        }
    };
    let side = if deleted {
        RevisionSide::Old
    } else {
        RevisionSide::New
    };
    Ok(SourceView {
        path: path.to_vec(),
        side,
        bytes,
        language,
        generation,
        request_id,
    })
}

/// Read a committed blob at a path from a pinned revision OID, with a size
/// budget.
///
/// The parameter is an object ID, not a revision name: this function cannot
/// re-resolve a ref, so "pinned once per analysis" holds by construction
/// rather than by convention.
fn read_revision_bytes(
    repo: &RepoContext,
    revision: gix::ObjectId,
    relative: &std::path::Path,
) -> Result<Vec<u8>, String> {
    let repository = repo.open().map_err(|error| error.to_string())?;
    let commit = repository
        .find_commit(revision)
        .map_err(|error| format!("{error:#}"))?;
    let tree = commit.tree().map_err(|error| format!("{error:#}"))?;
    let entry = tree
        .lookup_entry(
            relative
                .components()
                .map(|c| c.as_os_str().as_encoded_bytes()),
        )
        .map_err(|error| format!("{error:#}"))?;
    let Some(entry) = entry else {
        return Err("path does not exist in the selected revision".to_owned());
    };
    if entry.mode().is_tree() {
        return Err("path is a directory".to_owned());
    }
    let header = repository
        .objects
        .header(entry.oid().as_ref())
        .map_err(|error| format!("{error:#}"))?;
    if header.size() > fd_git::MAX_WORKTREE_FILE_BYTES as u64 {
        return Err("file exceeds the worktree budget".to_owned());
    }
    let object = entry.object().map_err(|error| format!("{error:#}"))?;
    let blob = object
        .try_into_blob()
        .map_err(|error| format!("{error:#}"))?;
    Ok(blob.data.clone())
}
