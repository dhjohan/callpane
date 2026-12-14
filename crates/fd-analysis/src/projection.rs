//! Engine-owned projection of a flow report for headless consumers.
//!
//! The raw report remains authoritative. This projection carries only the
//! metadata and evidence indices needed by a consumer that should not depend
//! on fd-flow types. Indices are local to one file side; they are not
//! persistent identities.

use std::collections::{BTreeMap, BTreeSet};

use fd_core::RevisionSide;
use fd_flow::{
    CallKind, CallSite, Callable, CallableKind, NodeId, ParseStatus, RevisionAnalysisResult,
    RevisionSide as FlowSide,
};

use crate::flow::{ImpactBoundary, Impacted, TruthLevel, UnresolvedReason};

/// Deterministic projected evidence for one side of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideProjection {
    /// Stable parse status label for this side.
    pub parse_status: &'static str,
    /// Nodes referenced by the changed set, impact chains, or boundaries.
    pub nodes: Vec<ProjectedNode>,
    /// Indices of changed module/callable nodes, in raw evidence order.
    pub changed: Vec<usize>,
    /// Impacted callables with their evidence chains as node indices.
    pub impacted: Vec<ProjectedImpacted>,
    /// Boundaries the analysis refused to cross, with reason labels.
    pub boundaries: Vec<ProjectedBoundary>,
}

/// One caller changed by an impact edge, rendered as node indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedImpacted {
    /// Index of the impacted callable in `nodes`.
    pub callable: usize,
    /// Indices forming the evidence chain, in raw evidence order.
    pub via: Vec<usize>,
}

/// One boundary the impact rail would not cross.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedBoundary {
    /// Index of the call site in `nodes`.
    pub site: usize,
    /// Stable truth-level label.
    pub level: &'static str,
    /// Stable reason label for unresolved boundaries.
    pub reason: Option<&'static str>,
}

/// One referenced node with every identity and syntax field the wire exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedNode {
    /// Canonical Git path bytes belonging to this node's side.
    pub path: Vec<u8>,
    /// Side this node belongs to.
    pub side: RevisionSide,
    /// `module`, `callable`, or `call`.
    pub kind: &'static str,
    /// Callable subtype when `kind` is `callable`.
    pub callable_kind: Option<&'static str>,
    /// Call subtype when `kind` is `call`.
    pub call_kind: Option<&'static str>,
    /// Zero-based inclusive byte offset.
    pub start_byte: usize,
    /// Zero-based exclusive byte offset.
    pub end_byte: usize,
    /// Ordinal assigned by fd-flow for this node kind and byte range.
    pub ordinal: u32,
    /// Whether this node was parsed from partial input.
    pub partial: bool,
    /// Callable name when the syntax node has one; never invented.
    pub name: Option<String>,
    /// Call-site callee text when fd-flow extracted one.
    pub callee: Option<String>,
}

/// Parse status label used by the headless wire.
pub(crate) fn parse_status_label(status: ParseStatus) -> &'static str {
    match status {
        ParseStatus::Clean => "clean",
        ParseStatus::PartialParse => "partialParse",
    }
}

/// Truth-level label used by the headless wire.
pub(crate) fn truth_level_label(level: TruthLevel) -> &'static str {
    match level {
        TruthLevel::PossibleCall => "possibleCall",
        TruthLevel::Ambiguous => "ambiguous",
        TruthLevel::Unresolved => "unresolved",
    }
}

/// Unresolved-reason label used by the headless wire.
pub(crate) fn unresolved_reason_label(reason: UnresolvedReason) -> &'static str {
    match reason {
        UnresolvedReason::NoCandidateInFile => "noCandidateInFile",
        UnresolvedReason::AnonymousCallee => "anonymousCallee",
        UnresolvedReason::BoundaryShape => "boundaryShape",
        UnresolvedReason::ReceiverUntyped => "receiverUntyped",
        UnresolvedReason::ConstructorDeferred => "constructorDeferred",
    }
}

/// Render a path for a human or log-facing flow message.
///
/// Valid UTF-8 is rendered unchanged. Invalid UTF-8 is explicitly marked and
/// carries its exact lowercase-hex bytes so the message is lossless rather
/// than silently substituting replacement characters.
pub(crate) fn display_path(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => format!(
            "{} (non-UTF-8; hex: {})",
            String::from_utf8_lossy(bytes),
            hex_encode(bytes)
        ),
    }
}

/// Render a slice of bytes as lowercase hex without separators.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn callable_kind_label(kind: CallableKind) -> &'static str {
    match kind {
        CallableKind::Function => "function",
        CallableKind::Generator => "generator",
        CallableKind::Method => "method",
        CallableKind::Constructor => "constructor",
        CallableKind::Closure => "closure",
    }
}

fn call_kind_label(kind: CallKind) -> &'static str {
    match kind {
        CallKind::Direct => "direct",
        CallKind::ThisMethod => "thisMethod",
        CallKind::NoncomputedMember => "noncomputedMember",
        CallKind::ConstructorCall => "constructorCall",
        CallKind::Computed => "computed",
        CallKind::Unsupported => "unsupported",
    }
}

