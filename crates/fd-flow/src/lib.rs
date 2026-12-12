//! Pure structural (syntax-tier) flow analysis over supplied revision bytes.
//!
//! fd-flow performs no I/O, network, environment, or LSP access: the caller
//! supplies the exact bytes of one file-revision and receives an immutable
//! [`RevisionAnalysisResult`]. The scope of this slice is the
//! TypeScript/JSX/JavaScript family (`Language::TypeScript`, `Tsx`,
//! `JavaScript`, `Jsx`) plus Python (`Language::Python`), Rust
//! (`Language::Rust`), and Go (`Language::Go`); anything else is rejected
//! with [`FlowError::UnsupportedLanguage`].
//!
//! Extraction rules (shared by every family):
//! - the module container (the grammar's root node) is always present, and its
//!   `changed` flag is computed from its range like any other node;
//! - only callable nodes *with bodies* become [`Callable`]s; signatures
//!   without bodies are not callables;
//! - call shapes are classified by syntax nodes, never by scanning text, so
//!   `run("a[b]")` in TS/JS stays a direct call;
//! - ERROR/MISSING subtrees of a partial parse are skipped entirely, while
//!   valid nodes outside them are kept; per-node `partial` comes from
//!   `Node::has_error` on the callable/call node itself;
//! - extractor recursion is bounded at 2048; depth-limited results are marked
//!   partial;
//! - invalid UTF-8 is rejected, never lossy-converted.
//!
//! Per-family rules (node kinds verified empirically against the pinned
//! grammars):
//! - TS/JSX/JS: constructors are recognized by the method's `name` field being
//!   `constructor`, never by scanning source text; `new` expressions are
//!   [`CallKind::ConstructorCall`].
//! - Python: `function_definition` is a `Function`, or a `Method` when the
//!   nearest enclosing scope is a class body (decorators wrap the definition in
//!   a `decorated_definition`, which is walked through); `lambda` is a
//!   `Closure`. A `call`'s callee is its `function` field: `identifier` is
//!   Direct, `attribute` on the `self` identifier is ThisMethod, any other
//!   `attribute` is NoncomputedMember, `subscript` is Computed.
//! - Rust: `function_item` is a `Function`, or a `Method` when declared inside
//!   an `impl_item`/`trait_item`; `closure_expression` is a `Closure`. A
//!   `call_expression`'s callee is its `function` field: `identifier` is
//!   Direct, `field_expression` on a `self` value is ThisMethod, any other
//!   `field_expression` is NoncomputedMember, `scoped_identifier` (`Foo::new`)
//!   is Direct with the whole path as the callee, `index_expression` is
//!   Computed. Struct literals (`struct_expression`) are not calls.
//! - Go: `function_declaration` is a `Function`, `method_declaration` is a
//!   `Method`, `func_literal` is a `Closure`. A `call_expression`'s callee is
//!   its `function` field: `identifier` is Direct, `selector_expression` is
//!   NoncomputedMember (Go has no `this`, so no ThisMethod), `index_expression`
//!   is Computed.
//!
//! Binding decision: [`CallKind::ConstructorCall`] remains a TS/JS-only shape
//! (`new_expression`). Python, Rust, and Go have no `new`-expression node, so
//! their constructor-ish calls (`ClassName()`, `Foo::new()`, `new(T)`) are
//! classified as Direct or NoncomputedMember like any other call;
//! constructor-ness is a semantic property the resolver tier decides later.

#![deny(missing_docs)]
// Repository restriction lints: production code here may never crash or swallow
// a failure. `clippy.toml` relaxes them for `#[cfg(test)]` code, and the lints
// are crate-level attributes so integration tests stay free to panic.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::dbg_macro,
    clippy::let_underscore_untyped,
    clippy::let_underscore_must_use
)]

use std::collections::BTreeMap;
use std::fmt;

use fd_core::{Language, SourceRange};

/// Extractor recursion depth limit (workspace budget contract: 2048).
const MAX_EXTRACTOR_DEPTH: usize = 2048;

