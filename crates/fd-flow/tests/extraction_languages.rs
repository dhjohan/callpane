//! Extraction tests for the Python, Rust, and Go families in fd-flow.
//!
//! The TS/JSX/JS family is covered by `extraction.rs`; this file locks the
//! per-family node kinds (verified empirically against the pinned grammars)
//! and the shared rules (module container, node ids, changed lines, partial
//! parses, side isolation) for the three new families.

use std::collections::BTreeMap;
use std::path::Path;

use fd_core::{Language, SourceRange};
use fd_flow::{
    CallKind, CallableKind, FlowError, NodeKind, ParseStatus, RevisionAnalysisInput, RevisionSide,
    analyze,
};

fn input(side: RevisionSide, path: &str, src: &str) -> RevisionAnalysisInput {
    input_with(side, path, src, Vec::new())
}

fn input_with(
    side: RevisionSide,
    path: &str,
    src: &str,
    changed_ranges: Vec<SourceRange>,
) -> RevisionAnalysisInput {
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

/// One-based inclusive `SourceRange` covering exactly `line` of `src`.
fn line_range(src: &str, line: usize) -> SourceRange {
    let bytes = src.as_bytes();
    let mut start = 0;
    let mut current = 1;
    for (index, byte) in bytes.iter().enumerate() {
        if current == line {
            break;
        }
        if *byte == b'\n' {
            current += 1;
            start = index + 1;
        }
    }
    let mut end = start;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    SourceRange::new(start, end, line, line).unwrap()
}

fn callable_text<'a>(src: &'a str, callable: &fd_flow::Callable) -> &'a str {
    &src[callable.id.byte_range.clone()]
}

/// (kind, callee) pairs of every call site, in NodeId order.
fn classified(result: &fd_flow::RevisionAnalysisResult) -> Vec<(CallKind, Option<String>)> {
    result
        .callsites
        .iter()
        .map(|site| (site.kind, site.callee.clone()))
        .collect()
}

fn kind_counts(result: &fd_flow::RevisionAnalysisResult) -> BTreeMap<CallableKind, usize> {
    let mut counts: BTreeMap<CallableKind, usize> = BTreeMap::new();
    for callable in &result.callables {
        *counts.entry(callable.kind).or_insert(0) += 1;
    }
    counts
}

#[test]
fn module_containers_for_python_rust_and_go() {
    let cases: [(&str, Language, &str); 4] = [
        ("src/a.py", Language::Python, "def f():\n    pass\n"),
        ("src/a.pyi", Language::Python, "def f() -> int: ...\n"),
        ("src/a.rs", Language::Rust, "fn f() {}\n"),
        ("src/a.go", Language::Go, "package p\n\nfunc f() {}\n"),
    ];
    for (path, language, src) in cases {
        assert_eq!(Language::from_path(Path::new(path)), language, "{path}");
        let result = analyze(&input(RevisionSide::New, path, src)).unwrap();
        assert_eq!(result.parse_status, ParseStatus::Clean, "{path}");
        assert_eq!(result.module.id.kind, NodeKind::Module, "{path}");
        assert_eq!(result.module.id.path, path.as_bytes(), "{path}");
        assert_eq!(result.module.id.side, RevisionSide::New, "{path}");
        assert_eq!(result.module.id.byte_range, 0..src.len(), "{path}");
        assert_eq!(result.module.id.ordinal, 0, "{path}");
        assert!(!result.module.changed, "{path}");
        assert!(!result.module.partial, "{path}");
        assert_eq!(result.callables.len(), 1, "{path}");
        assert_eq!(result.callables[0].kind, CallableKind::Function, "{path}");
    }
}

