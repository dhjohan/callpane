//! The resolution tier: pure in-file resolution of extracted call sites.
//!
//! fd-flow's syntax tier extracts callables (carrying their `name` when the
//! syntax node has one) and call sites (carrying a callee name when it is
//! statically known). This module turns every call site of one analyzed
//! file-revision into a [`Resolution`] with an exact [`TruthLevel`], and
//! projects those resolutions into the [`CallGraph`] of one file side. Both
//! operations are pure functions over the immutable
//! [`fd_flow::RevisionAnalysisResult`]: no I/O, no engine command, no state.
//!
//! Tier boundary (ADR 0003): this tier may only claim
//! [`TruthLevel::PossibleCall`] (exactly one syntax candidate),
//! [`TruthLevel::Ambiguous`] (several candidates), or
//! [`TruthLevel::Unresolved`] (a classified reason). `SemanticCall` and
//! `RuntimeExecution` are later phases and are deliberately absent from
//! [`TruthLevel`]: static syntax analysis never claims them, and no result of
//! this module may claim them either.
//!
//! What this tier deliberately does NOT resolve:
//!
//! - cross-file references: candidates are drawn from this file only;
//! - lexical scope: the syntax tier models no scope, so a name matches every
//!   same-named callable in the file (several matches become `Ambiguous`);
//! - receiver types: `obj.m()` stays [`UnresolvedReason::ReceiverUntyped`];
//! - constructor identity: `new Foo()` stays
//!   [`UnresolvedReason::ConstructorDeferred`], because classes are not
//!   callables in the syntax tier;
//! - bindings: an anonymous callee (an arrow, closure, lambda, or anonymous
//!   function expression) has no name, so it can only be reached through a
//!   binding the syntax tier does not track.
//!
//! Resolution never crosses revision sides: every [`fd_flow::NodeId`] carries
//! its side, and candidates come only from the same result, so resolving the
//! old side can never produce a new-side id (invariant 2).
//!
//! Ordering is deterministic by contract: resolutions are sorted by site
//! NodeId, candidates by NodeId, and edges by (caller, site). No hash
//! collections are used anywhere in this module (invariant 3).
//!
//! Rule precedence for one call site: a constructor call is deferred, a
//! member call on an untyped receiver stays unresolved, and computed access
//! is a boundary shape. A site with no statically known callee is an
//! anonymous callee. Only a named direct or this-method call is matched
//! against the file's callables. `Ambiguous` and `Unresolved` never fan out
//! edges: the full candidate list and the reason are reported, and at most
//! one callee appears per edge (invariant 4).

use std::cmp::Reverse;

use fd_flow::{CallKind, Callable, CallableKind, NodeId, RevisionSide};

/// The truth levels this tier may claim. `SemanticCall` and `RuntimeExecution`
/// are later phases and are deliberately absent from this enum: static syntax
/// analysis never claims them (ADR 0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TruthLevel {
    /// Exactly one syntax candidate: a possible call, never presented as
    /// verified.
    PossibleCall,
    /// Several candidates remain possible; the full candidate list is
    /// reported and NO edge is fanned out to the candidates.
    Ambiguous,
    /// The current analysis intentionally could not resolve the call; the
    /// reason says why.
    Unresolved,
}

/// Why a call site did not resolve to exactly one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnresolvedReason {
    /// No callable with that name exists in this file.
    NoCandidateInFile,
    /// The callee node has no name (an arrow, closure, lambda, or anonymous
    /// function expression): it can only be called through a binding the
    /// syntax tier does not track.
    AnonymousCallee,
    /// The call shape is a boundary (computed access or an unsupported shape).
    BoundaryShape,
    /// A member call whose receiver is untyped at this tier.
    ReceiverUntyped,
    /// A constructor call: classes are not callables in the syntax tier, so a
    /// `new Foo()` site stays unresolved until the class is modelled.
    ConstructorDeferred,
}