/// One side of a revision to analyze.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RevisionSide {
    /// The old side of a diff.
    Old,
    /// The new side of a diff.
    New,
}

/// Input for one file-revision. Supplied bytes only; no I/O happens in fd-flow.
#[derive(Debug, Clone)]
pub struct RevisionAnalysisInput {
    /// Which side this input belongs to.
    pub side: RevisionSide,
    /// Canonical Git path bytes.
    pub path: Vec<u8>,
    /// Language from fd-core's extension table.
    pub language: fd_core::Language,
    /// Exact bytes (invalid UTF-8 must be rejected, never lossy-converted).
    pub bytes: Vec<u8>,
    /// Changed line ranges for this side (inclusive one-based lines).
    pub changed_ranges: Vec<fd_core::SourceRange>,
    /// Whether this side exists (added/deleted files have a normal absent side;
    /// an absent side is expected to carry empty bytes and is analyzed like any
    /// other input).
    pub present: bool,
    /// Optional suppression: if present, no parsing happens.
    pub suppression: Option<fd_core::RevisionSuppression>,
}

/// Kinds of callable implementations. Only nodes with bodies are callables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallableKind {
    /// A `function` declaration or function expression.
    Function,
    /// A `function*` declaration or generator function expression.
    Generator,
    /// A class or object-literal method.
    Method,
    /// A constructor: a method whose `name` field is `constructor`.
    Constructor,
    /// An arrow closure.
    Closure,
}

/// Kinds of call sites. Computed and unsupported shapes become boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CallKind {
    /// Direct call: `foo()`.
    Direct,
    /// `this.method()`.
    ThisMethod,
    /// Noncomputed member call: `obj.method()` where the final member access is
    /// noncomputed, even if the receiver is dynamic (`items[i].name()`).
    NoncomputedMember,
    /// Constructor call: `new Foo()`.
    ConstructorCall,
    /// Computed access: `client[key]()`.
    Computed,
    /// Any call shape not covered above.
    Unsupported,
}

/// Stable identity of a node: side + path + kind + byte range + ordinal.
///
/// `Ord` is implemented manually in the declared field order because
/// `std::ops::Range<usize>` does not implement `Ord` itself; the byte range
/// is compared as its `(start, end)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeId {
    /// Revision side this node belongs to.
    pub side: RevisionSide,
    /// Canonical Git path bytes.
    pub path: Vec<u8>,
    /// Node kind.
    pub kind: NodeKind,
    /// Byte range in the supplied bytes.
    pub byte_range: std::ops::Range<usize>,
    /// Ordinal within (side, path, kind, byte_range).
    pub ordinal: u32,
}

impl PartialOrd for NodeId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NodeId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.side
            .cmp(&other.side)
            .then_with(|| self.path.cmp(&other.path))
            .then_with(|| self.kind.cmp(&other.kind))
            .then_with(|| {
                (self.byte_range.start, self.byte_range.end)
                    .cmp(&(other.byte_range.start, other.byte_range.end))
            })
            .then_with(|| self.ordinal.cmp(&other.ordinal))
    }
}

/// Node kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NodeKind {
    /// The module (program) container.
    Module,
    /// A callable implementation with a body.
    Callable(CallableKind),
    /// A call site.
    Call(CallKind),
}

/// A callable implementation with a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Callable {
    /// Stable identity.
    pub id: NodeId,
    /// The callable kind.
    pub kind: CallableKind,
    /// The callable's name from its `name` field, when the syntax node has one.
    /// Anonymous closures, arrows, lambdas, and function expressions with no
    /// name field carry `None`: they can only be called through a binding the
    /// syntax tier does not track.
    pub name: Option<String>,
    /// Whether the callable's range intersects changed lines.
    pub changed: bool,
    /// Whether this node was inside an ERROR/MISSING subtree (partial parse).
    pub partial: bool,
}