fn side(side: FlowSide) -> RevisionSide {
    match side {
        FlowSide::Old => RevisionSide::Old,
        FlowSide::New => RevisionSide::New,
    }
}

fn referenced_ids(
    changed: &[NodeId],
    impacted: &[Impacted],
    boundaries: &[ImpactBoundary],
) -> BTreeSet<NodeId> {
    let mut ids = BTreeSet::new();
    ids.extend(changed.iter().cloned());
    for impacted in impacted {
        ids.insert(impacted.callable.clone());
        ids.extend(impacted.via.iter().cloned());
    }
    for boundary in boundaries {
        ids.insert(boundary.site.clone());
    }
    ids
}

fn project_callable(callable: &Callable, callable_role: Option<CallableKind>) -> ProjectedNode {
    let kind = if callable_role.is_some() {
        "callable"
    } else {
        "module"
    };
    ProjectedNode {
        path: callable.id.path.clone(),
        side: side(callable.id.side),
        kind,
        callable_kind: callable_role.map(callable_kind_label),
        call_kind: None,
        start_byte: callable.id.byte_range.start,
        end_byte: callable.id.byte_range.end,
        ordinal: callable.id.ordinal,
        partial: callable.partial,
        name: callable.name.clone(),
        callee: None,
    }
}

fn project_callsite(callsite: &CallSite) -> ProjectedNode {
    ProjectedNode {
        path: callsite.id.path.clone(),
        side: side(callsite.id.side),
        kind: "call",
        callable_kind: None,
        call_kind: Some(call_kind_label(callsite.kind)),
        start_byte: callsite.id.byte_range.start,
        end_byte: callsite.id.byte_range.end,
        ordinal: callsite.id.ordinal,
        partial: callsite.partial,
        name: None,
        callee: callsite.callee.clone(),
    }
}

fn failure(path: &[u8], detail: &'static str) -> crate::FlowFailureReason {
    crate::FlowFailureReason::Read {
        path: path.to_vec(),
        reason: format!("flow projection {detail}"),
    }
}

fn node_index(
    index: &BTreeMap<NodeId, usize>,
    id: &NodeId,
    failure_path: &[u8],
) -> Result<usize, crate::FlowFailureReason> {
    index.get(id).copied().ok_or_else(|| {
        failure(
            failure_path,
            "referenced a node missing from its own projection",
        )
    })
}

/// Build the deterministic, referenced-only projection for one analyzed side.
///
/// Every referenced id must come from `result` (the same object the
/// impact report was built from), so the `Read` failure below is
/// unreachable by construction: it is the defensive edge for a future
/// refactor that breaks that invariant, not an expected outcome.
pub(crate) fn project_side(
    result: &RevisionAnalysisResult,
    failure_path: &[u8],
    changed: &[NodeId],
    impacted: &[Impacted],
    boundaries: &[ImpactBoundary],
) -> Result<SideProjection, crate::FlowFailureReason> {
    let referenced = referenced_ids(changed, impacted, boundaries);
    let mut candidates: Vec<(NodeId, ProjectedNode)> = Vec::with_capacity(referenced.len());

    if referenced.contains(&result.module.id) {
        candidates.push((
            result.module.id.clone(),
            project_callable(&result.module, None),
        ));
    }
    for callable in &result.callables {
        if referenced.contains(&callable.id) {
            candidates.push((
                callable.id.clone(),
                project_callable(callable, Some(callable.kind)),
            ));
        }
    }
    for callsite in &result.callsites {
        if referenced.contains(&callsite.id) {
            candidates.push((callsite.id.clone(), project_callsite(callsite)));
        }
    }

    candidates.sort_by(|(left, _), (right, _)| left.cmp(right));
    if candidates.len() != referenced.len() {
        return Err(failure(
            failure_path,
            "could not account for every referenced node",
        ));
    }

    let nodes = candidates
        .iter()
        .map(|(_, node)| node.clone())
        .collect::<Vec<_>>();
    let index: BTreeMap<NodeId, usize> = candidates
        .into_iter()
        .enumerate()
        .map(|(index, (id, _))| (id, index))
        .collect();

    let changed = changed
        .iter()
        .map(|id| node_index(&index, id, failure_path))
        .collect::<Result<Vec<_>, _>>()?;
    let impacted = impacted
        .iter()
        .map(|item| {
            let via = item
                .via
                .iter()
                .map(|id| node_index(&index, id, failure_path))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ProjectedImpacted {
                callable: node_index(&index, &item.callable, failure_path)?,
                via,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let boundaries = boundaries
        .iter()
        .map(|boundary| {
            Ok(ProjectedBoundary {
                site: node_index(&index, &boundary.site, failure_path)?,
                level: truth_level_label(boundary.level),
                reason: boundary.reason.map(unresolved_reason_label),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(SideProjection {
        parse_status: parse_status_label(result.parse_status),
        nodes,
        changed,
        impacted,
        boundaries,
    })
}
