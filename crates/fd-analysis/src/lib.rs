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

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use fd_core::{
    DiffTarget, Language, Notice, NoticeLevel, RevisionSide, RevisionSuppression, SourceRange,
};
use fd_flow::{
    ExportBinding, FlowError, ImportBinding, RevisionAnalysisInput, RevisionSide as FlowSide,
};

use crate::module_graph::{ModuleGraph, specifier_candidates};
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

/// Stack reserved for the engine worker.
///
/// The flow analysis recurses up to the workspace depth budget (2048), and a
/// debug build's stack frames are far larger than a release build's, so the
/// platform default for a spawned thread (2 MiB) is not enough: the cap would
/// turn a deep-but-legal file into a stack overflow. 16 MiB keeps even a
/// debug build comfortable; release builds use far less of it.
const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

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
    /// in the first slot this kind occupied, exactly like Open, Reload, and
    /// Select. The result is stamped with the active session's generation: a
    /// stale request still analyzes the current session rather than being
    /// dropped, and never labels that report with its own stale generation.
    AnalyzeFlow {
        /// The generation this analysis request belongs to.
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
    /// processed `AnalyzeFlow` command, stamped with the active session's
    /// generation.
    FlowReady {
        /// The generation this report answers to (the active session's).
        generation: u64,
        /// The immutable report.
        report: Arc<FileImpactReport>,
    },
    /// The flow analysis for a generation failed as a whole; no partial
    /// report is delivered (ADR 0002).
    FlowFailed {
        /// The generation this failure answers to (the active session's, or
        /// the request's when no session is open).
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
        let worker = thread::Builder::new()
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || {
                run_worker(repo, receiver, worker_events, worker_stop, event_sink);
            });
        match worker {
            Ok(worker) => Self {
                sender: Some(sender),
                events,
                stop,
                worker: Some(worker),
            },
            Err(_) => {
                // The worker never started and the channel receiver died with
                // it. Stay infallible for callers: a handle with no sender
                // rejects every send, so callers report a typed failure
                // instead of crashing the process.
                stop.store(true, Ordering::SeqCst);
                Self {
                    sender: None,
                    events,
                    stop,
                    worker: None,
                }
            }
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
/// latest Select, and the latest AnalyzeFlow in a batch. Each kind keeps the
/// first slot it occupied and takes the latest payload; other commands keep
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
    // Generations are monotonic: a newer generation invalidates older ones,
    // so an older open/reload that arrives after a newer active session is
    // ignored rather than replacing that session with stale state.
    if session.snapshot.is_some() && generation < session.generation {
        return true;
    }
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
/// (FlowReady or FlowFailed).
///
/// The result is stamped with the active session's generation, not the
/// request's generation: a stale `AnalyzeFlow` (request generation different
/// from the session generation) is not dropped, it analyzes the current
/// session under the session's own label so a report can never pair one
/// generation's manifest with another generation's number. With no session
/// open there is nothing to analyze and the failure answers to the request.
fn analyze_flow(
    repo: &RepoContext,
    session: &Session,
    request_generation: u64,
    emit: &mut impl FnMut(EngineUiEvent, &Arc<Mutex<Vec<EngineUiEvent>>>) -> bool,
    events: &Arc<Mutex<Vec<EngineUiEvent>>>,
) -> bool {
    let generation = if session.snapshot.is_some() {
        session.generation
    } else {
        request_generation
    };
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
    /// Whether the entry is a gitlink (submodule). Its contents live in
    /// another repository and are never read: both sides are skipped with a
    /// stated suppression before any freshness check or read.
    submodule: bool,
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
        submodule: bool,
        worktree_fingerprint: Option<WorktreeFingerprint>,
    ) -> Self {
        Self {
            path: path.to_vec(),
            old_path: old_path.map(<[u8]>::to_vec),
            status,
            language,
            binary,
            submodule,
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
                    entry.submodule,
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
                    entry.submodule,
                    Some(entry.fingerprint.clone()),
                )
            })
            .collect(),
    };
    deadline.check()?;
    // M2: open the policy-checked repository handle once for the whole
    // analysis. Committed reads and dependency probes reuse it instead of
    // each doing a fresh isolated open (which re-reads config and re-checks
    // the filter policy on every call). The open sits after the first
    // deadline checkpoint so an already-expired analysis never opens it.
    let repository = repo.open().map_err(|error| FlowFailureReason::Read {
        path: Vec::new(),
        reason: format!("could not open the repository: {error}"),
    })?;
    let mut state = FlowAnalysisState {
        deadline,
        total_read: 0,
        notices: Vec::new(),
    };
    // Phase one: read and parse every changed entry (deadline checkpoints
    // between entries and sides are preserved from the single-file flow).
    let mut prepared: Vec<PreparedEntry> = Vec::with_capacity(entries.len());
    for entry in &entries {
        state.deadline.check()?;
        prepared.push(prepare_flow_entry(
            repo,
            &repository,
            pinned,
            &session.target,
            entry,
            &conversion,
            &mut state,
        )?);
        state.deadline.check()?;
    }
    // Phase two: build each side's module graph (changed results are seeds
    // and are never re-read), resolve and run impact once per side, then
    // group the combined evidence back into the per-file report.
    let old_graph = build_side_graph(
        FlowSide::Old,
        &prepared,
        repo,
        &repository,
        pinned,
        &session.target,
        &mut state,
    )?;
    let old_impact = graph_impact(&old_graph, state.deadline)?;
    let new_graph = build_side_graph(
        FlowSide::New,
        &prepared,
        repo,
        &repository,
        pinned,
        &session.target,
        &mut state,
    )?;
    let new_impact = graph_impact(&new_graph, state.deadline)?;
    let mut files = Vec::with_capacity(prepared.len());
    for entry in &prepared {
        state.deadline.check()?;
        files.push(FileImpact {
            path: entry.path.clone(),
            language: entry.language,
            status: entry.status,
            old_path: entry.old_path.clone(),
            old: side_outcome(&entry.old, &old_graph, &old_impact)?,
            new: side_outcome(&entry.new, &new_graph, &new_impact)?,
        });
    }
    // Identical notices (same level and message) are recorded once: two
    // load requests for one missing target must not report it twice. A
    // `BTreeSet` of `(level rank, message)` keys keeps the first occurrence
    // in insertion order without the quadratic `Vec::contains` scan.
    let mut seen_notices: BTreeSet<(u8, String)> = BTreeSet::new();
    let mut notices: Vec<Notice> = Vec::new();
    for notice in state.notices {
        let level_rank = match notice.level {
            NoticeLevel::Info => 0_u8,
            NoticeLevel::Warning => 1,
            NoticeLevel::Error => 2,
        };
        if seen_notices.insert((level_rank, notice.message.clone())) {
            notices.push(notice);
        }
    }
    Ok(FileImpactReport {
        generation,
        files,
        notices,
    })
}