/// One resolution outcome for one call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The call site's stable identity.
    pub site: NodeId,
    /// The innermost enclosing callable, or the module container for a
    /// module-level call.
    pub caller: NodeId,
    /// The truth level of this outcome.
    pub level: TruthLevel,
    /// The resolved callee. `Some` only for `PossibleCall`.
    pub callee: Option<NodeId>,
    /// Every candidate found, sorted by NodeId. Empty when none were found.
    /// For `Ambiguous` this is the full candidate list — the caller reports
    /// the count, and NO edge is fanned out (invariant 4).
    pub candidates: Vec<NodeId>,
    /// Why the site is unresolved. `Some` only for `Unresolved`.
    pub reason: Option<UnresolvedReason>,
}

/// Every call-site resolution for one side of one file-revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileResolution {
    /// Canonical Git path bytes (from the result's module node id).
    pub path: Vec<u8>,
    /// The side these resolutions belong to.
    pub side: RevisionSide,
    /// Resolutions, sorted by site NodeId.
    pub resolutions: Vec<Resolution>,
}

/// One call edge: the caller, the site, and what it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEdge {
    /// The enclosing callable (or module container).
    pub caller: NodeId,
    /// The call site.
    pub site: NodeId,
    /// The truth level.
    pub level: TruthLevel,
    /// The resolved callee, for `PossibleCall` only.
    pub callee: Option<NodeId>,
}

/// The call graph of one file side: one edge per call site, in NodeId order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallGraph {
    /// Edges sorted by (caller, site) NodeId order.
    pub edges: Vec<CallEdge>,
}

/// Resolve every call site of one analyzed file-revision. Pure.
pub fn resolve_file(result: &fd_flow::RevisionAnalysisResult) -> FileResolution {
    let resolutions = result
        .callsites
        .iter()
        // `callsites` is already sorted by NodeId, so `resolutions` is too.
        .map(|site| {
            let caller = innermost_caller(&result.module, &result.callables, site);
            resolve_site(site, caller, &result.callables)
        })
        .collect();
    FileResolution {
        path: result.module.id.path.clone(),
        side: result.module.id.side,
        resolutions,
    }
}

/// Project the resolutions into the call graph. Pure.
pub fn call_graph(resolution: &FileResolution) -> CallGraph {
    let mut edges: Vec<CallEdge> = resolution
        .resolutions
        .iter()
        .map(|resolved| CallEdge {
            caller: resolved.caller.clone(),
            site: resolved.site.clone(),
            level: resolved.level,
            // Invariant 4, structural: only a PossibleCall carries a callee,
            // so Ambiguous and Unresolved never fan out an edge.
            callee: if resolved.level == TruthLevel::PossibleCall {
                resolved.callee.clone()
            } else {
                None
            },
        })
        .collect();
    edges.sort_by(|a, b| a.caller.cmp(&b.caller).then_with(|| a.site.cmp(&b.site)));
    CallGraph { edges }
}

/// The innermost callable (the module container counts) whose byte range
/// contains the call site's byte range. Containing ranges are nested, so the
/// innermost one has the largest start and, on a start tie, the smallest end;
/// `max_by_key` keeps the last of equal keys and the module container is
/// chained first, so a callable sharing the module's exact range (a file that
/// is a single declaration) still wins. The module container contains every
/// site, so the result is always bound.
fn innermost_caller<'a>(
    module: &'a Callable,
    callables: &'a [Callable],
    site: &fd_flow::CallSite,
) -> NodeId {
    std::iter::once(module)
        .chain(callables.iter())
        .filter(|callable| contains(callable, site))
        .max_by_key(|callable| {
            (
                callable.id.byte_range.start,
                Reverse(callable.id.byte_range.end),
            )
        })
        .unwrap_or(module)
        .id
        .clone()
}

/// Whether the callable's byte range contains the call site's byte range.
fn contains(callable: &Callable, site: &fd_flow::CallSite) -> bool {
    callable.id.byte_range.start <= site.id.byte_range.start
        && site.id.byte_range.end <= callable.id.byte_range.end
}

