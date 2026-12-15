//! Execution-impact rail tests: real `fd_flow::analyze` inputs with changed
//! line ranges, fed to `fd_analysis::flow::resolve_file` and then
//! `fd_analysis::flow::execution_impact`, in the repo's integration-test style
//! (pure fixtures, no repositories, no I/O).

use std::path::Path;

use fd_analysis::flow::{
    FileResolution, ImpactBoundary, ImpactError, ImpactReport, Impacted, MAX_IMPACT_VISITS,
    TruthLevel, UnresolvedReason, execution_impact, resolve_file,
};
use fd_core::{Language, SourceRange};
use fd_flow::{CallKind, CallableKind, NodeId, RevisionAnalysisInput, RevisionSide, analyze};

/// One analyzed fixture plus its resolution and impact report, kept together
/// so tests can assert exact NodeIds of call sites and callables.
struct Fixture {
    result: fd_flow::RevisionAnalysisResult,
    resolution: FileResolution,
    report: ImpactReport,
}

fn input(
    side: RevisionSide,
    path: &str,
    src: &str,
    changed_lines: &[(usize, usize)],
) -> RevisionAnalysisInput {
    let changed_ranges: Vec<SourceRange> = changed_lines
        .iter()
        .map(|(start_line, end_line)| {
            SourceRange::new(0, src.len(), *start_line, *end_line).expect("valid line range")
        })
        .collect();
    RevisionAnalysisInput {
        side,
        path: path.as_bytes().to_vec(),
        language: Language::from_path(Path::new(path)),
        bytes: src.as_bytes().to_vec(),
        changed_ranges,
        present: true,
        suppression: None,
    }
}

fn fixture(side: RevisionSide, path: &str, src: &str, changed_lines: &[(usize, usize)]) -> Fixture {
    let result = analyze(&input(side, path, src, changed_lines)).expect("fixture must analyze");
    let resolution = resolve_file(&result);
    let report = execution_impact(&result, &resolution).expect("the rail must compute");
    Fixture {
        result,
        resolution,
        report,
    }
}

impl Fixture {
    /// The unique call site whose callee name is `callee`.
    fn site_id(&self, callee: &str) -> NodeId {
        let sites: Vec<&fd_flow::CallSite> = self
            .result
            .callsites
            .iter()
            .filter(|site| site.callee.as_deref() == Some(callee))
            .collect();
        assert_eq!(
            sites.len(),
            1,
            "exactly one call site with callee {callee:?}"
        );
        sites[0].id.clone()
    }

    /// The unique call site of kind `kind`.
    fn site_id_of_kind(&self, kind: CallKind) -> NodeId {
        let sites: Vec<&fd_flow::CallSite> = self
            .result
            .callsites
            .iter()
            .filter(|site| site.kind == kind)
            .collect();
        assert_eq!(sites.len(), 1, "exactly one call site of kind {kind:?}");
        sites[0].id.clone()
    }

    /// The unique callable named `name`.
    fn callable_id(&self, name: &str) -> NodeId {
        let ids: Vec<NodeId> = self
            .result
            .callables
            .iter()
            .filter(|callable| callable.name.as_deref() == Some(name))
            .map(|callable| callable.id.clone())
            .collect();
        assert_eq!(ids.len(), 1, "exactly one callable named {name:?}");
        ids[0].clone()
    }

    /// The unique closure callable.
    fn closure_id(&self) -> NodeId {
        let closures: Vec<&fd_flow::Callable> = self
            .result
            .callables
            .iter()
            .filter(|callable| callable.kind == CallableKind::Closure)
            .collect();
        assert_eq!(closures.len(), 1, "exactly one closure callable");
        closures[0].id.clone()
    }

    /// The `Impacted` entry for `callable`, if any.
    fn impacted_of(&self, callable: &NodeId) -> Option<&Impacted> {
        self.report
            .impacted
            .iter()
            .find(|impacted| &impacted.callable == callable)
    }

