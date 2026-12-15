//! The headless flow driver: one worker, one session, one report.
//!
//! [`analyze_flow_headless`] answers "what changed, and how might it affect
//! execution flow?" for a caller that has no UI and no session: it spawns an
//! engine worker, opens the target, analyzes it, and returns the snapshot the
//! engine delivered together with the report it produced.
//!
//! The protocol is fixed by ADR 0009 and is not configurable:
//!
//! 1. Send `EngineCommand::Open { generation: 0 }`; wait for exactly one
//!    `EngineUiEvent::SessionOpened`.
//! 2. Send `EngineCommand::AnalyzeFlow { generation: 0 }`; wait for exactly
//!    one terminal event (`FlowReady` or `FlowFailed`).
//! 3. Progress events are informational and are ignored by validation; the
//!    snapshot returned is the one carried by `SessionOpened`, never a second
//!    manifest read.
//! 4. An event from any generation other than 0 is stale and fails the whole
//!    read as [`HeadlessFlowError::Engine`], never as an answer.
//!
//! The I/O and the validation are separate on purpose. [`run_headless`],
//! [`drive_headless`], and [`wait_for_events`] perform all side effects, while
//! the two `validate_*` functions are pure functions over an event slice, so
//! the protocol rules are unit-testable without a worker. Anything the
//! validators cannot place -- a duplicated, missing, unexpected, stale, or
//! unsupported event -- or a command that cannot be enqueued, or a wait that
//! elapses, fails the whole read as [`HeadlessFlowError::Engine`]. A failure
//! never yields a snapshot and never yields a partial report.
//!
//! The worker is shut down and joined on every return path.

use std::fmt;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fd_core::DiffTarget;
use fd_git::RepoContext;
use fd_git::manifest::EngineSessionSnapshot;

use crate::{EngineCommand, EngineHandle, EngineUiEvent, FileImpactReport, FlowFailureReason};

/// How long the headless driver waits for each engine phase.
///
/// This is an engine option, not a caller knob: the CLI does not expose it
/// and no environment variable overrides it (ADR 0009). The gate is generous
/// because a cold analysis can legitimately take seconds; it exists so a
/// wedged worker is a typed [`HeadlessFlowError::Engine`], never a hang.
const HEADLESS_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// The only generation a headless read ever uses (ADR 0009): a one-shot read
/// has no session generations, so every command is generation 0 and every
/// event from any other generation is stale.
const HEADLESS_GENERATION: u64 = 0;

/// How often the bounded wait polls the event queue.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A completed headless read of a target's flow report.
///
/// Both values are the ones the engine produced for this read: the snapshot
/// is the one carried by `SessionOpened`, and the report is the one carried
/// by `FlowReady`. Neither is rebuilt or re-read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessFlow {
    /// The immutable session snapshot the analysis ran against.
    pub snapshot: Arc<EngineSessionSnapshot>,
    /// The flow report the analysis produced.
    pub report: Arc<FileImpactReport>,
}

/// Why a headless flow read failed.
///
/// Every variant is a terminal outcome for the read: there is no snapshot and
/// no partial report on failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessFlowError {
    /// The engine could not open the target at all.
    Open {
        /// Why the open failed, as the engine reported it.
        reason: String,
    },
    /// The session opened but the analysis failed as a whole.
    ///
    /// The engine's reason is preserved; per-file problems are notices on a
    /// report, never this variant.
    Flow(FlowFailureReason),
    /// The engine violated the headless protocol, a command could not be
    /// enqueued, or a phase waited out its deadline.
    Engine {
        /// What went wrong.
        reason: String,
    },
}

impl fmt::Display for HeadlessFlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { reason } => write!(f, "could not open the session: {reason}"),
            // A flow failure prints exactly as it would for a UI caller: the
            // reason already names the cause.
            Self::Flow(reason) => write!(f, "{reason}"),
            Self::Engine { reason } => {
                write!(
                    f,
                    "the engine did not answer the headless protocol: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for HeadlessFlowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Flow(reason) => Some(reason),
            Self::Open { .. } | Self::Engine { .. } => None,
        }
    }
}

