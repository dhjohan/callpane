//! Cross-file resolution and graph-impact tests (S11B, ADR 0010): real
//! `fd_flow::analyze` inputs assembled into a per-side `ModuleGraph` by
//! hand (no repositories, no I/O), fed to
//! `fd_analysis::flow::resolve_file_with_graph` and
//! `execution_impact_graph`.

use std::collections::BTreeMap;
use std::path::Path;

use fd_analysis::flow::{
    FileResolution, ImpactError, Resolution, TruthLevel, UnresolvedReason, execution_impact_graph,
    resolve_file_with_graph,
};
use fd_analysis::module_graph::{ModuleGraph, specifier_candidates};
use fd_core::{Language, SourceRange};
use fd_flow::{NodeId, RevisionAnalysisInput, RevisionSide, analyze};

fn analyzed(
    side: RevisionSide,
    path: &str,
    src: &str,
    changed_lines: &[(usize, usize)],
) -> fd_flow::RevisionAnalysisResult {
    let changed_ranges: Vec<SourceRange> = changed_lines
        .iter()
        .map(|(start, end)| SourceRange::new(0, src.len(), *start, *end).expect("valid range"))
        .collect();
    analyze(&RevisionAnalysisInput {
        side,
        path: path.as_bytes().to_vec(),
        language: Language::from_path(Path::new(path)),
        bytes: src.as_bytes().to_vec(),
        changed_ranges,
        present: true,
        suppression: None,
    })
    .expect("fixture must analyze")
}

fn unchanged(side: RevisionSide, path: &str, src: &str) -> fd_flow::RevisionAnalysisResult {
    analyzed(side, path, src, &[])
}

fn graph_of(side: RevisionSide, results: Vec<fd_flow::RevisionAnalysisResult>) -> ModuleGraph {
    let mut graph = ModuleGraph::new(side);
    for result in results {
        graph.insert(result);
    }
    graph
}

fn site_by_callee(
    result: &fd_flow::RevisionAnalysisResult,
    resolution: &FileResolution,
    callee: &str,
) -> Resolution {
    let sites: Vec<&fd_flow::CallSite> = result
        .callsites
        .iter()
        .filter(|site| site.callee.as_deref() == Some(callee))
        .collect();
    assert_eq!(sites.len(), 1, "one site calling {callee:?} in fixture");
    resolution
        .resolutions
        .iter()
        .find(|resolved| resolved.site == sites[0].id)
        .expect("every site has a resolution")
        .clone()
}

fn callable_named(result: &fd_flow::RevisionAnalysisResult, name: &str) -> NodeId {
    result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("callable {name} must exist: {result:?}"))
        .id
        .clone()
}

#[test]
fn specifier_candidates_follow_adr_order_and_stay_in_root() {
    let candidates = specifier_candidates(b"src/deep/main.ts", "../util");
    assert_eq!(candidates[0], b"src/util".as_slice());
    assert_eq!(candidates[1], b"src/util.ts".as_slice());
    assert_eq!(candidates[2], b"src/util.tsx".as_slice());
    assert_eq!(candidates[8], b"src/util.cjs".as_slice());
    assert_eq!(candidates[9], b"src/util/index.ts".as_slice());
    assert_eq!(candidates.len(), 17);

    // Exact bytes win probing order for an explicit extension.
    let explicit = specifier_candidates(b"src/main.ts", "./b.ts");
    assert_eq!(explicit[0], b"src/b.ts".as_slice());

    // Root-level importer and directory index.
    let root = specifier_candidates(b"main.ts", "./lib");
    assert_eq!(root[0], b"lib".as_slice());
    assert_eq!(root[9], b"lib/index.ts".as_slice());

    // Bare, absolute, and escaping specifiers resolve to nothing.
    assert!(specifier_candidates(b"src/main.ts", "react").is_empty());
    assert!(specifier_candidates(b"src/main.ts", "@scope/pkg").is_empty());
    assert!(specifier_candidates(b"src/main.ts", "/abs/path").is_empty());
    assert!(specifier_candidates(b"src/main.ts", "../../outside").is_empty());
    assert!(specifier_candidates(b"main.ts", "../outside").is_empty());
}

#[test]
fn a_named_import_resolves_to_the_exact_external_callable() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolution = resolve_file_with_graph(&a, &graph);
    let resolved = site_by_callee(&a, &resolution, "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected.clone()));
    assert_eq!(resolved.candidates, vec![expected]);
    assert_eq!(resolved.reason, None);
    assert_eq!(resolved.callee.as_ref().expect("callee").path, b"src/b.ts");
}

#[test]
fn an_aliased_import_binds_to_the_source_name() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g as h } from \"./b\";\nexport function f() { h(); }\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolution = resolve_file_with_graph(&a, &graph);
    let resolved = site_by_callee(&a, &resolution, "h");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_default_import_resolves_named_and_anonymous_defaults() {
    // Named default function.
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import chosen from \"./b\";\nexport function f() { chosen(); }\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export default function impl() { return 1; }\n",
    );
    let expected = callable_named(&b, "impl");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "chosen");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));

    // Anonymous default arrow: no callable name, identity is the NodeId.
    let a2 = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import fallback from \"./c\";\nexport function f() { fallback(); }\n",
    );
    let c = unchanged(RevisionSide::New, "src/c.ts", "export default () => 1;\n");
    let anon = c
        .exports
        .iter()
        .find_map(|edge| match edge {
            fd_flow::ExportBinding::Local {
                exported_name,
                callable,
            } if exported_name == "default" => Some(callable.clone()),
            _ => None,
        })
        .expect("anonymous default must be a local export edge");
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), c]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "fallback");
    assert_eq!(resolved2.level, TruthLevel::PossibleCall);
    assert_eq!(resolved2.callee, Some(anon));
}

#[test]
fn reexport_chains_forward_the_source_name() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { renamed } from \"./barrel\";\nexport function f() { renamed(); }\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export { g as renamed } from \"./b\";\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "renamed");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn an_imported_binding_reexported_by_list_resolves_through() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./barrel\";\nexport function f() { g(); }\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "import { g } from \"./b\";\nexport { g };\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_unique_star_reexport_resolves_but_default_never_comes_through_a_star() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./barrel\";\nexport function f() { g(); }\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export * from \"./b\";\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\nexport default function impl() { return 2; }\n",
    );
    let expected = callable_named(&b, "g");
    let graph = graph_of(
        RevisionSide::New,
        vec![a.clone(), barrel.clone(), b.clone()],
    );
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));

    // The barrel's star does not forward b's default.
    let a2 = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import impl from \"./barrel\";\nexport function f() { impl(); }\n",
    );
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), barrel.clone(), b]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "impl");
    assert_eq!(resolved2.level, TruthLevel::Unresolved);
    assert_eq!(resolved2.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert!(resolved2.candidates.is_empty());
}

