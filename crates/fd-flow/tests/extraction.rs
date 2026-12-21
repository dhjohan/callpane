//! Extraction tests for the TS/JSX/JS structural parser in fd-flow.

use std::collections::BTreeMap;
use std::path::Path;

use fd_core::{Language, RevisionSuppression, SourceRange};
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

#[test]
fn module_containers_for_every_extension_variant() {
    let cases: [(&str, Language); 8] = [
        ("src/a.ts", Language::TypeScript),
        ("src/a.mts", Language::TypeScript),
        ("src/a.cts", Language::TypeScript),
        ("src/a.tsx", Language::Tsx),
        ("src/a.js", Language::JavaScript),
        ("src/a.mjs", Language::JavaScript),
        ("src/a.cjs", Language::JavaScript),
        ("src/a.jsx", Language::Jsx),
    ];
    let src = "function f() {}\n";
    for (path, language) in cases {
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
fn extracts_every_callable_kind() {
    let src = "\
function decl() {}
function* gen_decl() { yield 1; }
const fe = function () {};
const ge = function* () {};
const ar = () => 1;
class C {
  constructor() {}
  method() {}
}
";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    let mut counts: BTreeMap<CallableKind, usize> = BTreeMap::new();
    for callable in &result.callables {
        *counts.entry(callable.kind).or_insert(0) += 1;
    }
    assert_eq!(counts.get(&CallableKind::Function), Some(&2), "decl + fe");
    assert_eq!(
        counts.get(&CallableKind::Generator),
        Some(&2),
        "gen decl + expr"
    );
    assert_eq!(counts.get(&CallableKind::Closure), Some(&1), "arrow");
    assert_eq!(counts.get(&CallableKind::Method), Some(&1), "method");
    assert_eq!(
        counts.get(&CallableKind::Constructor),
        Some(&1),
        "constructor"
    );
    assert_eq!(result.callables.len(), 7);
    // The constructor is recognized via the method's name field, not by
    // scanning source text: its node range starts at the `constructor` name.
    let ctor = result
        .callables
        .iter()
        .find(|callable| callable.kind == CallableKind::Constructor)
        .unwrap();
    assert!(callable_text(src, ctor).starts_with("constructor"));
}

#[test]
fn classifies_call_sites_by_syntax_nodes() {
    let src = "\
foo();
this.bar();
obj.baz();
client[key]();
items[i].name();
run(\"a[b]\");
new Foo();
";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    let classified: Vec<(CallKind, Option<String>)> = result
        .callsites
        .iter()
        .map(|site| (site.kind, site.callee.clone()))
        .collect();
    // Results are sorted by NodeId (side, path, kind, byte range, ordinal),
    // so within Call nodes the CallKind orders before the byte range.
    assert_eq!(
        classified,
        vec![
            (CallKind::Direct, Some("foo".to_owned())),
            // run("a[b]"): the "[b]" lives inside a string argument, so the
            // callee is still the identifier `run` -> Direct, not Computed.
            (CallKind::Direct, Some("run".to_owned())),
            (CallKind::ThisMethod, Some("bar".to_owned())),
            (CallKind::NoncomputedMember, Some("baz".to_owned())),
            // items[i].name(): dynamic receiver but a noncomputed final member.
            (CallKind::NoncomputedMember, Some("name".to_owned())),
            (CallKind::ConstructorCall, Some("Foo".to_owned())),
            // client[key](): computed access, classified by the subscript node.
            (CallKind::Computed, None),
        ]
    );
}

#[test]
fn unsupported_call_shapes_become_boundaries() {
    let src = "f()();\nimport(\"x\");\n";
    let result = analyze(&input(RevisionSide::New, "src/a.js", src)).unwrap();
    let kinds: Vec<CallKind> = result.callsites.iter().map(|site| site.kind).collect();
    // `f()()` is two call sites: the inner `f()` is Direct, the outer call on
    // a call result is Unsupported; `import("x")` is Unsupported too.
    assert_eq!(
        kinds,
        vec![
            CallKind::Direct,
            CallKind::Unsupported,
            CallKind::Unsupported
        ]
    );
    assert_eq!(result.callsites[0].callee.as_deref(), Some("f"));
    assert!(
        result.callsites[1..]
            .iter()
            .all(|site| site.callee.is_none())
    );
}

#[test]
fn same_line_closures_keep_distinct_identities() {
    let src = "const f = () => 1, g = () => 2;\n";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.callables.len(), 2);
    assert!(
        result
            .callables
            .iter()
            .all(|callable| callable.kind == CallableKind::Closure)
    );
    assert_ne!(result.callables[0].id, result.callables[1].id);
    assert_ne!(
        result.callables[0].id.byte_range,
        result.callables[1].id.byte_range
    );
    assert_eq!(result.callables[0].id.ordinal, 0);
    assert_eq!(result.callables[1].id.ordinal, 0);
}

#[test]
fn invalid_utf8_is_rejected_never_lossy_converted() {
    let mut bytes = b"function f() {}".to_vec();
    bytes.push(0xff);
    let input = RevisionAnalysisInput {
        side: RevisionSide::New,
        path: b"src/a.ts".to_vec(),
        language: Language::TypeScript,
        bytes,
        changed_ranges: Vec::new(),
        present: true,
        suppression: None,
    };
    assert_eq!(analyze(&input), Err(FlowError::InvalidUtf8));
}

#[test]
fn partial_parse_skips_error_subtree_but_keeps_valid_nodes() {
    let src = "function good() { ok(); }\nfunction bad() { if ( { }\n";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::PartialParse);
    assert!(result.module.partial);
    // The broken function lives inside an ERROR subtree and is skipped; the
    // valid function outside the error is kept and not marked partial.
    assert_eq!(result.callables.len(), 1);
    let good = &result.callables[0];
    assert!(callable_text(src, good).starts_with("function good"));
    assert!(!good.partial);
    assert_eq!(result.callsites.len(), 1);
    assert_eq!(result.callsites[0].kind, CallKind::Direct);
    assert_eq!(result.callsites[0].callee.as_deref(), Some("ok"));
    assert!(!result.callsites[0].partial);
}

#[test]
fn per_node_partial_status_comes_from_has_error_on_the_node_itself() {
    // `g(1 + )` parses as a call_expression containing a MISSING node: the
    // call node itself has_error() == true, while `k()` in the other
    // function does not.
    let src = "function f() { g(1 + ); }\nfunction h() { k(); }\n";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::PartialParse);
    assert_eq!(result.callables.len(), 2);
    let f = result
        .callables
        .iter()
        .find(|callable| callable_text(src, callable).starts_with("function f"))
        .unwrap();
    let h = result
        .callables
        .iter()
        .find(|callable| callable_text(src, callable).starts_with("function h"))
        .unwrap();
    assert!(f.partial);
    assert!(!h.partial);
    let g_call = result
        .callsites
        .iter()
        .find(|site| site.callee.as_deref() == Some("g"))
        .unwrap();
    let k_call = result
        .callsites
        .iter()
        .find(|site| site.callee.as_deref() == Some("k"))
        .unwrap();
    assert_eq!(g_call.kind, CallKind::Direct);
    assert!(g_call.partial);
    assert!(!k_call.partial);
}