/// Analyze `target` and return the session snapshot and flow report.
///
/// This is the headless entry point the S10b4 `callpane flow` command will
/// use: one bounded worker, one session, one report. See [module docs](self)
/// for the protocol. On failure there is no snapshot and no partial report.
pub fn analyze_flow_headless(
    repo: &RepoContext,
    target: &DiffTarget,
) -> Result<HeadlessFlow, HeadlessFlowError> {
    analyze_flow_headless_with_wait(repo, target, HEADLESS_WAIT_TIMEOUT)
}

/// Open `target` and analyze it, waiting at most `wait` for each engine
/// phase. This is the private seam the zero-duration timeout test drives.
fn analyze_flow_headless_with_wait(
    repo: &RepoContext,
    target: &DiffTarget,
    wait: Duration,
) -> Result<HeadlessFlow, HeadlessFlowError> {
    let handle = EngineHandle::spawn(repo.clone(), |_| {});
    run_headless(handle, target, wait)
}

/// Drive one headless read to completion and always shut the worker down.
///
/// The handle is consumed so the shutdown happens on every return path, not
/// only on success; it joins the worker before this returns, so no thread is
/// leaked.
fn run_headless(
    handle: EngineHandle,
    target: &DiffTarget,
    wait: Duration,
) -> Result<HeadlessFlow, HeadlessFlowError> {
    let result = drive_headless(&handle, target, wait);
    handle.shutdown();
    result
}

/// Send the two commands and validate both event streams.
fn drive_headless(
    handle: &EngineHandle,
    target: &DiffTarget,
    wait: Duration,
) -> Result<HeadlessFlow, HeadlessFlowError> {
    let open = EngineCommand::Open {
        target: target.clone(),
        generation: HEADLESS_GENERATION,
    };
    if !handle.send(open) {
        return Err(HeadlessFlowError::Engine {
            reason: "the Open command was dropped before the engine could process it".to_owned(),
        });
    }
    let opening = wait_for_events(handle, wait);
    let snapshot = validate_open_events(&opening)?;
    let analyze = EngineCommand::AnalyzeFlow {
        generation: HEADLESS_GENERATION,
    };
    if !handle.send(analyze) {
        return Err(HeadlessFlowError::Engine {
            reason: "the AnalyzeFlow command was dropped before the engine could process it"
                .to_owned(),
        });
    }
    let analysis = wait_for_events(handle, wait);
    let report = validate_flow_events(&analysis)?;
    Ok(HeadlessFlow { snapshot, report })
}