    /// The `ImpactBoundary` for `site`, if any.
    fn boundary_of(&self, site: &NodeId) -> Option<&ImpactBoundary> {
        self.report
            .boundaries
            .iter()
            .find(|boundary| &boundary.site == site)
    }

    /// The resolution of the unique call site whose callee name is `callee`.
    fn resolution_of_callee(&self, callee: &str) -> &fd_analysis::flow::Resolution {
        let id = self.site_id(callee);
        self.resolution
            .resolutions
            .iter()
            .find(|resolved| resolved.site == id)
            .expect("every call site has a resolution")
    }

    /// The resolution of the unique call site of kind `kind`.
    fn resolution_of_kind(&self, kind: CallKind) -> &fd_analysis::flow::Resolution {
        let id = self.site_id_of_kind(kind);
        self.resolution
            .resolutions
            .iter()
            .find(|resolved| resolved.site == id)
            .expect("every call site has a resolution")
    }
}

#[test]
fn direct_change_propagates_to_the_unique_caller_with_the_exact_chain() {
    let src = "\
function helper() {}
function caller() {
  helper();
}
";
    // Line 1 is helper's line: helper is the changed seed.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);
    let helper = fixture.callable_id("helper");
    let caller = fixture.callable_id("caller");
    let site = fixture.site_id("helper");
    // The module container is changed too (its range covers every line), and
    // sorts before any callable.
    assert_eq!(
        fixture.report.changed,
        vec![fixture.result.module.id.clone(), helper.clone()]
    );
    assert_eq!(
        fixture.report.impacted,
        vec![Impacted {
            callable: caller,
            via: vec![site, helper],
        }],
        "one level: the chain is exactly [site, callee]"
    );
    assert!(fixture.report.boundaries.is_empty());
}

#[test]
fn two_level_propagation_builds_the_full_evidence_chain() {
    let src = "\
function c() {}
function b() {
  c();
}
function a() {
  b();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);
    let c = fixture.callable_id("c");
    let b = fixture.callable_id("b");
    let a = fixture.callable_id("a");
    let site_bc = fixture.site_id("c");
    let site_ab = fixture.site_id("b");
    assert_eq!(
        fixture.report.changed,
        vec![fixture.result.module.id.clone(), c.clone()]
    );
    // impacted is sorted by NodeId: b's range starts before a's.
    assert_eq!(
        fixture.report.impacted,
        vec![
            Impacted {
                callable: b.clone(),
                via: vec![site_bc.clone(), c.clone()],
            },
            Impacted {
                callable: a,
                via: vec![site_ab, b, site_bc, c],
            },
        ],
        "a's chain reads [a's site, b, b's site, c] from a down to the seed"
    );
    assert!(fixture.report.boundaries.is_empty());
}

#[test]
fn a_changed_function_impacts_its_nested_closure() {
    let src = "\
function outer() {
  const x = 1;
  const inner = () => 1;
}
";
    // Line 2 changes outer but not the closure on line 3.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(2, 2)]);
    let outer = fixture.callable_id("outer");
    let closure = fixture.closure_id();
    assert_eq!(
        fixture.report.changed,
        vec![fixture.result.module.id.clone(), outer.clone()]
    );
    assert_eq!(
        fixture.report.impacted,
        vec![Impacted {
            callable: closure.clone(),
            via: vec![closure],
        }],
        "the containment hop contributes the inner callable's NodeId"
    );
    assert!(fixture.report.boundaries.is_empty());
}

#[test]
fn a_changed_closure_does_not_impact_its_enclosing_function_by_containment() {
    let src = "\
function outer() {
  const inner = () => 1;
}
function driver() {
  outer();
}
";
    // Line 2 changes the closure; outer's range also covers line 2, so outer
    // is in `changed` (the seed rule), but containment must NOT put it in
    // `impacted`.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(2, 2)]);
    let outer = fixture.callable_id("outer");
    let driver = fixture.callable_id("driver");
    let site = fixture.site_id("outer");
    assert!(
        fixture.report.changed.contains(&outer),
        "outer is changed because its range overlaps line 2"
    );
    assert!(
        fixture.impacted_of(&outer).is_none(),
        "the changed closure does not make its enclosing function impacted"
    );
    assert_eq!(
        fixture.report.impacted,
        vec![Impacted {
            callable: driver,
            via: vec![site, outer],
        }],
        "only the resolved edge driver -> outer propagates"
    );
}