/// A call site (resolved later by the resolution tier).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSite {
    /// Stable identity (byte range + ordinal keeps same-line closures distinct).
    pub id: NodeId,
    /// The call kind.
    pub kind: CallKind,
    /// The callee name when known statically (e.g. "foo", "method"), else None.
    pub callee: Option<String>,
    /// Whether the call's range intersects changed lines.
    pub changed: bool,
    /// Whether this call was inside an ERROR/MISSING subtree.
    pub partial: bool,
}

/// Whether a file parsed cleanly or partially.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseStatus {
    /// No ERROR/MISSING subtree and the extractor never hit its depth limit.
    Clean,
    /// The tree contained ERROR/MISSING subtrees or extraction was
    /// depth-limited; such results keep only the valid nodes.
    PartialParse,
}

/// Immutable result for one file-revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionAnalysisResult {
    /// Parse status for this file.
    pub parse_status: ParseStatus,
    /// The module container (changed iff its range intersects changed lines).
    pub module: Callable,
    /// Callable implementations with bodies.
    pub callables: Vec<Callable>,
    /// Call sites found in valid (non-ERROR/MISSING) subtrees.
    pub callsites: Vec<CallSite>,
    /// Optional suppression carried from the input.
    pub suppression: Option<fd_core::RevisionSuppression>,
}

/// A typed analysis error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowError {
    /// The supplied bytes are not valid UTF-8; they are never lossy-converted.
    InvalidUtf8,
    /// The language is outside the families supported by this slice
    /// (TS/JSX/JS, Python, Rust, Go).
    UnsupportedLanguage,
    /// An internal extractor failure.
    Internal(String),
}

impl fmt::Display for FlowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => {
                write!(
                    formatter,
                    "input bytes are not valid UTF-8; refusing lossy conversion"
                )
            }
            Self::UnsupportedLanguage => {
                write!(
                    formatter,
                    "language is outside the families supported by this slice (TS/JSX/JS, Python, Rust, Go)"
                )
            }
            Self::Internal(message) => write!(formatter, "internal flow error: {message}"),
        }
    }
}

impl std::error::Error for FlowError {}

/// Analyze one file-revision. Pure: no I/O, network, env, or LSP.
pub fn analyze(input: &RevisionAnalysisInput) -> Result<RevisionAnalysisResult, FlowError> {
    if let Some(suppression) = input.suppression {
        // Suppression is data, never silence: no parsing happens, the module
        // container is still present over an empty range, and the suppression
        // is carried through. There is no clean parse to report, so the status
        // is PartialParse rather than an overclaiming Clean.
        let module = Callable {
            id: NodeId {
                side: input.side,
                path: input.path.clone(),
                kind: NodeKind::Module,
                byte_range: 0..0,
                ordinal: 0,
            },
            kind: CallableKind::Function,
            // The module container has no `name` field: it is not called by name.
            name: None,
            changed: input
                .changed_ranges
                .iter()
                .any(|range| range.start_line <= 1 && 1 <= range.end_line),
            partial: false,
        };
        return Ok(RevisionAnalysisResult {
            parse_status: ParseStatus::PartialParse,
            module,
            callables: Vec::new(),
            callsites: Vec::new(),
            suppression: Some(suppression),
        });
    }
    if std::str::from_utf8(&input.bytes).is_err() {
        return Err(FlowError::InvalidUtf8);
    }
    let language = grammar_for(input.language)?;
    let family = family_of(input.language).ok_or(FlowError::UnsupportedLanguage)?;
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&language)
        .map_err(|err| FlowError::Internal(format!("tree-sitter rejected the grammar: {err}")))?;
    let tree = parser
        .parse(&input.bytes, None)
        .ok_or_else(|| FlowError::Internal("tree-sitter parse produced no tree".to_owned()))?;
    let root = tree.root_node();
    let mut extractor = Extractor {
        family,
        side: input.side,
        path: &input.path,
        bytes: &input.bytes,
        changed_ranges: &input.changed_ranges,
        callables: Vec::new(),
        callsites: Vec::new(),
        ordinals: BTreeMap::new(),
        depth_limited: false,
    };
    extractor.visit(root, 0);
    let module = extractor.module_callable(root);
    let parse_status = if root.has_error() || extractor.depth_limited {
        ParseStatus::PartialParse
    } else {
        ParseStatus::Clean
    };
    let mut callables = extractor.callables;
    let mut callsites = extractor.callsites;
    callables.sort_by(|a, b| a.id.cmp(&b.id));
    callsites.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(RevisionAnalysisResult {
        parse_status,
        module,
        callables,
        callsites,
        suppression: input.suppression,
    })
}