/// Mutable state shared by one flow analysis, grouped so per-entry helpers do
/// not grow a parameter per counter or output list.
struct FlowAnalysisState<'a> {
    deadline: &'a dyn AnalysisClock,
    total_read: usize,
    notices: Vec<Notice>,
}

/// One prepared side of a changed entry: parsed and ready to seed its
/// side's module graph, or skipped for a stated reason. Resolution and
/// impact run later, once per side over the whole graph.
enum PreparedSide {
    Skipped(RevisionSuppression),
    Analyzed {
        result: Box<fd_flow::RevisionAnalysisResult>,
        present: bool,
    },
}

/// A manifest entry after the read/parse phase, before graph resolution.
struct PreparedEntry {
    path: Vec<u8>,
    old_path: Option<Vec<u8>>,
    status: ChangeStatus,
    language: Language,
    old: PreparedSide,
    new: PreparedSide,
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

/// Prepare one manifest entry: read both sides through the pinned
/// revisions, compute the changed ranges, and parse each side. Resolution
/// and impact wait for the per-side module graphs.
fn prepare_flow_entry(
    repo: &RepoContext,
    repository: &gix::Repository,
    pinned: PinnedSides,
    target: &DiffTarget,
    entry: &FlowEntry,
    conversion: &TextConversion,
    state: &mut FlowAnalysisState<'_>,
) -> Result<PreparedEntry, FlowFailureReason> {
    let label = crate::projection::display_path(&entry.path);
    // A submodule (gitlink) entry is a per-file non-analyzable condition:
    // its contents live in another repository and may not even exist in this
    // object database. Skip BOTH sides with a stated suppression BEFORE any
    // freshness check or read, so the worktree directory is never statted or
    // read as a source file and a missing submodule commit never becomes a
    // whole-analysis read failure.
    if entry.submodule {
        state.notices.push(Notice {
            level: NoticeLevel::Info,
            message: format!("{label}: submodule entry skipped (contents are not analyzed)"),
        });
        return Ok(PreparedEntry {
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            status: entry.status,
            language: entry.language,
            old: PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget),
            new: PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget),
        });
    }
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
        return Ok(PreparedEntry {
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            status: entry.status,
            language: entry.language,
            old: PreparedSide::Skipped(RevisionSuppression::Binary),
            new: PreparedSide::Skipped(RevisionSuppression::Binary),
        });
    }

    // The old side of a rename is read at the rename source path.
    let old_path = entry.old_path.as_deref().unwrap_or(&entry.path);
    let old = if old_present {
        read_committed_side(
            repository,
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
                    repository,
                    new_oid,
                    &entry.path,
                    &entry.path,
                    &mut state.total_read,
                )?
            }
            DiffTarget::Local { .. } => {
                let Some(expected) = entry.worktree_fingerprint.as_ref() else {
                    // ensure_worktree_fresh already rejects a local entry
                    // without a fingerprint; this is unreachable, but fail
                    // closed rather than read without a freshness bracket.
                    return Err(FlowFailureReason::Read {
                        path: entry.path.clone(),
                        reason: "local flow entry has no worktree fingerprint".to_owned(),
                    });
                };
                read_worktree_side(
                    repo,
                    &entry.path,
                    &entry.path,
                    expected,
                    &mut state.total_read,
                    |relative| repo.fingerprint(relative),
                )?
            }
        }
    };

    // A symlink side's bytes are a target path, not source: never parse them
    // as code. `SideRead::Skipped(UnsupportedTarget)` from a read is the
    // symlink marker (the only other read-produced skip is Oversized), so
    // both sides are skipped with a stated reason before ranges are computed.
    if matches!(
        old,
        SideRead::Skipped(RevisionSuppression::UnsupportedTarget)
    ) || matches!(
        new,
        SideRead::Skipped(RevisionSuppression::UnsupportedTarget)
    ) {
        state.notices.push(Notice {
            level: NoticeLevel::Warning,
            message: format!(
                "{label}: symlink entries are not analyzed; target paths are not source"
            ),
        });
        return Ok(PreparedEntry {
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            status: entry.status,
            language: entry.language,
            old: PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget),
            new: PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget),
        });
    }

    let (old_ranges, new_ranges) = revision_ranges(old.content(), new.content(), conversion);
    let (old_ranges, new_ranges) = match (old_ranges, new_ranges) {
        // A suppressed side suppresses BOTH sides: computing `changed` is
        // impossible, and an empty seed would be a lie.
        (RangeSet::Suppressed(reason), _) | (_, RangeSet::Suppressed(reason)) => {
            state.notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!("{label}: changed ranges are suppressed ({})", reason.code()),
            });
            return Ok(PreparedEntry {
                path: entry.path.clone(),
                old_path: entry.old_path.clone(),
                status: entry.status,
                language: entry.language,
                old: PreparedSide::Skipped(reason),
                new: PreparedSide::Skipped(reason),
            });
        }
        (RangeSet::Ranges(old), RangeSet::Ranges(new)) => (old, new),
    };

    let old_prepared = prepare_side(
        FlowSide::Old,
        old_path,
        entry.language,
        old,
        old_ranges,
        &entry.path,
        &mut state.notices,
    );
    state.deadline.check()?;
    let new_prepared = prepare_side(
        FlowSide::New,
        &entry.path,
        entry.language,
        new,
        new_ranges,
        &entry.path,
        &mut state.notices,
    );
    state.deadline.check()?;
    Ok(PreparedEntry {
        path: entry.path.clone(),
        old_path: entry.old_path.clone(),
        status: entry.status,
        language: entry.language,
        old: old_prepared,
        new: new_prepared,
    })
}