#[test]
fn depth_limited_input_is_marked_partial_without_a_parse_error() {
    // 100 nested arrays parse cleanly well below the 2048 extractor limit.
    let shallow = format!("{}1{}", "[".repeat(100), "]".repeat(100));
    let result = analyze(&input(RevisionSide::New, "src/a.js", &shallow)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    assert!(!result.module.partial);
    // 3000 nested arrays parse cleanly (the root has no ERROR node) but exceed
    // the extractor recursion depth limit, so the result is marked partial by
    // depth alone. module.partial comes from root.has_error(), so it stays
    // false here -- which is exactly what distinguishes depth limiting from a
    // genuine parse error below.
    let deep = format!("{}1{}", "[".repeat(3000), "]".repeat(3000));
    let result = analyze(&input(RevisionSide::New, "src/a.js", &deep)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::PartialParse);
    assert!(
        !result.module.partial,
        "the deep input parses cleanly; partial must come from the depth limit, not an ERROR node"
    );
    assert_eq!(result.module.id.kind, NodeKind::Module);
    // A genuine syntax error is distinguishable: partial parse AND a partial
    // module (the root carries an ERROR node).
    let broken = "const x = ;\n";
    let result = analyze(&input(RevisionSide::New, "src/a.js", broken)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::PartialParse);
    assert!(
        result.module.partial,
        "a parse error must mark the module partial"
    );
}

/// The depth tests run on a large explicit stack so they probe the
/// recursion *cap*, not the test runner's smaller default stack: with the
/// cap in place the analysis needs only a constant, small stack regardless
/// of nesting depth, so these tests are fast and stable on any platform. On
/// the unfixed code the walkers recursed to the full input depth and
/// overflowed this stack, which is how the crash was reported. The stack
/// sizes are chosen so the unfixed code overflows while the capped code
/// (2048 frames deep, independent of input depth) fits comfortably.
fn on_big_stack<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(f)
        .expect("spawn depth-test thread")
        .join()
        .expect("depth-test thread must not panic");
}