#[test]
fn explicit_exports_shadow_star_reexports_including_non_callable_ones() {
    // Non-callable explicit `f` shadows the star's callable `f`: no edge.
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { f } from \"./barrel\";\nexport function caller() { f(); }\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export const f = 1;\nexport * from \"./b\";\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function f() { return 1; }\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert!(resolved.candidates.is_empty(), "{resolved:?}");

    // Callable explicit `f` wins over the star's different `f`, uniquely.
    let barrel2 = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export function f() { return 0; }\nexport * from \"./b\";\n",
    );
    let b2 = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function f() { return 1; }\n",
    );
    let expected = callable_named(&barrel2, "f");
    let graph2 = graph_of(RevisionSide::New, vec![a.clone(), barrel2, b2]);
    let resolved2 = site_by_callee(&a, &resolve_file_with_graph(&a, &graph2), "f");
    assert_eq!(resolved2.level, TruthLevel::PossibleCall);
    assert_eq!(resolved2.callee, Some(expected));
}

#[test]
fn a_diamond_reexport_deduplicates_to_one_candidate() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./top\";\nexport function f() { g(); }\n",
    );
    let top = unchanged(
        RevisionSide::New,
        "src/top.ts",
        "export * from \"./left\";\nexport * from \"./right\";\n",
    );
    let left = unchanged(
        RevisionSide::New,
        "src/left.ts",
        "export * from \"./base\";\n",
    );
    let right = unchanged(
        RevisionSide::New,
        "src/right.ts",
        "export * from \"./base\";\n",
    );
    let base = unchanged(
        RevisionSide::New,
        "src/base.ts",
        "export function g() { return 1; }\n",
    );
    let expected = callable_named(&base, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), top, left, right, base]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.candidates, vec![expected]);
}

#[test]
fn two_distinct_star_candidates_are_ambiguous_without_fanout() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./top\";\nexport function f() { g(); }\n",
    );
    let top = unchanged(
        RevisionSide::New,
        "src/top.ts",
        "export * from \"./left\";\nexport * from \"./right\";\n",
    );
    let left = unchanged(
        RevisionSide::New,
        "src/left.ts",
        "export function g() { return 1; }\n",
    );
    let right = unchanged(
        RevisionSide::New,
        "src/right.ts",
        "export function g() { return 2; }\n",
    );
    let mut expected = vec![callable_named(&left, "g"), callable_named(&right, "g")];
    expected.sort();
    let graph = graph_of(RevisionSide::New, vec![a.clone(), top, left, right]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Ambiguous);
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, expected);
}

#[test]
fn cyclic_reexports_terminate_without_a_candidate() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./x\";\nexport function f() { g(); }\n",
    );
    let x = unchanged(RevisionSide::New, "src/x.ts", "export * from \"./y\";\n");
    let y = unchanged(RevisionSide::New, "src/y.ts", "export * from \"./x\";\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), x, y]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert!(resolved.candidates.is_empty());
}

#[test]
fn missing_bare_and_unavailable_imports_stay_unresolved() {
    // Missing file: not in the graph at all.
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./missing\";\nexport function f() { g(); }\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));

    // Bare specifier: never resolved in this slice.
    let a_bare = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"react\";\nexport function f() { g(); }\n",
    );
    let graph_bare = graph_of(RevisionSide::New, vec![a_bare.clone()]);
    let resolved_bare =
        site_by_callee(&a_bare, &resolve_file_with_graph(&a_bare, &graph_bare), "g");
    assert_eq!(resolved_bare.level, TruthLevel::Unresolved);
    assert_eq!(
        resolved_bare.reason,
        Some(UnresolvedReason::NoCandidateInFile)
    );

    // Existing but unavailable target: incomplete, still unresolved.
    let mut graph_un = graph_of(RevisionSide::New, vec![a.clone()]);
    graph_un.mark_unavailable(b"src/missing.ts");
    let resolved_un = site_by_callee(&a, &resolve_file_with_graph(&a, &graph_un), "g");
    assert_eq!(resolved_un.level, TruthLevel::Unresolved);
    assert_eq!(
        resolved_un.reason,
        Some(UnresolvedReason::NoCandidateInFile)
    );
}

#[test]
fn a_local_candidate_competing_with_an_import_is_ambiguous() {
    // No lexical scope at this tier: a nested same-named callable and the
    // imported binding are both candidates.
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        concat!(
            "import { g } from \"./b\";\n",
            "export function f() { function g() { return 0; } g(); }\n",
        ),
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let local = callable_named(&a, "g");
    let imported = callable_named(&b, "g");
    let mut expected = vec![local, imported];
    expected.sort();
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Ambiguous);
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, expected);
}

#[test]
fn an_incomplete_import_poisons_a_unique_local_candidate() {
    // The import cannot be searched (missing module), so the unique local
    // candidate must not be claimed: uniqueness is unproven.
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        concat!(
            "import { g } from \"./missing\";\n",
            "export function f() { function g() { return 0; } g(); }\n",
        ),
    );
    let local = callable_named(&a, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, vec![local]);
}

#[test]
fn namespace_member_and_constructor_shapes_stay_boundaries_with_a_graph() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        concat!(
            "import * as ns from \"./b\";\n",
            "export function f() { ns.g(); }\n",
            "export function h() { new ns.g(); }\n",
        ),
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolution = resolve_file_with_graph(&a, &graph);
    let by_kind = |kind: fd_flow::CallKind| {
        let site = a
            .callsites
            .iter()
            .find(|site| site.kind == kind)
            .expect("fixture site of kind");
        resolution
            .resolutions
            .iter()
            .find(|resolved| resolved.site == site.id)
            .expect("every site has a resolution")
            .clone()
    };
    let member = by_kind(fd_flow::CallKind::NoncomputedMember);
    assert_eq!(member.level, TruthLevel::Unresolved);
    assert_eq!(member.reason, Some(UnresolvedReason::ReceiverUntyped));
    let constructor = by_kind(fd_flow::CallKind::ConstructorCall);
    assert_eq!(constructor.level, TruthLevel::Unresolved);
    assert_eq!(
        constructor.reason,
        Some(UnresolvedReason::ConstructorDeferred)
    );
}

#[test]
fn resolution_never_crosses_sides_through_a_graph() {
    let old_a = unchanged(
        RevisionSide::Old,
        "src/a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\n",
    );
    let new_b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let new_graph = graph_of(RevisionSide::New, vec![new_b]);
    let resolution = resolve_file_with_graph(&old_a, &new_graph);
    let resolved = site_by_callee(&old_a, &resolution, "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.callee, None);
}

#[test]
fn graph_impact_propagates_across_files_with_exact_chains() {
    let c = analyzed(
        RevisionSide::New,
        "src/c.ts",
        "export function helper() {\n  return 1;\n}\n",
        &[(2, 2)],
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "import { helper } from \"./c\";\nexport function gb() { helper(); }\n",
    );
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { gb } from \"./b\";\nexport function ga() { gb(); }\n",
    );
    let c_helper = callable_named(&c, "helper");
    let gb = callable_named(&b, "gb");
    let ga = callable_named(&a, "ga");
    let site_b = b.callsites[0].id.clone();
    let site_a = a.callsites[0].id.clone();

    let graph = graph_of(RevisionSide::New, vec![a.clone(), b.clone(), c.clone()]);
    let mut resolutions: BTreeMap<Vec<u8>, FileResolution> = BTreeMap::new();
    for result in [&a, &b, &c] {
        resolutions.insert(
            result.module.id.path.clone(),
            resolve_file_with_graph(result, &graph),
        );
    }
    let report = execution_impact_graph(&graph, &resolutions).expect("graph rail must compute");
    assert!(report.changed.contains(&c_helper), "{report:?}");

    let gb_impacted = report
        .impacted
        .iter()
        .find(|impacted| impacted.callable == gb)
        .expect("gb impacted through the cross-file edge");
    assert_eq!(gb_impacted.via, vec![site_b.clone(), c_helper.clone()]);

    let ga_impacted = report
        .impacted
        .iter()
        .find(|impacted| impacted.callable == ga)
        .expect("ga transitively impacted");
    assert_eq!(
        ga_impacted.via,
        vec![site_a, gb.clone(), site_b, c_helper.clone()]
    );
    assert!(report.boundaries.is_empty(), "{report:?}");
}