/// Collect the next protocol-relevant events, giving up after `wait`.
///
/// The deadline is checked **before** the first drain, so a zero wait
/// collects nothing regardless of how fast the worker is; tests rely on this
/// to stay deterministic. `ProgressChanged` never settles the wait: the
/// caller decides when the stream is complete, based on the first
/// non-progress event. Whatever is drained is returned for the validators to
/// judge; this function makes no protocol decisions of its own.
fn wait_for_events(handle: &EngineHandle, wait: Duration) -> Vec<EngineUiEvent> {
    let deadline = Instant::now() + wait;
    let mut collected = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return collected;
        }
        let events = handle.try_recv_events();
        let conclusive = events
            .iter()
            .any(|event| !matches!(event, EngineUiEvent::ProgressChanged(_)));
        collected.extend(events);
        if conclusive {
            return collected;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Validate the opening phase of the protocol.
///
/// Exactly one `SessionOpened` is permitted and it is the only success.
/// `OpenFailed` maps to [`HeadlessFlowError::Open`] (or [`HeadlessFlowError::Engine`]
/// if it arrives after a session or from a stale generation, neither of which
/// is a legal opening). Anything else -- a flow or selection event before the
/// session exists, a duplicate session, a shutdown, or nothing at all -- is an
/// engine failure, never a session.
fn validate_open_events(
    events: &[EngineUiEvent],
) -> Result<Arc<EngineSessionSnapshot>, HeadlessFlowError> {
    let mut opened: Option<Arc<EngineSessionSnapshot>> = None;
    for event in events {
        match event {
            EngineUiEvent::ProgressChanged(_) => {}
            EngineUiEvent::SessionOpened(snapshot) => {
                if let Some(stale) = stale_generation(snapshot.generation) {
                    return Err(stale);
                }
                if opened.is_some() {
                    return Err(HeadlessFlowError::Engine {
                        reason: "the engine delivered more than one SessionOpened".to_owned(),
                    });
                }
                opened = Some(Arc::clone(snapshot));
            }
            EngineUiEvent::OpenFailed { generation, reason } => {
                if let Some(stale) = stale_generation(*generation) {
                    return Err(stale);
                }
                if opened.is_some() {
                    return Err(HeadlessFlowError::Engine {
                        reason: "the engine delivered an OpenFailed after the session opened"
                            .to_owned(),
                    });
                }
                return Err(HeadlessFlowError::Open {
                    reason: reason.clone(),
                });
            }
            other => {
                return Err(HeadlessFlowError::Engine {
                    reason: format!(
                        "the engine delivered {} during the open phase, which is not part of it",
                        event_label(other)
                    ),
                });
            }
        }
    }
    opened.ok_or_else(|| HeadlessFlowError::Engine {
        reason: "the engine delivered no SessionOpened for the open it was asked to perform"
            .to_owned(),
    })
}

/// Validate the analysis phase of the protocol.
///
/// The session has already opened (its events were drained by the previous
/// wait), so exactly one terminal event is permitted: the report
/// (`FlowReady`) or the analysis failure (`FlowFailed`, preserved as
/// [`HeadlessFlowError::Flow`]). A duplicated terminal event, a stale
/// generation, or any other event is an engine failure; so is silence.
fn validate_flow_events(
    events: &[EngineUiEvent],
) -> Result<Arc<FileImpactReport>, HeadlessFlowError> {
    let mut report: Option<Arc<FileImpactReport>> = None;
    let mut failure: Option<FlowFailureReason> = None;
    for event in events {
        match event {
            EngineUiEvent::ProgressChanged(_) => {}
            EngineUiEvent::FlowReady {
                generation,
                report: ready,
            } => {
                if let Some(stale) = stale_generation(*generation) {
                    return Err(stale);
                }
                if report.is_some() || failure.is_some() {
                    return Err(duplicated_terminal());
                }
                report = Some(Arc::clone(ready));
            }
            EngineUiEvent::FlowFailed { generation, reason } => {
                if let Some(stale) = stale_generation(*generation) {
                    return Err(stale);
                }
                if report.is_some() || failure.is_some() {
                    return Err(duplicated_terminal());
                }
                failure = Some(reason.clone());
            }
            other => {
                return Err(HeadlessFlowError::Engine {
                    reason: format!(
                        "the engine delivered {} during the flow phase, which is not part of it",
                        event_label(other)
                    ),
                });
            }
        }
    }
    if let Some(reason) = failure {
        return Err(HeadlessFlowError::Flow(reason));
    }
    report.ok_or_else(|| HeadlessFlowError::Engine {
        reason: "the engine delivered no terminal flow event for the analysis it was asked to run"
            .to_owned(),
    })
}

/// Reject an event from a generation the headless read never used: a stale
/// event is an engine failure, never an answer (ADR 0009).
fn stale_generation(generation: u64) -> Option<HeadlessFlowError> {
    (generation != HEADLESS_GENERATION).then(|| HeadlessFlowError::Engine {
        reason: format!(
            "the engine delivered an event for generation {generation}; a headless read only uses generation {HEADLESS_GENERATION}"
        ),
    })
}

/// The error used when more than one terminal flow event arrives.
fn duplicated_terminal() -> HeadlessFlowError {
    HeadlessFlowError::Engine {
        reason: "the engine delivered more than one terminal flow event".to_owned(),
    }
}

/// A stable event name for failure messages, so a protocol error never dumps
/// a whole report payload into a string.
fn event_label(event: &EngineUiEvent) -> &'static str {
    match event {
        EngineUiEvent::ProgressChanged(_) => "ProgressChanged",
        EngineUiEvent::SessionOpened(_) => "SessionOpened",
        EngineUiEvent::SourceViewReady(_) => "SourceViewReady",
        EngineUiEvent::OpenFailed { .. } => "OpenFailed",
        EngineUiEvent::SourceViewFailed { .. } => "SourceViewFailed",
        EngineUiEvent::FlowReady { .. } => "FlowReady",
        EngineUiEvent::FlowFailed { .. } => "FlowFailed",
        EngineUiEvent::ShutdownComplete => "ShutdownComplete",
    }
}