/// Resolve the compiled grammar for a supported language through the
/// fd-grammars registry. `Language::Unknown` is out of scope for this slice.
fn grammar_for(language: Language) -> Result<tree_sitter::Language, FlowError> {
    match language {
        Language::TypeScript
        | Language::Tsx
        | Language::JavaScript
        | Language::Jsx
        | Language::Python
        | Language::Rust
        | Language::Go => fd_grammars::language_for(language).ok_or_else(|| {
            FlowError::Internal(format!(
                "grammar for {language:?} is not compiled into this build"
            ))
        }),
        Language::Unknown => Err(FlowError::UnsupportedLanguage),
    }
}

/// The language family whose node kinds the extractor handles. Every
/// supported language maps to exactly one family; `Unknown` maps to none.
fn family_of(language: Language) -> Option<Family> {
    match language {
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            Some(Family::Ts)
        }
        Language::Python => Some(Family::Python),
        Language::Rust => Some(Family::Rust),
        Language::Go => Some(Family::Go),
        Language::Unknown => None,
    }
}

/// Language family, deciding which syntax node kinds the extractor recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    /// TypeScript/TSX/JavaScript/JSX.
    Ts,
    /// Python (`.py`, `.pyi`).
    Python,
    /// Rust.
    Rust,
    /// Go.
    Go,
}

/// One-based inclusive line span of a node.
fn node_lines(node: &tree_sitter::Node<'_>) -> (usize, usize) {
    let start = node.start_position();
    let end = node.end_position();
    let start_line = start.row + 1;
    // A node ending at column 0 ends on the previous line's last byte.
    let end_line = if end.column == 0 && node.end_byte() > node.start_byte() {
        end.row
    } else {
        end.row + 1
    };
    (start_line, end_line)
}

/// Text of a node. The whole input was validated as UTF-8 before parsing, so
/// this only fails on a tree-sitter inconsistency, which is mapped to None.
fn node_text<'a>(node: &tree_sitter::Node<'_>, bytes: &'a [u8]) -> Option<&'a str> {
    node.utf8_text(bytes).ok()
}

/// A method is a constructor iff its `name` field is exactly `constructor`.
fn is_constructor(node: tree_sitter::Node<'_>, bytes: &[u8]) -> bool {
    node.child_by_field_name("name")
        .and_then(|name| node_text(&name, bytes))
        .is_some_and(|text| text == "constructor")
}

/// The callable's name from its `name` field, when the syntax node has one.
///
/// Every callable node kind the extractor handles (`function_declaration`,
/// `generator_function_declaration`, `function_expression` when it has one,
/// `generator_function`, `method_definition` — a constructor's name is
/// `constructor` — and the Python/Rust/Go equivalents) takes its `name` field
/// text when that field exists. The anonymous shapes (`arrow_function`,
/// `closure_expression`, `lambda`, `func_literal`) have no `name` field in
/// their grammars and are forced to `None`: they can only be called through a
/// binding the syntax tier does not track.
fn callable_name(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    match node.kind() {
        "arrow_function" | "closure_expression" | "lambda" | "func_literal" => None,
        _ => node
            .child_by_field_name("name")
            .and_then(|name| node_text(&name, bytes).map(str::to_owned)),
    }
}

