//! Resolution-tier tests: real `fd_flow::analyze` inputs fed to
//! `fd_analysis::flow::resolve_file` and `call_graph`, in the repo's
//! integration-test style (pure fixtures, no repositories, no I/O).

use std::path::Path;

use fd_analysis::flow::{
    FileResolution, Resolution, TruthLevel, UnresolvedReason, call_graph, resolve_file,
};
use fd_core::Language;
use fd_flow::{CallKind, CallableKind, NodeId, RevisionAnalysisInput, RevisionSide, analyze};

fn input(side: RevisionSide, path: &str, src: &str) -> RevisionAnalysisInput {
    RevisionAnalysisInput {
        side,
        path: path.as_bytes().to_vec(),
        language: Language::from_path(Path::new(path)),
        bytes: src.as_bytes().to_vec(),
        changed_ranges: Vec::new(),
        present: true,
        suppression: None,
    }
}

/// One analyzed fixture plus its resolution, kept together so tests can
/// assert exact NodeIds of both call sites and callables.
struct Fixture {
    result: fd_flow::RevisionAnalysisResult,
    resolution: FileResolution,
}

fn fixture(side: RevisionSide, path: &str, src: &str) -> Fixture {
    let result = analyze(&input(side, path, src)).expect("fixture must analyze");
    let resolution = resolve_file(&result);
    Fixture { result, resolution }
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

    /// The resolution of the unique call site whose callee name is `callee`.
    fn resolution_of(&self, callee: &str) -> &Resolution {
        let id = self.site_id(callee);
        self.resolution
            .resolutions
            .iter()
            .find(|resolved| resolved.site == id)
            .expect("every call site has a resolution")
    }

    /// The resolution of the unique call site of kind `kind`.
    fn resolution_of_kind(&self, kind: CallKind) -> &Resolution {
        let id = self.site_id_of_kind(kind);
        self.resolution
            .resolutions
            .iter()
            .find(|resolved| resolved.site == id)
            .expect("every call site has a resolution")
    }

    /// Every callable named `name`.
    fn callable_ids(&self, name: &str) -> Vec<NodeId> {
        self.result
            .callables
            .iter()
            .filter(|callable| callable.name.as_deref() == Some(name))
            .map(|callable| callable.id.clone())
            .collect()
    }

    /// The unique callable named `name`.
    fn callable_id(&self, name: &str) -> NodeId {
        let ids = self.callable_ids(name);
        assert_eq!(ids.len(), 1, "exactly one callable named {name:?}");
        ids[0].clone()
    }
}