#[cfg(test)]
mod headless_tests {
    use super::*;
    use fd_core::{Language, RevisionSide};
    use fd_git::local::LocalManifest;
    use fd_git::manifest::SessionManifest;
    use std::path::PathBuf;
    use std::sync::mpsc::channel;

    fn null_oid() -> gix::ObjectId {
        gix::ObjectId::from_hex(b"0000000000000000000000000000000000000000")
            .expect("the null OID is valid")
    }

    fn local_target() -> DiffTarget {
        DiffTarget::Local {
            base_commit: None,
            include_untracked: true,
        }
    }

    fn snapshot() -> Arc<EngineSessionSnapshot> {
        snapshot_with_generation(0)
    }

    fn snapshot_with_generation(generation: u64) -> Arc<EngineSessionSnapshot> {
        Arc::new(EngineSessionSnapshot {
            repo_path: PathBuf::from("/tmp/callpane-fixture"),
            target: local_target(),
            generation,
            manifest: Arc::new(SessionManifest::Local(LocalManifest {
                base: null_oid(),
                entries: Vec::new(),
                notices: Vec::new(),
            })),
        })
    }

    fn report() -> Arc<FileImpactReport> {
        Arc::new(FileImpactReport {
            generation: 0,
            files: Vec::new(),
            notices: Vec::new(),
        })
    }

    fn progress() -> EngineUiEvent {
        EngineUiEvent::ProgressChanged(crate::ProgressState::ReadingGit)
    }

    fn analyze_progress() -> EngineUiEvent {
        EngineUiEvent::ProgressChanged(crate::ProgressState::AnalyzingFlow)
    }

    fn session_opened(snapshot: &Arc<EngineSessionSnapshot>) -> EngineUiEvent {
        EngineUiEvent::SessionOpened(Arc::clone(snapshot))
    }

    fn open_failed(reason: &str) -> EngineUiEvent {
        open_failed_at(0, reason)
    }

    fn open_failed_at(generation: u64, reason: &str) -> EngineUiEvent {
        EngineUiEvent::OpenFailed {
            generation,
            reason: reason.to_owned(),
        }
    }

    fn flow_ready(report: &Arc<FileImpactReport>) -> EngineUiEvent {
        flow_ready_at(0, report)
    }

    fn flow_ready_at(generation: u64, report: &Arc<FileImpactReport>) -> EngineUiEvent {
        EngineUiEvent::FlowReady {
            generation,
            report: Arc::clone(report),
        }
    }

    fn flow_failed(reason: FlowFailureReason) -> EngineUiEvent {
        flow_failed_at(0, reason)
    }

    fn flow_failed_at(generation: u64, reason: FlowFailureReason) -> EngineUiEvent {
        EngineUiEvent::FlowFailed { generation, reason }
    }

