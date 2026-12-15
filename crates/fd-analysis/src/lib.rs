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
pub mod headless;
pub mod module_graph;
pub mod projection;

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use fd_core::{
    DiffTarget, Language, Notice, NoticeLevel, RevisionSide, RevisionSuppression, SourceRange,
};
use fd_flow::{FlowError, RevisionAnalysisInput, RevisionSide as FlowSide};
use fd_git::diff::TextConversion;
use fd_git::manifest::{
    ChangeStatus, EngineSessionSnapshot, SessionManifest, language_for_path_bytes,
};
use fd_git::ranges::{
    MAX_MANIFEST_REVISION_BYTES, RangeSet, SideContent, WorktreeFingerprint, revision_ranges,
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
    /// Analyze the active session's flow (generation-scoped). Joins the
    /// replaceable-burst set: within one batch only the latest survives,
    /// exactly like Open, Reload, and Select.
    AnalyzeFlow {
        /// The generation this analysis belongs to.
        generation: u64,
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
    /// Flow analysis is running over the active session's manifest.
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
    /// The flow analysis for a generation is ready. Exactly one terminal
    /// flow event (this or [`EngineUiEvent::FlowFailed`]) is delivered per
    /// processed `AnalyzeFlow` command.
    FlowReady {
        /// The generation this report answers to.
        generation: u64,
        /// The immutable report.
        report: Arc<FileImpactReport>,
    },
    /// The flow analysis for a generation failed as a whole; no partial
    /// report is delivered (ADR 0002).
    FlowFailed {
        /// The generation this failure answers to.
        generation: u64,
        /// Why the analysis failed as a whole.
        reason: FlowFailureReason,
    },
    /// The engine has fully stopped.
    ShutdownComplete,
}

/// Why a whole flow analysis failed. Per-file problems are notices, never
/// this: only conditions that make a partial answer a lie reach it
/// (ADR 0002).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowFailureReason {
    /// A budget truncated the analysis; the reason names the budget.
    Truncated {
        /// The budget that was hit, in words.
        reason: String,
    },
    /// The engine could not read bytes the analysis needs.
    Read {
        /// Canonical Git path bytes of the file whose bytes failed.
        path: Vec<u8>,
        /// Why the read failed.
        reason: String,
    },
    /// The local worktree changed after the manifest captured its fingerprint.
    /// The analysis must be reopened instead of combining the old manifest
    /// with bytes from a different worktree state.
    Stale {
        /// Canonical Git path bytes of the stale file.
        path: Vec<u8>,
    },
}

impl fmt::Display for FlowFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { reason } => write!(f, "the flow analysis was truncated: {reason}"),
            Self::Read { path, reason } => {
                write!(
                    f,
                    "could not read {}: {reason}",
                    crate::projection::display_path(path)
                )
            }
            Self::Stale { path } => write!(
                f,
                "{} changed after the manifest was opened; reopen the analysis",
                crate::projection::display_path(path)
            ),
        }
    }
}

impl std::error::Error for FlowFailureReason {}

/// One side of one analyzed file: what was analyzed, or why it was not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideOutcome {
    /// The side was analyzed.
    Analyzed {
        /// Whether the file parsed cleanly or partially.
        parse_status: fd_flow::ParseStatus,
        /// Whether this side exists in the source tree.
        present: bool,
        /// The changed seed (callables whose range intersects changed lines,
        /// plus the module container when module-level lines changed).
        changed: Vec<fd_flow::NodeId>,
        /// Impacted callables with their evidence chains.
        impacted: Vec<crate::flow::Impacted>,
        /// Boundaries the rail refused to cross, kept visible.
        boundaries: Vec<crate::flow::ImpactBoundary>,
        /// Code-free evidence and node metadata for headless consumers.
        projection: crate::projection::SideProjection,
    },
    /// The side was not analyzed, for a stated reason (binary, oversized,
    /// unsupported language, or an internal analysis failure). Absence alone is
    /// never a reason here: an absent side is analyzed with `present: false`.
    Skipped {
        /// Why this side was not analyzed.
        suppression: RevisionSuppression,
    },
}