/// Read one side from a pinned committed revision. The blob header is
/// inspected BEFORE any content is decoded: a blob over the per-file parser
/// budget is never read, and a blob that would push the analysis past the
/// manifest revision-byte budget aborts the whole analysis before the read.
/// No revision name is ever resolved here; `revision` is a pinned OID.
fn read_committed_side(
    repository: &gix::Repository,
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
    // M2: the repository handle is opened once per flow analysis and passed
    // in, instead of a fresh isolated open per committed read.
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
    if entry.mode().kind() == gix::objs::tree::EntryKind::Link {
        // A symlink blob's bytes are a target path, not source: never parse
        // them as code. `prepare_flow_entry` turns this skip into a stated
        // notice for both sides.
        return Ok(SideRead::Skipped(RevisionSuppression::UnsupportedTarget));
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

/// Read the local new side from the worktree, bracketed by before/after
/// fingerprint captures.
///
/// The manifest's fingerprint must describe the exact worktree state this read
/// captures: `before` is checked against the manifest fingerprint (a file that
/// changed since the pre-read freshness check is stale here, not something to
/// read), and `after` must agree with `before` so a file changing mid-read is
/// not mixed with the manifest. A persistently changing entry is retried a
/// bounded number of times, then fails closed as [`FlowFailureReason::Stale`].
/// `read_worktree_entry` checks the entry's metadata length against the
/// per-file parser budget before reading, so an oversized file yields TooLarge
/// without reading it. A read failure is a terminal `Read` failure, never a
/// HEAD/index substitution. The `fingerprint` closure is the deterministic test
/// seam: production passes [`RepoContext::fingerprint`], tests pass synthetic
/// pairs.
fn read_worktree_side(
    repo: &RepoContext,
    path: &[u8],
    entry_path: &[u8],
    expected: &WorktreeFingerprint,
    total_read: &mut usize,
    fingerprint: impl Fn(&std::path::Path) -> Result<WorktreeFingerprint, GitError>,
) -> Result<SideRead, FlowFailureReason> {
    let read_failed = |reason: String| FlowFailureReason::Read {
        path: entry_path.to_vec(),
        reason,
    };
    let relative =
        gix::path::from_byte_slice(path).map_err(|error| read_failed(format!("{error:#}")))?;
    // Bounded retries: fail closed rather than mix two worktree states.
    const MAX_READ_ATTEMPTS: usize = 3;
    for _attempt in 0..MAX_READ_ATTEMPTS {
        let before = fingerprint(relative).map_err(|error| read_failed(error.to_string()))?;
        if expected.is_stale(&before) {
            // The worktree state this read would capture is not the state the
            // manifest described: stale, never a read.
            return Err(FlowFailureReason::Stale {
                path: entry_path.to_vec(),
            });
        }
        let content = repo.read_worktree_entry(relative, MAX_PARSER_FILE_BYTES);
        let after = fingerprint(relative).map_err(|error| read_failed(error.to_string()))?;
        if before.is_stale(&after) {
            // The entry changed while it was being read; retry the whole read.
            continue;
        }
        return match content {
            Err(error) => Err(read_failed(error.to_string())),
            Ok(WorktreeContent::Missing) => Ok(SideRead::Absent),
            Ok(WorktreeContent::TooLarge) => Ok(SideRead::Skipped(RevisionSuppression::Oversized)),
            Ok(WorktreeContent::Symlink(_)) => {
                // A symlink's bytes are a target path, not source: never
                // parsed as code, never charged to the read budget.
                // `prepare_flow_entry` turns this skip into a stated notice.
                Ok(SideRead::Skipped(RevisionSuppression::UnsupportedTarget))
            }
            Ok(WorktreeContent::File(bytes)) => {
                *total_read += bytes.len();
                if *total_read > MAX_MANIFEST_REVISION_BYTES {
                    return Err(FlowFailureReason::Truncated {
                        reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
                    });
                }
                Ok(SideRead::Bytes(bytes))
            }
        };
    }
    Err(FlowFailureReason::Stale {
        path: entry_path.to_vec(),
    })
}

/// Run the syntax tier for one side of a changed entry. Per-side problems
/// (unsupported language, invalid UTF-8, sniffed binary) are a Skipped
/// prepared side plus a notice, never a terminal failure; resolution and
/// impact run later over the whole module graph.
fn prepare_side(
    side: FlowSide,
    side_path: &[u8],
    language: Language,
    read: SideRead,
    changed_ranges: Vec<SourceRange>,
    entry_path: &[u8],
    notices: &mut Vec<Notice>,
) -> PreparedSide {
    let label = crate::projection::display_path(entry_path);
    let (present, bytes, suppression) = match read {
        // An absent side carries empty bytes and present = false; fd-flow
        // analyzes it like any other input.
        SideRead::Absent => (false, Vec::new(), None),
        // The read step already classified this side; the ranges step
        // emitted the notice that suppresses both sides.
        SideRead::Skipped(reason) => {
            return PreparedSide::Skipped(reason);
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
            return PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget);
        }
        Err(FlowError::InvalidUtf8) => {
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!("{label}: bytes are not valid UTF-8; refusing lossy conversion"),
            });
            return PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget);
        }
        Err(FlowError::Internal(message)) => {
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!("{label}: flow analysis failed internally: {message}"),
            });
            return PreparedSide::Skipped(RevisionSuppression::UnsupportedTarget);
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
        return PreparedSide::Skipped(suppression);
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
    PreparedSide::Analyzed {
        result: Box::new(result),
        present,
    }
}

/// The outcome of probing one import-target candidate. `Missing` and
/// `Directory` let probing continue to the next candidate; every other
/// outcome is first-hit terminal for that specifier.
enum ProbeOutcome {
    Missing,
    Directory,
    Oversized,
    Failed(String),
    Bytes(Vec<u8>),
}

fn flow_side_label(side: FlowSide) -> &'static str {
    match side {
        FlowSide::Old => "old",
        FlowSide::New => "new",
    }
}

/// Probe one candidate in a pinned committed revision. The blob header is
/// inspected before decoding, exactly as for changed sides: over the
/// per-file parser budget is `Oversized` without a read, and a blob that
/// would exhaust the shared 16 MB budget is the terminal `Truncated`.
/// No revision name is resolved; `revision` is a pinned OID.
fn probe_committed_target(
    repository: &gix::Repository,
    revision: gix::ObjectId,
    path: &[u8],
    total_read: &mut usize,
) -> Result<ProbeOutcome, FlowFailureReason> {
    let Ok(relative) = gix::path::from_byte_slice(path) else {
        return Ok(ProbeOutcome::Failed(
            "path is not representable in the pinned revision".to_owned(),
        ));
    };
    let failed = |reason: String| Ok(ProbeOutcome::Failed(reason));
    // M2: the repository handle is opened once per flow analysis and passed
    // in, instead of a fresh isolated open per probe.
    let Ok(commit) = repository.find_commit(revision) else {
        return failed("pinned revision is not a commit".to_owned());
    };
    let Ok(tree) = commit.tree() else {
        return failed("pinned revision has no readable tree".to_owned());
    };
    // A lookup error means the path cannot be traversed in this tree: an
    // intermediate gitlink (whose commit object lives in another repository
    // and may not exist here), an intermediate blob, or a corrupt entry.
    // None of those is a file at this path, so the candidate is missing and
    // probing continues -- exactly as the worktree side treats an
    // unchecked-out submodule directory. A genuine repository failure would
    // already have failed the phase-one reads of the changed sides.
    let Ok(Some(entry)) = tree.lookup_entry(
        relative
            .components()
            .map(|c| c.as_os_str().as_encoded_bytes()),
    ) else {
        return Ok(ProbeOutcome::Missing);
    };
    if entry.mode().is_tree() {
        return Ok(ProbeOutcome::Directory);
    }
    if entry.mode().kind() == gix::objs::tree::EntryKind::Commit {
        // A gitlink names a commit in another repository whose object may
        // not exist here; its tree is not readable from this object
        // database. Treat it as a directory so probing falls through to
        // later candidates exactly as the worktree side does.
        return Ok(ProbeOutcome::Directory);
    }
    if entry.mode().kind() == gix::objs::tree::EntryKind::Link {
        // A symlink blob's bytes are a target path, not source: parsing
        // them as a phantom module would fabricate a complete lookup.
        return Ok(ProbeOutcome::Failed(
            "symlink import targets are not followed".to_owned(),
        ));
    }
    let Ok(header) = repository.objects.header(entry.oid().as_ref()) else {
        return failed("blob header could not be read".to_owned());
    };
    let size = header.size();
    if size > MAX_PARSER_FILE_BYTES as u64 {
        return Ok(ProbeOutcome::Oversized);
    }
    let remaining = MAX_MANIFEST_REVISION_BYTES.saturating_sub(*total_read) as u64;
    if size > remaining {
        return Err(FlowFailureReason::Truncated {
            reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
        });
    }
    let Ok(object) = entry.object() else {
        return failed("blob object could not be read".to_owned());
    };
    let Ok(blob) = object.try_into_blob() else {
        return failed("blob could not be decoded".to_owned());
    };
    *total_read += blob.data.len();
    if *total_read > MAX_MANIFEST_REVISION_BYTES {
        return Err(FlowFailureReason::Truncated {
            reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
        });
    }
    Ok(ProbeOutcome::Bytes(blob.data.clone()))
}