#[test]
fn graph_impact_rejects_cross_side_and_unknown_external_pairings() {
    let a_new = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\n",
    );
    let b_new = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let a_old = unchanged(
        RevisionSide::Old,
        "src/a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a_new.clone(), b_new.clone()]);
    let mut resolutions: BTreeMap<Vec<u8>, FileResolution> = BTreeMap::new();
    resolutions.insert(
        b"src/a.ts".to_vec(),
        resolve_file_with_graph(&a_old, &graph),
    );
    resolutions.insert(
        b"src/b.ts".to_vec(),
        resolve_file_with_graph(&b_new, &graph),
    );
    match execution_impact_graph(&graph, &resolutions) {
        Err(ImpactError::MismatchedInputs { .. }) => {}
        other => panic!("expected typed mismatch, got {other:?}"),
    }

    // A tampered same-side callee that does not exist in the graph fails
    // too: side alone cannot catch it, graph membership must.
    let mut resolutions2: BTreeMap<Vec<u8>, FileResolution> = BTreeMap::new();
    resolutions2.insert(
        b"src/a.ts".to_vec(),
        resolve_file_with_graph(&a_new, &graph),
    );
    let mut b_resolution = resolutions2
        .get(b"src/a.ts".as_slice())
        .cloned()
        .expect("a resolution present");
    let foreign = NodeId {
        side: RevisionSide::New,
        path: b"src/foreign.ts".to_vec(),
        kind: fd_flow::NodeKind::Callable(fd_flow::CallableKind::Function),
        byte_range: 0..1,
        ordinal: 0,
    };
    b_resolution.resolutions[0].callee = Some(foreign);
    resolutions2.insert(b"src/a.ts".to_vec(), b_resolution);
    resolutions2.insert(
        b"src/b.ts".to_vec(),
        resolve_file_with_graph(&b_new, &graph),
    );
    match execution_impact_graph(&graph, &resolutions2) {
        Err(ImpactError::MismatchedInputs { .. }) => {}
        other => panic!("expected typed mismatch for foreign callee, got {other:?}"),
    }
}

#[test]
fn an_escaped_import_specifier_poisons_a_unique_local_candidate() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        concat!(
            "import { g } from \"./b\\u0067\";\n",
            "export function f() { function g() { return 0; } g(); }\n",
        ),
    );
    let local = callable_named(&a, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, vec![local]);
}

#[test]
fn a_destructured_export_shadows_a_star_of_the_same_name() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { f } from \"./barrel\";\nexport function caller() { f(); }\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export const { f } = { f: 1 };\nexport * from \"./b\";\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function f() { return 1; }\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_module_graph_refuses_a_foreign_side_module() {
    let old_b = unchanged(
        RevisionSide::Old,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let mut graph = ModuleGraph::new(RevisionSide::New);
    graph.insert(old_b);
    assert!(
        graph.get(b"src/b.ts").is_none(),
        "an Old module must never enter a New graph"
    );
    assert!(graph.modules().is_empty());
}

#[test]
fn graph_impact_requires_a_resolution_for_every_site() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\n",
    );
    let b = analyzed(
        RevisionSide::New,
        "src/b.ts",
        "export function g() {\n  return 1;\n}\n",
        &[(2, 2)],
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b.clone()]);
    let mut resolutions: BTreeMap<Vec<u8>, FileResolution> = BTreeMap::new();
    // a's resolution omits its only site: the walk must fail closed
    // instead of silently reporting no impact.
    resolutions.insert(
        b"src/a.ts".to_vec(),
        FileResolution {
            path: b"src/a.ts".to_vec(),
            side: RevisionSide::New,
            resolutions: Vec::new(),
        },
    );
    resolutions.insert(b"src/b.ts".to_vec(), resolve_file_with_graph(&b, &graph));
    match execution_impact_graph(&graph, &resolutions) {
        Err(ImpactError::MismatchedInputs { node: None }) => {}
        other => panic!("expected typed mismatch for missing site resolution, got {other:?}"),
    }
}

#[test]
fn an_escaped_barrel_reexport_poisons_the_importers_local_candidate() {
    // The barrel's explicit re-export source is escaped: occupancy stops
    // the star, but the name's real source was never searched, so the
    // importer's nested local f must not be claimed either.
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        concat!(
            "import { f } from \"./barrel\";\n",
            "export function caller() { function f() { return 0; } f(); }\n",
        ),
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export { f } from \"./x\\u0079\";\nexport * from \"./b\";\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function f() { return 1; }\n",
    );
    let local = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, vec![local]);
}

#[test]
fn an_escaped_barrel_star_poisons_the_importers_local_candidate() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        concat!(
            "import { f } from \"./barrel\";\n",
            "export function caller() { function f() { return 0; } f(); }\n",
        ),
    );
    let barrel = unchanged(
        RevisionSide::New,
        "src/barrel.ts",
        "export * from \"./b\\u0067\";\n",
    );
    let local = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, vec![local]);
}

#[test]
fn graph_resolution_is_deterministic() {
    let a = unchanged(
        RevisionSide::New,
        "src/a.ts",
        "import { g } from \"./b\";\nexport function f() { g(); }\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "src/b.ts",
        "export function g() { return 1; }\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    assert_eq!(
        resolve_file_with_graph(&a, &graph),
        resolve_file_with_graph(&a, &graph)
    );
}

#[test]
fn python_specifier_candidates_are_package_first_and_root_contained() {
    let absolute = specifier_candidates(b"src/main.py", "pkg.sub");
    assert_eq!(
        absolute,
        vec![b"pkg/sub/__init__.py".as_slice(), b"pkg/sub.py".as_slice(),]
    );
    // Relative from a plain module: anchor is its package directory.
    let relative = specifier_candidates(b"pkg/sub/mod.py", "..other");
    assert_eq!(
        relative,
        vec![
            b"pkg/other/__init__.py".as_slice(),
            b"pkg/other.py".as_slice(),
        ]
    );
    // From __init__.py itself: one dot is the package directory.
    let dots_only = specifier_candidates(b"pkg/__init__.py", ".");
    assert_eq!(dots_only, vec![b"pkg/__init__.py".as_slice()]);
    let sibling = specifier_candidates(b"pkg/__init__.py", ".sub");
    assert_eq!(
        sibling,
        vec![b"pkg/sub/__init__.py".as_slice(), b"pkg/sub.py".as_slice(),]
    );
    // Root-level importer has no package: relative imports resolve nowhere.
    assert!(specifier_candidates(b"main.py", ".mod").is_empty());
    // Beyond the top-level package and above the root: nothing.
    assert!(specifier_candidates(b"pkg/mod.py", "..mod").is_empty());
    assert!(specifier_candidates(b"pkg/mod.py", "../../mod").is_empty());
    // Invalid segments never probe.
    assert!(specifier_candidates(b"pkg/mod.py", ".1bad").is_empty());
    assert!(specifier_candidates(b"pkg/mod.py", "pkg..sub").is_empty());
    assert!(specifier_candidates(b"pkg/mod.py", "").is_empty());
}