/// One analyzed file of the active session's manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileImpact {
    /// Canonical Git path bytes.
    pub path: Vec<u8>,
    /// Language classification from fd-core.
    pub language: Language,
    /// What happened to the file.
    pub status: ChangeStatus,
    /// Old path for renames; byte identity is preserved from the manifest.
    pub old_path: Option<Vec<u8>>,
    /// The old side (absent for an added file).
    pub old: SideOutcome,
    /// The new side (absent for a deleted file).
    pub new: SideOutcome,
}

/// The immutable result of one flow analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileImpactReport {
    /// The generation this report answers to.
    pub generation: u64,
    /// One entry per manifest entry, in manifest order (deterministic).
    pub files: Vec<FileImpact>,
    /// Structured notices recorded while analyzing (binary, oversized,
    /// unsupported language, suppressed ranges, ...). Never hidden in logs.
    pub notices: Vec<Notice>,
}

/// The per-file parser byte budget (workspace contract: 1 MB). A side over
/// it is Skipped(Oversized) with a notice; its bytes are never read.
pub const MAX_PARSER_FILE_BYTES: usize = 1024 * 1024;

/// Internal wall-clock bound for one flow-analysis command. This is an engine
/// option, not a user-facing tuning knob (ADR 0002). Checks are cooperative:
/// one bounded parser or impact-walk unit may finish after the deadline, but
/// no further file or side is started once it has expired.
const ANALYZE_FLOW_DEADLINE: Duration = Duration::from_secs(30);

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