fn on_stack<F>(stack_size: usize, f: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(stack_size)
        .spawn(f)
        .expect("spawn depth-test thread")
        .join()
        .expect("depth-test thread must not panic");
}

const DEEP_NESTING: usize = 65_536;

#[test]
fn deeply_nested_python_expression_does_not_overflow_the_stack() {
    on_big_stack(|| {
        let src = format!(
            "x = {}1{}\n",
            "(".repeat(DEEP_NESTING),
            ")".repeat(DEEP_NESTING)
        );
        let result = analyze(&input(RevisionSide::New, "src/a.py", &src)).unwrap();
        assert_eq!(result.parse_status, ParseStatus::PartialParse);
    });
}

#[test]
fn deeply_nested_python_walrus_chain_does_not_overflow_the_stack() {
    on_big_stack(|| {
        let mut src = String::from("x = ");
        for name in ["a", "b", "c"].iter().cycle().take(DEEP_NESTING) {
            src.push('(');
            src.push_str(name);
            src.push_str(" := ");
        }
        src.push('1');
        src.push_str(&")".repeat(DEEP_NESTING));
        src.push('\n');
        let result = analyze(&input(RevisionSide::New, "src/a.py", &src)).unwrap();
        assert_eq!(result.parse_status, ParseStatus::PartialParse);
    });
}

#[test]
fn deeply_nested_declarator_pattern_does_not_overflow_the_stack() {
    on_stack(4 * 1024 * 1024, || {
        // Nested array-destructuring pattern in a binding position: this
        // drives `collect_pattern_names`, which was unbounded before.
        let src = format!(
            "export const {}1{} = y;\n",
            "[".repeat(DEEP_NESTING),
            "]".repeat(DEEP_NESTING)
        );
        let result = analyze(&input(RevisionSide::New, "src/a.ts", &src)).unwrap();
        assert_eq!(result.parse_status, ParseStatus::PartialParse);
    });
}

#[test]
fn old_and_new_sides_produce_disjoint_node_identities() {
    let src = "function f() { g(); }\n";
    let old = analyze(&input(RevisionSide::Old, "src/a.ts", src)).unwrap();
    let new = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    let old_ids: Vec<&fd_flow::NodeId> = std::iter::once(&old.module.id)
        .chain(old.callables.iter().map(|callable| &callable.id))
        .chain(old.callsites.iter().map(|site| &site.id))
        .collect();
    let new_ids: Vec<&fd_flow::NodeId> = std::iter::once(&new.module.id)
        .chain(new.callables.iter().map(|callable| &callable.id))
        .chain(new.callsites.iter().map(|site| &site.id))
        .collect();
    assert!(!old_ids.is_empty());
    assert_eq!(old_ids.len(), new_ids.len());
    assert!(old_ids.iter().all(|id| id.side == RevisionSide::Old));
    assert!(new_ids.iter().all(|id| id.side == RevisionSide::New));
    for old_id in &old_ids {
        for new_id in &new_ids {
            assert_ne!(old_id, new_id, "side is part of every NodeId");
        }
    }
}

