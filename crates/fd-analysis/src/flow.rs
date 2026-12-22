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
//! Cross-file resolution (S11B, ADR 0010) is an extension of this tier, not
//! a replacement: [`resolve_file_with_graph`] unions the same-file
//! candidates with candidates reached through static import bindings in
//! the per-side [`ModuleGraph`](crate::module_graph::ModuleGraph) (named
//! and default imports, following re-export chains), and
//! [`execution_impact_graph`] runs the same impact walk over every loaded
//! module. [`resolve_file`] and [`execution_impact`] keep their strict
//! single-file contracts unchanged. An import lookup that cannot be
//! completed (missing/unavailable target, exhausted bound) poisons
//! uniqueness: the site stays `Unresolved` with no edge rather than
//! claiming a possibly wrong unique candidate.
//!
//! What this tier deliberately does NOT resolve:
//!
//! - bare (non-relative) module specifiers and namespace member calls
//!   (`ns.g()` stays `ReceiverUntyped`);
//! - lexical scope: the syntax tier records whether a call site sits at
//!   module level or inside a nested scope ([`CallSiteScope`]) but models no
//!   scope contents. A module-level site uses the Python last-binding-wins
//!   rule below; a nested site unions the module-level binding's candidates
//!   with every same-file same-named callable, because nested shadowing is
//!   not modeled — several candidates become `Ambiguous` rather than a
//!   guessed winner;
//! - receiver types: `obj.m()` stays [`UnresolvedReason::ReceiverUntyped`];
//! - constructor identity: `new Foo()` stays
//!   [`UnresolvedReason::ConstructorDeferred`], because classes are not
//!   callables in the syntax tier;
//! - bindings: an anonymous callee (an arrow, closure, lambda, or anonymous
//!   function expression) has no name, so it can only be reached through a
//!   binding the syntax tier does not track.
//!
//! Resolution never crosses revision sides: every [`fd_flow::NodeId`] carries
//! its side, and candidates come only from the same side's result or graph,
//! so resolving the old side can never produce a new-side id (invariant 2).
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
//!
//! The execution-impact rail ([`execution_impact`]) builds on this tier to
//! answer the product's core question for one file side — what changed, and how
//! might it affect execution flow? The changed-line seed (the changed
//! callables, plus the module container when module-level lines changed)
//! propagates upward along resolved `PossibleCall` edges and downward into
//! nested callables, so a caller of changed code and a closure inside changed
//! code are both reported as impacted, each with the evidence chain that
//! connects it back to the seed. The graph rail propagates the same way
//! across module boundaries within one side. The rail deliberately does NOT
//! resolve receiver-typed member calls, constructor identity,
//! or bindings: those are exactly the [`TruthLevel::Ambiguous`] /
//! [`TruthLevel::Unresolved`] outcomes of this tier, and the rail never fans
//! out such a site — each becomes a visible [`ImpactBoundary`] instead. A walk
//! that exceeds [`MAX_IMPACT_VISITS`] is a typed [`ImpactError`], never a
//! partial graph presented as a complete answer (ADR 0002).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use fd_flow::{
    CallKind, CallSiteScope, Callable, CallableKind, ExportBinding, ImportBinding, NodeId,
    RevisionSide,
};

use crate::module_graph::{ModuleGraph, SpecTarget};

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
    /// syntax tier does not track. An unsupported call shape with no
    /// statically known callee lands here too, because it is equally
    /// unreachable by name at this tier (see `resolve_site`).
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