/// Classify a `call_expression` by the syntax node in its `function` field.
fn classify_call(node: tree_sitter::Node<'_>, bytes: &[u8]) -> (CallKind, Option<String>) {
    let Some(function) = node.child_by_field_name("function") else {
        return (CallKind::Unsupported, None);
    };
    match function.kind() {
        "identifier" => (
            CallKind::Direct,
            node_text(&function, bytes).map(str::to_owned),
        ),
        "member_expression" => {
            let callee = function
                .child_by_field_name("property")
                .and_then(|property| node_text(&property, bytes).map(str::to_owned));
            let is_this = function
                .child_by_field_name("object")
                .is_some_and(|object| object.kind() == "this");
            if is_this {
                (CallKind::ThisMethod, callee)
            } else {
                (CallKind::NoncomputedMember, callee)
            }
        }
        "subscript_expression" => (CallKind::Computed, None),
        _ => (CallKind::Unsupported, None),
    }
}

/// Callee name of a `new` expression when statically known.
fn constructor_callee(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    let constructor = node.child_by_field_name("constructor")?;
    match constructor.kind() {
        "identifier" => node_text(&constructor, bytes).map(str::to_owned),
        "member_expression" => constructor
            .child_by_field_name("property")
            .and_then(|property| node_text(&property, bytes).map(str::to_owned)),
        _ => None,
    }
}

/// Whether a Python `function_definition` is a method: the nearest enclosing
/// scope is a class body. Decorators wrap the definition in a
/// `decorated_definition`, which is walked through; a nested
/// function/lambda is its own scope and stops the walk.
fn python_encloses_class(node: tree_sitter::Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        match parent.kind() {
            "class_definition" => return true,
            "function_definition" | "lambda" | "module" => return false,
            _ => {}
        }
        current = parent.parent();
    }
    false
}

/// Whether a Rust `function_item` is a method: it is declared inside an
/// `impl_item` or `trait_item` declaration list. A function item nested in
/// another function body is its own scope and stops the walk.
fn rust_in_impl_or_trait(node: tree_sitter::Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        match parent.kind() {
            "impl_item" | "trait_item" => return true,
            "function_item" | "closure_expression" | "source_file" => return false,
            _ => {}
        }
        current = parent.parent();
    }
    false
}

/// Classify a Python `call` by the syntax node in its `function` field.
fn classify_python_call(node: tree_sitter::Node<'_>, bytes: &[u8]) -> (CallKind, Option<String>) {
    let Some(function) = node
        .child_by_field_name("function")
        .or_else(|| node.named_child(0))
    else {
        return (CallKind::Unsupported, None);
    };
    match function.kind() {
        "identifier" => (
            CallKind::Direct,
            node_text(&function, bytes).map(str::to_owned),
        ),
        "attribute" => {
            // `self.m()` vs `obj.m()`: the receiver decides. The attribute
            // name must be a plain (noncomputed) identifier.
            let Some(attribute) = function.child_by_field_name("attribute") else {
                return (CallKind::Unsupported, None);
            };
            if attribute.kind() != "identifier" {
                return (CallKind::Unsupported, None);
            }
            let callee = node_text(&attribute, bytes).map(str::to_owned);
            let is_self = function
                .child_by_field_name("object")
                .is_some_and(|object| {
                    object.kind() == "identifier" && node_text(&object, bytes) == Some("self")
                });
            if is_self {
                (CallKind::ThisMethod, callee)
            } else {
                (CallKind::NoncomputedMember, callee)
            }
        }
        "subscript" => (CallKind::Computed, None),
        _ => (CallKind::Unsupported, None),
    }
}

/// Classify a Rust `call_expression` by the syntax node in its `function`
/// field. A `scoped_identifier` (`Foo::new`) is a Direct call whose callee is
/// the whole path text, because a Rust path is the function's name.
fn classify_rust_call(node: tree_sitter::Node<'_>, bytes: &[u8]) -> (CallKind, Option<String>) {
    let Some(function) = node.child_by_field_name("function") else {
        return (CallKind::Unsupported, None);
    };
    match function.kind() {
        "identifier" => (
            CallKind::Direct,
            node_text(&function, bytes).map(str::to_owned),
        ),
        "field_expression" => {
            let callee = function
                .child_by_field_name("field")
                .and_then(|field| node_text(&field, bytes).map(str::to_owned));
            let is_self = function
                .child_by_field_name("value")
                .is_some_and(|value| value.kind() == "self");
            if is_self {
                (CallKind::ThisMethod, callee)
            } else {
                (CallKind::NoncomputedMember, callee)
            }
        }
        "scoped_identifier" => (
            CallKind::Direct,
            node_text(&function, bytes).map(str::to_owned),
        ),
        "index_expression" => (CallKind::Computed, None),
        _ => (CallKind::Unsupported, None),
    }
}