#[test]
fn a_python_from_import_resolves_to_the_exact_external_function() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import g\ndata = 1\ndef f():\n    g()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def g():\n    return 1\n");
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
    assert_eq!(resolved.callee.as_ref().expect("callee").path, b"b.py");
}

#[test]
fn a_python_aliased_from_import_binds_to_the_source_name() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import g as h\ndef f():\n    h()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def g():\n    return 1\n");
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "h");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_package_init_reexport_resolves_through_to_the_implementation() {
    let a = unchanged(
        RevisionSide::New,
        "pkg/a.py",
        "from . import g\ndef f():\n    g()\n",
    );
    let init = unchanged(
        RevisionSide::New,
        "pkg/__init__.py",
        "from .impl import g\n",
    );
    let impl_module = unchanged(RevisionSide::New, "pkg/impl.py", "def g():\n    return 1\n");
    let expected = callable_named(&impl_module, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), init, impl_module]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_package_attribute_wins_over_a_same_named_submodule() {
    let a = unchanged(
        RevisionSide::New,
        "main.py",
        "from pkg import f\ndef caller():\n    f()\n",
    );
    let init = unchanged(
        RevisionSide::New,
        "pkg/__init__.py",
        "def f():\n    return 0\n",
    );
    let sub = unchanged(RevisionSide::New, "pkg/f.py", "def f():\n    return 1\n");
    let expected = callable_named(&init, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), init, sub]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_submodule_binding_is_not_a_callable_candidate() {
    let a = unchanged(
        RevisionSide::New,
        "main.py",
        "from pkg import sub\ndef caller():\n    sub()\n",
    );
    let init = unchanged(RevisionSide::New, "pkg/__init__.py", "VALUE = 1\n");
    let sub = unchanged(RevisionSide::New, "pkg/sub.py", "def f():\n    return 1\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), init, sub]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "sub");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_namespace_package_submodule_resolves_without_an_init_file() {
    let a = unchanged(
        RevisionSide::New,
        "main.py",
        "from pkg.sub import g\ndef f():\n    g()\n",
    );
    let sub = unchanged(RevisionSide::New, "pkg/sub.py", "def g():\n    return 1\n");
    let expected = callable_named(&sub, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), sub]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn python_star_imports_honor_all_then_public_names() {
    let target = "def pub():\n    return 1\n\ndef _priv():\n    return 2\n";
    // With __all__ = ['_priv']: only the private name is star-bound.
    let with_all = unchanged(
        RevisionSide::New,
        "b.py",
        &format!("{target}\n__all__ = ['_priv']\n"),
    );
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef f():\n    _priv()\n    pub()\n",
    );
    let priv_id = callable_named(&with_all, "_priv");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), with_all]);
    let resolution = resolve_file_with_graph(&a, &graph);
    let priv_resolved = site_by_callee(&a, &resolution, "_priv");
    assert_eq!(priv_resolved.level, TruthLevel::PossibleCall);
    assert_eq!(priv_resolved.callee, Some(priv_id));
    let pub_resolved = site_by_callee(&a, &resolution, "pub");
    assert_eq!(pub_resolved.level, TruthLevel::Unresolved);
    assert!(pub_resolved.candidates.is_empty(), "{pub_resolved:?}");

    // Without __all__: public names only.
    let no_all = unchanged(RevisionSide::New, "b.py", target);
    let pub_id = callable_named(&no_all, "pub");
    let graph2 = graph_of(RevisionSide::New, vec![a.clone(), no_all]);
    let resolution2 = resolve_file_with_graph(&a, &graph2);
    assert_eq!(site_by_callee(&a, &resolution2, "pub").callee, Some(pub_id));
    let priv2 = site_by_callee(&a, &resolution2, "_priv");
    assert_eq!(priv2.level, TruthLevel::Unresolved);
    assert!(priv2.candidates.is_empty(), "{priv2:?}");
}

#[test]
fn python_star_import_empty_all_binds_nothing_and_dynamic_all_poisons() {
    // __all__ = [] proves nothing is bound, so a local candidate stands.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef f():\n    def g():\n        return 0\n    g()\n",
    );
    let local = callable_named(&a, "g");
    let empty_all = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = []\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), empty_all]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(local.clone()));

    // Dynamic __all__: the star source is unsearchable, so the local
    // candidate must not be claimed.
    let dynamic = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = NAMES\n",
    );
    let graph2 = graph_of(RevisionSide::New, vec![a.clone(), dynamic]);
    let resolved2 = site_by_callee(&a, &resolve_file_with_graph(&a, &graph2), "g");
    assert_eq!(resolved2.level, TruthLevel::Unresolved);
    assert_eq!(resolved2.candidates, vec![local]);
}

#[test]
fn a_later_star_import_rebinds_an_earlier_star_candidate() {
    // Python executes star imports in order: `from one import *` binds f to
    // one.f, then `from two import *` rebinds it to two.f. The call reaches
    // the later binding, never the union of both.
    let one = unchanged(RevisionSide::New, "one.py", "def f():\n    return 1\n");
    let two = unchanged(RevisionSide::New, "two.py", "def f():\n    return 2\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from one import *\nfrom two import *\ndef caller():\n    f()\n",
    );
    let expected = callable_named(&two, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), one, two]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected), "{resolved:?}");
}

#[test]
fn a_later_star_non_callable_binding_erases_the_earlier_star_candidate() {
    // `two.py` rebinds f to a non-callable: the earlier star's callable is
    // shadowed, so claiming it would be a wrong edge.
    let one = unchanged(RevisionSide::New, "one.py", "def f():\n    return 1\n");
    let two = unchanged(RevisionSide::New, "two.py", "f = 1\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from one import *\nfrom two import *\ndef caller():\n    f()\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), one, two]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_later_star_that_does_not_bind_keeps_the_earlier_candidate() {
    // A star import that does not bind the name leaves the earlier binding
    // in place - order matters, but only a real rebinding replaces.
    let one = unchanged(RevisionSide::New, "one.py", "def f():\n    return 1\n");
    let two = unchanged(RevisionSide::New, "two.py", "def g():\n    return 2\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from one import *\nfrom two import *\ndef caller():\n    f()\n",
    );
    let expected = callable_named(&one, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), one, two]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected), "{resolved:?}");
}

#[test]
fn a_repeated_star_import_rebinds_back_to_the_first_source() {
    // Python executes star imports in source order, so `from one import *`,
    // then `from two import *`, then `from one import *` again leaves f bound
    // to one.f. The ordered binding log must keep every star occurrence:
    // collapsing the repeated `StarReExport { one }` would let the middle two
    // binding masquerade as the final one -- a wrong PossibleCall edge.
    let one = unchanged(RevisionSide::New, "one.py", "def f():\n    return 1\n");
    let two = unchanged(RevisionSide::New, "two.py", "def f():\n    return 2\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from one import *\nfrom two import *\nfrom one import *\ndef caller():\n    f()\n",
    );
    let expected = callable_named(&one, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), one, two]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected), "{resolved:?}");
}