/// Resolve every call site of one analyzed file-revision against its own
/// callables plus the imported candidates reachable in `graph` (ADR 0010).
/// Pure.
///
/// For a `Direct` call, same-file candidates and candidates reached
/// through matching named/default import bindings are unioned (this tier
/// has no lexical scope, so competing bindings become `Ambiguous` rather
/// than a guessed winner). If any matching import cannot be searched
/// completely -- the target module is missing or unavailable in the graph,
/// the specifier is bare/escaping, or an export lookup is incomplete --
/// uniqueness is poisoned and the site stays `Unresolved` with the known
/// candidates reported and no edge. A graph for the other revision side
/// is never consulted for candidates.
pub fn resolve_file_with_graph(
    result: &fd_flow::RevisionAnalysisResult,
    graph: &ModuleGraph,
) -> FileResolution {
    let graph = if graph.side() == result.module.id.side {
        Some(graph)
    } else {
        None
    };
    let resolutions = result
        .callsites
        .iter()
        .map(|site| {
            let caller = innermost_caller(&result.module, &result.callables, site);
            resolve_site_with_graph(site, caller, result, graph)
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

/// The kind-specific boundary reason for a site, if its shape is refused
/// before any name matching: a constructor call is deferred (classes are
/// not callables in the syntax tier), a member call on an untyped receiver
/// stays unresolved, and computed access is a boundary shape.
fn boundary_reason(site: &fd_flow::CallSite) -> Option<UnresolvedReason> {
    match site.kind {
        CallKind::ConstructorCall => Some(UnresolvedReason::ConstructorDeferred),
        CallKind::NoncomputedMember => Some(UnresolvedReason::ReceiverUntyped),
        CallKind::Computed => Some(UnresolvedReason::BoundaryShape),
        CallKind::Direct | CallKind::ThisMethod | CallKind::Unsupported => None,
    }
}

/// Resolve one call site against the callables of its own file side.
fn resolve_site(site: &fd_flow::CallSite, caller: NodeId, callables: &[Callable]) -> Resolution {
    if let Some(reason) = boundary_reason(site) {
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
    let candidates = local_candidate_ids(site, name, callables);
    outcome_from_candidates(site, caller, candidates, true)
}

/// The decisive module-level binding of a name in a Python importer, in
/// source order: the last one wins, exactly as CPython executes the module.
enum PythonLastBinding<'a> {
    /// A non-callable rebinding (assignment, class, plain import, conditional
    /// import, ...): the name no longer reaches an earlier callable provider.
    Opaque,
    /// A from-import: the name reaches whatever the target module exports.
    Import {
        module: &'a str,
        source_name: &'a str,
    },
    /// A local definition: exactly this callable (an earlier same-named
    /// definition is shadowed and must not remain a candidate).
    Local(&'a NodeId),
}

/// Resolve one call site against its own file plus, for direct calls, the
/// imported candidates of a same-side module graph. Boundary precedence
/// and anonymous handling are identical to [`resolve_site`].
fn resolve_site_with_graph(
    site: &fd_flow::CallSite,
    caller: NodeId,
    result: &fd_flow::RevisionAnalysisResult,
    graph: Option<&ModuleGraph>,
) -> Resolution {
    if let Some(reason) = boundary_reason(site) {
        return unresolved(site, caller, reason);
    }
    let Some(name) = site.callee.as_deref() else {
        return unresolved(site, caller, UnresolvedReason::AnonymousCallee);
    };
    if site.kind == CallKind::Unsupported {
        return unresolved(site, caller, UnresolvedReason::BoundaryShape);
    }
    let mut candidates: BTreeSet<NodeId> = local_candidate_ids(site, name, &result.callables)
        .into_iter()
        .collect();
    // Completeness starts true and is poisoned by any matching import that
    // cannot be fully searched. With no graph (wrong-side graph supplied),
    // every matching import poisons: a same-file unique candidate must not
    // be claimed while an imported binding of the same name is unsearched.
    let mut complete = true;
    // An escaped/dynamic import binding of this name was never searchable:
    // absence of a recorded edge must not leave uniqueness provable.
    if result
        .unresolved_import_locals
        .iter()
        .any(|local| local == name)
    {
        complete = false;
    }
    // A nested call site (inside a function/lambda/class body) does not
    // execute at module level, so the module-level last-binding decision is
    // not decisive for it: keep the same-file candidates it already has and
    // union the decisive binding's candidates instead of replacing. A
    // module-level site keeps the replace semantics (last binding wins).
    let nested_scope = site.scope == CallSiteScope::Nested;
    if crate::module_graph::is_python_module_path(&result.module.id.path)
        && site.kind == CallKind::Direct
    {
        // Python executes a module top to bottom, so a call reaches the LAST
        // binding of its callee, never an earlier shadowed one. Unioning every
        // import of the name claimed shadowed imports, ignored a later
        // non-callable rebinding, and missed conditional imports (recorded as
        // occupancy only, never in `imports`). `result.exports` is the ordered
        // binding log -- imports record `ReExport`, rebindings `Opaque`,
        // definitions `Local`, stars `StarReExport` -- so resolve against it.
        // Member calls (`mod.g()`) already returned ReceiverUntyped above, and
        // a conditional star in this module may bind any name, so it poisons
        // every direct call.
        if result.unresolved_star_export {
            complete = false;
        }
        let mut last: Option<PythonLastBinding<'_>> = None;
        let mut stars: Vec<&str> = Vec::new();
        let mut stars_after_last: usize = 0;
        for binding in &result.exports {
            match binding {
                ExportBinding::Local {
                    exported_name,
                    callable,
                } if exported_name == name => {
                    last = Some(PythonLastBinding::Local(callable));
                    stars_after_last = 0;
                }
                ExportBinding::ReExport {
                    exported_name,
                    module,
                    source_name,
                } if exported_name == name => {
                    last = Some(PythonLastBinding::Import {
                        module,
                        source_name,
                    });
                    stars_after_last = 0;
                }
                ExportBinding::Opaque { exported_name } if exported_name == name => {
                    last = Some(PythonLastBinding::Opaque);
                    stars_after_last = 0;
                }
                ExportBinding::StarReExport { module } => {
                    stars.push(module);
                    stars_after_last += 1;
                }
                _ => {}
            }
        }
        match last {
            Some(PythonLastBinding::Opaque) => {
                // A non-callable final binding: never claim an earlier
                // provider, and never claim uniqueness (a nested scope may
                // still hold a callable of the same name).
                complete = false;
            }
            Some(PythonLastBinding::Import {
                module,
                source_name,
            }) => match graph {
                Some(graph) => {
                    let lookup =
                        graph.resolve_python_import(&result.module.id.path, module, source_name);
                    complete = complete && lookup.complete;
                    if lookup.complete && nested_scope && lookup.candidates.is_empty() {
                        // The module global is decisively not a callable (an
                        // uncallable binding, or an absent one): the same-file
                        // candidates it shadows stay reported, but claiming
                        // one of them would assert the call reaches a def the
                        // module binding provably displaces. A nested scope
                        // might rebind the name to one of them; we cannot
                        // know, so the claim must stay unresolved.
                        complete = false;
                    }
                    if lookup.complete && !nested_scope {
                        // A decisive, fully searched import shadows every
                        // earlier same-file definition at module level:
                        // replace, never extend. A nested site keeps the
                        // union (see `nested_scope` above).
                        candidates.clear();
                    }
                    // An incomplete import keeps the known local candidates
                    // for reporting but stays Unresolved (ADR 0010).
                    candidates.extend(lookup.candidates);
                }
                None => complete = false,
            },
            Some(PythonLastBinding::Local(callable)) => {
                if !nested_scope {
                    // Only the LAST definition is reachable at module level;
                    // earlier same-named definitions are shadowed. A nested
                    // site keeps the union (see `nested_scope` above).
                    candidates.clear();
                }
                candidates.insert(callable.clone());
            }
            None => {
                // No explicit binding of the name: only star imports can
                // provide it. They execute top to bottom, so each star that
                // definitely binds the name replaces every earlier star's
                // candidates (including with an empty set when the later
                // binding is non-callable). A star that definitely does not
                // bind the name leaves the earlier binding in place, and an
                // incomplete lookup poisons completeness instead of guessing.
                let mut star_candidates: BTreeSet<NodeId> = BTreeSet::new();
                for module in &stars {
                    let Some(graph) = graph else {
                        complete = false;
                        continue;
                    };
                    match graph.resolve_spec(&result.module.id.path, module) {
                        SpecTarget::Found(target_path) => {
                            let lookup = graph.resolve_star_import(&target_path, name);
                            if !lookup.complete {
                                complete = false;
                                star_candidates.extend(lookup.candidates);
                            } else if lookup.bound {
                                star_candidates = lookup.candidates;
                            }
                        }
                        SpecTarget::Unavailable | SpecTarget::Missing => {
                            complete = false;
                        }
                    }
                }
                if nested_scope {
                    // A nested call site may be shadowed by a same-file
                    // definition, so keep those candidates alongside the
                    // decisive star binding.
                    candidates.extend(star_candidates);
                } else {
                    candidates = star_candidates;
                }
            }
        }
        if last.is_some() && stars_after_last > 0 {
            // A star import after the last explicit binding may rebind the
            // name; keeping the earlier candidate would be a guess.
            complete = false;
        }
        return outcome_from_candidates(site, caller, candidates.into_iter().collect(), complete);
    }
    if site.kind == CallKind::Direct && !name.contains("::") {
        for import in &result.imports {
            let (module_specifier, exported_name) = match import {
                ImportBinding::Named {
                    module,
                    local,
                    exported,
                } if local == name => (module, exported.as_str()),
                ImportBinding::Default { module, local } if local == name => (module, "default"),
                _ => continue,
            };
            let Some(graph) = graph else {
                complete = false;
                continue;
            };
            match graph.resolve_spec(&result.module.id.path, module_specifier) {
                SpecTarget::Found(target_path) => {
                    let lookup = graph.resolve_export(&target_path, exported_name);
                    candidates.extend(lookup.candidates);
                    complete = complete && lookup.complete;
                }
                SpecTarget::Unavailable | SpecTarget::Missing => {
                    complete = false;
                }
            }
        }
    }
    outcome_from_candidates(site, caller, candidates.into_iter().collect(), complete)
}

/// The same-file candidate ids for a named direct or this-method call,
/// sorted by NodeId.
fn local_candidate_ids(
    site: &fd_flow::CallSite,
    name: &str,
    callables: &[Callable],
) -> Vec<NodeId> {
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
    candidates.dedup();
    candidates
}

/// The shared zero/one/many outcome for a deduplicated, sorted candidate
/// set. An incomplete search (`complete == false`) always stays
/// `Unresolved` with the known candidates reported and no edge: claiming
/// the sole known candidate could be a wrong edge, which is worse than a
/// visible non-resolution (ADR 0010).
fn outcome_from_candidates(
    site: &fd_flow::CallSite,
    caller: NodeId,
    candidates: Vec<NodeId>,
    complete: bool,
) -> Resolution {
    if !complete {
        return Resolution {
            site: site.id.clone(),
            caller,
            level: TruthLevel::Unresolved,
            callee: None,
            reason: Some(UnresolvedReason::NoCandidateInFile),
            candidates,
        };
    }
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

/// One callable whose execution flow may change because of the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Impacted {
    /// The impacted callable.
    pub callable: fd_flow::NodeId,
    /// The evidence chain from this callable (exclusive) to the changed
    /// callable (inclusive). Each resolved call edge contributes its call
    /// site's NodeId and then the callee's NodeId; a containment hop
    /// contributes the inner callable's NodeId.
    pub via: Vec<fd_flow::NodeId>,
}

/// One boundary the rail refuses to cross, kept visible (invariant 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactBoundary {
    /// The call site that did not resolve.
    pub site: fd_flow::NodeId,
    /// The truth level it stopped at.
    pub level: TruthLevel,
    /// The reason, for `Unresolved`.
    pub reason: Option<UnresolvedReason>,
}

/// The execution-impact rail for one file side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactReport {
    /// The changed seed: callables whose range intersects the changed lines,
    /// plus the module container when module-level lines changed. Sorted.
    pub changed: Vec<fd_flow::NodeId>,
    /// Impacted callables with their evidence chains, sorted by NodeId.
    pub impacted: Vec<Impacted>,
    /// Boundaries encountered while walking, sorted by site NodeId.
    pub boundaries: Vec<ImpactBoundary>,
}

/// The visit budget of the propagation walk. Exceeding it fails the analysis
/// instead of publishing a partial graph presented as complete (ADR 0002).
pub const MAX_IMPACT_VISITS: usize = 1_000_000;

/// Why the rail could not be computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImpactError {
    /// The walk exceeded `MAX_IMPACT_VISITS`; no report is produced.
    BudgetExhausted {
        /// Visits performed before giving up.
        visits: usize,
        /// The budget that was hit.
        limit: usize,
    },
    /// The resolution does not belong to the result it was paired with: a
    /// referenced node carries a different side or path. The engine always
    /// pairs one result with its own resolution, so this is unreachable by
    /// construction; it exists so a mismatched API call fails closed with a
    /// typed error instead of silently producing an incomplete report.
    MismatchedInputs {
        /// The first referenced node that does not belong to the result, or
        /// `None` when the resolution's own side/path disagree with the
        /// result (possible even with zero resolutions).
        node: Option<NodeId>,
    },
}

/// Compute the execution-impact rail for one analyzed file-revision. Pure.
///
/// The seed is the changed callables (plus the module container in
/// [`ImpactReport::changed`] when module-level lines changed). Impact
/// propagates upward along resolved `PossibleCall` edges — a caller becomes
/// impacted when one of its resolved call sites has a callee that is changed
/// or already impacted — and downward into callables nested inside an
/// impacted callable (a closure executes within its enclosing callable's
/// flow). Containment is downward only: a changed closure does not make its
/// enclosing callable impacted by containment alone, because the closure runs
/// only when called, which is what the resolved-edge rule covers. The module
/// container never propagates: defining a callable is not executing it, so a
/// module-level change must not cascade into every callable in the file.
///
/// `Ambiguous` and `Unresolved` sites never propagate and never fan out
/// (invariant 4): each becomes an [`ImpactBoundary`] when its enclosing
/// callable is changed or impacted, so the boundary the rail refused to cross
/// stays visible. A boundary in an unchanged, unimpacted callable is not
/// interesting yet and is not emitted.
///
/// The walk is a deterministic fixpoint: work is processed in NodeId order,
/// and each callable keeps the shortest — then lexicographically smallest —
/// evidence chain offered to it. Every propagation visit (each candidate
/// caller examined, each containment hop) counts against
/// [`MAX_IMPACT_VISITS`]; hitting the budget returns
/// [`ImpactError::BudgetExhausted`] instead of a partial report. There is no
/// wall-clock deadline here: this function is pure, and the engine owns
/// clocks.
///
/// Every node `resolution` references (and the resolution's own side/path)
/// is checked against `result`'s side and path before the walk (the engine
/// always pairs a result with its own resolution), and a mismatch returns
/// [`ImpactError::MismatchedInputs`] instead of an incomplete report.
pub fn execution_impact(
    result: &fd_flow::RevisionAnalysisResult,
    resolution: &FileResolution,
) -> Result<ImpactReport, ImpactError> {
    // The "never crosses sides" guarantee is only as strong as the pairing
    // the caller supplies, so validate it explicitly: every node the
    // resolution references (site, caller, callee, candidates) must carry
    // this result's side and path.
    let expected_side = result.module.id.side;
    let expected_path = &result.module.id.path;
    if resolution.side != expected_side || &resolution.path != expected_path {
        return Err(ImpactError::MismatchedInputs { node: None });
    }
    for resolved in &resolution.resolutions {
        for node in std::iter::once(&resolved.site)
            .chain(std::iter::once(&resolved.caller))
            .chain(resolved.callee.iter())
            .chain(resolved.candidates.iter())
        {
            if node.side != expected_side || &node.path != expected_path {
                return Err(ImpactError::MismatchedInputs {
                    node: Some(node.clone()),
                });
            }
        }
    }

    let path = result.module.id.path.clone();
    let mut modules: BTreeMap<Vec<u8>, &fd_flow::RevisionAnalysisResult> = BTreeMap::new();
    modules.insert(path.clone(), result);
    let mut resolutions: BTreeMap<Vec<u8>, &FileResolution> = BTreeMap::new();
    resolutions.insert(path, resolution);
    impact_walk(&modules, &resolutions)
}

/// Compute the execution-impact rail over every module of one side's
/// graph (ADR 0010, S11B). Pure.
///
/// Resolutions must cover exactly the graph's modules: each resolution's
/// sites and callers must belong to its own module, while callees and
/// ambiguous candidates may name any same-side node in the graph. A
/// pairing that violates this -- cross-side ids, ids from modules outside
/// the graph, or a module without a resolution -- returns
/// [`ImpactError::MismatchedInputs`] instead of a silently incomplete
/// report, exactly as the single-file rail does for its pairing. The
/// combined report is grouped back into per-file outcomes by the caller.
pub fn execution_impact_graph(
    graph: &ModuleGraph,
    resolutions: &BTreeMap<Vec<u8>, FileResolution>,
) -> Result<ImpactReport, ImpactError> {
    let modules: BTreeMap<Vec<u8>, &fd_flow::RevisionAnalysisResult> = graph
        .modules()
        .iter()
        .map(|(path, result)| (path.clone(), result))
        .collect();
    if resolutions.len() != modules.len()
        || !resolutions.keys().all(|path| modules.contains_key(path))
    {
        return Err(ImpactError::MismatchedInputs { node: None });
    }
    let graph_node_ids = graph.node_ids();
    let mut resolution_refs: BTreeMap<Vec<u8>, &FileResolution> = BTreeMap::new();
    for (path, resolution) in resolutions {
        let Some(module) = modules.get(path) else {
            return Err(ImpactError::MismatchedInputs { node: None });
        };
        if resolution.side != graph.side() || &resolution.path != path {
            return Err(ImpactError::MismatchedInputs { node: None });
        }
        let site_ids: BTreeSet<NodeId> = module
            .callsites
            .iter()
            .map(|site| site.id.clone())
            .collect();
        let own_ids: BTreeSet<NodeId> = std::iter::once(module.module.id.clone())
            .chain(module.callables.iter().map(|callable| callable.id.clone()))
            .collect();
        // Every call site must have exactly one resolution: a missing or
        // duplicated entry would silently drop edges from the walk.
        let mut seen_sites: BTreeSet<NodeId> = BTreeSet::new();
        for resolved in &resolution.resolutions {
            if !seen_sites.insert(resolved.site.clone()) {
                return Err(ImpactError::MismatchedInputs {
                    node: Some(resolved.site.clone()),
                });
            }
        }
        if seen_sites != site_ids {
            return Err(ImpactError::MismatchedInputs { node: None });
        }
        for resolved in &resolution.resolutions {
            if !site_ids.contains(&resolved.site) {
                return Err(ImpactError::MismatchedInputs {
                    node: Some(resolved.site.clone()),
                });
            }
            if !own_ids.contains(&resolved.caller) {
                return Err(ImpactError::MismatchedInputs {
                    node: Some(resolved.caller.clone()),
                });
            }
            for node in resolved.callee.iter().chain(resolved.candidates.iter()) {
                if node.side != graph.side() || !graph_node_ids.contains(node) {
                    return Err(ImpactError::MismatchedInputs {
                        node: Some(node.clone()),
                    });
                }
            }
        }
        resolution_refs.insert(path.clone(), resolution);
    }
    impact_walk(&modules, &resolution_refs)
}

/// The shared deterministic fixpoint behind [`execution_impact`] and
/// [`execution_impact_graph`]: seeds are every changed callable (plus each
/// changed module container in `changed`, never propagating), propagation
/// runs upward along `PossibleCall` edges across modules and downward
/// into callables contained in the same module, and every
/// Ambiguous/Unresolved site in a changed or impacted caller is reported
/// as a boundary. Callers validate their pairings before delegating here.
fn impact_walk(
    modules: &BTreeMap<Vec<u8>, &fd_flow::RevisionAnalysisResult>,
    resolutions: &BTreeMap<Vec<u8>, &FileResolution>,
) -> Result<ImpactReport, ImpactError> {
    // The changed seed: every changed callable in every module, plus each
    // changed module container. Sorted by NodeId.
    let mut changed: Vec<NodeId> = Vec::new();
    let mut work: BTreeSet<NodeId> = BTreeSet::new();
    let mut module_ids: BTreeSet<NodeId> = BTreeSet::new();
    for result in modules.values() {
        module_ids.insert(result.module.id.clone());
        for callable in &result.callables {
            if callable.changed {
                changed.push(callable.id.clone());
                work.insert(callable.id.clone());
            }
        }
        if result.module.changed {
            changed.push(result.module.id.clone());
        }
    }
    changed.sort();
    changed.dedup();
    let changed_set: BTreeSet<NodeId> = changed.iter().cloned().collect();

    // callee -> [(caller, site)] from the PossibleCall resolutions of every
    // module. Ambiguous and Unresolved never contribute an edge.
    let mut callers_of: BTreeMap<NodeId, Vec<(NodeId, NodeId)>> = BTreeMap::new();
    for resolution in resolutions.values() {
        for resolved in &resolution.resolutions {
            if resolved.level == TruthLevel::PossibleCall
                && let Some(callee) = &resolved.callee
            {
                callers_of
                    .entry(callee.clone())
                    .or_default()
                    .push((resolved.caller.clone(), resolved.site.clone()));
            }
        }
    }
    for edges in callers_of.values_mut() {
        edges.sort();
        edges.dedup();
    }

    // Impacted callable -> its evidence chain. Seeds carry an empty chain.
    let mut impacted: BTreeMap<NodeId, Vec<NodeId>> = BTreeMap::new();
    let mut visits: usize = 0;

    while let Some(node) = work.pop_first() {
        // A module container never propagates, even when module-level code
        // reaches a changed callable through a resolved edge.
        if module_ids.contains(&node) {
            continue;
        }
        let via_node: Vec<NodeId> = impacted.get(&node).cloned().unwrap_or_default();

        // Upward along resolved edges: each candidate caller examined is one
        // visit. The chain contributed by the edge is the site's NodeId then
        // the callee's NodeId, prepended to the callee's own chain.
        if let Some(edges) = callers_of.get(&node) {
            for (caller, site) in edges {
                if visits >= MAX_IMPACT_VISITS {
                    return Err(ImpactError::BudgetExhausted {
                        visits,
                        limit: MAX_IMPACT_VISITS,
                    });
                }
                visits += 1;
                if changed_set.contains(caller) {
                    continue;
                }
                let mut chain = Vec::with_capacity(via_node.len() + 2);
                chain.push(site.clone());
                chain.push(node.clone());
                chain.extend_from_slice(&via_node);
                offer(&mut impacted, &mut work, caller.clone(), chain);
            }
        }

        // Downward into nesting within the node's own module only: each
        // containment hop is one visit, innermost callables first.
        let Some(owning) = modules.get(&node.path) else {
            continue;
        };
        let node_range = callable_range(owning, &node);
        let mut contained: Vec<&Callable> = owning
            .callables
            .iter()
            .filter(|callable| {
                callable.id != node
                    && node_range.start <= callable.id.byte_range.start
                    && callable.id.byte_range.end <= node_range.end
            })
            .collect();
        contained.sort_by(|a, b| {
            (Reverse(a.id.byte_range.start), a.id.byte_range.end)
                .cmp(&(Reverse(b.id.byte_range.start), b.id.byte_range.end))
        });
        for callable in contained {
            if visits >= MAX_IMPACT_VISITS {
                return Err(ImpactError::BudgetExhausted {
                    visits,
                    limit: MAX_IMPACT_VISITS,
                });
            }
            visits += 1;
            if changed_set.contains(&callable.id) {
                continue;
            }
            let mut chain = Vec::with_capacity(via_node.len() + 1);
            chain.push(callable.id.clone());
            chain.extend_from_slice(&via_node);
            offer(&mut impacted, &mut work, callable.id.clone(), chain);
        }
    }

    // Boundaries: every Ambiguous/Unresolved site whose enclosing callable is
    // in changed union impacted. No boundary ever propagates impact.
    let mut boundaries: Vec<ImpactBoundary> = Vec::new();
    for resolution in resolutions.values() {
        for resolved in &resolution.resolutions {
            if (resolved.level == TruthLevel::Ambiguous || resolved.level == TruthLevel::Unresolved)
                && (changed_set.contains(&resolved.caller)
                    || impacted.contains_key(&resolved.caller))
            {
                boundaries.push(ImpactBoundary {
                    site: resolved.site.clone(),
                    level: resolved.level,
                    reason: resolved.reason,
                });
            }
        }
    }
    boundaries.sort_by(|a, b| a.site.cmp(&b.site));

    let impacted: Vec<Impacted> = impacted
        .into_iter()
        .map(|(callable, via)| Impacted { callable, via })
        .collect();

    Ok(ImpactReport {
        changed,
        impacted,
        boundaries,
    })
}

/// Offer one candidate impact. The first chain wins; a later candidate
/// replaces it only when it is shorter or, on equal length, lexicographically
/// smaller, so at the fixpoint every callable carries the shortest (then
/// lexicographically smallest) evidence chain. A replaced callable is
/// re-queued so its new chain propagates onward.
fn offer(
    impacted: &mut BTreeMap<NodeId, Vec<NodeId>>,
    work: &mut BTreeSet<NodeId>,
    callable: NodeId,
    chain: Vec<NodeId>,
) {
    match impacted.get(&callable) {
        None => {
            impacted.insert(callable.clone(), chain);
            work.insert(callable);
        }
        Some(existing) => {
            if (chain.len(), &chain) < (existing.len(), existing) {
                impacted.insert(callable.clone(), chain);
                work.insert(callable);
            }
        }
    }
}

/// The byte range of the callable with this id (the module container's range
/// as the fallback; the module is never expanded, so the fallback is only a
/// defensive bound).
fn callable_range(result: &fd_flow::RevisionAnalysisResult, id: &NodeId) -> std::ops::Range<usize> {
    result
        .callables
        .iter()
        .find(|callable| callable.id == *id)
        .map(|callable| callable.id.byte_range.clone())
        .unwrap_or_else(|| result.module.id.byte_range.clone())
}