/// Probe one candidate in the local worktree, bracketed by before/after
/// fingerprint captures that must agree (bounded retries, then terminal
/// `Stale`): bytes paired with a fingerprint from a different worktree
/// state are a correctness lie. Symlinks are never followed.
fn probe_worktree_target(
    repo: &RepoContext,
    path: &[u8],
    total_read: &mut usize,
) -> Result<ProbeOutcome, FlowFailureReason> {
    let Ok(relative) = gix::path::from_byte_slice(path) else {
        return Ok(ProbeOutcome::Failed(
            "path is not representable in the worktree".to_owned(),
        ));
    };
    for _attempt in 0..3 {
        let before = match repo.fingerprint(relative) {
            Ok(fingerprint) => fingerprint,
            Err(error) => return Ok(ProbeOutcome::Failed(error.to_string())),
        };
        // A directory read fails inside fd-git; distinguish it (typed, by
        // metadata) from a genuine read failure so probing falls through
        // to `index.*` candidates exactly as on committed sides.
        enum Content {
            Entry(WorktreeContent),
            Directory,
        }
        let content = match repo.read_worktree_entry(relative, MAX_PARSER_FILE_BYTES) {
            Ok(content) => Content::Entry(content),
            Err(error) => match repo.worktree_is_directory(relative) {
                Ok(true) => Content::Directory,
                _ => return Ok(ProbeOutcome::Failed(error.to_string())),
            },
        };
        let after = match repo.fingerprint(relative) {
            Ok(fingerprint) => fingerprint,
            Err(error) => return Ok(ProbeOutcome::Failed(error.to_string())),
        };
        if before.is_stale(&after) {
            continue;
        }
        return match content {
            Content::Directory => Ok(ProbeOutcome::Directory),
            Content::Entry(WorktreeContent::Missing) => Ok(ProbeOutcome::Missing),
            Content::Entry(WorktreeContent::TooLarge) => Ok(ProbeOutcome::Oversized),
            Content::Entry(WorktreeContent::Symlink(_)) => Ok(ProbeOutcome::Failed(
                "symlink import targets are not followed".to_owned(),
            )),
            Content::Entry(WorktreeContent::File(bytes)) => {
                if bytes.len() > MAX_MANIFEST_REVISION_BYTES.saturating_sub(*total_read) {
                    return Err(FlowFailureReason::Truncated {
                        reason: "manifest revision-byte budget (16 MB) exceeded".to_owned(),
                    });
                }
                *total_read += bytes.len();
                Ok(ProbeOutcome::Bytes(bytes))
            }
        };
    }
    Err(FlowFailureReason::Stale {
        path: path.to_vec(),
    })
}

/// Probe one import-target candidate on the correct side source: pinned
/// OID for committed sides, the bracketed worktree read for a local new
/// side. Never a revision name, never HEAD/index substitution.
fn probe_side_target(
    repo: &RepoContext,
    repository: &gix::Repository,
    pinned: PinnedSides,
    target: &DiffTarget,
    side: FlowSide,
    path: &[u8],
    total_read: &mut usize,
) -> Result<ProbeOutcome, FlowFailureReason> {
    match side {
        FlowSide::Old => probe_committed_target(repository, pinned.old, path, total_read),
        FlowSide::New => match target {
            DiffTarget::Range { .. } => match pinned.new {
                Some(new_oid) => probe_committed_target(repository, new_oid, path, total_read),
                None => Ok(ProbeOutcome::Failed(
                    "range session has no pinned new revision".to_owned(),
                )),
            },
            DiffTarget::Local { .. } => probe_worktree_target(repo, path, total_read),
        },
    }
}

/// One queued module load: the specifier as written, an optional silent
/// submodule fallback (Python `from pkg import sub` where `pkg` may be a
/// namespace package with no `__init__.py`), and whether a completely
/// missing target earns a notice (relative specifiers do; absolute Python
/// and bare TS specifiers legitimately name external modules and do not).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LoadSpec {
    module: String,
    fallback_member: Option<String>,
    notice_on_missing: bool,
}

/// The specifiers whose targets a loaded module needs for direct-call
/// resolution: named/default/star imports and re-export/star sources.
/// Namespace and side-effect imports create no direct callable candidate
/// in this slice and are not loaded.
fn collect_specifiers(result: &fd_flow::RevisionAnalysisResult) -> Vec<LoadSpec> {
    let python = crate::module_graph::is_python_module_path(&result.module.id.path);
    let mut specifiers = Vec::new();
    let mut push = |module: &str, fallback_member: Option<String>| {
        specifiers.push(LoadSpec {
            module: module.to_owned(),
            fallback_member,
            notice_on_missing: !python || module.starts_with('.'),
        });
    };
    for import in &result.imports {
        match import {
            ImportBinding::Named {
                module, exported, ..
            } => push(module, python.then(|| exported.clone())),
            ImportBinding::Default { module, .. } => push(module, None),
            ImportBinding::Star { module } => push(module, None),
            ImportBinding::Namespace { .. } | ImportBinding::SideEffect { .. } => {}
        }
    }
    for export in &result.exports {
        match export {
            ExportBinding::ReExport {
                module,
                source_name,
                ..
            } => push(module, python.then(|| source_name.clone())),
            ExportBinding::StarReExport { module } | ExportBinding::ConditionalStar { module } => {
                push(module, None)
            }
            ExportBinding::Local { .. } | ExportBinding::Opaque { .. } => {}
        }
    }
    specifiers
}