#[test]
fn an_ambiguous_site_never_propagates_but_becomes_a_boundary() {
    let src = "\
function dup() {}
class A {
  dup() {}
}
function use() {
  dup();
}
";
    // Line 6 is the `dup();` call inside use(): use is the changed seed.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(6, 6)]);
    let use_fn = fixture.callable_id("use");
    let site = fixture.site_id("dup");
    assert_eq!(
        fixture.report.changed,
        vec![fixture.result.module.id.clone(), use_fn.clone()]
    );
    assert!(
        fixture.report.impacted.is_empty(),
        "Ambiguous fans out NO edge, so nothing becomes impacted"
    );
    assert_eq!(
        fixture.report.boundaries,
        vec![ImpactBoundary {
            site,
            level: TruthLevel::Ambiguous,
            reason: None,
        }],
        "the ambiguous site in a changed callable is a visible boundary"
    );
}

#[test]
fn every_unresolved_reason_is_a_boundary_and_never_propagates() {
    let src = "\
function use(obj, client, key) {
  missing();
  obj.m();
  client[key]();
  new Foo();
  (() => 1)();
}
";
    // Line 1 changes use(); the five sites below it all stop at a boundary.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);
    let use_fn = fixture.callable_id("use");
    assert_eq!(
        fixture.report.changed,
        vec![fixture.result.module.id.clone(), use_fn.clone()]
    );
    assert_eq!(
        fixture.report.boundaries.len(),
        5,
        "one boundary per unresolved site in the changed callable"
    );
    let missing = fixture.site_id("missing");
    let member = fixture.site_id_of_kind(CallKind::NoncomputedMember);
    let computed = fixture.site_id_of_kind(CallKind::Computed);
    let constructor = fixture.site_id_of_kind(CallKind::ConstructorCall);
    let anonymous = fixture.site_id_of_kind(CallKind::Unsupported);
    for (site, reason) in [
        (missing, UnresolvedReason::NoCandidateInFile),
        (member, UnresolvedReason::ReceiverUntyped),
        (computed, UnresolvedReason::BoundaryShape),
        (constructor, UnresolvedReason::ConstructorDeferred),
        (anonymous, UnresolvedReason::AnonymousCallee),
    ] {
        let boundary = fixture
            .boundary_of(&site)
            .expect("every unresolved site in a changed callable is a boundary");
        assert_eq!(boundary.level, TruthLevel::Unresolved);
        assert_eq!(boundary.reason, Some(reason));
    }
    // The only impact is the closure nested inside the changed `use` — none of
    // the unresolved sites propagated to a caller.
    let closure = fixture.closure_id();
    assert_eq!(
        fixture.report.impacted,
        vec![Impacted {
            callable: closure.clone(),
            via: vec![closure],
        }]
    );
}

#[test]
fn a_site_in_an_unchanged_unimpacted_caller_produces_no_boundary() {
    let src = "\
function helper() {}
function caller() {
  helper();
}
function untouched(obj) {
  obj.m();
  missing();
}
";
    // helper changed: caller becomes impacted through the resolved edge, but
    // untouched is neither changed nor impacted.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);
    let helper = fixture.callable_id("helper");
    let caller = fixture.callable_id("caller");
    let site = fixture.site_id("helper");
    assert_eq!(
        fixture.report.impacted,
        vec![Impacted {
            callable: caller,
            via: vec![site, helper],
        }]
    );
    assert!(
        fixture.report.boundaries.is_empty(),
        "obj.m() and missing() sit in untouched, which is out of scope: \
         a boundary in an unchanged, unimpacted callable is not emitted"
    );
}