#[test]
fn a_repeated_named_import_rebinds_back_to_the_first_source() {
    // Same last-binding-wins rule for named imports: each `from one import f`
    // records a ReExport binding, so a third identical import after
    // `from two import f` must rebind f to one.f. Deduplicating the repeated
    // ReExport would end the last-binding scan at two -- a wrong edge.
    let one = unchanged(RevisionSide::New, "one.py", "def f():\n    return 1\n");
    let two = unchanged(RevisionSide::New, "two.py", "def f():\n    return 2\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from one import f\nfrom two import f\nfrom one import f\ndef caller():\n    f()\n",
    );
    let expected = callable_named(&one, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), one, two]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected), "{resolved:?}");
}

#[test]
fn a_local_rebound_back_after_an_import_is_not_deduplicated_away() {
    // `def f` binds f to a.py:f; `g = f` aliases it; `from two import f`
    // rebinds f to two.f; `f = g` rebinds f BACK to a.py:f. The final
    // `Local{f, c1}` is identical to the first, but it is a distinct, later
    // positional event: dropping it would let the intervening import
    // masquerade as the final binding (a wrong PossibleCall to two.py:f
    // while runtime reaches a.py:f).
    let two = unchanged(RevisionSide::New, "two.py", "def f():\n    return 2\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 1\n\ng = f\n\nfrom two import f\n\nf = g\n\nf()\n",
    );
    let expected = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), two]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected), "{resolved:?}");
}

#[test]
fn export_lookup_carries_bound_and_submodule() {
    let init = unchanged(RevisionSide::New, "pkg/__init__.py", "VALUE = 1\n");
    let sub = unchanged(RevisionSide::New, "pkg/sub.py", "def f():\n    return 1\n");
    let empty_all = unchanged(
        RevisionSide::New,
        "b.py",
        "def f():\n    return 1\n__all__ = []\n",
    );
    let listed_all = unchanged(
        RevisionSide::New,
        "c.py",
        "def f():\n    return 1\n__all__ = ['f']\n",
    );
    let graph = graph_of(RevisionSide::New, vec![init, sub, empty_all, listed_all]);
    // A package member that is only a submodule file stays bound and is
    // flagged as a submodule binding.
    let submodule = graph.resolve_python_import(b"main.py", "pkg", "sub");
    assert!(submodule.bound, "{submodule:?}");
    assert!(submodule.submodule, "{submodule:?}");
    // An empty __all__ proves the star binds nothing; a listed name is bound.
    let unbound = graph.resolve_star_import(b"b.py", "f");
    assert!(!unbound.bound, "{unbound:?}");
    assert!(unbound.complete, "{unbound:?}");
    let bound = graph.resolve_star_import(b"c.py", "f");
    assert!(bound.bound, "{bound:?}");
}

#[test]
fn a_module_level_call_never_claims_a_nested_only_definition() {
    // `f` exists only inside outer's scope; a module-level call cannot
    // reach it, so no candidate may be claimed (no stars involved).
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def outer():\n    def f():\n        return 0\nf()\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert!(resolved.candidates.is_empty(), "{resolved:?}");

    // With stars, the module-level replace path keeps only the decisive
    // star binding: never the nested def, never the earlier star.
    let one = unchanged(RevisionSide::New, "one.py", "def f():\n    return 1\n");
    let two = unchanged(RevisionSide::New, "two.py", "def f():\n    return 2\n");
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "from one import *\ndef outer():\n    def f():\n        return 0\nfrom two import *\nf()\n",
    );
    let expected = callable_named(&two, "f");
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), one, two]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "f");
    assert_eq!(resolved2.level, TruthLevel::PossibleCall, "{resolved2:?}");
    assert_eq!(resolved2.callee, Some(expected), "{resolved2:?}");
}

#[test]
fn a_python_class_binding_and_rebinding_shadow_star_candidates() {
    // Class defined after the star import: last binding wins (occupied).
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from barrel import f\ndef caller():\n    f()\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "barrel.py",
        "from b import *\nclass f:\n    pass\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");

    // def then non-callable rebinding in the target: no candidate.
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\ndef caller():\n    f()\n",
    );
    let b2 = unchanged(
        RevisionSide::New,
        "b.py",
        "def f():\n    return 1\n\nf = 42\n",
    );
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), b2]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "f");
    assert_eq!(resolved2.level, TruthLevel::Unresolved);
    assert!(resolved2.candidates.is_empty(), "{resolved2:?}");
}

#[test]
fn a_python_importer_uses_only_the_last_binding_of_a_name() {
    // A later non-callable rebinding shadows an earlier from-import: the
    // call reaches `42`, never `b.f`.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\nf = 42\ndef caller():\n    f()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b_f = callable_named(&b, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert!(
        !resolved.candidates.contains(&b_f),
        "a shadowed import must never be a candidate: {resolved:?}"
    );

    // Competing from-imports: the last one wins, and its target is
    // non-callable, so the earlier callable import is not claimed.
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\nfrom c import f\ndef caller():\n    f()\n",
    );
    let b2 = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b2_f = callable_named(&b2, "f");
    let c2 = unchanged(RevisionSide::New, "c.py", "f = 1\n");
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), b2, c2]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "f");
    assert_eq!(resolved2.level, TruthLevel::Unresolved, "{resolved2:?}");
    assert!(
        !resolved2.candidates.contains(&b2_f),
        "the shadowed first import must not survive the second: {resolved2:?}"
    );

    // A conditional from-import is a possible rebinding: it is recorded as
    // occupancy (never in `imports`), and must still poison uniqueness.
    let a3 = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\nif x:\n    from c import f\ndef caller():\n    f()\n",
    );
    let b3 = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b3_f = callable_named(&b3, "f");
    let graph3 = graph_of(RevisionSide::New, vec![a3.clone(), b3]);
    let resolved3 = site_by_callee(&a3, &resolve_file_with_graph(&a3, &graph3), "f");
    assert_eq!(resolved3.level, TruthLevel::Unresolved, "{resolved3:?}");
    assert!(
        !resolved3.candidates.contains(&b3_f),
        "a conditional rebinding must poison the unique import: {resolved3:?}"
    );

    // A later local definition shadows the import: the call is the local
    // function, never the imported one.
    let a4 = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\ndef f():\n    return 2\ndef caller():\n    f()\n",
    );
    let b4 = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b4_f = callable_named(&b4, "f");
    let local4 = callable_named(&a4, "f");
    let graph4 = graph_of(RevisionSide::New, vec![a4.clone(), b4]);
    let resolved4 = site_by_callee(&a4, &resolve_file_with_graph(&a4, &graph4), "f");
    assert_eq!(resolved4.level, TruthLevel::PossibleCall, "{resolved4:?}");
    assert_eq!(resolved4.callee, Some(local4), "{resolved4:?}");
    assert!(
        !resolved4.candidates.contains(&b4_f),
        "the imported binding is shadowed by the local definition: {resolved4:?}"
    );
}