    fn source_view_ready() -> EngineUiEvent {
        EngineUiEvent::SourceViewReady(crate::SourceView {
            path: b"a.ts".to_vec(),
            side: RevisionSide::New,
            bytes: b"export const a = 1;\n".to_vec(),
            language: Language::TypeScript,
            generation: 0,
            request_id: 1,
        })
    }

    fn source_view_failed() -> EngineUiEvent {
        EngineUiEvent::SourceViewFailed {
            path: b"a.ts".to_vec(),
            request_id: 1,
            generation: 0,
            reason: "path is not part of the active manifest".to_owned(),
        }
    }

    fn stale_reason() -> FlowFailureReason {
        FlowFailureReason::Stale {
            path: b"main.ts".to_vec(),
        }
    }

    fn engine_error(result: Result<Arc<EngineSessionSnapshot>, HeadlessFlowError>) -> String {
        match result {
            Err(HeadlessFlowError::Engine { reason }) => reason,
            other => panic!("expected an Engine error, got {other:?}"),
        }
    }

    fn engine_error_on_flow(result: Result<Arc<FileImpactReport>, HeadlessFlowError>) -> String {
        match result {
            Err(HeadlessFlowError::Engine { reason }) => reason,
            other => panic!("expected an Engine error, got {other:?}"),
        }
    }

    #[test]
    fn a_progress_only_open_stream_is_an_engine_failure() {
        let reason = engine_error(validate_open_events(&[progress()]));
        assert!(
            reason.contains("no SessionOpened"),
            "the failure must say the session never opened: {reason}"
        );
    }

    #[test]
    fn a_session_opened_event_yields_that_snapshot() {
        let snapshot = snapshot();
        let events = [progress(), session_opened(&snapshot), progress()];
        let opened = validate_open_events(&events).expect("a single SessionOpened must open");
        assert!(
            Arc::ptr_eq(&opened, &snapshot),
            "the returned snapshot must be the one carried by SessionOpened"
        );
    }

    #[test]
    fn two_session_opened_events_are_an_engine_failure() {
        let snapshot = snapshot();
        let events = [session_opened(&snapshot), session_opened(&snapshot)];
        let reason = engine_error(validate_open_events(&events));
        assert!(
            reason.contains("more than one SessionOpened"),
            "a duplicated session event is a protocol failure: {reason}"
        );
    }

    #[test]
    fn an_open_failure_maps_to_the_open_error_with_the_engines_reason() {
        let result = validate_open_events(&[progress(), open_failed("no such revision")]);
        match result {
            Err(HeadlessFlowError::Open { reason }) => {
                assert_eq!(reason, "no such revision");
            }
            other => panic!("expected an Open error, got {other:?}"),
        }
    }

    #[test]
    fn an_open_failure_after_a_session_is_an_engine_failure() {
        let snapshot = snapshot();
        let events = [session_opened(&snapshot), open_failed("late failure")];
        let reason = engine_error(validate_open_events(&events));
        assert!(
            reason.contains("OpenFailed after the session opened"),
            "a stale open failure is not a plausible read: {reason}"
        );
    }

    #[test]
    fn a_flow_event_during_the_open_phase_is_an_engine_failure() {
        let report = report();
        for event in [flow_ready(&report), flow_failed(stale_reason())] {
            let reason = engine_error(validate_open_events(&[progress(), event]));
            assert!(
                reason.contains("during the open phase"),
                "a flow event before the session is a protocol failure: {reason}"
            );
        }
    }

    #[test]
    fn a_selection_or_shutdown_event_during_the_open_phase_is_an_engine_failure() {
        for event in [
            source_view_ready(),
            source_view_failed(),
            EngineUiEvent::ShutdownComplete,
        ] {
            let reason = engine_error(validate_open_events(&[event]));
            assert!(
                reason.contains("during the open phase"),
                "an out-of-protocol event must not be mistaken for a session: {reason}"
            );
        }
    }

    #[test]
    fn an_empty_open_stream_is_an_engine_failure() {
        let reason = engine_error(validate_open_events(&[]));
        assert!(
            reason.contains("no SessionOpened"),
            "silence is an engine failure, not an empty session: {reason}"
        );
    }