#[test]
fn a_module_level_change_reports_the_module_without_cascading() {
    let src = "\
missing();
helper();
function helper() {}
function a() {}
function b() {}
";
    // Line 3 changes helper. The module-level `helper();` edge reaches the
    // module container, but the module never propagates, so a() and b() stay
    // untouched.
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(3, 3)]);
    let helper = fixture.callable_id("helper");
    assert_eq!(
        fixture.report.changed,
        vec![fixture.result.module.id.clone(), helper.clone()],
        "the module container appears in changed"
    );
    assert_eq!(
        fixture.report.impacted.len(),
        0,
        "module-level change does not cascade into every callable: \
         defining a callable is not executing it"
    );
    let missing = fixture.site_id("missing");
    assert_eq!(
        fixture.report.boundaries,
        vec![ImpactBoundary {
            site: missing,
            level: TruthLevel::Unresolved,
            reason: Some(UnresolvedReason::NoCandidateInFile),
        }],
        "a module-level unresolved site produces a boundary (the module is in changed)"
    );
}

#[test]
fn the_rail_never_crosses_revision_sides() {
    let src = "\
function helper() {}
function caller() {
  helper();
  missing();
}
";
    let mut reports = Vec::new();
    for side in [RevisionSide::Old, RevisionSide::New] {
        let fixture = fixture(side, "src/a.ts", src, &[(1, 1)]);
        for id in &fixture.report.changed {
            assert_eq!(id.side, side);
        }
        for impacted in &fixture.report.impacted {
            assert_eq!(impacted.callable.side, side);
            for id in &impacted.via {
                assert_eq!(id.side, side, "every chain element stays on its own side");
            }
        }
        for boundary in &fixture.report.boundaries {
            assert_eq!(boundary.site.side, side);
        }
        reports.push(fixture.report);
    }
    assert_ne!(
        reports[0], reports[1],
        "the old and new side never produce equal ids, so the reports differ"
    );
}

#[test]
fn the_rail_is_deterministic() {
    let src = "\
function helper() {}
function dup() {}
class A {
  dup() {}
}
function caller(obj) {
  helper();
  dup();
  missing();
  obj.m();
}
function outer() {
  const x = 1;
  const inner = () => 1;
}
";
    let result = analyze(&input(
        RevisionSide::New,
        "src/a.ts",
        src,
        &[(1, 1), (9, 9)],
    ))
    .expect("fixture must analyze");
    let resolution = resolve_file(&result);
    let first = execution_impact(&result, &resolution).expect("the rail must compute");
    let second = execution_impact(&result, &resolution).expect("the rail must compute");
    assert_eq!(first, second, "identical input gives an identical report");
    let again = analyze(&input(
        RevisionSide::New,
        "src/a.ts",
        src,
        &[(1, 1), (9, 9)],
    ))
    .expect("fixture must analyze");
    assert_eq!(
        first,
        execution_impact(&again, &resolve_file(&again)).expect("the rail must compute"),
        "a fresh analysis of the same bytes gives the same report"
    );
}

#[test]
fn exceeding_the_visit_budget_is_a_typed_error_never_a_partial_report() {
    assert_eq!(MAX_IMPACT_VISITS, 1_000_000);
    // 2000 nested closures on one line: every closure is changed (line 1), so
    // each of the 2000 seeds walks its contained callables, performing
    // 2000*1999/2 = 1,999,000 containment hops — far past the 1,000,000 budget.
    // The walk therefore fails with the typed error instead of a report.
    let depth = 2000;
    let src = format!("const f = {}1;\n", "() => ".repeat(depth));
    let result = analyze(&input(RevisionSide::New, "src/a.ts", &src, &[(1, 1)]))
        .expect("fixture must analyze");
    assert_eq!(result.callables.len(), depth);
    let resolution = resolve_file(&result);
    assert_eq!(
        execution_impact(&result, &resolution),
        Err(ImpactError::BudgetExhausted {
            visits: MAX_IMPACT_VISITS,
            limit: MAX_IMPACT_VISITS,
        }),
        "the budget is hit at exactly MAX_IMPACT_VISITS visits performed"
    );
}