#[test]
fn an_unsearchable_nested_star_never_becomes_complete_empty() {
    // b has no `__all__` and only an unsearchable star source, so whether it
    // binds `f` is unknowable: the lookup must stay incomplete, never turn
    // into a complete "b exports nothing".
    let b = unchanged(RevisionSide::New, "b.py", "from missing import *\n");
    let barrel = unchanged(RevisionSide::New, "barrel.py", "from b import *\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 2\nfrom barrel import f\nf()\n",
    );
    let local = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b]);
    let star = graph.resolve_star_import(b"b.py", "f");
    assert!(
        !star.complete,
        "an unsearchable star source is not complete: {star:?}"
    );
    let imported = graph.resolve_python_import(b"a.py", "barrel", "f");
    assert!(
        !imported.complete,
        "incompleteness must propagate through the barrel: {imported:?}"
    );
    // The module-level `f` was rebound by the import, so the earlier local
    // definition is shadowed and must never be claimed as the callee.
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert_eq!(resolved.candidates, vec![local], "{resolved:?}");
}

#[test]
fn a_later_import_shadows_an_earlier_local_definition() {
    // The import's target is non-callable: the shadowed local def must not
    // be claimed.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 1\nfrom c import f\ndef caller():\n    f()\n",
    );
    let c = unchanged(RevisionSide::New, "c.py", "f = 42\n");
    let local = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), c]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    // Nested call: the shadowed def stays visible as a candidate for
    // reporting, but the decisive module-global binding is a non-callable,
    // so it must never be claimed (module-level calls keep the replace
    // rule and claim nothing: see
    // `a_module_level_python_call_keeps_last_binding_replace_semantics`).
    assert_eq!(resolved.candidates, vec![local], "{resolved:?}");

    // The import's target is callable: it is the ONLY candidate.
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 1\nfrom b import f\ndef caller():\n    f()\n",
    );
    let b2 = unchanged(RevisionSide::New, "b.py", "def f():\n    return 2\n");
    let b2_f = callable_named(&b2, "f");
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), b2]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "f");
    // Nested call: the shadowed def and the import are both candidates and
    // the tier cannot tell which the nested scope binds, so neither is
    // claimed (module-level calls keep the replace rule: see
    // `a_module_level_python_call_keeps_last_binding_replace_semantics`).
    let a2_local = callable_named(&a2, "f");
    let mut expected2 = vec![a2_local, b2_f];
    expected2.sort();
    assert_eq!(resolved2.level, TruthLevel::Ambiguous, "{resolved2:?}");
    assert_eq!(resolved2.callee, None, "{resolved2:?}");
    assert_eq!(resolved2.candidates, expected2, "{resolved2:?}");
}

#[test]
fn the_last_of_repeated_local_definitions_wins() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 1\ndef f():\n    return 2\nf()\n",
    );
    let mut ids: Vec<NodeId> = a
        .callables
        .iter()
        .filter(|callable| callable.name.as_deref() == Some("f"))
        .map(|callable| callable.id.clone())
        .collect();
    ids.sort();
    assert_eq!(
        ids.len(),
        2,
        "fixture has two definitions: {:?}",
        a.callables
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(ids[1].clone()), "{resolved:?}");
    assert!(
        !resolved.candidates.contains(&ids[0]),
        "the earlier definition is shadowed: {resolved:?}"
    );
}

#[test]
fn python_member_calls_stay_receiver_untyped_and_plain_imports_poison() {
    let a = unchanged(RevisionSide::New, "a.py", "import b\ndef f():\n    b.g()\n");
    let b = unchanged(RevisionSide::New, "b.py", "def g():\n    return 1\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::ReceiverUntyped));

    // Direct call to a plain-imported module name: poisoned, local kept
    // as a known candidate but never claimed.
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "import b\ndef f():\n    def b():\n        return 0\n    b()\n",
    );
    let local = callable_named(&a2, "b");
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), b]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "b");
    assert_eq!(resolved2.level, TruthLevel::Unresolved);
    assert_eq!(resolved2.candidates, vec![local]);
}

#[test]
fn a_missing_absolute_python_import_poisons_a_local_candidate() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from os import getcwd\ndef f():\n    def getcwd():\n        return ''\n    getcwd()\n",
    );
    let local = callable_named(&a, "getcwd");
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "getcwd");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.candidates, vec![local]);
}

#[test]
fn python_graph_impact_propagates_across_files_with_exact_chains() {
    let c = analyzed(
        RevisionSide::New,
        "c.py",
        "def helper():\n    return 1\n",
        &[(2, 2)],
    );
    let b = unchanged(
        RevisionSide::New,
        "b.py",
        "from c import helper\ndef gb():\n    helper()\n",
    );
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import gb\ndef ga():\n    gb()\n",
    );
    let c_helper = callable_named(&c, "helper");
    let gb = callable_named(&b, "gb");
    let ga = callable_named(&a, "ga");
    let site_b = b.callsites[0].id.clone();
    let site_a = a.callsites[0].id.clone();

    let graph = graph_of(RevisionSide::New, vec![a.clone(), b.clone(), c.clone()]);
    let mut resolutions: BTreeMap<Vec<u8>, FileResolution> = BTreeMap::new();
    for result in [&a, &b, &c] {
        resolutions.insert(
            result.module.id.path.clone(),
            resolve_file_with_graph(result, &graph),
        );
    }
    let report = execution_impact_graph(&graph, &resolutions).expect("graph rail must compute");
    assert!(report.changed.contains(&c_helper), "{report:?}");
    let gb_impacted = report
        .impacted
        .iter()
        .find(|impacted| impacted.callable == gb)
        .expect("gb impacted through the cross-file edge");
    assert_eq!(gb_impacted.via, vec![site_b.clone(), c_helper.clone()]);
    let ga_impacted = report
        .impacted
        .iter()
        .find(|impacted| impacted.callable == ga)
        .expect("ga transitively impacted");
    assert_eq!(ga_impacted.via, vec![site_a, gb.clone(), site_b, c_helper]);
    assert!(report.boundaries.is_empty(), "{report:?}");
}

#[test]
fn an_intermediate_plain_module_shadows_submodule_imports() {
    // pkg.py exists beside pkg/sub.py: `pkg` is not a package, so
    // `from pkg.sub import g` fails in CPython and must not claim sub.g.
    let a = unchanged(
        RevisionSide::New,
        "main.py",
        "from pkg.sub import g\ndef f():\n    g()\n",
    );
    let pkg_module = unchanged(RevisionSide::New, "pkg.py", "def g():\n    return 0\n");
    let sub = unchanged(RevisionSide::New, "pkg/sub.py", "def g():\n    return 1\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), pkg_module, sub]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_conditional_star_in_a_barrel_poisons_the_downstream_lookup() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from barrel import f\ndef caller():\n    f()\n",
    );
    let barrel = unchanged(
        RevisionSide::New,
        "barrel.py",
        "from b import *\nif x:\n    from c import *\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let c = unchanged(RevisionSide::New, "c.py", "def f():\n    return 2\n");
    let mut expected = vec![callable_named(&b, "f"), callable_named(&c, "f")];
    expected.sort();
    let graph = graph_of(RevisionSide::New, vec![a.clone(), barrel, b, c]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.callee, None);
    assert_eq!(resolved.candidates, expected);
}

#[test]
fn a_conditional_star_import_poisons_direct_calls_in_the_importer() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        concat!(
            "from b import *\n",
            "if x:\n    from c import *\n",
            "def caller():\n    def f():\n        return 0\n    f()\n",
        ),
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let local = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.contains(&local), "{resolved:?}");
}