/// Coalesce only replaceable bursts: the latest Open, the latest Reload, the
/// latest Select, and the latest AnalyzeFlow in a batch. Other commands keep
/// their order.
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
            EngineCommand::AnalyzeFlow { .. } => {
                if let Some(existing) = out
                    .iter_mut()
                    .find(|c| matches!(c, EngineCommand::AnalyzeFlow { .. }))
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
        EngineCommand::AnalyzeFlow { generation } => {
            analyze_flow(repo, session, generation, emit, events)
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

/// Handle `EngineCommand::AnalyzeFlow`: mark the phase, analyze the active
/// session's manifest, and deliver exactly one terminal flow event
/// (FlowReady or FlowFailed) for the generation.
fn analyze_flow(
    repo: &RepoContext,
    session: &Session,
    generation: u64,
    emit: &mut impl FnMut(EngineUiEvent, &Arc<Mutex<Vec<EngineUiEvent>>>) -> bool,
    events: &Arc<Mutex<Vec<EngineUiEvent>>>,
) -> bool {
    if !emit(
        EngineUiEvent::ProgressChanged(ProgressState::AnalyzingFlow),
        events,
    ) {
        return false;
    }
    match run_flow_analysis(repo, session, generation) {
        Ok(report) => emit(
            EngineUiEvent::FlowReady {
                generation,
                report: Arc::new(report),
            },
            events,
        ),
        Err(reason) => emit(EngineUiEvent::FlowFailed { generation, reason }, events),
    }
}

/// One manifest entry as the flow analysis sees it. Both manifest flavors
/// expose the same semantic fields, so the analysis is identical for a
/// committed range and for local changes.
struct FlowEntry {
    path: Vec<u8>,
    old_path: Option<Vec<u8>>,
    status: ChangeStatus,
    language: Language,
    binary: bool,
    /// The local worktree state captured by the manifest. Committed ranges
    /// have no worktree side to revalidate.
    worktree_fingerprint: Option<WorktreeFingerprint>,
}

impl FlowEntry {
    fn from_parts(
        path: &[u8],
        old_path: Option<&[u8]>,
        status: ChangeStatus,
        language: Language,
        binary: bool,
        worktree_fingerprint: Option<WorktreeFingerprint>,
    ) -> Self {
        Self {
            path: path.to_vec(),
            old_path: old_path.map(<[u8]>::to_vec),
            status,
            language,
            binary,
            worktree_fingerprint,
        }
    }
}

/// A cooperative deadline checked only where abandoning the analysis cannot
/// publish a partial result. The parser and impact walk remain bounded work
/// units rather than being interrupted internally.
struct AnalysisDeadline {
    started: Instant,
    limit: Duration,
}

impl AnalysisDeadline {
    fn new(limit: Duration) -> Self {
        Self {
            started: Instant::now(),
            limit,
        }
    }
}

/// The cooperative clock interface. Production uses [`AnalysisDeadline`];
/// the unit tests use a counted clock so they can prove every check point
/// without sleeping.
trait AnalysisClock {
    fn check(&self) -> Result<(), FlowFailureReason>;
}

impl AnalysisClock for AnalysisDeadline {
    fn check(&self) -> Result<(), FlowFailureReason> {
        if self.started.elapsed() >= self.limit {
            return Err(FlowFailureReason::Truncated {
                reason: "analysis deadline exceeded".to_owned(),
            });
        }
        Ok(())
    }
}

/// Run the whole flow analysis for the active session using the engine's
/// internal deadline. The separate deadline-aware function is the deterministic
/// test seam; it drives this same analysis path without a public time knob.
fn run_flow_analysis(
    repo: &RepoContext,
    session: &Session,
    generation: u64,
) -> Result<FileImpactReport, FlowFailureReason> {
    run_flow_analysis_with_deadline(
        repo,
        session,
        generation,
        &AnalysisDeadline::new(ANALYZE_FLOW_DEADLINE),
    )
}

/// Run the whole flow analysis for the active session: per manifest entry
/// (in manifest order), both revision sides are read through the session's
/// pinned OIDs, the changed ranges are computed, and the syntax, resolution,
/// and impact tiers run per side. Returns the immutable report, or the typed
/// reason the WHOLE analysis failed -- a budget or deadline that would force a
/// partial answer never produces one (ADR 0002).
fn run_flow_analysis_with_deadline(
    repo: &RepoContext,
    session: &Session,
    generation: u64,
    deadline: &dyn AnalysisClock,
) -> Result<FileImpactReport, FlowFailureReason> {
    let no_session = || FlowFailureReason::Read {
        path: Vec::new(),
        reason: "no session is open".to_owned(),
    };
    let Some(snapshot) = &session.snapshot else {
        return Err(no_session());
    };
    let Some(pinned) = session.pinned else {
        return Err(no_session());
    };
    let conversion = repo
        .text_conversion()
        .map_err(|error| FlowFailureReason::Read {
            path: Vec::new(),
            reason: format!("could not read the repository text conversion settings: {error}"),
        })?;
    let entries: Vec<FlowEntry> = match &*snapshot.manifest {
        SessionManifest::Range(manifest) => manifest
            .entries
            .iter()
            .map(|entry| {
                FlowEntry::from_parts(
                    &entry.path,
                    entry.old_path.as_deref(),
                    entry.status,
                    entry.language,
                    entry.binary,
                    None,
                )
            })
            .collect(),
        SessionManifest::Local(manifest) => manifest
            .entries
            .iter()
            .map(|entry| {
                FlowEntry::from_parts(
                    &entry.path,
                    entry.old_path.as_deref(),
                    entry.status,
                    entry.language,
                    entry.binary,
                    Some(entry.fingerprint.clone()),
                )
            })
            .collect(),
    };
    deadline.check()?;
    let mut state = FlowAnalysisState {
        deadline,
        total_read: 0,
        notices: Vec::new(),
    };
    let mut files = Vec::with_capacity(entries.len());
    for entry in &entries {
        state.deadline.check()?;
        let impact = analyze_flow_entry(
            repo,
            pinned,
            &session.target,
            entry,
            &conversion,
            &mut state,
        )?;
        state.deadline.check()?;
        files.push(impact);
    }
    Ok(FileImpactReport {
        generation,
        files,
        notices: state.notices,
    })
}

/// Mutable state shared by one flow analysis, grouped so per-entry helpers do
/// not grow a parameter per counter or output list.
struct FlowAnalysisState<'a> {
    deadline: &'a dyn AnalysisClock,
    total_read: usize,
    notices: Vec<Notice>,
}

/// What reading one side produced. `Skipped` carries the suppression; its
/// notice is emitted once per file when the changed ranges are computed,
/// because a suppressed side suppresses BOTH sides.
enum SideRead {
    /// The side does not exist (added or deleted file).
    Absent,
    /// The side exists but was not read: its size exceeds the per-file
    /// parser budget, so its bytes were never materialized.
    Skipped(RevisionSuppression),
    /// Exact bytes, counted against the manifest revision-byte budget.
    Bytes(Vec<u8>),
}

impl SideRead {
    fn content(&self) -> SideContent<'_> {
        match self {
            SideRead::Absent => SideContent::Absent,
            SideRead::Skipped(reason) => SideContent::Suppressed(*reason),
            SideRead::Bytes(bytes) => SideContent::Present(bytes),
        }
    }
}