#[test]
fn python_extracts_function_method_and_closure() {
    // Verified node kinds: function_definition (async is a token), lambda,
    // and function_definition whose nearest enclosing scope is a class body
    // (possibly via decorated_definition) -> Method.
    let src = "\
def f():
    pass

async def g():
    pass

class C:
    def m(self):
        pass

    @property
    def p(self):
        return 1

def outer():
    def inner():
        pass

lam = lambda: 1
";
    let result = analyze(&input(RevisionSide::New, "src/a.py", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let counts = kind_counts(&result);
    // f, g, outer, and the nested inner are Functions (inner's nearest scope
    // is `outer`, not the class).
    assert_eq!(counts.get(&CallableKind::Function), Some(&4));
    assert_eq!(
        counts.get(&CallableKind::Method),
        Some(&2),
        "m + decorated p"
    );
    assert_eq!(counts.get(&CallableKind::Closure), Some(&1), "lambda");
    assert_eq!(result.callables.len(), 7);
    assert!(
        !result
            .callables
            .iter()
            .any(|callable| callable.kind == CallableKind::Generator)
    );
}

#[test]
fn python_classifies_calls_by_callee_node() {
    let src = "\
def h():
    self.m()
    obj.m()
    d[k]()
    ClassName()
    d['k']()
";
    let result = analyze(&input(RevisionSide::New, "src/a.py", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let mut got = classified(&result);
    got.sort_by_key(|(kind, _)| *kind);
    assert_eq!(
        got,
        vec![
            // ClassName() is a plain Direct call: Python has no new-expression
            // node, and constructor-ness is never guessed from capitalization.
            (CallKind::Direct, Some("ClassName".to_owned())),
            (CallKind::ThisMethod, Some("m".to_owned())),
            (CallKind::NoncomputedMember, Some("m".to_owned())),
            (CallKind::Computed, None),
            (CallKind::Computed, None),
        ]
    );
    // No constructor rule outside the TS/JS family.
    assert!(
        !result
            .callsites
            .iter()
            .any(|site| site.kind == CallKind::ConstructorCall)
    );
}

#[test]
fn rust_extracts_function_method_and_closure() {
    // Verified node kinds: function_item (async via function_modifiers) inside
    // an impl_item/trait_item declaration list -> Method; trait signatures
    // without bodies are function_signature_item and stay non-callables.
    let src = "\
fn f() {}

async fn g() {}

impl C {
    fn m(&self) {}
}

trait T {
    fn t(&self);
    fn d(&self) {}
}

fn outer() {
    fn inner() {}
    let c = |x| x;
}
";
    let result = analyze(&input(RevisionSide::New, "src/a.rs", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let counts = kind_counts(&result);
    assert_eq!(
        counts.get(&CallableKind::Function),
        Some(&4),
        "f, g, outer, inner"
    );
    assert_eq!(
        counts.get(&CallableKind::Method),
        Some(&2),
        "impl m + trait d"
    );
    assert_eq!(counts.get(&CallableKind::Closure), Some(&1), "closure c");
    assert_eq!(result.callables.len(), 7);
    // The trait signature `fn t(&self);` has no body and is not a callable.
    assert!(
        !result
            .callables
            .iter()
            .any(|callable| callable_text(src, callable).contains("fn t("))
    );
}

#[test]
fn rust_classifies_calls_by_callee_node() {
    let src = "\
fn h() {
    self.f();
    x.f();
    a.b.f();
    Foo::new();
    Self::f();
    v[i]();
    let s = Foo { a: 1 };
    f()();
}
";
    let result = analyze(&input(RevisionSide::New, "src/a.rs", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let mut got = classified(&result);
    got.sort_by_key(|(kind, _)| *kind);
    assert_eq!(
        got,
        vec![
            // Scoped paths keep their whole text as the callee.
            (CallKind::Direct, Some("Foo::new".to_owned())),
            (CallKind::Direct, Some("Self::f".to_owned())),
            // f()(): the inner f() is Direct.
            (CallKind::Direct, Some("f".to_owned())),
            (CallKind::ThisMethod, Some("f".to_owned())),
            (CallKind::NoncomputedMember, Some("f".to_owned())),
            (CallKind::NoncomputedMember, Some("f".to_owned())),
            (CallKind::Computed, None),
            // The outer call on a call result is Unsupported.
            (CallKind::Unsupported, None),
        ]
    );
    // A struct literal (struct_expression) produces no call site at all:
    // 8 call sites for the 8 real calls above, nothing for `Foo { a: 1 }`.
    assert_eq!(result.callsites.len(), 8);
    assert!(
        !result
            .callsites
            .iter()
            .any(|site| site.kind == CallKind::ConstructorCall)
    );
}

#[test]
fn go_extracts_function_method_and_closure() {
    // Verified node kinds: function_declaration, method_declaration (with a
    // receiver), func_literal.
    let src = "\
package p

func f() {}

type R struct{}

func (r R) M() {}

var g = func() {}
";
    let result = analyze(&input(RevisionSide::New, "src/a.go", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let counts = kind_counts(&result);
    assert_eq!(counts.get(&CallableKind::Function), Some(&1));
    assert_eq!(counts.get(&CallableKind::Method), Some(&1));
    assert_eq!(counts.get(&CallableKind::Closure), Some(&1));
    assert_eq!(result.callables.len(), 3);
}

#[test]
fn go_classifies_calls_by_callee_node() {
    let src = "\
package p

func h() {
    pkg.F()
    x.M()
    m[k]()
    new(T)
    make([]int, 0)
    _ = &T{}
    f()()
}
";
    let result = analyze(&input(RevisionSide::New, "src/a.go", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let mut got = classified(&result);
    got.sort_by_key(|(kind, _)| *kind);
    assert_eq!(
        got,
        vec![
            // new(T) and make(...) are ordinary Direct calls; Go has no
            // new-expression node and no ConstructorCall shape. Within Direct
            // the stable sort keeps byte order: new, make, f.
            (CallKind::Direct, Some("new".to_owned())),
            (CallKind::Direct, Some("make".to_owned())),
            (CallKind::Direct, Some("f".to_owned())),
            // Go has no `this`, so selectors are always NoncomputedMember.
            (CallKind::NoncomputedMember, Some("F".to_owned())),
            (CallKind::NoncomputedMember, Some("M".to_owned())),
            (CallKind::Computed, None),
            (CallKind::Unsupported, None),
        ]
    );
    // 7 call sites: `&T{}` is a composite literal, not a call.
    assert_eq!(result.callsites.len(), 7);
    assert!(
        !result
            .callsites
            .iter()
            .any(|site| site.kind == CallKind::ConstructorCall)
    );
    assert!(
        !result
            .callsites
            .iter()
            .any(|site| site.kind == CallKind::ThisMethod)
    );
}

#[test]
fn same_line_closures_keep_distinct_identities_per_family() {
    // Python: two lambdas in one list (one-line tuple assignment is invalid).
    let py = "fs = [lambda: 1, lambda: 2]\n";
    let result = analyze(&input(RevisionSide::New, "src/a.py", py)).unwrap();
    let closures: Vec<&fd_flow::Callable> = result
        .callables
        .iter()
        .filter(|callable| callable.kind == CallableKind::Closure)
        .collect();
    assert_eq!(closures.len(), 2, "py");
    assert_ne!(closures[0].id, closures[1].id);
    assert_ne!(closures[0].id.byte_range, closures[1].id.byte_range);

    // Rust: two closures on one line.
    let rs = "fn h() { let f = |_| 1; let g = |_| 2; }\n";
    let result = analyze(&input(RevisionSide::New, "src/a.rs", rs)).unwrap();
    let closures: Vec<&fd_flow::Callable> = result
        .callables
        .iter()
        .filter(|callable| callable.kind == CallableKind::Closure)
        .collect();
    assert_eq!(closures.len(), 2, "rs");
    assert_ne!(closures[0].id, closures[1].id);
    assert_ne!(closures[0].id.byte_range, closures[1].id.byte_range);

    // Go: two func literals on one line.
    let go = "package p\n\nfunc h() { f := func() {}; g := func() {} }\n";
    let result = analyze(&input(RevisionSide::New, "src/a.go", go)).unwrap();
    let closures: Vec<&fd_flow::Callable> = result
        .callables
        .iter()
        .filter(|callable| callable.kind == CallableKind::Closure)
        .collect();
    assert_eq!(closures.len(), 2, "go");
    assert_ne!(closures[0].id, closures[1].id);
    assert_ne!(closures[0].id.byte_range, closures[1].id.byte_range);
}

#[test]
fn partial_parse_per_family_keeps_valid_nodes() {
    let cases: [(&str, &str); 3] = [
        (
            "src/a.py",
            "def good():\n    ok()\n\ndef bad():\n    if ( {\n",
        ),
        ("src/a.rs", "fn good() { ok(); }\nfn bad() { if ( { }\n"),
        (
            "src/a.go",
            "package p\n\nfunc good() { ok() }\nfunc bad() { if ( { }\n",
        ),
    ];
    for (path, src) in cases {
        let result = analyze(&input(RevisionSide::New, path, src)).unwrap();
        assert_eq!(result.parse_status, ParseStatus::PartialParse, "{path}");
        assert!(result.module.partial, "{path}");
        // The valid function outside the error is kept and not partial.
        let good = result
            .callables
            .iter()
            .find(|callable| callable_text(src, callable).contains("good"))
            .unwrap_or_else(|| panic!("good function missing for {path}"));
        assert!(!good.partial, "{path}");
        // Any surviving broken function is marked partial via has_error().
        assert!(
            result
                .callables
                .iter()
                .filter(|callable| callable_text(src, callable).contains("bad"))
                .all(|callable| callable.partial),
            "{path}"
        );
        let ok_call = result
            .callsites
            .iter()
            .find(|site| site.callee.as_deref() == Some("ok"))
            .unwrap_or_else(|| panic!("ok() missing for {path}"));
        assert_eq!(ok_call.kind, CallKind::Direct, "{path}");
        assert!(!ok_call.partial, "{path}");
    }
}

#[test]
fn old_and_new_sides_are_disjoint_per_family() {
    let cases: [(&str, &str); 3] = [
        ("src/a.py", "def f():\n    g()\n"),
        ("src/a.rs", "fn f() { g(); }\n"),
        ("src/a.go", "package p\n\nfunc f() { g() }\n"),
    ];
    for (path, src) in cases {
        let old = analyze(&input(RevisionSide::Old, path, src)).unwrap();
        let new = analyze(&input(RevisionSide::New, path, src)).unwrap();
        let old_ids: Vec<&fd_flow::NodeId> = std::iter::once(&old.module.id)
            .chain(old.callables.iter().map(|callable| &callable.id))
            .chain(old.callsites.iter().map(|site| &site.id))
            .collect();
        let new_ids: Vec<&fd_flow::NodeId> = std::iter::once(&new.module.id)
            .chain(new.callables.iter().map(|callable| &callable.id))
            .chain(new.callsites.iter().map(|site| &site.id))
            .collect();
        assert!(!old_ids.is_empty(), "{path}");
        assert_eq!(old_ids.len(), new_ids.len(), "{path}");
        assert!(
            old_ids.iter().all(|id| id.side == RevisionSide::Old),
            "{path}"
        );
        assert!(
            new_ids.iter().all(|id| id.side == RevisionSide::New),
            "{path}"
        );
        for old_id in &old_ids {
            for new_id in &new_ids {
                assert_ne!(old_id, new_id, "side is part of every NodeId ({path})");
            }
        }
    }
}

#[test]
fn changed_line_ranges_mark_nodes_per_family() {
    let cases: [(&str, &str, usize); 3] = [
        (
            "src/a.py",
            "def a():\n    return 1\n\ndef b():\n    return 2\n",
            2,
        ),
        (
            "src/a.rs",
            "fn a() {\n    ok();\n}\n\nfn b() {\n    ok();\n}\n",
            2,
        ),
        (
            "src/a.go",
            "package p\n\nfunc a() {\n    ok()\n}\n\nfunc b() {\n    ok()\n}\n",
            4,
        ),
    ];
    for (path, src, line) in cases {
        let result = analyze(&input_with(
            RevisionSide::New,
            path,
            src,
            vec![line_range(src, line)],
        ))
        .unwrap();
        let a = result
            .callables
            .iter()
            .find(|callable| callable_text(src, callable).contains("a"))
            .unwrap_or_else(|| panic!("a missing for {path}"));
        let b = result
            .callables
            .iter()
            .find(|callable| callable_text(src, callable).contains("b"))
            .unwrap_or_else(|| panic!("b missing for {path}"));
        assert!(a.changed, "{path}");
        assert!(!b.changed, "{path}");
        assert!(result.module.changed, "{path}");
        // Without changed ranges nothing is marked changed.
        let result = analyze(&input(RevisionSide::New, path, src)).unwrap();
        assert!(!result.module.changed, "{path}");
        assert!(
            result.callables.iter().all(|callable| !callable.changed),
            "{path}"
        );
    }
}

#[test]
fn unknown_extensions_stay_rejected() {
    for path in ["src/a.txt", "src/a.md", "src/a"] {
        assert_eq!(
            Language::from_path(Path::new(path)),
            Language::Unknown,
            "{path}"
        );
        let result = analyze(&input(RevisionSide::New, path, "x = 1\n"));
        assert_eq!(result, Err(FlowError::UnsupportedLanguage), "{path}");
    }
}

#[test]
fn invalid_utf8_is_rejected_for_the_new_families_too() {
    for path in ["src/a.py", "src/a.rs", "src/a.go"] {
        let mut bytes = b"x = 1".to_vec();
        bytes.push(0xff);
        let input = RevisionAnalysisInput {
            side: RevisionSide::New,
            path: path.as_bytes().to_vec(),
            language: Language::from_path(Path::new(path)),
            bytes,
            changed_ranges: Vec::new(),
            present: true,
            suppression: None,
        };
        assert_eq!(analyze(&input), Err(FlowError::InvalidUtf8), "{path}");
    }
}

#[test]
fn ts_family_classification_is_unchanged() {
    // Regression check in the same style as extraction.rs: the TS/JS family
    // must classify identically after the new families were added.
    let src = "\
foo();
this.bar();
obj.baz();
client[key]();
new Foo();
";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    assert_eq!(
        classified(&result),
        vec![
            (CallKind::Direct, Some("foo".to_owned())),
            (CallKind::ThisMethod, Some("bar".to_owned())),
            (CallKind::NoncomputedMember, Some("baz".to_owned())),
            (CallKind::ConstructorCall, Some("Foo".to_owned())),
            (CallKind::Computed, None),
        ]
    );
}

#[test]
fn call_sites_are_tagged_with_their_enclosing_scope() {
    use fd_flow::CallSiteScope;

    fn scopes_by_callee(
        result: &fd_flow::RevisionAnalysisResult,
    ) -> std::collections::BTreeMap<String, CallSiteScope> {
        result
            .callsites
            .iter()
            .map(|site| (site.callee.clone().expect("named callee"), site.scope))
            .collect()
    }

    // Python: module level vs function, classmethod body, lambda, and a
    // class-body call site at module level.
    let python = analyze(&input(
        RevisionSide::New,
        "src/a.py",
        "top()\ndef f():\n    inner()\n    class C:\n        body_call()\n    g = lambda: lam()\n",
    ))
    .unwrap();
    let tags = scopes_by_callee(&python);
    assert_eq!(tags.get("top"), Some(&CallSiteScope::Module));
    assert_eq!(tags.get("inner"), Some(&CallSiteScope::Nested));
    assert_eq!(tags.get("body_call"), Some(&CallSiteScope::Nested));
    assert_eq!(tags.get("lam"), Some(&CallSiteScope::Nested));

    // A call in a class body at module level is Nested too: the class body
    // is its own namespace, not the module statement sequence.
    let python2 = analyze(&input(
        RevisionSide::New,
        "src/b.py",
        "class C:\n    x = class_body()\n",
    ))
    .unwrap();
    let tags2 = scopes_by_callee(&python2);
    assert_eq!(tags2.get("class_body"), Some(&CallSiteScope::Nested));

    // Rust: function bodies and closures nest.
    let rust = analyze(&input(
        RevisionSide::New,
        "src/a.rs",
        "fn top() { inner(); let f = || { closure_body() }; }\n",
    ))
    .unwrap();
    let tags = scopes_by_callee(&rust);
    for scope in tags.values() {
        assert_eq!(scope, &CallSiteScope::Nested);
    }

    // Go: function bodies nest.
    let go = analyze(&input(
        RevisionSide::New,
        "src/a.go",
        "package p\n\nfunc f() {\n\tinner()\n}\n",
    ))
    .unwrap();
    let tags = scopes_by_callee(&go);
    assert_eq!(tags.get("inner"), Some(&CallSiteScope::Nested));
}