/// Enqueue silent submodule loads for every name a package `__init__`
/// lists in a literal `__all__`: star-import eligibility for submodule
/// names is decidable only once the submodule file is in the graph.
fn enqueue_package_all_submodules(
    queue: &mut BTreeSet<(Vec<u8>, LoadSpec)>,
    result: &fd_flow::RevisionAnalysisResult,
) {
    let importer = &result.module.id.path;
    if !crate::module_graph::is_package_init_path(importer) {
        return;
    }
    let Some(all) = &result.all_export_names else {
        return;
    };
    for name in all {
        if !name.contains('.') {
            queue.insert((
                importer.clone(),
                LoadSpec {
                    module: crate::module_graph::join_python_specifier(".", name),
                    fallback_member: None,
                    notice_on_missing: false,
                },
            ));
        }
    }
}

/// Parse one loaded dependency with no changed ranges. Any per-file
/// problem is a warning notice plus `None` (the target is recorded
/// unavailable and its dependent calls stay unresolved), never terminal.
fn analyze_dependency(
    side: FlowSide,
    path: &[u8],
    bytes: Vec<u8>,
    notices: &mut Vec<Notice>,
    python_graph: bool,
) -> Option<fd_flow::RevisionAnalysisResult> {
    let label = crate::projection::display_path(path);
    // Every per-side dependency notice carries the side marker (ADR 0010:
    // one warning notice per target per side), so identical problems on the
    // old and new sides are distinct notices instead of one collapsed
    // entry.
    let side_label = flow_side_label(side);
    let mut warn = |message: String| {
        notices.push(Notice {
            level: NoticeLevel::Warning,
            message,
        });
    };
    if fd_git::diff::is_binary(&bytes) {
        warn(format!(
            "{label} ({side_label}): import target is binary and was not analyzed"
        ));
        return None;
    }
    let language = language_for_path_bytes(path);
    // A dependency loads only into its own family's graph: an exact-path
    // target in another analyzable family (TS importing `./b.py`, Python
    // importing `./b.ts`) is unsupported for graph purposes and must stay
    // an incomplete lookup, not load as a complete-but-empty module.
    let target_python = matches!(language, Language::Python);
    if target_python != python_graph {
        let family = if python_graph {
            "Python"
        } else {
            "TypeScript/JavaScript"
        };
        warn(format!(
            "{label} ({side_label}): import target is not a {family} module"
        ));
        return None;
    }
    if !matches!(
        language,
        Language::TypeScript
            | Language::Tsx
            | Language::JavaScript
            | Language::Jsx
            | Language::Python
    ) {
        warn(format!(
            "{label} ({side_label}): language {} is outside the families supported by flow analysis",
            language.grammar_id()
        ));
        return None;
    }
    let result = match fd_flow::analyze(&RevisionAnalysisInput {
        side,
        path: path.to_vec(),
        language,
        bytes,
        changed_ranges: Vec::new(),
        present: true,
        suppression: None,
    }) {
        Ok(result) => result,
        Err(FlowError::UnsupportedLanguage) => {
            warn(format!(
                "{label} ({side_label}): language {} is outside the families supported by flow analysis",
                language.grammar_id()
            ));
            return None;
        }
        Err(FlowError::InvalidUtf8) => {
            warn(format!(
                "{label} ({side_label}): bytes are not valid UTF-8; refusing lossy conversion"
            ));
            return None;
        }
        Err(FlowError::Internal(message)) => {
            warn(format!(
                "{label} ({side_label}): flow analysis failed internally: {message}"
            ));
            return None;
        }
    };
    if result.parse_status == fd_flow::ParseStatus::PartialParse {
        warn(format!(
            "{label} ({side_label}): parsed partially; nodes in error subtrees or beyond the extraction depth limit are omitted"
        ));
    }
    Some(result)
}

fn prepared_side(entry: &PreparedEntry, side: FlowSide) -> &PreparedSide {
    match side {
        FlowSide::Old => &entry.old,
        FlowSide::New => &entry.new,
    }
}

/// Record one probed dependency target: analyzed bytes join the graph (and
/// their own specifiers queue), every existing-but-unanalyzable outcome is
/// marked unavailable with its notice, and a missing or directory candidate
/// is silent.
fn record_probe_outcome(
    outcome: ProbeOutcome,
    graph: &mut ModuleGraph,
    queue: &mut BTreeSet<(Vec<u8>, LoadSpec)>,
    side: FlowSide,
    path: &[u8],
    python_graph: bool,
    notices: &mut Vec<Notice>,
) {
    // Per-side dependency notices carry the side marker (ADR 0010), so the
    // same problem on both sides is two notices instead of one collapsed
    // entry.
    let side_label = flow_side_label(side);
    let label = crate::projection::display_path(path);
    match outcome {
        ProbeOutcome::Missing | ProbeOutcome::Directory => {}
        ProbeOutcome::Oversized => {
            graph.mark_unavailable(path);
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!(
                    "{label} ({side_label}): import target exceeds the per-file parser budget and was not analyzed"
                ),
            });
        }
        ProbeOutcome::Failed(reason) => {
            graph.mark_unavailable(path);
            notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!(
                    "{label} ({side_label}): import target could not be read ({reason})"
                ),
            });
        }
        ProbeOutcome::Bytes(bytes) => {
            match analyze_dependency(side, path, bytes, notices, python_graph) {
                Some(result) => {
                    let loaded_path = result.module.id.path.clone();
                    for nested in collect_specifiers(&result) {
                        queue.insert((loaded_path.clone(), nested));
                    }
                    enqueue_package_all_submodules(queue, &result);
                    graph.insert(result);
                }
                None => graph.mark_unavailable(path),
            }
        }
    }
}

/// Whether a loaded module explicitly binds `name` as a namespace entry (a
/// local export, a re-export, or an opaque occupancy binding). Such a
/// binding wins over a same-named submodule for `from pkg import name`, so
/// the loader must not probe the submodule fallback. Star re-exports and
/// conditional stars are not unconditional bindings.
fn module_binds_name(result: &fd_flow::RevisionAnalysisResult, name: &str) -> bool {
    result.exports.iter().any(|binding| match binding {
        ExportBinding::Local { exported_name, .. }
        | ExportBinding::ReExport { exported_name, .. }
        | ExportBinding::Opaque { exported_name } => exported_name == name,
        ExportBinding::StarReExport { .. } | ExportBinding::ConditionalStar { .. } => false,
    })
}

/// Whether the joined submodule fallback of a `from pkg import member`
/// request still needs probing after the primary specifier decided: the
/// winner must be a loaded package `__init__.py` that does not explicitly
/// bind `member` (CPython then falls back to importing `pkg.member` as a
/// submodule). A plain-module winner, an unavailable package marker, or a
/// package that binds the member needs no fallback.
fn submodule_fallback_needed(
    graph: &ModuleGraph,
    request: &LoadSpec,
    decided_path: Option<&[u8]>,
) -> bool {
    let Some(member) = &request.fallback_member else {
        return false;
    };
    let Some(path) = decided_path else {
        return false;
    };
    if !crate::module_graph::is_package_init_path(path) {
        return false;
    }
    let Some(module) = graph.get(path) else {
        return false;
    };
    !module_binds_name(module, member)
}