/// Analyze one manifest entry: read both sides through the pinned revisions,
/// compute the changed ranges, and run the analysis tiers per side.
fn analyze_flow_entry(
    repo: &RepoContext,
    pinned: PinnedSides,
    target: &DiffTarget,
    entry: &FlowEntry,
    conversion: &TextConversion,
    state: &mut FlowAnalysisState<'_>,
) -> Result<FileImpact, FlowFailureReason> {
    let label = crate::projection::display_path(&entry.path);
    let skipped = |suppression: RevisionSuppression| SideOutcome::Skipped { suppression };
    let old_present = entry.status != ChangeStatus::Added;
    let new_present = entry.status != ChangeStatus::Deleted;
    // Every local entry is validated before ANY manifest-based shortcut
    // (including the binary skip) can describe it. The fingerprint captures
    // absence too, so a deleted file that reappeared is stale as well.
    if matches!(target, DiffTarget::Local { .. }) {
        ensure_worktree_fresh(repo, entry)?;
    }
    if entry.binary {
        // The manifest already sniffed binary content: no bytes are read.
        state.notices.push(Notice {
            level: NoticeLevel::Info,
            message: format!("{label}: binary content is not analyzed"),
        });
        return Ok(FileImpact {
            path: entry.path.clone(),
            language: entry.language,
            status: entry.status,
            old_path: entry.old_path.clone(),
            old: skipped(RevisionSuppression::Binary),
            new: skipped(RevisionSuppression::Binary),
        });
    }

    // The old side of a rename is read at the rename source path.
    let old_path = entry.old_path.as_deref().unwrap_or(&entry.path);
    let old = if old_present {
        read_committed_side(
            repo,
            pinned.old,
            old_path,
            &entry.path,
            &mut state.total_read,
        )?
    } else {
        SideRead::Absent
    };
    let new = if !new_present {
        SideRead::Absent
    } else {
        match target {
            DiffTarget::Range { .. } => {
                let Some(new_oid) = pinned.new else {
                    return Err(FlowFailureReason::Read {
                        path: entry.path.clone(),
                        reason: "range session has no pinned new revision".to_owned(),
                    });
                };
                read_committed_side(
                    repo,
                    new_oid,
                    &entry.path,
                    &entry.path,
                    &mut state.total_read,
                )?
            }
            DiffTarget::Local { .. } => {
                read_worktree_side(repo, &entry.path, &entry.path, &mut state.total_read)?
            }
        }
    };

    let (old_ranges, new_ranges) = revision_ranges(old.content(), new.content(), conversion);
    let (old_ranges, new_ranges) = match (old_ranges, new_ranges) {
        // A suppressed side suppresses BOTH sides: computing `changed` is
        // impossible, and an empty seed would be a lie.
        (RangeSet::Suppressed(reason), _) | (_, RangeSet::Suppressed(reason)) => {
            state.notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!("{label}: changed ranges are suppressed ({})", reason.code()),
            });
            return Ok(FileImpact {
                path: entry.path.clone(),
                language: entry.language,
                status: entry.status,
                old_path: entry.old_path.clone(),
                old: skipped(reason),
                new: skipped(reason),
            });
        }
        (RangeSet::Ranges(old), RangeSet::Ranges(new)) => (old, new),
    };

    let old_outcome = analyze_side(
        FlowSide::Old,
        old_path,
        entry.language,
        old,
        old_ranges,
        &entry.path,
        &mut state.notices,
    )?;
    state.deadline.check()?;
    let new_outcome = analyze_side(
        FlowSide::New,
        &entry.path,
        entry.language,
        new,
        new_ranges,
        &entry.path,
        &mut state.notices,
    )?;
    state.deadline.check()?;
    Ok(FileImpact {
        path: entry.path.clone(),
        language: entry.language,
        status: entry.status,
        old_path: entry.old_path.clone(),
        old: old_outcome,
        new: new_outcome,
    })
}