#[test]
fn root_package_candidates_anchor_at_the_repository_root() {
    assert_eq!(
        specifier_candidates(b"__init__.py", ".sub"),
        vec![b"sub/__init__.py".as_slice(), b"sub.py".as_slice(),]
    );
    assert_eq!(
        specifier_candidates(b"__init__.py", "."),
        vec![b"__init__.py".as_slice()]
    );
}

#[test]
fn a_submodule_file_alone_is_not_star_bound_without_all() {
    // pkg/__init__.py never imports sub, so `from pkg import *` does not
    // bind sub's f: unresolved with no candidates (not a claimed edge).
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from pkg import *\ndef caller():\n    f()\n",
    );
    let init = unchanged(RevisionSide::New, "pkg/__init__.py", "VALUE = 1\n");
    let sub = unchanged(RevisionSide::New, "pkg/sub.py", "def f():\n    return 1\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), init, sub]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn an_alias_bound_after_a_rebinding_never_claims_the_stale_def_e2e() {
    let m = unchanged(
        RevisionSide::New,
        "m.py",
        "def f():\n    return 1\n\nf = 42\n\ng = f\n",
    );
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from m import g\ndef caller():\n    g()\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), m]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_star_import_after_a_subscript_rebinding_is_unresolved_e2e() {
    let b = unchanged(
        RevisionSide::New,
        "b.py",
        "def f():\n    return 1\n\ndef g():\n    return 2\n\n__all__ = ['f', 'g']\n__all__[1] = 'h'\n",
    );
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef caller():\n    g()\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_star_rebound_alias_never_claims_the_stale_def_e2e() {
    let m = unchanged(
        RevisionSide::New,
        "m.py",
        "def f():\n    return 1\n\nfrom b import *\n\ng = f\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 2\n");
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from m import g\ndef caller():\n    g()\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), m, b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert!(resolved.candidates.is_empty(), "{resolved:?}");

    let f_case = unchanged(
        RevisionSide::New,
        "a.py",
        "from m import f\ndef caller():\n    f()\n",
    );
    let m2 = unchanged(
        RevisionSide::New,
        "m.py",
        "def f():\n    return 1\n\nfrom b import *\n",
    );
    let b2 = unchanged(RevisionSide::New, "b.py", "def f():\n    return 2\n");
    let b_f = callable_named(&b2, "f");
    let graph2 = graph_of(RevisionSide::New, vec![f_case.clone(), m2, b2]);
    let resolved2 = site_by_callee(&f_case, &resolve_file_with_graph(&f_case, &graph2), "f");
    assert_eq!(resolved2.level, TruthLevel::PossibleCall, "{resolved2:?}");
    assert_eq!(resolved2.callee, Some(b_f));
}

#[test]
fn a_nested_python_call_never_claims_the_module_level_import_over_a_local_def() {
    // F1: `from b import f` + `def outer(): def f(): ...; f()`. The nested
    // def shadows the import inside `outer`; the module-level import
    // binding must not be claimed for the nested call site.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\ndef outer():\n    def f():\n        return 0\n    f()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b_f = callable_named(&b, "f");
    let nested = a
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("f"))
        .expect("the nested def exists")
        .id
        .clone();
    let mut expected = vec![nested, b_f];
    expected.sort();
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Ambiguous, "{resolved:?}");
    assert_eq!(resolved.callee, None, "{resolved:?}");
    assert_eq!(resolved.candidates, expected, "{resolved:?}");
}

#[test]
fn a_nested_python_call_never_claims_a_later_import_over_an_earlier_local_def() {
    // Same F1 defect with the import ordered after the nested call: the
    // nested def is still a shadow of anything module-level the name binds
    // to at run time, so the import must not be claimed either.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def outer():\n    def f():\n        return 0\n    f()\nfrom b import f\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b_f = callable_named(&b, "f");
    let nested = a
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("f"))
        .expect("the nested def exists")
        .id
        .clone();
    let mut expected = vec![nested, b_f];
    expected.sort();
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Ambiguous, "{resolved:?}");
    assert_eq!(resolved.candidates, expected, "{resolved:?}");
}

#[test]
fn a_module_level_python_call_keeps_last_binding_replace_semantics() {
    // Module-level call sites keep the #55 rule: last binding wins.
    let a = unchanged(RevisionSide::New, "a.py", "from b import f\nf()\n");
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b_f = callable_named(&b, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(b_f));

    // A later local definition shadows the import at module level.
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\ndef f():\n    return 2\nf()\n",
    );
    let b2 = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let local = callable_named(&a2, "f");
    let b2_f = callable_named(&b2, "f");
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), b2]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "f");
    assert_eq!(resolved2.level, TruthLevel::PossibleCall, "{resolved2:?}");
    assert_eq!(resolved2.callee, Some(local), "{resolved2:?}");
    assert!(!resolved2.candidates.contains(&b2_f));
}

#[test]
fn a_nested_python_call_with_only_the_import_claims_it() {
    // No same-named callable anywhere in the importer: the only reachable
    // callee is the imported one.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\ndef outer():\n    f()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let b_f = callable_named(&b, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(b_f));
}

#[test]
fn a_class_body_call_does_not_claim_the_module_binding_over_a_method() {
    // A class body executes in its own namespace: a call there is not a
    // module-level call either.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\nclass C:\n    def f(self):\n        return 0\n    x = f()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "def f():\n    return 1\n");
    let method_f = callable_named(&a, "f");
    let b_f = callable_named(&b, "f");
    let mut expected = vec![method_f, b_f];
    expected.sort();
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Ambiguous, "{resolved:?}");
    assert_eq!(resolved.candidates, expected, "{resolved:?}");
}

#[test]
fn an_all_alias_poisons_a_star_lookup_after_the_list_is_emptied() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef local():\n    pass\ndef caller():\n    g()\n",
    );
    let poisoned = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = ['g']\nalias = __all__\nalias.clear()\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), poisoned]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert!(resolved.candidates.is_empty(), "{resolved:?}");

    let chained = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = ['g']\nouter = alias = __all__\nalias.clear()\n",
    );
    let a2 = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef caller():\n    g()\n",
    );
    let graph2 = graph_of(RevisionSide::New, vec![a2.clone(), chained]);
    let resolved2 = site_by_callee(&a2, &resolve_file_with_graph(&a2, &graph2), "g");
    assert_eq!(resolved2.level, TruthLevel::Unresolved, "{resolved2:?}");
}

#[test]
fn a_literal_chained_all_assignment_keeps_a_star_binding_searchable() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef caller():\n    g()\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = f = ['g']\n",
    );
    let expected = callable_named(&b, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_walrus_bound_import_resolves_as_an_export_binding() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import f\ndef caller():\n    f()\n",
    );
    let b = unchanged(RevisionSide::New, "b.py", "from c import g\n(f := g)\n");
    let c = unchanged(RevisionSide::New, "c.py", "def g():\n    return 1\n");
    let expected = callable_named(&c, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b, c]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn a_commented_parenthesized_all_subscript_poisons_a_star_lookup() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef caller():\n    g()\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = ['g']\n(\n    # leading comment\n    __all__\n)[0] = 'h'\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn repeated_defs_stay_ambiguous_at_a_nested_call_site() {
    // The nested call cannot be attributed to either definition without a
    // scope model; both are reported, neither is claimed.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 1\ndef f():\n    return 2\ndef caller():\n    f()\n",
    );
    let mut ids: Vec<NodeId> = a
        .callables
        .iter()
        .filter(|callable| callable.name.as_deref() == Some("f"))
        .map(|callable| callable.id.clone())
        .collect();
    ids.sort();
    assert_eq!(ids.len(), 2, "fixture has two definitions");
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Ambiguous, "{resolved:?}");
    assert_eq!(resolved.candidates, ids);
}