/// Build one side's module graph: the prepared (present) changed results
/// seed it and are never re-read; every other reachable target is probed
/// in ADR candidate order, parsed once, and recorded unavailable (with
/// one notice) when it cannot be analyzed. The shared byte budget and
/// the cooperative deadline apply across loading exactly as across
/// changed files.
fn build_side_graph(
    side: FlowSide,
    prepared: &[PreparedEntry],
    repo: &RepoContext,
    repository: &gix::Repository,
    pinned: PinnedSides,
    target: &DiffTarget,
    state: &mut FlowAnalysisState<'_>,
) -> Result<ModuleGraph, FlowFailureReason> {
    let mut graph = ModuleGraph::new(side);
    let mut queue: BTreeSet<(Vec<u8>, LoadSpec)> = BTreeSet::new();
    // M2: negative probe cache. A path probed absent (or a directory) on this
    // side is recorded here so other importers, specifiers, and fallback
    // member requests skip the re-probe: the pinned revision cannot have
    // produced it since, so the outcome is stable for the whole side.
    let mut missing: BTreeSet<Vec<u8>> = BTreeSet::new();
    for entry in prepared {
        match prepared_side(entry, side) {
            PreparedSide::Analyzed {
                result,
                present: true,
            } => {
                let importer = result.module.id.path.clone();
                for specifier in collect_specifiers(result) {
                    queue.insert((importer.clone(), specifier));
                }
                enqueue_package_all_submodules(&mut queue, result);
                graph.insert((**result).clone());
            }
            // A skipped changed side already produced its phase-one notice;
            // record it unavailable so dependency probing neither re-reads
            // (and re-charges) it nor notices it a second time.
            PreparedSide::Skipped(_) => {
                // Only a present side is an existing-but-unanalyzable
                // target. An absent side of a both-sides-skipped entry
                // (added file's old side, deleted file's new side) does
                // not exist on this side at all and must not block
                // first-hit fall-through to a later existing candidate.
                let present = match side {
                    FlowSide::Old => entry.status != ChangeStatus::Added,
                    FlowSide::New => entry.status != ChangeStatus::Deleted,
                };
                if present {
                    let side_path = match side {
                        FlowSide::Old => entry.old_path.as_deref().unwrap_or(&entry.path),
                        FlowSide::New => &entry.path,
                    };
                    graph.mark_unavailable(side_path);
                }
            }
            PreparedSide::Analyzed { present: false, .. } => {}
        }
    }
    while let Some((importer, request)) = queue.pop_first() {
        state.deadline.check()?;
        let python_graph = crate::module_graph::is_python_module_path(&importer);
        let importer_label = crate::projection::display_path(&importer);
        // Primary specifier first, then the silent submodule fallback
        // (Python `from pkg import sub`: `pkg` may be a namespace package
        // with no `__init__.py`, or a package whose `__init__.py` does not
        // bind `sub` -- CPython then falls back to the submodule import).
        let mut specs: Vec<(String, bool)> = vec![(request.module.clone(), false)];
        if let Some(member) = &request.fallback_member {
            specs.push((
                crate::module_graph::join_python_specifier(&request.module, member),
                true,
            ));
        }
        let mut any_candidates = false;
        let mut decided = false;
        let mut decided_path: Option<Vec<u8>> = None;
        for (specifier, is_fallback) in &specs {
            // Intermediate shadowing probes (Python): for every proper
            // prefix, the package marker `prefix/__init__.py` is probed
            // first. A present marker (loaded or unavailable) makes the
            // prefix a package, so a sibling `prefix.py` never shadows the
            // specifier. A prefix that is only a plain module file makes
            // the whole specifier fail in CPython, and every deeper target
            // is unreachable -- probing stops there. Missing intermediates
            // are the common case and stay silent; existing-but-
            // unanalyzable ones notice like any other existing target.
            let mut shadowed = false;
            if python_graph {
                for (init_path, module_path) in
                    crate::module_graph::python_intermediate_module_paths(&importer, specifier)
                {
                    // The cooperative deadline is checked between bounded
                    // work units (each probe), so a long chain of
                    // intermediates cannot run past expiry unnoticed.
                    state.deadline.check()?;
                    if graph.get(&init_path).is_none()
                        && !graph.is_unavailable(&init_path)
                        && !missing.contains(&init_path)
                    {
                        let outcome = probe_side_target(
                            repo,
                            repository,
                            pinned,
                            target,
                            side,
                            &init_path,
                            &mut state.total_read,
                        )?;
                        record_probe_outcome(
                            outcome,
                            &mut graph,
                            &mut queue,
                            side,
                            &init_path,
                            python_graph,
                            &mut state.notices,
                        );
                        if graph.get(&init_path).is_none() && !graph.is_unavailable(&init_path) {
                            missing.insert(init_path.clone());
                        }
                    }
                    if graph.get(&init_path).is_some() || graph.is_unavailable(&init_path) {
                        // The prefix is a package: a sibling `prefix.py` is
                        // a different top-level module, never probed or
                        // charged.
                        continue;
                    }
                    if graph.get(&module_path).is_none()
                        && !graph.is_unavailable(&module_path)
                        && !missing.contains(&module_path)
                    {
                        let outcome = probe_side_target(
                            repo,
                            repository,
                            pinned,
                            target,
                            side,
                            &module_path,
                            &mut state.total_read,
                        )?;
                        record_probe_outcome(
                            outcome,
                            &mut graph,
                            &mut queue,
                            side,
                            &module_path,
                            python_graph,
                            &mut state.notices,
                        );
                        if graph.get(&module_path).is_none() && !graph.is_unavailable(&module_path)
                        {
                            missing.insert(module_path.clone());
                        }
                    }
                    if graph.get(&module_path).is_some() || graph.is_unavailable(&module_path) {
                        shadowed = true;
                        break;
                    }
                }
            }
            if shadowed {
                // `resolve_spec` reports the specifier unavailable; probing
                // its candidates would charge and notice modules CPython
                // never reaches.
                any_candidates = true;
                continue;
            }
            let candidates = specifier_candidates(&importer, specifier);
            if candidates.is_empty() {
                continue;
            }
            any_candidates = true;
            for candidate in &candidates {
                // The cooperative deadline is checked between bounded work
                // units (each candidate probe), so a wide candidate list
                // cannot run past expiry unnoticed.
                state.deadline.check()?;
                // First-hit in probe order: a candidate already in the graph
                // (a changed seed or a module loaded through another specifier)
                // wins only once every earlier candidate has been probed and
                // found missing/a directory in this same pass. Skipping the
                // specifier whenever any candidate is present would let a
                // later-extension seed shadow an existing earlier file.
                if graph.get(candidate).is_some() || graph.is_unavailable(candidate) {
                    decided = true;
                    decided_path = Some(candidate.clone());
                    break;
                }
                // M2: skip a candidate already probed absent on this side.
                if missing.contains(candidate) {
                    continue;
                }
                let outcome = probe_side_target(
                    repo,
                    repository,
                    pinned,
                    target,
                    side,
                    candidate,
                    &mut state.total_read,
                )?;
                record_probe_outcome(
                    outcome,
                    &mut graph,
                    &mut queue,
                    side,
                    candidate,
                    python_graph,
                    &mut state.notices,
                );
                if graph.get(candidate).is_some() || graph.is_unavailable(candidate) {
                    decided = true;
                    decided_path = Some(candidate.clone());
                    break;
                }
                // The probe fell through (missing or directory): remember it
                // so other importers/specifiers skip the re-probe.
                missing.insert(candidate.to_vec());
            }
            if decided {
                // A loaded package `__init__.py` that does not bind the
                // fallback member still leaves the submodule import to try
                // (CPython falls back to `pkg.member`), so the joined
                // candidate is probed as well.
                if !is_fallback
                    && submodule_fallback_needed(&graph, &request, decided_path.as_deref())
                {
                    continue;
                }
                break;
            }
        }
        if any_candidates && !decided && request.notice_on_missing {
            state.notices.push(Notice {
                level: NoticeLevel::Warning,
                message: format!(
                    "{importer_label}: import {:?} could not be resolved on the {} side",
                    request.module,
                    flow_side_label(side)
                ),
            });
        }
    }
    Ok(graph)
}