    #[test]
    fn a_session_opened_from_a_stale_generation_is_an_engine_failure() {
        let stale = snapshot_with_generation(7);
        let reason = engine_error(validate_open_events(&[session_opened(&stale)]));
        assert!(
            reason.contains("generation 7") && reason.contains("only uses generation 0"),
            "a stale-generation session event is an engine failure: {reason}"
        );
    }

    #[test]
    fn an_open_failure_from_a_stale_generation_is_an_engine_failure_not_open() {
        let reason = engine_error(validate_open_events(&[open_failed_at(5, "late failure")]));
        assert!(
            reason.contains("generation 5"),
            "a stale-generation open failure must not be mistaken for this read's open: {reason}"
        );
    }

    #[test]
    fn a_stale_generation_terminal_is_an_engine_failure_not_flow() {
        let report = report();
        for event in [flow_ready_at(3, &report), flow_failed_at(3, stale_reason())] {
            let reason = engine_error_on_flow(validate_flow_events(&[event]));
            assert!(
                reason.contains("generation 3"),
                "a stale-generation terminal event is an engine failure: {reason}"
            );
        }
    }

    #[test]
    fn a_delivered_report_is_returned_unchanged() {
        let report = report();
        let events = [analyze_progress(), flow_ready(&report)];
        let delivered = validate_flow_events(&events).expect("a FlowReady must deliver its report");
        assert!(
            Arc::ptr_eq(&delivered, &report),
            "the returned report must be the one carried by FlowReady"
        );
    }

    #[test]
    fn a_flow_failure_preserves_the_reason_verbatim() {
        let events = [analyze_progress(), flow_failed(stale_reason())];
        match validate_flow_events(&events) {
            Err(HeadlessFlowError::Flow(reason)) => assert_eq!(reason, stale_reason()),
            other => panic!("expected a Flow error, got {other:?}"),
        }
    }

    #[test]
    fn a_duplicated_terminal_event_is_an_engine_failure() {
        let report = report();
        let cases: Vec<Vec<EngineUiEvent>> = vec![
            vec![flow_ready(&report), flow_ready(&report)],
            vec![flow_failed(stale_reason()), flow_failed(stale_reason())],
            vec![flow_ready(&report), flow_failed(stale_reason())],
            vec![flow_failed(stale_reason()), flow_ready(&report)],
        ];
        for events in cases {
            let reason = engine_error_on_flow(validate_flow_events(&events));
            assert!(
                reason.contains("more than one terminal flow event"),
                "a duplicated terminal event is a protocol failure: {reason}"
            );
        }
    }

    #[test]
    fn a_session_or_open_event_during_the_flow_phase_is_an_engine_failure() {
        let snapshot = snapshot();
        for event in [
            session_opened(&snapshot),
            open_failed("late"),
            source_view_ready(),
            EngineUiEvent::ShutdownComplete,
        ] {
            let reason = engine_error_on_flow(validate_flow_events(&[event]));
            assert!(
                reason.contains("during the flow phase"),
                "a non-terminal event after the session is a protocol failure: {reason}"
            );
        }
    }

    #[test]
    fn an_empty_or_progress_only_flow_stream_is_an_engine_failure() {
        for events in [Vec::new(), vec![analyze_progress(), analyze_progress()]] {
            let reason = engine_error_on_flow(validate_flow_events(&events));
            assert!(
                reason.contains("no terminal flow event"),
                "silence is an engine failure, not an empty report: {reason}"
            );
        }
    }

    #[test]
    fn headless_flow_error_display_names_the_failure() {
        assert_eq!(
            HeadlessFlowError::Open {
                reason: "no such revision".to_owned()
            }
            .to_string(),
            "could not open the session: no such revision"
        );
        assert_eq!(
            HeadlessFlowError::Flow(stale_reason()).to_string(),
            stale_reason().to_string(),
            "a flow failure prints as its own reason"
        );
        assert_eq!(
            HeadlessFlowError::Engine {
                reason: "timed out".to_owned()
            }
            .to_string(),
            "the engine did not answer the headless protocol: timed out"
        );
    }