/// Classify a Go `call_expression` by the syntax node in its `function`
/// field. Go has no `this`, so every selector call is a NoncomputedMember
/// (a receiver named `self` is just a variable).
fn classify_go_call(node: tree_sitter::Node<'_>, bytes: &[u8]) -> (CallKind, Option<String>) {
    let Some(function) = node.child_by_field_name("function") else {
        return (CallKind::Unsupported, None);
    };
    match function.kind() {
        "identifier" => (
            CallKind::Direct,
            node_text(&function, bytes).map(str::to_owned),
        ),
        "selector_expression" => {
            let callee = function
                .child_by_field_name("field")
                .and_then(|field| node_text(&field, bytes).map(str::to_owned));
            (CallKind::NoncomputedMember, callee)
        }
        "index_expression" => (CallKind::Computed, None),
        _ => (CallKind::Unsupported, None),
    }
}

/// Deterministic tree walker that extracts callables and call sites.
struct Extractor<'a> {
    family: Family,
    side: RevisionSide,
    path: &'a [u8],
    bytes: &'a [u8],
    changed_ranges: &'a [SourceRange],
    callables: Vec<Callable>,
    callsites: Vec<CallSite>,
    ordinals: BTreeMap<(NodeKind, usize, usize), u32>,
    depth_limited: bool,
}