/// Resolve every graph module and run the graph impact walk once.
/// Whole-graph budget exhaustion is terminal; pairing defects are
/// defensive and unreachable by construction (the engine resolves the
/// graph's own results), so they fail closed as a `Read`.
fn graph_impact(
    graph: &ModuleGraph,
    deadline: &dyn AnalysisClock,
) -> Result<crate::flow::ImpactReport, FlowFailureReason> {
    // Deadline checkpoints between bounded work units also cover phase
    // two: resolution per module and the walk itself must not publish a
    // report after expiry just because graph loading finished in time.
    deadline.check()?;
    if graph.modules().is_empty() {
        return Ok(crate::flow::ImpactReport {
            changed: Vec::new(),
            impacted: Vec::new(),
            boundaries: Vec::new(),
        });
    }
    let mut resolutions: BTreeMap<Vec<u8>, crate::flow::FileResolution> = BTreeMap::new();
    for (path, result) in graph.modules() {
        deadline.check()?;
        resolutions.insert(
            path.clone(),
            crate::flow::resolve_file_with_graph(result, graph),
        );
    }
    deadline.check()?;
    match crate::flow::execution_impact_graph(graph, &resolutions) {
        Ok(report) => Ok(report),
        Err(crate::flow::ImpactError::BudgetExhausted { .. }) => {
            Err(FlowFailureReason::Truncated {
                reason: "impact walk exceeded MAX_IMPACT_VISITS".to_owned(),
            })
        }
        Err(crate::flow::ImpactError::MismatchedInputs { .. }) => Err(FlowFailureReason::Read {
            path: Vec::new(),
            reason: "flow resolution did not match its module graph".to_owned(),
        }),
    }
}