#[test]
fn changed_line_range_marks_enclosing_callable_and_module() {
    let src = "function a() {\n  return 1;\n}\nfunction b() {\n  return 2;\n}\n";
    // Line 2 is inside `function a` only.
    let result = analyze(&input_with(
        RevisionSide::New,
        "src/a.ts",
        src,
        vec![line_range(src, 2)],
    ))
    .unwrap();
    let a = result
        .callables
        .iter()
        .find(|callable| callable_text(src, callable).starts_with("function a"))
        .unwrap();
    let b = result
        .callables
        .iter()
        .find(|callable| callable_text(src, callable).starts_with("function b"))
        .unwrap();
    assert!(a.changed);
    assert!(!b.changed);
    assert!(result.module.changed);
    // Without changed ranges nothing is marked changed (the module flag is
    // computed, not hard-coded).
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert!(!result.module.changed);
    assert!(result.callables.iter().all(|callable| !callable.changed));
}

#[test]
fn only_nodes_with_bodies_are_callables() {
    // An overload signature (function_signature) and an interface method
    // (method_signature) have no body and must not become callables.
    let src = "function overload(a: string): void;\ninterface I { m(): void; }\n";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    assert!(result.callables.is_empty());
    assert!(result.callsites.is_empty());
    assert_eq!(result.module.id.kind, NodeKind::Module);
}

#[test]
fn unsupported_languages_are_rejected() {
    // Python/Rust/Go are supported families since the S8b slice (covered in
    // extraction_languages.rs); only unknown extensions stay rejected here.
    for path in ["src/a.txt", "src/a.md"] {
        let result = analyze(&input(RevisionSide::New, path, "x = 1\n"));
        assert_eq!(result, Err(FlowError::UnsupportedLanguage), "{path}");
    }
}

#[test]
fn suppression_skips_parsing_and_is_carried_through() {
    // Invalid UTF-8 plus a suppression: suppression wins, no parsing happens.
    let mut bytes = b"not utf8: ".to_vec();
    bytes.push(0xff);
    let input = RevisionAnalysisInput {
        side: RevisionSide::Old,
        path: b"src/blob.ts".to_vec(),
        language: Language::TypeScript,
        bytes,
        changed_ranges: Vec::new(),
        present: true,
        suppression: Some(RevisionSuppression::Binary),
    };
    let result = analyze(&input).unwrap();
    assert_eq!(result.suppression, Some(RevisionSuppression::Binary));
    assert_eq!(result.parse_status, ParseStatus::PartialParse);
    assert_eq!(result.module.id.kind, NodeKind::Module);
    assert_eq!(result.module.id.byte_range, 0..0);
    assert!(result.callables.is_empty());
    assert!(result.callsites.is_empty());
}

#[test]
fn absent_side_with_empty_bytes_yields_an_empty_clean_module() {
    let input = RevisionAnalysisInput {
        side: RevisionSide::Old,
        path: b"src/deleted.ts".to_vec(),
        language: Language::TypeScript,
        bytes: Vec::new(),
        changed_ranges: Vec::new(),
        present: false,
        suppression: None,
    };
    let result = analyze(&input).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    assert_eq!(result.module.id.byte_range, 0..0);
    assert!(!result.module.changed);
    assert!(result.callables.is_empty());
    assert!(result.callsites.is_empty());
}

#[test]
fn tsx_closures_and_calls_are_extracted() {
    let src = "const el = <div onClick={() => go()}>{x}</div>;\n";
    let result = analyze(&input(RevisionSide::New, "src/a.tsx", src)).unwrap();
    assert_eq!(result.parse_status, ParseStatus::Clean);
    assert!(
        result
            .callables
            .iter()
            .any(|callable| callable.kind == CallableKind::Closure)
    );
    assert!(
        result
            .callsites
            .iter()
            .any(|site| site.kind == CallKind::Direct && site.callee.as_deref() == Some("go"))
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

    let result = analyze(&input(
        RevisionSide::New,
        "src/a.ts",
        "top();\nfunction f() { inner(); const g = () => arrow(); }\nconst o = { m() { return method(); } };\n",
    ))
    .unwrap();
    let tags = scopes_by_callee(&result);
    assert_eq!(tags.get("top"), Some(&CallSiteScope::Module));
    assert_eq!(tags.get("inner"), Some(&CallSiteScope::Nested));
    assert_eq!(tags.get("arrow"), Some(&CallSiteScope::Nested));
    assert_eq!(tags.get("method"), Some(&CallSiteScope::Nested));
}