#[test]
fn a_moderate_chain_stays_within_the_budget_and_returns_ok() {
    // 50 nested closures: 50*49/2 = 1225 containment hops, far below the
    // budget, so the rail completes with a report.
    let depth = 50;
    let src = format!("const f = {}1;\n", "() => ".repeat(depth));
    let fixture = fixture(RevisionSide::New, "src/a.ts", &src, &[(1, 1)]);
    assert_eq!(
        fixture.report.changed.len(),
        depth + 1,
        "all closures + module"
    );
    assert!(
        fixture.report.impacted.is_empty(),
        "every closure is already in `changed`, so nothing else is impacted"
    );
}

#[test]
fn the_rail_composes_with_resolve_file_on_a_fixture_mixing_all_outcomes() {
    let src = "\
function helper() {}
function dup() {}
class A {
  dup() {}
}
function caller(obj) {
  helper();
  dup();
  missing();
  obj.m();
}
function outer() {
  const inner = () => 1;
}
function untouched() {
  nope();
}
";
    // helper's line and the changed closure's line (line 13).
    let fixture = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1), (13, 13)]);

    // The resolution mixes one PossibleCall, one Ambiguous, one
    // NoCandidateInFile, and one ReceiverUntyped.
    let helper = fixture.resolution_of_callee("helper");
    assert_eq!(helper.level, TruthLevel::PossibleCall);
    assert_eq!(helper.callee, Some(fixture.callable_id("helper")));
    assert_eq!(
        fixture.resolution_of_callee("dup").level,
        TruthLevel::Ambiguous
    );
    assert_eq!(
        fixture.resolution_of_callee("missing").reason,
        Some(UnresolvedReason::NoCandidateInFile)
    );
    assert_eq!(
        fixture
            .resolution_of_kind(CallKind::NoncomputedMember)
            .reason,
        Some(UnresolvedReason::ReceiverUntyped)
    );

    // The changed seed: helper, the changed closure `inner`, its enclosing
    // `outer` (range overlap), and the module.
    let helper_id = fixture.callable_id("helper");
    let outer = fixture.callable_id("outer");
    let inner = fixture.closure_id();
    let mut expected_changed = vec![
        fixture.result.module.id.clone(),
        helper_id.clone(),
        outer.clone(),
        inner.clone(),
    ];
    expected_changed.sort();
    assert_eq!(fixture.report.changed, expected_changed);

    // The one resolved edge propagates: caller is impacted via [site, helper].
    let caller = fixture.callable_id("caller");
    let site = fixture.site_id("helper");
    assert_eq!(
        fixture.report.impacted,
        vec![Impacted {
            callable: caller.clone(),
            via: vec![site, helper_id],
        }]
    );

    // caller is impacted, so its Ambiguous / NoCandidateInFile /
    // ReceiverUntyped sites become boundaries; untouched's NoCandidateInFile
    // site is out of scope and stays invisible.
    let dup = fixture.site_id("dup");
    let missing = fixture.site_id("missing");
    let member = fixture.site_id_of_kind(CallKind::NoncomputedMember);
    let nope = fixture.site_id("nope");
    let mut expected_boundaries = vec![
        ImpactBoundary {
            site: dup,
            level: TruthLevel::Ambiguous,
            reason: None,
        },
        ImpactBoundary {
            site: missing,
            level: TruthLevel::Unresolved,
            reason: Some(UnresolvedReason::NoCandidateInFile),
        },
        ImpactBoundary {
            site: member,
            level: TruthLevel::Unresolved,
            reason: Some(UnresolvedReason::ReceiverUntyped),
        },
    ];
    expected_boundaries.sort_by(|a, b| a.site.cmp(&b.site));
    assert_eq!(fixture.report.boundaries, expected_boundaries);
    assert!(fixture.boundary_of(&nope).is_none());
}