/// Group one side of the combined graph report back into its file's
/// outcome: `changed`/`impacted`/`boundaries` entries naming this file's
/// own nodes, projected through the whole graph so cross-file evidence
/// carries each node's own path.
fn side_outcome(
    prepared: &PreparedSide,
    graph: &ModuleGraph,
    report: &crate::flow::ImpactReport,
) -> Result<SideOutcome, FlowFailureReason> {
    match prepared {
        PreparedSide::Skipped(suppression) => Ok(SideOutcome::Skipped {
            suppression: *suppression,
        }),
        PreparedSide::Analyzed { result, present } => {
            let own_path = &result.module.id.path;
            let changed: Vec<fd_flow::NodeId> = report
                .changed
                .iter()
                .filter(|id| &id.path == own_path)
                .cloned()
                .collect();
            let impacted: Vec<crate::flow::Impacted> = report
                .impacted
                .iter()
                .filter(|impacted| &impacted.callable.path == own_path)
                .cloned()
                .collect();
            let boundaries: Vec<crate::flow::ImpactBoundary> = report
                .boundaries
                .iter()
                .filter(|boundary| &boundary.site.path == own_path)
                .cloned()
                .collect();
            let projection = crate::projection::project_side_with_graph(
                graph,
                result,
                own_path,
                &changed,
                &impacted,
                &boundaries,
            )?;
            Ok(SideOutcome::Analyzed {
                parse_status: result.parse_status,
                present: *present,
                changed,
                impacted,
                boundaries,
                projection,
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
            submodule: false,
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

    #[test]
    fn deadline_is_checked_during_graph_resolution() {
        // One added entry with no imports: phase one uses checks 1-5
        // (initial, before entry, after old side, after new side, after
        // entry). Check 6 is the first phase-two checkpoint, at the start
        // of graph resolution for the old side. Expiry there must still
        // truncate the whole analysis instead of publishing a report
        // whose resolution/impact/projection ran past the deadline.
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
            fail_at: 6,
        };

        let failure = run_flow_analysis_with_deadline(&repo, &session, 0, &clock)
            .expect_err("the graph-resolution deadline check must stop the analysis");
        assert_eq!(
            failure,
            FlowFailureReason::Truncated {
                reason: "analysis deadline exceeded".to_owned(),
            }
        );
        assert_eq!(
            clock.checks.get(),
            6,
            "exactly the phase-one checkpoints plus the first graph checkpoint ran"
        );
    }

    struct CountingClock {
        checks: Cell<usize>,
    }

    impl AnalysisClock for CountingClock {
        fn check(&self) -> Result<(), FlowFailureReason> {
            self.checks.set(self.checks.get() + 1);
            Ok(())
        }
    }

    /// Run one single-entry local analysis of `main_ts` and return the
    /// number of deadline checks it performed.
    fn run_counting(main_ts: &str) -> usize {
        let temp = tempfile::tempdir().expect("create fixture directory");
        gix::init(temp.path()).expect("initialize repository");
        let repo = RepoContext::discover(temp.path()).expect("discover fixture repository");
        let base = null_base();
        std::fs::write(repo.path().join("main.ts"), main_ts).expect("write fixture file");
        let fingerprint = repo
            .fingerprint(Path::new("main.ts"))
            .expect("fingerprint fixture file");
        let session = synthetic_session(
            &repo,
            local_target(),
            base,
            LocalManifest {
                base,
                entries: vec![LocalFileChange {
                    path: b"main.ts".to_vec(),
                    old_path: None,
                    staged_status: None,
                    worktree_status: Some(ChangeStatus::Added),
                    status: ChangeStatus::Added,
                    language: Language::TypeScript,
                    binary: false,
                    submodule: false,
                    fingerprint,
                }],
                notices: Vec::new(),
            },
        );
        let clock = CountingClock {
            checks: Cell::new(0),
        };
        run_flow_analysis_with_deadline(&repo, &session, 0, &clock)
            .expect("the analysis must complete");
        clock.checks.get()
    }

    #[test]
    fn the_inner_probe_loop_checks_the_deadline_per_candidate() {
        // Phase two's candidate probe loop checks the cooperative deadline
        // per candidate, so an analysis whose single import probes many
        // absent candidates (TS: exact + 8 extensions + 8 index forms) runs
        // strictly more deadline checks than the same analysis without the
        // import. Without the inner check both run the same outer-only
        // number of checks (just the queue-item checkpoint).
        let without = run_counting("export const a = 1;\n");
        let with = run_counting("import { x } from \"./missing\";\nexport function f() { x(); }\n");
        assert!(
            with >= without + 8,
            "the candidate loop must add a deadline check per probed candidate: without={without} with={with}"
        );
    }
}

#[cfg(test)]
mod worktree_read_tests {
    use super::{
        FlowFailureReason, RepoContext, SideRead, WorktreeFingerprint, read_worktree_side,
    };
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn fp(length: u64) -> WorktreeFingerprint {
        WorktreeFingerprint {
            path: PathBuf::from("main.ts"),
            present: true,
            length,
            modified: Some(SystemTime::UNIX_EPOCH),
            content_hash: None,
        }
    }

    /// A one-file fixture repository built with gix alone: fd-analysis
    /// production code must never spawn a process, so even a test fixture
    /// cannot use the Git CLI here.
    fn fixture() -> (tempfile::TempDir, RepoContext) {
        let temp = tempfile::tempdir().expect("create fixture directory");
        gix::init(temp.path()).expect("init repository");
        std::fs::write(temp.path().join("main.ts"), b"export const a = 1;\n")
            .expect("write fixture file");
        let repo = RepoContext::discover(temp.path()).expect("discover repository");
        (temp, repo)
    }

    /// A fingerprint seam that replays `values` in order, two per attempt.
    fn sequence(
        values: Vec<WorktreeFingerprint>,
    ) -> impl Fn(&std::path::Path) -> Result<WorktreeFingerprint, fd_git::GitError> {
        let queue = RefCell::new(VecDeque::from(values));
        move |_relative| {
            queue.borrow_mut().pop_front().ok_or(fd_git::GitError::Git {
                source: "fingerprint sequence exhausted".to_owned(),
            })
        }
    }

    #[test]
    fn a_read_bracketed_by_matching_fingerprints_returns_the_bytes() {
        let (_temp, repo) = fixture();
        let mut total = 0;
        let bytes = match read_worktree_side(
            &repo,
            b"main.ts",
            b"main.ts",
            &fp(20),
            &mut total,
            sequence(vec![fp(20), fp(20)]),
        ) {
            Ok(SideRead::Bytes(bytes)) => bytes,
            Ok(_) => panic!("expected the read to return bytes"),
            Err(error) => panic!("expected a successful read, got {error:?}"),
        };
        assert_eq!(bytes, b"export const a = 1;\n");
        assert_eq!(total, bytes.len(), "the read is charged to the budget");
    }

    #[test]
    fn a_file_that_changed_during_the_read_is_retried_then_stale() {
        let (_temp, repo) = fixture();
        let mut total = 0;
        // Every attempt: before matches the manifest but after disagrees, so
        // the read is discarded and retried; after the bounded attempts the
        // analysis fails closed as stale rather than mixing states.
        let failure = match read_worktree_side(
            &repo,
            b"main.ts",
            b"main.ts",
            &fp(20),
            &mut total,
            sequence(vec![fp(20), fp(30), fp(20), fp(30), fp(20), fp(30)]),
        ) {
            Ok(_) => panic!("expected a stale failure, got a read"),
            Err(error) => error,
        };
        assert_eq!(
            failure,
            FlowFailureReason::Stale {
                path: b"main.ts".to_vec(),
            }
        );
        assert_eq!(total, 0, "discarded reads are never charged");
    }

    #[test]
    fn a_file_that_changed_since_the_manifest_is_stale_immediately() {
        let (_temp, repo) = fixture();
        let mut total = 0;
        // The worktree state captured for the read differs from the manifest's
        // fingerprint: stale before any bytes are read.
        let failure = match read_worktree_side(
            &repo,
            b"main.ts",
            b"main.ts",
            &fp(20),
            &mut total,
            sequence(vec![fp(30)]),
        ) {
            Ok(_) => panic!("expected a stale failure, got a read"),
            Err(error) => error,
        };
        assert_eq!(
            failure,
            FlowFailureReason::Stale {
                path: b"main.ts".to_vec(),
            }
        );
    }

    #[test]
    fn a_transient_change_is_retried_and_then_succeeds() {
        let (_temp, repo) = fixture();
        let mut total = 0;
        // Attempt 1: before matches but after disagrees (discard). Attempt 2:
        // before and after agree (read).
        let bytes = match read_worktree_side(
            &repo,
            b"main.ts",
            b"main.ts",
            &fp(20),
            &mut total,
            sequence(vec![fp(20), fp(30), fp(20), fp(20)]),
        ) {
            Ok(SideRead::Bytes(bytes)) => bytes,
            Ok(_) => panic!("expected the read to return bytes"),
            Err(error) => panic!("expected a successful read, got {error:?}"),
        };
        assert_eq!(bytes, b"export const a = 1;\n");
    }
}

#[cfg(test)]
mod coalesce_tests {
    use super::{EngineCommand, coalesce};
    use fd_core::DiffTarget;

    fn open(generation: u64) -> EngineCommand {
        EngineCommand::Open {
            target: DiffTarget::Local {
                base_commit: None,
                include_untracked: true,
            },
            generation,
        }
    }

    #[test]
    fn coalescing_keeps_the_first_position_of_a_coalesced_command_kind() {
        let batch = vec![
            open(1),
            EngineCommand::Select {
                path: b"a.ts".to_vec(),
                request_id: 1,
            },
            EngineCommand::AnalyzeFlow { generation: 1 },
            open(2),
            EngineCommand::Select {
                path: b"b.ts".to_vec(),
                request_id: 2,
            },
            EngineCommand::Reload { generation: 2 },
            EngineCommand::AnalyzeFlow { generation: 2 },
        ];
        assert_eq!(
            coalesce(batch),
            vec![
                open(2),
                EngineCommand::Select {
                    path: b"b.ts".to_vec(),
                    request_id: 2,
                },
                EngineCommand::AnalyzeFlow { generation: 2 },
                EngineCommand::Reload { generation: 2 },
            ],
            "each kind keeps its first slot with the latest payload"
        );
    }
}