    #[test]
    fn a_flow_error_carries_its_reason_as_source() {
        let err = HeadlessFlowError::Flow(stale_reason());
        let source = std::error::Error::source(&err).expect("a Flow error carries its source");
        assert_eq!(source.to_string(), stale_reason().to_string());
        let open = HeadlessFlowError::Open {
            reason: "x".to_owned(),
        };
        assert!(std::error::Error::source(&open).is_none());
        let engine = HeadlessFlowError::Engine {
            reason: "x".to_owned(),
        };
        assert!(std::error::Error::source(&engine).is_none());
    }

    #[test]
    fn flow_failure_reason_display_is_specific_and_lossless() {
        assert_eq!(
            FlowFailureReason::Truncated {
                reason: "analysis deadline exceeded".to_owned()
            }
            .to_string(),
            "the flow analysis was truncated: analysis deadline exceeded"
        );
        assert_eq!(
            FlowFailureReason::Read {
                path: b"main.ts".to_vec(),
                reason: "gone".to_owned()
            }
            .to_string(),
            "could not read main.ts: gone"
        );
        assert_eq!(
            FlowFailureReason::Stale {
                path: b"main.ts".to_vec()
            }
            .to_string(),
            "main.ts changed after the manifest was opened; reopen the analysis"
        );
        // An invalid-UTF-8 path is marked and carries its exact lowercase hex.
        let invalid = FlowFailureReason::Read {
            path: b"brok\xff.ts".to_vec(),
            reason: "bad bytes".to_owned(),
        }
        .to_string();
        assert!(
            invalid.contains("(non-UTF-8; hex: 62726f6bff2e7473)"),
            "the invalid bytes must be hex-encoded, not lossy: {invalid}"
        );
        assert!(std::error::Error::source(&stale_reason()).is_none());
    }