/// Read one side from a pinned committed revision. The blob header is
/// inspected BEFORE any content is decoded: a blob over the per-file parser
/// budget is never read, and a blob that would push the analysis past the
/// manifest revision-byte budget aborts the whole analysis before the read.
/// No revision name is ever resolved here; `revision` is a pinned OID.
fn read_committed_side(
    repo: &RepoContext,
    revision: gix::ObjectId,
    path: &[u8],
    entry_path: &[u8],
    total_read: &mut usize,
) -> Result<SideRead, FlowFailureReason> {
    let read_failed = |reason: String| FlowFailureReason::Read {
        path: entry_path.to_vec(),
        reason,
    };
    let relative =
        gix::path::from_byte_slice(path).map_err(|error| read_failed(format!("{error:#}")))?;
    let repository = repo
        .open()
        .map_err(|error| read_failed(error.to_string()))?;
    let commit = repository
        .find_commit(revision)
        .map_err(|error| read_failed(format!("{error:#}")))?;
    let tree = commit
        .tree()
        .map_err(|error| read_failed(format!("{error:#}")))?;
    let entry = tree
        .lookup_entry(
            relative
                .components()
                .map(|c| c.as_os_str().as_encoded_bytes()),
        )
        .map_err(|error| read_failed(format!("{error:#}")))?;
    let Some(entry) = entry else {
        return Err(read_failed(
            "path does not exist in the pinned revision".to_owned(),
        ));
    };
    if entry.mode().is_tree() {
        return Err(read_failed(
            "path is a directory in the pinned revision".to_owned(),
        ));
    }
    let header = repository
        .objects
        .header(entry.oid().as_ref())
        .map_err(|error| read_failed(format!("{error:#}")))?;
    let size = header.size();
    if size > MAX_PARSER_FILE_BYTES as u64 {
        // Over the per-file parser budget: the blob is never decoded.
        return Ok(SideRead::Skipped(RevisionSuppression::Oversized));
    }
    let remaining = MAX_MANIFEST_REVISION_BYTES.saturating_sub(*total_read) as u64;
    if size > remaining {
        return Err(FlowFailureReason::Truncated {
            reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
        });
    }
    let object = entry
        .object()
        .map_err(|error| read_failed(format!("{error:#}")))?;
    let blob = object
        .try_into_blob()
        .map_err(|error| read_failed(format!("{error:#}")))?;
    *total_read += blob.data.len();
    if *total_read > MAX_MANIFEST_REVISION_BYTES {
        return Err(FlowFailureReason::Truncated {
            reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
        });
    }
    Ok(SideRead::Bytes(blob.data.clone()))
}

/// Revalidate the worktree state captured by the manifest before any local
/// side is described. The check runs even for manifest-binary entries, because
/// a binary manifest entry that changed afterward is still a different question.
fn ensure_worktree_fresh(repo: &RepoContext, entry: &FlowEntry) -> Result<(), FlowFailureReason> {
    let Some(expected) = entry.worktree_fingerprint.as_ref() else {
        // Local entries always carry a fingerprint today. Fail closed if a
        // future manifest path omits one rather than silently skipping the
        // freshness guard.
        return Err(FlowFailureReason::Read {
            path: entry.path.clone(),
            reason: "local flow entry has no worktree fingerprint".to_owned(),
        });
    };
    let relative =
        gix::path::from_byte_slice(&entry.path).map_err(|error| FlowFailureReason::Read {
            path: entry.path.clone(),
            reason: format!("{error:#}"),
        })?;
    let current = repo
        .fingerprint(relative)
        .map_err(|error| FlowFailureReason::Read {
            path: entry.path.clone(),
            reason: error.to_string(),
        })?;
    if expected.is_stale(&current) {
        return Err(FlowFailureReason::Stale {
            path: entry.path.clone(),
        });
    }
    Ok(())
}