#[test]
fn ts_unique_direct_call_is_possible_call_with_the_exact_callee() {
    let src = "\
function helper() {}
function caller() {
  helper();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    assert_eq!(fixture.resolution.path, b"src/a.ts");
    assert_eq!(fixture.resolution.side, RevisionSide::New);
    let resolved = fixture.resolution_of("helper");
    assert_eq!(resolved.site, fixture.site_id("helper"));
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(
        resolved.callee,
        Some(fixture.callable_id("helper")),
        "the exact callee NodeId, not just the level"
    );
    assert_eq!(resolved.candidates, vec![fixture.callable_id("helper")]);
    assert_eq!(resolved.reason, None);
    assert_eq!(
        resolved.caller,
        fixture.callable_id("caller"),
        "the call sits inside caller()"
    );
}

#[test]
fn ts_module_level_call_caller_is_the_module_container() {
    let src = "\
function top() {}
top();
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    let resolved = fixture.resolution_of("top");
    assert_eq!(resolved.caller, fixture.result.module.id);
    assert_eq!(resolved.level, TruthLevel::PossibleCall);
    assert_eq!(resolved.callee, Some(fixture.callable_id("top")));
}

#[test]
fn ts_call_inside_a_nested_closure_has_the_innermost_caller() {
    let src = "\
function top() {}
function outer() {
  const inner = () => {
    top();
  };
  inner();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    let closure_id = fixture
        .result
        .callables
        .iter()
        .find(|callable| callable.kind == CallableKind::Closure)
        .expect("the arrow is a callable")
        .id
        .clone();
    assert_eq!(
        fixture.resolution_of("top").caller,
        closure_id,
        "the innermost enclosing callable is the arrow, not outer()"
    );
    // The arrow carries no name, so the direct call through its binding has
    // no named candidate: the fd-flow `name` field keeps it unresolved.
    let inner = fixture.resolution_of("inner");
    assert_eq!(inner.level, TruthLevel::Unresolved);
    assert_eq!(inner.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(inner.callee, None);
    assert!(inner.candidates.is_empty());
}

#[test]
fn ts_two_same_named_callables_are_ambiguous_without_fanout() {
    let src = "\
function dup() {}
class A {
  dup() {}
}
function use() {
  dup();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    let mut expected = fixture.callable_ids("dup");
    assert_eq!(
        expected.len(),
        2,
        "the function and the method are both candidates"
    );
    expected.sort();
    let resolved = fixture.resolution_of("dup");
    assert_eq!(resolved.level, TruthLevel::Ambiguous);
    assert_eq!(resolved.callee, None, "Ambiguous fans out NO edge");
    assert_eq!(
        resolved.candidates, expected,
        "the full candidate list, sorted"
    );
    assert_eq!(resolved.reason, None);
    // Invariant 4 holds in the projection too: the graph edge carries no callee.
    let graph = call_graph(&fixture.resolution);
    let edge = graph
        .edges
        .iter()
        .find(|edge| edge.site == resolved.site)
        .expect("one edge per call site");
    assert_eq!(edge.level, TruthLevel::Ambiguous);
    assert_eq!(edge.callee, None);
}

#[test]
fn ts_missing_name_is_unresolved_with_no_candidate_in_file() {
    let src = "\
function use() {
  missing();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    let resolved = fixture.resolution_of("missing");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(resolved.callee, None);
    assert!(resolved.candidates.is_empty());
}

#[test]
fn ts_member_boundary_anonymous_and_constructor_shapes() {
    let src = "\
function use(obj: any, client: any, key: string) {
  obj.m();
  client[key]();
  new Foo();
  (() => 1)();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    let member = fixture.resolution_of_kind(CallKind::NoncomputedMember);
    assert_eq!(member.site, fixture.site_id("m"));
    assert_eq!(member.level, TruthLevel::Unresolved);
    assert_eq!(member.reason, Some(UnresolvedReason::ReceiverUntyped));

    let computed = fixture.resolution_of_kind(CallKind::Computed);
    assert_eq!(computed.level, TruthLevel::Unresolved);
    assert_eq!(computed.reason, Some(UnresolvedReason::BoundaryShape));

    let constructor = fixture.resolution_of_kind(CallKind::ConstructorCall);
    assert_eq!(constructor.site, fixture.site_id("Foo"));
    assert_eq!(constructor.level, TruthLevel::Unresolved);
    assert_eq!(
        constructor.reason,
        Some(UnresolvedReason::ConstructorDeferred)
    );

    // An arrow callee: the callee node is anonymous, so the site carries no
    // callee name and stays unresolved as an anonymous callee.
    let arrow_callee = fixture.resolution_of_kind(CallKind::Unsupported);
    assert_eq!(arrow_callee.level, TruthLevel::Unresolved);
    assert_eq!(arrow_callee.reason, Some(UnresolvedReason::AnonymousCallee));
    assert_eq!(arrow_callee.callee, None);
}

#[test]
fn python_this_method_resolves_to_the_unique_method() {
    let src = "\
class C:
    def m(self):
        pass

    def run(self):
        self.m()
        obj.m()
";
    let fixture = fixture(RevisionSide::New, "src/a.py", src);
    let this_method = fixture.resolution_of_kind(CallKind::ThisMethod);
    assert_eq!(
        this_method.site,
        fixture.site_id_of_kind(CallKind::ThisMethod)
    );
    assert_eq!(this_method.level, TruthLevel::PossibleCall);
    assert_eq!(this_method.callee, Some(fixture.callable_id("m")));
    assert_eq!(this_method.caller, fixture.callable_id("run"));
    assert_eq!(
        fixture
            .result
            .callables
            .iter()
            .find(|callable| callable.name.as_deref() == Some("m"))
            .expect("method m exists")
            .kind,
        CallableKind::Method
    );

    let member = fixture.resolution_of_kind(CallKind::NoncomputedMember);
    assert_eq!(member.level, TruthLevel::Unresolved);
    assert_eq!(member.reason, Some(UnresolvedReason::ReceiverUntyped));
}

#[test]
fn rust_scoped_paths_and_this_method_resolve() {
    let src = "\
struct Foo;

impl Foo {
    fn new() -> Foo {
        Foo
    }

    fn f(&self) {
        self.f();
        x.f();
    }
}

fn main() {
    let a = Foo::new();
    let b = Self::f();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.rs", src);
    // Foo::new(): the last path segment matches the unique Method `new`.
    let scoped_new = fixture.resolution_of("Foo::new");
    assert_eq!(scoped_new.level, TruthLevel::PossibleCall);
    assert_eq!(scoped_new.callee, Some(fixture.callable_id("new")));
    assert_eq!(scoped_new.caller, fixture.callable_id("main"));
    // Self::f(): the last path segment matches the unique Method `f`.
    let scoped_self = fixture.resolution_of("Self::f");
    assert_eq!(scoped_self.level, TruthLevel::PossibleCall);
    assert_eq!(scoped_self.callee, Some(fixture.callable_id("f")));
    // self.f() inside the method: ThisMethod resolves to the same method.
    let this_method = fixture.resolution_of_kind(CallKind::ThisMethod);
    assert_eq!(this_method.level, TruthLevel::PossibleCall);
    assert_eq!(this_method.callee, Some(fixture.callable_id("f")));
    assert_eq!(this_method.caller, fixture.callable_id("f"));
    // x.f(): the receiver is untyped at this tier.
    let member = fixture.resolution_of_kind(CallKind::NoncomputedMember);
    assert_eq!(member.level, TruthLevel::Unresolved);
    assert_eq!(member.reason, Some(UnresolvedReason::ReceiverUntyped));
}

#[test]
fn go_direct_call_resolves_and_selector_stays_receiver_untyped() {
    let src = "\
package p

func F() {}

func h() {
    F()
    pkg.F()
}
";
    let fixture = fixture(RevisionSide::New, "src/a.go", src);
    let direct = fixture.resolution_of_kind(CallKind::Direct);
    assert_eq!(direct.site, fixture.site_id_of_kind(CallKind::Direct));
    assert_eq!(direct.level, TruthLevel::PossibleCall);
    assert_eq!(direct.callee, Some(fixture.callable_id("F")));
    assert_eq!(direct.caller, fixture.callable_id("h"));

    let selector = fixture.resolution_of_kind(CallKind::NoncomputedMember);
    assert_eq!(selector.level, TruthLevel::Unresolved);
    assert_eq!(selector.reason, Some(UnresolvedReason::ReceiverUntyped));
}

#[test]
fn resolution_never_crosses_revision_sides() {
    let src = "\
function helper() {}
function caller() {
  helper();
}
";
    for side in [RevisionSide::Old, RevisionSide::New] {
        let fixture = fixture(side, "src/a.ts", src);
        assert_eq!(fixture.resolution.side, side);
        for resolved in &fixture.resolution.resolutions {
            assert_eq!(resolved.site.side, side);
            assert_eq!(resolved.caller.side, side);
            for candidate in &resolved.candidates {
                assert_eq!(candidate.side, side);
            }
            if let Some(callee) = &resolved.callee {
                assert_eq!(callee.side, side, "the callee stays on its own side");
            }
        }
        // The graph projection inherits the same ids.
        for edge in &call_graph(&fixture.resolution).edges {
            assert_eq!(edge.caller.side, side);
            assert_eq!(edge.site.side, side);
            if let Some(callee) = &edge.callee {
                assert_eq!(callee.side, side);
            }
        }
    }
    // The two sides never produce equal ids.
    let old = fixture(RevisionSide::Old, "src/a.ts", src);
    let new = fixture(RevisionSide::New, "src/a.ts", src);
    for old_resolution in &old.resolution.resolutions {
        for new_resolution in &new.resolution.resolutions {
            assert_ne!(old_resolution.site, new_resolution.site);
            assert_ne!(old_resolution.caller, new_resolution.caller);
        }
    }
}

#[test]
fn resolution_is_deterministic() {
    let src = "\
function helper() {}
function dup() {}
class A {
  dup() {}
}
function use() {
  helper();
  dup();
  missing();
}
";
    let first = resolve_file(&analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap());
    let second = resolve_file(&analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap());
    assert_eq!(first, second, "resolving the same input twice is equal");
    assert_eq!(call_graph(&first), call_graph(&second));
}

#[test]
fn call_graph_projects_one_edge_per_call_site() {
    let src = "\
function helper() {}
function dup() {}
class A {
  dup() {}
}
function use(obj: any) {
  helper();
  dup();
  missing();
  obj.m();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.ts", src);
    let graph = call_graph(&fixture.resolution);
    assert_eq!(
        graph.edges.len(),
        fixture.result.callsites.len(),
        "one edge per call site"
    );
    assert_eq!(graph.edges.len(), fixture.resolution.resolutions.len());
    // Resolutions are sorted by site NodeId.
    let mut sorted_sites: Vec<NodeId> = fixture
        .resolution
        .resolutions
        .iter()
        .map(|resolved| resolved.site.clone())
        .collect();
    sorted_sites.sort();
    assert_eq!(
        fixture
            .resolution
            .resolutions
            .iter()
            .map(|resolved| resolved.site.clone())
            .collect::<Vec<_>>(),
        sorted_sites
    );
    // Edges are sorted by (caller, site) and mirror the resolutions.
    for window in graph.edges.windows(2) {
        assert!(
            (window[0].caller.clone(), window[0].site.clone())
                <= (window[1].caller.clone(), window[1].site.clone()),
            "edges are sorted by (caller, site)"
        );
    }
    for resolved in &fixture.resolution.resolutions {
        let edge = graph
            .edges
            .iter()
            .find(|edge| edge.site == resolved.site)
            .expect("one edge per call site");
        assert_eq!(edge.caller, resolved.caller);
        assert_eq!(edge.level, resolved.level);
        match resolved.level {
            TruthLevel::PossibleCall => {
                assert_eq!(
                    edge.callee, resolved.callee,
                    "a PossibleCall edge carries the callee"
                )
            }
            TruthLevel::Ambiguous | TruthLevel::Unresolved => {
                assert_eq!(
                    edge.callee, None,
                    "never fan out Ambiguous/Unresolved edges"
                )
            }
        }
    }
    // The concrete levels of this fixture: one PossibleCall, one Ambiguous,
    // one NoCandidateInFile, one ReceiverUntyped.
    let helper = fixture.resolution_of("helper");
    assert_eq!(helper.level, TruthLevel::PossibleCall);
    assert_eq!(helper.callee, Some(fixture.callable_id("helper")));
    let dup = fixture.resolution_of("dup");
    assert_eq!(dup.level, TruthLevel::Ambiguous);
    assert_eq!(dup.candidates.len(), 2);
    let missing = fixture.resolution_of("missing");
    assert_eq!(missing.reason, Some(UnresolvedReason::NoCandidateInFile));
    let member = fixture.resolution_of_kind(CallKind::NoncomputedMember);
    assert_eq!(member.reason, Some(UnresolvedReason::ReceiverUntyped));
}

#[test]
fn rust_scoped_path_without_a_matching_method_falls_back_to_the_whole_path() {
    // `Foo::bar()` where no method is named `bar`: the scoped match finds no
    // method, the documented fallback matches the whole path as a name, and
    // no callable is named `Foo::bar`, so the site is unresolved with a reason
    // instead of silently resolving to an unrelated callable.
    let src = "\
impl Foo {
    fn other(&self) {}
}

fn main() {
    Foo::bar();
}
";
    let fixture = fixture(RevisionSide::New, "src/a.rs", src);
    let resolved = fixture.resolution_of("Foo::bar");
    assert_eq!(resolved.level, TruthLevel::Unresolved);
    assert_eq!(resolved.reason, Some(UnresolvedReason::NoCandidateInFile));
    assert_eq!(resolved.callee, None);
    assert!(resolved.candidates.is_empty());
}

#[test]
fn a_file_that_is_a_single_declaration_keeps_the_declaration_as_the_caller() {
    // The callable shares the module container's exact byte range, so the
    // caller tie is the documented case: the declaration wins over the module.
    let src = "fn only() { inner(); }\n";
    let fixture = fixture(RevisionSide::New, "src/a.rs", src);
    let resolved = fixture.resolution_of("inner");
    assert_eq!(
        resolved.caller,
        fixture.callable_id("only"),
        "the innermost callable wins even when it spans the whole file"
    );
    assert_ne!(
        resolved.caller, fixture.result.module.id,
        "the module container is the fallback, not the winner"
    );
}