    /// A one-commit fixture repository (never the development checkout),
    /// built with gix alone: the architecture guardrail scans this file for
    /// `std::process`, so even a test fixture cannot spawn the Git CLI here.
    fn unit_fixture_repo() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().to_path_buf();
        let repo = gix::init(&root).expect("init fixture repository");
        let content = b"export const a = 1;\n";
        let blob = repo
            .write_object(gix::objs::Blob {
                data: content.to_vec(),
            })
            .expect("write fixture blob");
        let tree = repo
            .write_object(gix::objs::Tree {
                entries: vec![gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Blob.into(),
                    filename: b"main.ts".into(),
                    oid: blob.detach(),
                }],
            })
            .expect("write fixture tree");
        let signature = gix::actor::Signature {
            name: "Fixture".into(),
            email: "fixture@example.invalid".into(),
            time: gix::date::Time {
                seconds: 1_700_000_000,
                offset: 0,
            },
        };
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let signature_ref = signature.to_ref(&mut time_buf);
        let _commit = repo
            .commit_as(
                signature_ref,
                signature_ref,
                "HEAD",
                "c1\n",
                tree.detach(),
                Vec::<gix::ObjectId>::new(),
            )
            .expect("write fixture commit");
        // A worktree modification on top of the commit, so the local
        // manifest has one modified entry.
        std::fs::write(root.join("main.ts"), "export const a = 2;\n").expect("write fixture file");
        (temp, root)
    }

    fn discover(root: &std::path::Path) -> RepoContext {
        RepoContext::discover(root).expect("discover fixture repository")
    }

    #[test]
    fn a_zero_wait_collects_nothing_even_when_the_worker_is_live() {
        let (_temp, root) = unit_fixture_repo();
        let context = discover(&root);
        let handle = EngineHandle::spawn(context, |_| {});
        handle.send(EngineCommand::Open {
            target: local_target(),
            generation: 0,
        });
        // Let the worker emit its opening events, so the queue is provably
        // non-empty before the zero wait runs.
        thread::sleep(Duration::from_millis(500));
        let events = wait_for_events(&handle, Duration::ZERO);
        assert!(
            events.is_empty(),
            "a zero wait must not drain the queue at all: {events:?}"
        );
        handle.shutdown();
    }

    #[test]
    fn an_expired_open_wait_is_an_engine_failure_not_a_hang() {
        let (_temp, root) = unit_fixture_repo();
        let context = discover(&root);
        let started = Instant::now();
        let outcome = analyze_flow_headless_with_wait(&context, &local_target(), Duration::ZERO);
        let elapsed = started.elapsed();
        match outcome {
            Err(HeadlessFlowError::Engine { reason }) => assert!(
                reason.contains("no SessionOpened"),
                "the expired wait must surface as a typed engine failure: {reason}"
            ),
            other => panic!("a zero wait must fail, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(30),
            "the zero-duration wait returned in {elapsed:?}; it must never approach the real deadline"
        );
    }

    #[test]
    fn a_headless_read_reports_exactly_the_protocol_events_and_shuts_down() {
        let (_temp, root) = unit_fixture_repo();
        let context = discover(&root);
        let (tx, rx) = channel::<EngineUiEvent>();
        let sink = move |event: EngineUiEvent| {
            // Explicit drop, never a silent `let _ =`: the result is handled.
            drop(tx.send(event));
        };
        let handle = EngineHandle::spawn(context, sink);
        let outcome = run_headless(handle, &local_target(), Duration::from_secs(30));
        let flow = outcome.expect("the headless read must succeed for the fixture");
        // run_headless joined the worker before returning, so every event the
        // sink ever received is already queued on the channel.
        let events: Vec<EngineUiEvent> = rx.try_iter().collect();
        let labels: Vec<&'static str> = events.iter().map(event_label).collect();
        assert_eq!(
            labels,
            [
                "ProgressChanged",
                "SessionOpened",
                "ProgressChanged",
                "FlowReady",
                "ShutdownComplete"
            ],
            "exactly one SessionOpened, then exactly one terminal event, then shutdown"
        );
        assert_eq!(flow.snapshot.generation, 0);
        let EngineUiEvent::FlowReady { report, .. } = &events[3] else {
            panic!("events[3] is the FlowReady: {events:?}");
        };
        assert!(
            Arc::ptr_eq(&flow.report, report),
            "the returned report must be the one the engine emitted"
        );
    }

    #[test]
    fn a_failed_headless_read_still_shuts_the_worker_down() {
        let (_temp, root) = unit_fixture_repo();
        let context = discover(&root);
        let (tx, rx) = channel::<EngineUiEvent>();
        let sink = move |event: EngineUiEvent| {
            // Explicit drop, never a silent `let _ =`: the result is handled.
            drop(tx.send(event));
        };
        let handle = EngineHandle::spawn(context, sink);
        // A zero wait fails before the session can open; the worker must
        // still be shut down and joined, which the sink observes as the
        // worker's own final ShutdownComplete event.
        let outcome = run_headless(handle, &local_target(), Duration::ZERO);
        assert!(
            matches!(outcome, Err(HeadlessFlowError::Engine { .. })),
            "a zero wait must fail as Engine: {outcome:?}"
        );
        let events: Vec<EngineUiEvent> = rx.try_iter().collect();
        assert_eq!(
            events.last().map(event_label),
            Some("ShutdownComplete"),
            "the worker must reach its terminal shutdown event on every return path: {events:?}"
        );
        for event in &events[..events.len() - 1] {
            assert!(
                matches!(
                    event,
                    EngineUiEvent::ProgressChanged(_) | EngineUiEvent::SessionOpened(_)
                ),
                "only pre-analysis events may precede the shutdown: {event:?}"
            );
        }
    }
}