impl Extractor<'_> {
    fn visit(&mut self, node: tree_sitter::Node<'_>, depth: usize) {
        // ERROR/MISSING subtrees of a partial parse are skipped entirely.
        if node.is_error() || node.is_missing() {
            return;
        }
        if depth > MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return;
        }
        match self.family {
            Family::Ts => self.visit_ts(node),
            Family::Python => self.visit_python(node),
            Family::Rust => self.visit_rust(node),
            Family::Go => self.visit_go(node),
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(child, depth + 1);
        }
    }

    /// TS/JSX/JS node kinds.
    fn visit_ts(&mut self, node: tree_sitter::Node<'_>) {
        match node.kind() {
            "function_declaration" => self.push_callable(node, CallableKind::Function),
            "generator_function_declaration" => self.push_callable(node, CallableKind::Generator),
            "function_expression" => self.push_callable(node, CallableKind::Function),
            "generator_function" => self.push_callable(node, CallableKind::Generator),
            "arrow_function" => self.push_callable(node, CallableKind::Closure),
            "method_definition" => {
                let kind = if is_constructor(node, self.bytes) {
                    CallableKind::Constructor
                } else {
                    CallableKind::Method
                };
                self.push_callable(node, kind);
            }
            "call_expression" => {
                let (kind, callee) = classify_call(node, self.bytes);
                self.push_callsite(node, kind, callee);
            }
            "new_expression" => {
                let callee = constructor_callee(node, self.bytes);
                self.push_callsite(node, CallKind::ConstructorCall, callee);
            }
            _ => {}
        }
    }

    /// Python node kinds.
    fn visit_python(&mut self, node: tree_sitter::Node<'_>) {
        match node.kind() {
            "function_definition" => {
                // `async def` is still a function_definition (async is a
                // token); a definition whose enclosing scope is a class body
                // is a method, possibly wrapped in a decorated_definition.
                let kind = if python_encloses_class(node) {
                    CallableKind::Method
                } else {
                    CallableKind::Function
                };
                self.push_callable(node, kind);
            }
            "lambda" => self.push_callable(node, CallableKind::Closure),
            "call" => {
                let (kind, callee) = classify_python_call(node, self.bytes);
                self.push_callsite(node, kind, callee);
            }
            _ => {}
        }
    }

    /// Rust node kinds.
    fn visit_rust(&mut self, node: tree_sitter::Node<'_>) {
        match node.kind() {
            "function_item" => {
                // `async fn` is still a function_item; one declared inside an
                // impl or trait declaration list is a method.
                let kind = if rust_in_impl_or_trait(node) {
                    CallableKind::Method
                } else {
                    CallableKind::Function
                };
                self.push_callable(node, kind);
            }
            "closure_expression" => self.push_callable(node, CallableKind::Closure),
            "call_expression" => {
                let (kind, callee) = classify_rust_call(node, self.bytes);
                self.push_callsite(node, kind, callee);
            }
            _ => {}
        }
    }

    /// Go node kinds.
    fn visit_go(&mut self, node: tree_sitter::Node<'_>) {
        match node.kind() {
            "function_declaration" => self.push_callable(node, CallableKind::Function),
            "method_declaration" => self.push_callable(node, CallableKind::Method),
            "func_literal" => self.push_callable(node, CallableKind::Closure),
            "call_expression" => {
                let (kind, callee) = classify_go_call(node, self.bytes);
                self.push_callsite(node, kind, callee);
            }
            _ => {}
        }
    }

    fn push_callable(&mut self, node: tree_sitter::Node<'_>, kind: CallableKind) {
        // Only nodes with bodies are callable implementations; signatures
        // without bodies (function_signature, method_signature, ...) and
        // error-recovered nodes whose body is missing are not callables.
        let has_body = node
            .child_by_field_name("body")
            .is_some_and(|body| !body.is_missing() && !body.is_error());
        if !has_body {
            return;
        }
        let range = node.start_byte()..node.end_byte();
        let id = self.node_id(NodeKind::Callable(kind), range);
        let (start_line, end_line) = node_lines(&node);
        self.callables.push(Callable {
            id,
            kind,
            name: callable_name(node, self.bytes),
            changed: self.changed_for_lines(start_line, end_line),
            partial: node.has_error(),
        });
    }

    fn push_callsite(
        &mut self,
        node: tree_sitter::Node<'_>,
        kind: CallKind,
        callee: Option<String>,
    ) {
        let range = node.start_byte()..node.end_byte();
        let id = self.node_id(NodeKind::Call(kind), range);
        let (start_line, end_line) = node_lines(&node);
        self.callsites.push(CallSite {
            id,
            kind,
            callee,
            changed: self.changed_for_lines(start_line, end_line),
            partial: node.has_error(),
        });
    }

    fn module_callable(&mut self, root: tree_sitter::Node<'_>) -> Callable {
        let range = root.start_byte()..root.end_byte();
        let id = self.node_id(NodeKind::Module, range);
        let (start_line, end_line) = node_lines(&root);
        Callable {
            id,
            // The module container shares the `Callable` shape; its identity
            // kind is `NodeKind::Module`, and its body executes like a
            // top-level function body. It has no name: nothing calls it.
            kind: CallableKind::Function,
            name: None,
            changed: self.changed_for_lines(start_line, end_line),
            partial: root.has_error(),
        }
    }

    fn node_id(&mut self, kind: NodeKind, byte_range: std::ops::Range<usize>) -> NodeId {
        // Keyed by (kind, start, end) because Range<usize> is not Ord.
        let counter = self
            .ordinals
            .entry((kind, byte_range.start, byte_range.end))
            .or_insert(0);
        let ordinal = *counter;
        *counter += 1;
        NodeId {
            side: self.side,
            path: self.path.to_vec(),
            kind,
            byte_range,
            ordinal,
        }
    }

    /// Inclusive line-number intersection with the changed ranges.
    fn changed_for_lines(&self, start_line: usize, end_line: usize) -> bool {
        self.changed_ranges
            .iter()
            .any(|range| range.start_line <= end_line && start_line <= range.end_line)
    }
}
