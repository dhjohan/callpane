//! Extraction tests for the `Callable::name` field in fd-flow.
//!
//! Every callable node kind takes its `name` field text when the syntax node
//! has one; anonymous shapes (arrows, closures, lambdas, func literals) and
//! the module container carry `None`. The existing `Callable` fields are
//! asserted alongside so a regression in either is caught here.

use std::path::Path;

use fd_core::Language;
use fd_flow::{CallableKind, NodeKind, RevisionAnalysisInput, RevisionSide, analyze};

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

fn callable_text<'a>(src: &'a str, callable: &fd_flow::Callable) -> &'a str {
    &src[callable.id.byte_range.clone()]
}

/// The name of the unique callable whose source text contains `needle`.
fn name_of(src: &str, result: &fd_flow::RevisionAnalysisResult, needle: &str) -> Option<String> {
    let matches: Vec<&fd_flow::Callable> = result
        .callables
        .iter()
        .filter(|callable| callable_text(src, callable).contains(needle))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "exactly one callable must contain {needle:?} in {src:?}"
    );
    matches[0].name.clone()
}

#[test]
fn ts_callable_names_come_from_the_name_field() {
    let src = "\
function foo() {}
function* gen() { yield 1; }
const named = function bar() {};
const anon = function () {};
const arrow = () => 1;
class C {
  constructor() {}
  method() {}
}
";
    let result = analyze(&input(RevisionSide::New, "src/a.ts", src)).unwrap();
    assert_eq!(result.parse_status, fd_flow::ParseStatus::Clean);
    // The module container has no name.
    assert_eq!(result.module.id.kind, NodeKind::Module);
    assert_eq!(result.module.name, None);

    assert_eq!(
        name_of(src, &result, "function foo"),
        Some("foo".to_owned())
    );
    assert_eq!(
        name_of(src, &result, "function* gen"),
        Some("gen".to_owned())
    );
    assert_eq!(
        name_of(src, &result, "function bar"),
        Some("bar".to_owned())
    );
    assert_eq!(
        name_of(src, &result, "function ()"),
        None,
        "anonymous function expression"
    );
    assert_eq!(name_of(src, &result, "=> 1"), None, "arrow function");
    assert_eq!(
        name_of(src, &result, "constructor()"),
        Some("constructor".to_owned())
    );
    assert_eq!(name_of(src, &result, "method()"), Some("method".to_owned()));

    // The other Callable fields still behave: kinds and identities are intact.
    let foo = result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("foo"))
        .unwrap();
    assert_eq!(foo.kind, CallableKind::Function);
    assert_eq!(foo.id.kind, NodeKind::Callable(CallableKind::Function));
    assert_eq!(foo.id.path, b"src/a.ts");
    assert!(!foo.changed);
    assert!(!foo.partial);
    let constructor = result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("constructor"))
        .unwrap();
    assert_eq!(constructor.kind, CallableKind::Constructor);
    let arrow = result
        .callables
        .iter()
        .find(|callable| callable.kind == CallableKind::Closure)
        .unwrap();
    assert_eq!(arrow.name, None);
}

#[test]
fn python_callable_names_come_from_the_name_field() {
    let src = "\
def f():
    pass

class C:
    def m(self):
        pass

lam = lambda: 1
";
    let result = analyze(&input(RevisionSide::New, "src/a.py", src)).unwrap();
    assert_eq!(result.module.name, None);
    assert_eq!(name_of(src, &result, "def f"), Some("f".to_owned()));
    assert_eq!(name_of(src, &result, "def m"), Some("m".to_owned()));
    let lambda = result
        .callables
        .iter()
        .find(|callable| callable.kind == CallableKind::Closure)
        .unwrap();
    assert!(callable_text(src, lambda).contains("lambda"));
    assert_eq!(lambda.name, None, "lambda");
    let method = result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("m"))
        .unwrap();
    assert_eq!(method.kind, CallableKind::Method);
}

#[test]
fn rust_callable_names_come_from_the_name_field() {
    let src = "\
fn f() {}

impl C {
    fn m(&self) {}
}

fn outer() {
    let c = |x| x;
}
";
    let result = analyze(&input(RevisionSide::New, "src/a.rs", src)).unwrap();
    assert_eq!(result.module.name, None);
    assert_eq!(name_of(src, &result, "fn f"), Some("f".to_owned()));
    assert_eq!(name_of(src, &result, "fn m"), Some("m".to_owned()));
    let closure = result
        .callables
        .iter()
        .find(|callable| callable.kind == CallableKind::Closure)
        .unwrap();
    assert!(callable_text(src, closure).contains("|x| x"));
    assert_eq!(closure.name, None, "closure expression");
    let method = result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("m"))
        .unwrap();
    assert_eq!(method.kind, CallableKind::Method);
}

#[test]
fn go_callable_names_come_from_the_name_field() {
    let src = "\
package p

func f() {}

type R struct{}

func (r R) M() {}

var g = func() {}
";
    let result = analyze(&input(RevisionSide::New, "src/a.go", src)).unwrap();
    assert_eq!(result.module.name, None);
    assert_eq!(name_of(src, &result, "func f"), Some("f".to_owned()));
    assert_eq!(name_of(src, &result, "func (r R) M"), Some("M".to_owned()));
    let literal = result
        .callables
        .iter()
        .find(|callable| callable.kind == CallableKind::Closure)
        .unwrap();
    assert!(callable_text(src, literal).contains("func() {}"));
    assert_eq!(literal.name, None, "func literal");
    let method = result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some("M"))
        .unwrap();
    assert_eq!(method.kind, CallableKind::Method);
}