#[test]
fn a_chained_pattern_all_assignment_poisons_a_star_lookup() {
    // `f = x, __all__ = ['gx', 'gy']` binds `__all__` (via the pattern) to
    // one element of the list, not the list, so the star lookup cannot
    // trust the literal and must stay unresolved.
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef caller():\n    gx()\n",
    );
    let b = unchanged(
        RevisionSide::New,
        "b.py",
        "def gx():\n    return 1\n\ndef gy():\n    return 2\n\nf = x, __all__ = ['gx', 'gy']\n",
    );
    let graph = graph_of(RevisionSide::New, vec![a.clone(), b]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "gx");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn an_assignment_rhs_walrus_does_not_leave_a_rebound_name_callable() {
    // `f = [f := lambda: 1]` evaluates the RHS walrus first, then binds `f`
    // to the list: a later `f()` cannot claim the lambda as PossibleCall.
    let a = unchanged(RevisionSide::New, "a.py", "f = [f := lambda: 1]\nf()\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::Unresolved, "{resolved:?}");
    assert!(resolved.candidates.is_empty(), "{resolved:?}");
}

#[test]
fn a_python_self_alias_keeps_the_definition_callable() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "def f():\n    return 1\n\nf = f\nf()\n",
    );
    let expected = callable_named(&a, "f");
    let graph = graph_of(RevisionSide::New, vec![a.clone()]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "f");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected));
}

#[test]
fn all_reads_and_bare_annotations_keep_a_star_export_searchable() {
    let a = unchanged(
        RevisionSide::New,
        "a.py",
        "from b import *\ndef caller():\n    g()\n",
    );
    let read = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = ['g']\nif __all__[0]:\n    pass\n",
    );
    let expected = callable_named(&read, "g");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), read]);
    let resolved = site_by_callee(&a, &resolve_file_with_graph(&a, &graph), "g");
    assert_eq!(resolved.level, TruthLevel::PossibleCall, "{resolved:?}");
    assert_eq!(resolved.callee, Some(expected.clone()));

    let annotated = unchanged(
        RevisionSide::New,
        "b.py",
        "def g():\n    return 1\n\n__all__ = ['g']\n__all__: list[str]\n",
    );
    let graph2 = graph_of(RevisionSide::New, vec![a.clone(), annotated]);
    let resolved2 = site_by_callee(&a, &resolve_file_with_graph(&a, &graph2), "g");
    assert_eq!(resolved2.level, TruthLevel::PossibleCall, "{resolved2:?}");
    assert_eq!(resolved2.callee, Some(expected));
}

#[test]
fn a_reexport_to_a_module_that_lacks_the_name_stays_unbound_and_incomplete() {
    // M9: `from b import f` against a module that does not bind `f` raises
    // ImportError at runtime, so the re-export is not a complete binding.
    // The lookup must stay incomplete and unbound instead of claiming the
    // name is bound (which would mask earlier star or local providers).
    let a = unchanged(
        RevisionSide::New,
        "main.py",
        "from pkg import f\ndef caller():\n    f()\n",
    );
    let init = unchanged(RevisionSide::New, "pkg/__init__.py", "from b import f\n");
    let b = unchanged(RevisionSide::New, "b.py", "def g():\n    return 1\n");
    let graph = graph_of(RevisionSide::New, vec![a.clone(), init, b.clone()]);
    let lookup = graph.resolve_python_import(b"main.py", "pkg", "f");
    assert!(
        !lookup.bound,
        "a missing re-export target is not bound: {lookup:?}"
    );
    assert!(
        !lookup.complete,
        "a missing re-export target is not a complete lookup: {lookup:?}"
    );
    assert!(lookup.candidates.is_empty(), "{lookup:?}");

    // An earlier star binding must survive: the broken re-export behind it
    // stays incomplete instead of replacing the star candidate with an
    // empty-but-bound answer.
    let star = unchanged(RevisionSide::New, "star.py", "def f():\n    return 1\n");
    let star_f = callable_named(&star, "f");
    let init2 = unchanged(
        RevisionSide::New,
        "pkg2/__init__.py",
        "from star import *\nfrom b import f\n",
    );
    let a2 = unchanged(
        RevisionSide::New,
        "main2.py",
        "from pkg2 import f\ndef caller():\n    f()\n",
    );
    let graph2 = graph_of(RevisionSide::New, vec![a2, init2, star, b]);
    let lookup2 = graph2.resolve_python_import(b"main2.py", "pkg2", "f");
    assert!(
        !lookup2.complete,
        "the broken re-export keeps the lookup incomplete: {lookup2:?}"
    );
    assert!(
        !lookup2.bound,
        "the broken re-export must not report the name bound: {lookup2:?}"
    );
    assert!(
        lookup2.candidates.contains(&star_f),
        "the earlier star candidate survives the broken re-export: {lookup2:?}"
    );
}

#[test]
fn a_leading_dot_file_is_not_a_python_module_for_graph_dispatch() {
    // M12: `.py` is a dotfile, not a Python module: it gets no Python
    // specifier candidates (parity with fd-git's language_for_path_bytes,
    // which rejects a leading dot as an extension separator).
    assert!(specifier_candidates(b".py", "pkg").is_empty());
    assert!(specifier_candidates(b".pkg", "x").is_empty());
    // A dot inside the name still decides the extension.
    assert!(!specifier_candidates(b".hidden.py", "pkg").is_empty());
    assert!(!specifier_candidates(b"pkg/mod.py", "pkg").is_empty());
}

#[test]
fn a_pathologically_long_python_specifier_is_unavailable_not_missing() {
    // C7: a specifier with more than the segment cap is refused as
    // Unavailable (never Missing), so uniqueness stays poisoned and the
    // O(k^2) intermediate/candidate paths are never built. A within-cap
    // specifier still resolves normally.
    let long = "a.".repeat(1_000);
    let long = long.trim_end_matches('.');
    let graph = graph_of(RevisionSide::New, vec![]);
    assert_eq!(
        graph.resolve_spec(b"main.py", long),
        fd_analysis::module_graph::SpecTarget::Unavailable,
        "an over-cap specifier must be unavailable, not missing"
    );
    assert!(
        specifier_candidates(b"main.py", long).is_empty(),
        "an over-cap specifier must produce no candidate paths"
    );

    // Exactly at the cap (256 segments) the specifier is still processed:
    // no candidate is loaded, so it is Missing, not Unavailable.
    let at_cap = "a.".repeat(256);
    let at_cap = at_cap.trim_end_matches('.');
    assert_eq!(
        graph.resolve_spec(b"main.py", at_cap),
        fd_analysis::module_graph::SpecTarget::Missing,
        "a within-cap specifier with no loaded target is missing"
    );
    assert!(
        !specifier_candidates(b"main.py", at_cap).is_empty(),
        "a within-cap specifier produces candidate paths"
    );
}