/// Resolve one call site against the callables of its own file side.
fn resolve_site(site: &fd_flow::CallSite, caller: NodeId, callables: &[Callable]) -> Resolution {
    // Kind-specific boundaries first: a constructor call is deferred (classes
    // are not callables in the syntax tier), a member call on an untyped
    // receiver stays unresolved, and computed access is a boundary shape.
    let boundary = match site.kind {
        CallKind::ConstructorCall => Some(UnresolvedReason::ConstructorDeferred),
        CallKind::NoncomputedMember => Some(UnresolvedReason::ReceiverUntyped),
        CallKind::Computed => Some(UnresolvedReason::BoundaryShape),
        CallKind::Direct | CallKind::ThisMethod | CallKind::Unsupported => None,
    };
    if let Some(reason) = boundary {
        return unresolved(site, caller, reason);
    }
    // A site with no statically known callee: the callee node is anonymous
    // (an arrow, closure, lambda, or anonymous function expression) or an
    // unsupported expression — either way it can only be reached through a
    // binding or shape the syntax tier does not track.
    let Some(name) = site.callee.as_deref() else {
        return unresolved(site, caller, UnresolvedReason::AnonymousCallee);
    };
    // An unsupported shape that still carries a callee name is a boundary.
    // Defensive: every classifier in this crate's grammar version returns
    // `(Unsupported, None)`, so this arm is unreachable today; it exists so a
    // future classifier that names an unsupported shape reports the shape,
    // not an anonymous callee.
    if site.kind == CallKind::Unsupported {
        return unresolved(site, caller, UnresolvedReason::BoundaryShape);
    }
    resolve_named(site, caller, name, callables)
}

/// Resolve a named direct or this-method call against the file's callables.
fn resolve_named(
    site: &fd_flow::CallSite,
    caller: NodeId,
    name: &str,
    callables: &[Callable],
) -> Resolution {
    let matches: Vec<&Callable> = if site.kind == CallKind::ThisMethod {
        // `this.m()` / `self.f()`: method callables named `m`. There is no
        // class scoping yet (a later slice), so every same-named method in
        // the file is a candidate.
        callables
            .iter()
            .filter(|callable| {
                callable.kind == CallableKind::Method && callable.name.as_deref() == Some(name)
            })
            .collect()
    } else if let Some((_, last_segment)) = name.rsplit_once("::") {
        // A Rust scoped path (`Foo::new`, `Self::f`): the last `::`-separated
        // segment is the method, and the prefix names the type, which this
        // tier does not model. Match Method callables on the last segment;
        // if that yields nothing, fall back to the whole path text as a name.
        let by_segment: Vec<&Callable> = callables
            .iter()
            .filter(|callable| {
                callable.kind == CallableKind::Method
                    && callable.name.as_deref() == Some(last_segment)
            })
            .collect();
        if by_segment.is_empty() {
            callables
                .iter()
                .filter(|callable| callable.name.as_deref() == Some(name))
                .collect()
        } else {
            by_segment
        }
    } else {
        // A direct call: every callable in this file named `name`,
        // kind-agnostic — the syntax tier models no scope.
        callables
            .iter()
            .filter(|callable| callable.name.as_deref() == Some(name))
            .collect()
    };
    // `callables` is sorted by NodeId, so the candidates are too; sort again
    // so the contract does not depend on the extractor's ordering.
    let mut candidates: Vec<NodeId> = matches.iter().map(|callable| callable.id.clone()).collect();
    candidates.sort();
    match candidates.len() {
        0 => Resolution {
            site: site.id.clone(),
            caller,
            level: TruthLevel::Unresolved,
            callee: None,
            reason: Some(UnresolvedReason::NoCandidateInFile),
            candidates,
        },
        1 => Resolution {
            site: site.id.clone(),
            caller,
            level: TruthLevel::PossibleCall,
            callee: Some(candidates[0].clone()),
            reason: None,
            candidates,
        },
        _ => Resolution {
            site: site.id.clone(),
            caller,
            // Invariant 4: Ambiguous reports every candidate and fans out
            // NO edge.
            level: TruthLevel::Ambiguous,
            callee: None,
            reason: None,
            candidates,
        },
    }
}

/// Build the unresolved outcome for a site.
fn unresolved(site: &fd_flow::CallSite, caller: NodeId, reason: UnresolvedReason) -> Resolution {
    Resolution {
        site: site.id.clone(),
        caller,
        level: TruthLevel::Unresolved,
        callee: None,
        candidates: Vec::new(),
        reason: Some(reason),
    }
}