#[test]
fn a_resolution_from_the_other_side_is_a_typed_mismatch_not_a_report() {
    let src = "function g() { return 1; }\nfunction f() { g(); }\n";
    let old = fixture(RevisionSide::Old, "src/a.ts", src, &[(1, 1)]);
    let new = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);

    // The engine always pairs one result with its own resolution; a caller
    // that pairs across sides gets a typed failure, never a silently
    // incomplete report (the sides' NodeIds cannot join, so the rail would
    // otherwise report an empty impact for a changed callable).
    // A whole-resolution mismatch trips the resolution's own side check
    // first (node: None); per-node mismatches are isolated in
    // a_wrong_caller_or_candidate_alone_is_a_typed_mismatch.
    match execution_impact(&old.result, &new.resolution) {
        Err(ImpactError::MismatchedInputs { node: None }) => {}
        other => panic!("expected a top-level MismatchedInputs, got {other:?}"),
    }
    match execution_impact(&new.result, &old.resolution) {
        Err(ImpactError::MismatchedInputs { node: None }) => {}
        other => panic!("expected a top-level MismatchedInputs, got {other:?}"),
    }
}

#[test]
fn a_resolution_from_another_path_is_a_typed_mismatch_not_a_report() {
    let src = "function g() { return 1; }\nfunction f() { g(); }\n";
    let here = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);
    let there = fixture(RevisionSide::New, "src/b.ts", src, &[(1, 1)]);

    match execution_impact(&here.result, &there.resolution) {
        Err(ImpactError::MismatchedInputs { node: None }) => {}
        other => panic!("expected a top-level MismatchedInputs, got {other:?}"),
    }
    // The correctly paired inputs still compute.
    assert!(execution_impact(&here.result, &here.resolution).is_ok());
}

#[test]
fn an_empty_resolution_from_the_other_side_is_a_typed_mismatch() {
    // A file with no call sites resolves to zero entries, but its top-level
    // side/path still identify the wrong file-revision: pairing it with a
    // result that does have calls must fail closed, not silently report no
    // impact.
    let src = "function g() { return 1; }\nfunction f() { g(); }\n";
    let with_calls = fixture(RevisionSide::Old, "src/a.ts", src, &[(1, 1)]);
    let empty_new_side = fixture(
        RevisionSide::New,
        "src/a.ts",
        "export const x = 1;\n",
        &[(1, 1)],
    );
    assert!(
        empty_new_side.resolution.resolutions.is_empty(),
        "the fixture must resolve to zero call sites"
    );

    match execution_impact(&with_calls.result, &empty_new_side.resolution) {
        Err(ImpactError::MismatchedInputs { node: None }) => {}
        other => panic!("expected a top-level MismatchedInputs (node None), got {other:?}"),
    }
}

#[test]
fn a_wrong_caller_or_candidate_alone_is_a_typed_mismatch() {
    // Pin each chain link independently: with only the caller wrong, and
    // with only a candidate wrong, the pairing must still fail closed.
    let src = "function g() { return 1; }\nfunction f() { g(); }\n";
    let old = fixture(RevisionSide::Old, "src/a.ts", src, &[(1, 1)]);
    let new = fixture(RevisionSide::New, "src/a.ts", src, &[(1, 1)]);
    let wrong_side_node = new.result.module.id.clone();

    let mut wrong_caller = old.resolution.clone();
    wrong_caller.resolutions[0].caller = wrong_side_node.clone();
    match execution_impact(&old.result, &wrong_caller) {
        Err(ImpactError::MismatchedInputs { node: Some(node) }) => {
            assert_eq!(node.side, RevisionSide::New);
        }
        other => panic!("expected a caller mismatch, got {other:?}"),
    }

    let mut wrong_candidate = old.resolution.clone();
    wrong_candidate.resolutions[0].candidates = vec![wrong_side_node];
    match execution_impact(&old.result, &wrong_candidate) {
        Err(ImpactError::MismatchedInputs { node: Some(node) }) => {
            assert_eq!(node.side, RevisionSide::New);
        }
        other => panic!("expected a candidate mismatch, got {other:?}"),
    }
}