/// Read the local new side from the worktree. The caller has already
/// revalidated the manifest fingerprint. `read_worktree_entry` checks the
/// entry's metadata length against the per-file parser budget BEFORE reading,
/// so an oversized file yields TooLarge without reading it. A read failure is a
/// terminal `Read` failure, never a HEAD/index substitution.
fn read_worktree_side(
    repo: &RepoContext,
    path: &[u8],
    entry_path: &[u8],
    total_read: &mut usize,
) -> Result<SideRead, FlowFailureReason> {
    let relative = gix::path::from_byte_slice(path).map_err(|error| FlowFailureReason::Read {
        path: entry_path.to_vec(),
        reason: format!("{error:#}"),
    })?;
    match repo.read_worktree_entry(relative, MAX_PARSER_FILE_BYTES) {
        Err(error) => Err(FlowFailureReason::Read {
            path: entry_path.to_vec(),
            reason: error.to_string(),
        }),
        Ok(WorktreeContent::Missing) => Ok(SideRead::Absent),
        Ok(WorktreeContent::TooLarge) => Ok(SideRead::Skipped(RevisionSuppression::Oversized)),
        Ok(WorktreeContent::File(bytes)) | Ok(WorktreeContent::Symlink(bytes)) => {
            *total_read += bytes.len();
            if *total_read > MAX_MANIFEST_REVISION_BYTES {
                return Err(FlowFailureReason::Truncated {
                    reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
                });
            }
            Ok(SideRead::Bytes(bytes))
        }
    }
}

/// Run the syntax, resolution, and impact tiers for one side. Per-side
/// problems (unsupported language, invalid UTF-8, sniffed binary) are a
/// Skipped outcome plus a notice, never a terminal failure; only the impact
/// walk budget is terminal, because a partial graph would be a lie (ADR
/// 0002).
fn analyze_side(
    side: FlowSide,
    side_path: &[u8],
    language: Language,
    read: SideRead,
    changed_ranges: Vec<SourceRange>,
    entry_path: &[u8],
    notices: &mut Vec<Notice>,
) -> Result<SideOutcome, FlowFailureReason> {
    let label = crate::projection::display_path(entry_path);
    let (present, bytes, suppression) = match read {
        // An absent side carries empty bytes and present = false; fd-flow
        // analyzes it like any other input.
        SideRead::Absent => (false, Vec::new(), None),
        // The read step already classified this side; the ranges step
        // emitted the notice that suppresses both sides.
        SideRead::Skipped(reason) => {
            return Ok(SideOutcome::Skipped {
                suppression: reason,
            });
        }
        SideRead::Bytes(bytes) => {
            let suppression = if fd_git::diff::is_binary(&bytes) {
                Some(RevisionSuppression::Binary)
            } else {
                None
            };
            (true, bytes, suppression)
        }
    };
    let result = match fd_flow::analyze(&RevisionAnalysisInput {
        side,
        // The input path is the path of the bytes being parsed (the rename
        // source for an old side), because fd-flow stamps it into every node
        // id the projection later carries. Its only observable consequence is
        // a projected node path, and an exact-blob rename's projections are
        // always empty, so that link is pinned by the unit contract in
        // `projection_tests` rather than end to end.
        path: side_path.to_vec(),
        language,
        bytes,
        changed_ranges,
        present,
        suppression,
    }) {
        Ok(result) => result,
        Err(FlowError::UnsupportedLanguage) => {
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!(
                    "{label}: language {} is outside the families supported by flow analysis",
                    language.grammar_id()
                ),
            });
            return Ok(SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget,
            });
        }
        Err(FlowError::InvalidUtf8) => {
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!("{label}: bytes are not valid UTF-8; refusing lossy conversion"),
            });
            return Ok(SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget,
            });
        }
        Err(FlowError::Internal(message)) => {
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!("{label}: flow analysis failed internally: {message}"),
            });
            return Ok(SideOutcome::Skipped {
                suppression: RevisionSuppression::UnsupportedTarget,
            });
        }
    };
    if let Some(suppression) = result.suppression {
        notices.push(Notice {
            level: NoticeLevel::Warning,
            message: format!(
                "{label}: content sniffed as {} is not parsed",
                suppression.code()
            ),
        });
        return Ok(SideOutcome::Skipped { suppression });
    }
    if result.parse_status == fd_flow::ParseStatus::PartialParse {
        let side_label = match side {
            FlowSide::Old => "old",
            FlowSide::New => "new",
        };
        // The notice names the bytes actually parsed (the rename source for
        // an old side), not the manifest entry's new path.
        let side_path_label = crate::projection::display_path(side_path);
        notices.push(Notice {
            level: NoticeLevel::Warning,
            message: format!(
                "{side_path_label} ({side_label}): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted"
            ),
        });
    }
    let resolution = crate::flow::resolve_file(&result);
    match crate::flow::execution_impact(&result, &resolution) {
        Ok(report) => {
            // The projection is built from the same result and report the
            // raw fields carry, so the headless wire can share node metadata
            // without re-parsing and without re-deriving evidence. Indices
            // are local to one file side; the raw NodeIds stay authoritative.
            let projection = crate::projection::project_side(
                &result,
                side_path,
                &report.changed,
                &report.impacted,
                &report.boundaries,
            )?;
            Ok(SideOutcome::Analyzed {
                parse_status: result.parse_status,
                present,
                changed: report.changed,
                impacted: report.impacted,
                boundaries: report.boundaries,
                projection,
            })
        }
        Err(crate::flow::ImpactError::BudgetExhausted { .. }) => {
            Err(FlowFailureReason::Truncated {
                reason: "impact walk exceeded MAX_IMPACT_VISITS".to_owned(),
            })
        }
        Err(crate::flow::ImpactError::MismatchedInputs { .. }) => {
            // Defensive and unreachable by construction: the engine pairs each
            // result with its own resolution just above, so a mismatch here
            // means the pairing invariant itself was broken. Fail closed.
            Err(FlowFailureReason::Read {
                path: entry_path.to_vec(),
                reason: "flow resolution did not match its analysis result".to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::{
        AnalysisClock, AnalysisDeadline, FlowFailureReason, PinnedSides, Session,
        run_flow_analysis_with_deadline,
    };
    use fd_core::{DiffTarget, Language};
    use fd_git::RepoContext;
    use fd_git::local::{LocalFileChange, LocalManifest};
    use fd_git::manifest::{ChangeStatus, EngineSessionSnapshot, SessionManifest};
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    fn synthetic_session(
        repo: &RepoContext,
        target: DiffTarget,
        base: gix::ObjectId,
        manifest: LocalManifest,
    ) -> Session {
        let snapshot = Arc::new(EngineSessionSnapshot {
            repo_path: repo.path().to_path_buf(),
            target: target.clone(),
            generation: 0,
            manifest: Arc::new(SessionManifest::Local(manifest)),
        });
        Session {
            generation: 0,
            target,
            snapshot: Some(snapshot),
            pinned: Some(PinnedSides {
                old: base,
                new: None,
            }),
            accepted_request: 0,
            selected_path: None,
        }
    }

    fn null_base() -> gix::ObjectId {
        gix::ObjectId::from_hex(b"0000000000000000000000000000000000000000")
            .expect("parse null object id")
    }

    fn local_target() -> DiffTarget {
        DiffTarget::Local {
            base_commit: None,
            include_untracked: true,
        }
    }

    fn added_entry(repo: &RepoContext, name: &str) -> LocalFileChange {
        std::fs::write(repo.path().join(name), "export const a = 1;\n")
            .expect("write fixture file");
        let path = name.as_bytes().to_vec();
        let fingerprint = repo
            .fingerprint(Path::new(name))
            .expect("fingerprint fixture file");
        LocalFileChange {
            path,
            old_path: None,
            staged_status: None,
            worktree_status: Some(ChangeStatus::Added),
            status: ChangeStatus::Added,
            language: Language::TypeScript,
            binary: false,
            fingerprint,
        }
    }

    #[test]
    fn an_expired_deadline_stops_flow_analysis_before_publishing_a_report() {
        let temp = tempfile::tempdir().expect("create fixture directory");
        gix::init(temp.path()).expect("initialize repository");
        let repo = RepoContext::discover(temp.path()).expect("discover fixture repository");
        let base = null_base();
        let session = synthetic_session(
            &repo,
            local_target(),
            base,
            LocalManifest {
                base,
                entries: Vec::new(),
                notices: Vec::new(),
            },
        );

        let failure = run_flow_analysis_with_deadline(
            &repo,
            &session,
            0,
            &AnalysisDeadline::new(Duration::ZERO),
        )
        .expect_err("an expired deadline must fail before a report is produced");
        assert_eq!(
            failure,
            FlowFailureReason::Truncated {
                reason: "analysis deadline exceeded".to_owned(),
            }
        );
    }

    struct FailAtCheck {
        checks: Cell<usize>,
        fail_at: usize,
    }

    impl AnalysisClock for FailAtCheck {
        fn check(&self) -> Result<(), FlowFailureReason> {
            let checks = self.checks.get() + 1;
            self.checks.set(checks);
            if checks >= self.fail_at {
                return Err(FlowFailureReason::Truncated {
                    reason: "analysis deadline exceeded".to_owned(),
                });
            }
            Ok(())
        }
    }

    #[test]
    fn deadline_is_checked_after_a_completed_side() {
        let temp = tempfile::tempdir().expect("create fixture directory");
        gix::init(temp.path()).expect("initialize repository");
        let repo = RepoContext::discover(temp.path()).expect("discover fixture repository");
        let base = null_base();
        let session = synthetic_session(
            &repo,
            local_target(),
            base,
            LocalManifest {
                base,
                entries: vec![added_entry(&repo, "main.ts")],
                notices: Vec::new(),
            },
        );
        let clock = FailAtCheck {
            checks: Cell::new(0),
            fail_at: 3,
        };

        let failure = run_flow_analysis_with_deadline(&repo, &session, 0, &clock)
            .expect_err("the post-side deadline check must stop the analysis");
        assert_eq!(
            failure,
            FlowFailureReason::Truncated {
                reason: "analysis deadline exceeded".to_owned(),
            }
        );
        assert_eq!(
            clock.checks.get(),
            3,
            "at least one deadline checkpoint must run after the entry starts"
        );
    }

    #[test]
    fn deadline_is_checked_before_the_next_manifest_entry() {
        let temp = tempfile::tempdir().expect("create fixture directory");
        gix::init(temp.path()).expect("initialize repository");
        let repo = RepoContext::discover(temp.path()).expect("discover fixture repository");
        let base = null_base();
        let entries = vec![added_entry(&repo, "a.ts"), added_entry(&repo, "b.ts")];
        // Remove the second file after its fingerprint is captured. If the
        // deadline check before that entry were removed, starting it would
        // produce Stale instead of Truncated, so this test distinguishes
        // "the check fired" from "the second entry never started".
        std::fs::remove_file(repo.path().join("b.ts")).expect("remove second fixture file");
        let session = synthetic_session(
            &repo,
            local_target(),
            base,
            LocalManifest {
                base,
                entries,
                notices: Vec::new(),
            },
        );
        let clock = FailAtCheck {
            checks: Cell::new(0),
            fail_at: 6,
        };

        let failure = run_flow_analysis_with_deadline(&repo, &session, 0, &clock)
            .expect_err("the next-entry deadline check must stop the analysis");
        assert_eq!(
            failure,
            FlowFailureReason::Truncated {
                reason: "analysis deadline exceeded".to_owned(),
            }
        );
        assert_eq!(
            clock.checks.get(),
            6,
            "the second entry must not start once the first entry's checks have expired"
        );
    }
}
