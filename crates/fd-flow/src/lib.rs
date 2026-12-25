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
//! - extractor recursion — every recursive walker included — is bounded at
//!   2048; depth-limited results are marked partial;
//! - invalid UTF-8 is rejected, never lossy-converted.
//!
//! Stack usage: even with every recursive walker bounded, a capped recursion
//! of 2048 frames is several megabytes of stack in a debug build. Callers
//! must run analysis on a thread with adequate headroom (the engine spawns
//! its worker with a 16 MiB stack for this reason).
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
//! Cross-file metadata (TypeScript/JavaScript and Python): the analyzer also
//! records the static import/export edges the module graph needs for those
//! families (S11B for TS/JS, S11C for Python). Rust and Go still produce empty
//! import/export lists; the serialized flow contract is unchanged.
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

use std::collections::{BTreeMap, BTreeSet};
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

/// Where a call site sits relative to the module's top-level statement
/// sequence.
///
/// The resolution tier uses this to avoid claiming that a module-level
/// binding decides a call made inside a nested scope: a name bound at
/// module level says nothing decisive about a call whose nearest enclosing
/// scope is a function, lambda, method, closure, or class body. The syntax
/// tier records only this binary marker (it models no scope contents); it is
/// family-wide, not Python-specific.
///
/// The marker is lexical, so it approximates Python's evaluation-time scopes
/// instead of modeling them. A def-time default value is where lexical
/// position and evaluation diverge: `def f(x = g())` marks `g` as `Nested`
/// (inside the `function_definition`) although Python evaluates the default in
/// the enclosing scope when the `def` runs. A decorator call is instead marked
/// where the decorated definition appears (its `decorated_definition` wrapper
/// is walked through), not inside the function body, and a comprehension body
/// follows its lexical position rather than Python 3's comprehension scope.
/// The resolver treats `Nested` conservatively -- it unions the module-level
/// binding's candidates with every same-file same-named callable instead of
/// asserting a decisive module-level binding -- so the lexical approximation
/// never yields a wrong decisive claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallSiteScope {
    /// Directly in the module's top-level statement sequence.
    Module,
    /// Inside a nested scope (see the type docs) at any depth.
    Nested,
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
    /// Where the call sits relative to the module's top-level statement
    /// sequence. The resolution tier uses this to avoid applying module-level
    /// binding decisions to calls made inside a nested scope.
    pub scope: CallSiteScope,
}

/// A static import declaration from a TypeScript/JavaScript or Python module.
///
/// Specifier text is present only when it is one static string literal with
/// no escapes; otherwise the import is absent so the resolver keeps the call
/// unresolved instead of guessing. `module` is the exact decoded specifier.
/// Python produces [`ImportBinding::Named`], [`ImportBinding::Namespace`], and
/// [`ImportBinding::Star`]; `Default` and `SideEffect` are TS/JS shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportBinding {
    /// `import { exported as local } from "module"`.
    Named {
        /// The module specifier exactly as written.
        module: String,
        /// The local binding introduced by the import.
        local: String,
        /// The name exported by the target module.
        exported: String,
    },
    /// `import local from "module"`.
    Default {
        /// The module specifier exactly as written.
        module: String,
        /// The local binding introduced by the import.
        local: String,
    },
    /// `import * as local from "module"`.
    Namespace {
        /// The module specifier exactly as written.
        module: String,
        /// The local namespace binding.
        local: String,
    },
    /// `import "module"`: no bindings are introduced.
    SideEffect {
        /// The module specifier exactly as written.
        module: String,
    },
    /// Python `from module import *`: binds the target's star-exported
    /// names without naming them. The resolver looks each direct call up
    /// through this binding under the target's `__all__`/public rules.
    Star {
        /// The module specifier exactly as written (dotted, leading dots
        /// preserved for relative imports).
        module: String,
    },
}

/// A static export edge extracted from one module.
// `PartialEq`/`Eq` support the adjacent-identical collapse in
// `finalize_exports`; the ordering traits are not derived because no
// `BTreeSet`/`BTreeMap`/sort over `ExportBinding` remains (the old M1
// dedup that needed `Ord` is gone). Ordering is not part of the serialized
// contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportBinding {
    /// `export function f`, `export const f = () => {}`, or `export { f }`.
    Local {
        /// The externally visible name, or `default` for a default export.
        exported_name: String,
        /// The callable exported under that name.
        callable: NodeId,
    },
    /// `export { f as g } from "./mod"` -- the callable lives elsewhere.
    ReExport {
        /// The module specifier exactly as written.
        module: String,
        /// The externally visible name exported by this module.
        exported_name: String,
        /// The name looked up in the target module.
        source_name: String,
    },
    /// `export * from "./mod"` -- candidates come from the target module.
    StarReExport {
        /// The module specifier exactly as written.
        module: String,
    },
    /// An explicit non-callable binding event (Python: a class, a
    /// non-function assignment, a plain module import, or a conditional
    /// rebinding). It occupies `exported_name` at its position in source
    /// order: the Python lookup is last-binding-wins, so this marker
    /// decisively shadows earlier providers of the same name. TS/JS
    /// extraction does not emit it.
    Opaque {
        /// The externally visible name bound to a non-callable.
        exported_name: String,
    },
    /// A conditional star import (`if x: from mod import *`): may or may
    /// not bind a given name at runtime. Lookup poisons completeness
    /// when the source could bind the name instead of claiming either
    /// side. Python only.
    ConditionalStar {
        /// The module specifier exactly as written.
        module: String,
    },
}

/// A binding observed in a Python expression. Evaluation order is retained:
/// values are recorded before the binding that consumes them.
enum WalrusBinding<'tree> {
    Value {
        name: String,
        value: tree_sitter::Node<'tree>,
    },
    /// A call to a mutating `__all__` method after its arguments were seen.
    AllMutation,
}

impl WalrusBinding<'_> {
    fn name(&self) -> &str {
        match self {
            Self::Value { name, .. } => name,
            Self::AllMutation => "__all__",
        }
    }
}

/// Provenance of one collected chained-assignment target. A bare identifier
/// target is rebound to the (single) terminal value, so ordinary value-binding
/// semantics apply; grouping parentheses around it (`(x)`, `((x))`) are not
/// unpacking and unwrap to this same case. A name bound inside a real unpack
/// pattern (a comma-carrying tuple/list or a star) receives one element of the
/// unpacked value, never the value itself, so it must never claim the terminal
/// value's provider or the literal `__all__` claim.
enum ChainedTarget {
    Identifier(String),
    Pattern(String),
}

/// The provider live for one Python module name at a point in the scan.
/// Identifier aliases resolve only against providers live at the alias
/// statement; any intervening rebinding (opaque event) invalidates them.
#[derive(Debug, Clone)]
enum LiveProvider {
    Range(std::ops::Range<usize>),
    Import { module: String, exported: String },
}

/// A binding recorded while export declarations are walked. Local ranges are
/// resolved to callables after the walk so argument evaluation order does not
/// matter.
#[derive(Debug, Clone)]
enum PendingExport {
    LocalRange {
        exported_name: String,
        range: std::ops::Range<usize>,
    },
    LocalName {
        exported_name: String,
        local_name: String,
    },
    ReExport {
        module: String,
        exported_name: String,
        source_name: String,
    },
    StarReExport {
        module: String,
    },
    Opaque {
        exported_name: String,
    },
    ConditionalStar {
        module: String,
    },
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
    /// Static import declarations, in source order.
    pub imports: Vec<ImportBinding>,
    /// Static export edges, in source order.
    pub exports: Vec<ExportBinding>,
    /// Every explicitly exported runtime name, including non-callable
    /// exports (for example `export const f = 1`) and namespace
    /// re-exports. An explicit name shadows a same-named star re-export
    /// (ESM semantics); the cross-file resolver consults this list before
    /// following any `export *`. Type-only exports are excluded, as they
    /// bind types rather than runtime values. Deduplicated, source order.
    pub explicit_export_names: Vec<String>,
    /// Local names bound by named/default imports whose specifier was not
    /// a single static string literal (escaped or dynamic), so no import
    /// edge could be recorded. The resolver treats a call to such a name
    /// as unsearchable (poisoning uniqueness) instead of silently falling
    /// back to same-file candidates. Deduplicated, source order.
    pub unresolved_import_locals: Vec<String>,
    /// Explicit export names whose re-export source was escaped/dynamic,
    /// so no re-export edge could be recorded. Export lookup reaching one
    /// of these names is incomplete (the resolver poisons uniqueness)
    /// rather than complete-empty. Deduplicated, source order.
    pub unresolved_export_names: Vec<String>,
    /// Whether this module has a star re-export whose source was
    /// escaped/dynamic (`export * from "./x\u{75}"`), or a Python
    /// conditional star import (`if x: from mod import *`) whose execution
    /// is not guaranteed: no star edge could be recorded (or the star may
    /// bind any name), so star traversal is incomplete for every
    /// non-explicit name.
    pub unresolved_star_export: bool,
    /// Python `__all__` when the module's final top-level `__all__`
    /// assignment is a literal list/tuple of plain strings: exactly the
    /// names a star import binds. `None` when no `__all__` exists or it
    /// is unresolved (`all_export_unresolved` distinguishes the two).
    /// Always `None` for non-Python families.
    pub all_export_names: Option<Vec<String>>,
    /// Whether a Python `__all__` exists but its final contents could not
    /// be determined statically (non-literal, computed, conditionally or
    /// dynamically mutated). Star lookups into such a module are
    /// incomplete, never complete-empty. Once a direct module-level alias
    /// of `__all__` is observed, this remains true for the rest of the
    /// extraction because the alias may mutate the live list after a later
    /// literal assignment.
    pub all_export_unresolved: bool,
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
            imports: Vec::new(),
            exports: Vec::new(),
            explicit_export_names: Vec::new(),
            unresolved_import_locals: Vec::new(),
            unresolved_export_names: Vec::new(),
            unresolved_star_export: false,
            all_export_names: None,
            all_export_unresolved: false,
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
        imports: Vec::new(),
        pending_exports: Vec::new(),
        explicit_export_names: Vec::new(),
        unresolved_import_locals: Vec::new(),
        unresolved_export_names: Vec::new(),
        explicit_export_names_seen: BTreeSet::new(),
        unresolved_import_locals_seen: BTreeSet::new(),
        unresolved_export_names_seen: BTreeSet::new(),
        unresolved_star_export: false,
        all_export_names: None,
        all_export_unresolved: false,
        all_alias_seen: false,
        module_bindings: Vec::new(),
        live_providers: BTreeMap::new(),
        ordinals: BTreeMap::new(),
        depth_limited: false,
    };
    extractor.visit(
        root,
        0,
        false,
        false,
        CallSiteScope::Module,
        Ancestry::default(),
    );
    if family == Family::Python {
        extractor.extract_python_module(root);
    }
    let module = extractor.module_callable(root);
    let parse_status = if root.has_error() || extractor.depth_limited {
        ParseStatus::PartialParse
    } else {
        ParseStatus::Clean
    };
    let mut callables = extractor.callables;
    let mut callsites = extractor.callsites;
    let imports = extractor.imports;
    callables.sort_by(|a, b| a.id.cmp(&b.id));
    callsites.sort_by(|a, b| a.id.cmp(&b.id));
    let exports = finalize_exports(
        extractor.pending_exports,
        &callables,
        &extractor.module_bindings,
        &imports,
    );
    Ok(RevisionAnalysisResult {
        parse_status,
        module,
        callables,
        callsites,
        imports,
        exports,
        explicit_export_names: extractor.explicit_export_names,
        unresolved_import_locals: extractor.unresolved_import_locals,
        unresolved_export_names: extractor.unresolved_export_names,
        unresolved_star_export: extractor.unresolved_star_export,
        all_export_names: extractor.all_export_names,
        all_export_unresolved: extractor.all_export_unresolved,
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

fn find_child<'n>(node: tree_sitter::Node<'n>, kind: &str) -> Option<tree_sitter::Node<'n>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() == kind)
}

fn has_unnamed_child(node: tree_sitter::Node<'_>, kind: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| child.kind() == kind)
}

fn ts_static_string(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let mut out = String::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "string_fragment" => out.push_str(node_text(&child, bytes)?),
            "escape_sequence" => return None,
            _ => {}
        }
    }
    Some(out)
}

/// One plain Python string literal's decoded value, or `None` when the
/// node is not a plain string (bytes/f-string prefixes, interpolated
/// parts, or any escape sequence anywhere inside it). Adjacent literal
/// concatenation is folded. Depth-bounded: nested concatenations deeper
/// than [`MAX_EXTRACTOR_DEPTH`] report `None` (unresolvable) rather than
/// overflowing the stack.
fn python_plain_string(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    python_plain_string_inner(node, bytes, 0)
}

fn python_plain_string_inner(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    depth: usize,
) -> Option<String> {
    fn has_escape(node: tree_sitter::Node<'_>, depth: usize) -> bool {
        if node.kind() == "escape_sequence" {
            return true;
        }
        if depth >= MAX_EXTRACTOR_DEPTH {
            return true;
        }
        let mut cursor = node.walk();
        node.named_children(&mut cursor)
            .any(|child| has_escape(child, depth + 1))
    }
    if depth >= MAX_EXTRACTOR_DEPTH {
        return None;
    }
    match node.kind() {
        "string" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "string_start" => {
                        let text = node_text(&child, bytes)?;
                        let prefix = text.split(['\'', '"']).next().unwrap_or_default();
                        if prefix
                            .bytes()
                            .any(|b| matches!(b, b'b' | b'B' | b'f' | b'F'))
                        {
                            return None;
                        }
                    }
                    "string_content" => {
                        if has_escape(child, depth + 1) {
                            return None;
                        }
                        out.push_str(node_text(&child, bytes)?);
                    }
                    "interpolation" => return None,
                    _ => {}
                }
            }
            Some(out)
        }
        "concatenated_string" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                out.push_str(&python_plain_string_inner(child, bytes, depth + 1)?);
            }
            Some(out)
        }
        _ => None,
    }
}

/// A literal Python `__all__` right-hand side: a list/tuple (optionally
/// parenthesized) whose every element is a plain string. `Some` names are
/// deduplicated in source order; anything else is `None` (unresolved).
fn python_all_literal(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<Vec<String>> {
    let current = python_unwrap_parenthesized(node)?;
    if !matches!(current.kind(), "list" | "tuple") {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    let mut cursor = current.walk();
    for child in current.named_children(&mut cursor) {
        let name = python_plain_string(child, bytes)?;
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Some(names)
}

/// Unwrap a Python parenthesized expression, ignoring comments and requiring
/// exactly one significant child at each level.
fn python_unwrap_parenthesized(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut current = node;
    while current.kind() == "parenthesized_expression" {
        let mut cursor = current.walk();
        let mut significant = current
            .named_children(&mut cursor)
            .filter(|child| child.kind() != "comment");
        let inner = significant.next()?;
        if significant.next().is_some() {
            return None;
        }
        current = inner;
    }
    Some(current)
}

/// Unwrap grouping parentheses in a Python assignment-target position,
/// returning the node that actually receives the value.
///
/// The pinned grammar (tree-sitter-python 0.25.0) represents a parenthesized
/// assignment target `(x)` as a `tuple_pattern`, never as a
/// `parenthesized_expression`; `parenthesized_expression` only appears in
/// expression position. A `tuple_pattern` that carries a `,` child (or more
/// than one named child) is a real unpack pattern; a `tuple_pattern` with no
/// `,` and exactly one named child is grouping, and CPython binds `(x) = v`
/// as `x = v` (the whole value), so grouping unwraps to that single child.
/// Nested groupings such as `((x))` unwrap recursively. A node that is not a
/// grouping is returned unchanged.
fn python_unwrap_grouping_target(node: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
    let mut current = node;
    loop {
        match current.kind() {
            "parenthesized_expression" => {
                let mut cursor = current.walk();
                let mut significant = current
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() != "comment");
                let inner = match significant.next() {
                    Some(inner) => inner,
                    None => return current,
                };
                if significant.next().is_some() {
                    return current;
                }
                current = inner;
            }
            "tuple_pattern" => {
                let mut cursor = current.walk();
                let named: Vec<_> = current
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() != "comment")
                    .collect();
                let mut comma_cursor = current.walk();
                let has_comma = current
                    .children(&mut comma_cursor)
                    .any(|child| !child.is_named() && child.kind() == ",");
                if has_comma || named.len() != 1 {
                    return current;
                }
                current = named[0];
            }
            _ => return current,
        }
    }
}

/// Whether a value is a direct alias of `__all__` (`alias = __all__`, modulo
/// parentheses and comments). Containers and calls are deliberately not
/// treated as aliases: they may hold the list, but they are not the list.
fn python_is_all_alias_value(node: tree_sitter::Node<'_>, bytes: &[u8]) -> bool {
    python_unwrap_parenthesized(node).is_some_and(|current| {
        current.kind() == "identifier" && node_text(&current, bytes) == Some("__all__")
    })
}

/// The terminal value of a Python assignment chain (`a = b = value`).
fn python_terminal_assignment_value(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut value = node.child_by_field_name("right")?;
    while value.kind() == "assignment" {
        value = value.child_by_field_name("right")?;
    }
    Some(value)
}

fn ts_module_specifier(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    let source = node.child_by_field_name("source")?;
    ts_static_string(source, bytes)
}

/// The alias of an `export * as <alias> from ...` statement: an identifier
/// or a static string literal (`export * as "strange-name" from ...`).
fn namespace_export_alias(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    let namespace_export = find_child(node, "namespace_export")?;
    let mut cursor = namespace_export.walk();
    for child in namespace_export.named_children(&mut cursor) {
        if matches!(child.kind(), "identifier" | "string")
            && let Some(alias) = ts_symbol_text(child, bytes)
        {
            return Some(alias);
        }
    }
    None
}

fn ts_symbol_text(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "property_identifier" | "type_identifier" => {
            node_text(&node, bytes).map(str::to_owned)
        }
        "string" => ts_static_string(node, bytes),
        _ => None,
    }
}

fn is_function_like_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration" | "generator_function_declaration"
    )
}

fn is_callable_expression_kind(kind: &str) -> bool {
    matches!(
        kind,
        "arrow_function" | "function_expression" | "generator_function"
    )
}

/// Whether `kind` opens a nested scope for the family: every call site
/// inside it executes in that scope, not at module level. Python classes
/// count: a class body is its own namespace, and a call in one must not be
/// attributed to the module-level statement sequence.
fn is_scope_node(family: Family, kind: &str) -> bool {
    match family {
        Family::Ts => matches!(
            kind,
            "function_declaration"
                | "generator_function_declaration"
                | "function_expression"
                | "generator_function"
                | "arrow_function"
                | "method_definition"
        ),
        Family::Python => matches!(kind, "function_definition" | "lambda" | "class_definition"),
        Family::Rust => matches!(kind, "function_item" | "closure_expression"),
        Family::Go => matches!(
            kind,
            "function_declaration" | "method_declaration" | "func_literal"
        ),
    }
}

fn find_callable_expression(node: tree_sitter::Node<'_>) -> Option<std::ops::Range<usize>> {
    let mut current = node;
    loop {
        if is_callable_expression_kind(current.kind()) {
            return Some(current.start_byte()..current.end_byte());
        }
        match current.kind() {
            "parenthesized_expression" | "as_expression" | "satisfies_expression" => {
                current = current.named_child(0)?;
            }
            _ => return None,
        }
    }
}

fn finalize_exports(
    pending_exports: Vec<PendingExport>,
    callables: &[Callable],
    module_bindings: &[(String, std::ops::Range<usize>)],
    imports: &[ImportBinding],
) -> Vec<ExportBinding> {
    // M1: index the three lookup tables once (O(callables + module_bindings +
    // imports)) so each pending export does an O(log n) lookup instead of a
    // linear scan; the O(pending * callables) worst case becomes
    // O(pending * log callables).
    let mut callables_by_range: BTreeMap<(usize, usize), Vec<NodeId>> = BTreeMap::new();
    for callable in callables {
        callables_by_range
            .entry((callable.id.byte_range.start, callable.id.byte_range.end))
            .or_default()
            .push(callable.id.clone());
    }
    let mut module_bindings_by_name: BTreeMap<&str, Vec<&std::ops::Range<usize>>> = BTreeMap::new();
    for (name, range) in module_bindings {
        module_bindings_by_name
            .entry(name.as_str())
            .or_default()
            .push(range);
    }
    let mut imports_by_local: BTreeMap<&str, Vec<&ImportBinding>> = BTreeMap::new();
    for import in imports {
        let local = match import {
            ImportBinding::Named { local, .. }
            | ImportBinding::Default { local, .. }
            | ImportBinding::Namespace { local, .. } => local,
            ImportBinding::Star { .. } | ImportBinding::SideEffect { .. } => continue,
        };
        imports_by_local
            .entry(local.as_str())
            .or_default()
            .push(import);
    }

    let mut exports: Vec<ExportBinding> = Vec::new();
    // `exports` is an ORDERED binding log, not a set: Python resolves a name
    // last-binding-wins, and the consumers (flow.rs, module_graph.rs) walk it
    // in source order, so every binding event is positional. The only safe
    // collapse is a repeat of the IMMEDIATELY PRECEDING identical binding: two
    // consecutive identical events are the same binding state persisting, and
    // last-binding-wins resolves them identically to the single kept event. A
    // repeat that is NOT adjacent (an intervening binding occurred) is a
    // distinct, decisive rebinding -- dropping it would let an earlier binding
    // masquerade as the final one (a wrong PossibleCall edge), so it is always
    // pushed. This replaces the old global dedup, which collapsed such
    // non-adjacent repeats and was unsound for every variant.
    let push_export = |exports: &mut Vec<ExportBinding>, binding: ExportBinding| {
        let redundant = exports.last() == Some(&binding);
        if !redundant {
            exports.push(binding);
        }
    };
    for pending in pending_exports {
        match pending {
            PendingExport::LocalRange {
                exported_name,
                range,
            } => {
                if let Some(ids) = callables_by_range.get(&(range.start, range.end)) {
                    for callable in ids {
                        let binding = ExportBinding::Local {
                            exported_name: exported_name.clone(),
                            callable: callable.clone(),
                        };
                        push_export(&mut exports, binding);
                    }
                }
            }
            PendingExport::LocalName {
                exported_name,
                local_name,
            } => {
                // Resolve through the module-scope binding table by range
                // only. Matching by callable name would also claim nested
                // functions and methods with the same name, which are not
                // module exports.
                let mut ids = BTreeSet::new();
                if let Some(ranges) = module_bindings_by_name.get(local_name.as_str()) {
                    for range in ranges {
                        if let Some(matched) = callables_by_range.get(&(range.start, range.end)) {
                            ids.extend(matched.iter().cloned());
                        }
                    }
                }
                for callable in ids {
                    let binding = ExportBinding::Local {
                        exported_name: exported_name.clone(),
                        callable,
                    };
                    push_export(&mut exports, binding);
                }
                // `import { f } from "./x"; export { f };` re-exports the
                // imported binding. It has no local callable range, so it
                // becomes a re-export edge through the import's module.
                // Namespace imports are not callable edges.
                if let Some(matched) = imports_by_local.get(local_name.as_str()) {
                    for import in matched {
                        let binding = match import {
                            ImportBinding::Named {
                                module,
                                exported: source_name,
                                ..
                            } => Some(ExportBinding::ReExport {
                                module: module.clone(),
                                exported_name: exported_name.clone(),
                                source_name: source_name.clone(),
                            }),
                            ImportBinding::Default { module, .. } => {
                                Some(ExportBinding::ReExport {
                                    module: module.clone(),
                                    exported_name: exported_name.clone(),
                                    source_name: "default".to_owned(),
                                })
                            }
                            _ => None,
                        };
                        if let Some(binding) = binding {
                            push_export(&mut exports, binding);
                        }
                    }
                }
            }
            PendingExport::ReExport {
                module,
                exported_name,
                source_name,
            } => {
                let binding = ExportBinding::ReExport {
                    module,
                    exported_name,
                    source_name,
                };
                push_export(&mut exports, binding);
            }
            PendingExport::StarReExport { module } => {
                let binding = ExportBinding::StarReExport { module };
                push_export(&mut exports, binding);
            }
            PendingExport::Opaque { exported_name } => {
                let binding = ExportBinding::Opaque { exported_name };
                push_export(&mut exports, binding);
            }
            PendingExport::ConditionalStar { module } => {
                let binding = ExportBinding::ConditionalStar { module };
                push_export(&mut exports, binding);
            }
        }
    }
    exports
}

/// Enclosing-scope ancestry threaded through the walk so method
/// classification never climbs `node.parent()` per callable (tree-sitter
/// parent lookup is not O(1) on comment-heavy files).
#[derive(Debug, Clone, Copy, Default)]
struct Ancestry {
    /// The nearest enclosing Python scope is a class body (decorated
    /// definitions walk through; functions, lambdas, and the module reset it).
    python_in_class: bool,
    /// The enclosing Rust scope is an `impl_item` or `trait_item`
    /// declaration list (function items, closures, and the source file reset
    /// it).
    rust_in_impl_or_trait: bool,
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
    imports: Vec<ImportBinding>,
    pending_exports: Vec<PendingExport>,
    explicit_export_names: Vec<String>,
    unresolved_import_locals: Vec<String>,
    unresolved_export_names: Vec<String>,
    // O(1) dedup mirrors for the three `Vec<String>` outputs above: the Vecs
    // carry source order for the public result, while the sets make the
    // "already recorded?" check O(log n) instead of a linear scan (M1).
    explicit_export_names_seen: BTreeSet<String>,
    unresolved_import_locals_seen: BTreeSet<String>,
    unresolved_export_names_seen: BTreeSet<String>,
    unresolved_star_export: bool,
    all_export_names: Option<Vec<String>>,
    all_export_unresolved: bool,
    all_alias_seen: bool,
    module_bindings: Vec<(String, std::ops::Range<usize>)>,
    live_providers: BTreeMap<String, LiveProvider>,
    ordinals: BTreeMap<(NodeKind, usize, usize), u32>,
    depth_limited: bool,
}

impl Extractor<'_> {
    fn visit(
        &mut self,
        node: tree_sitter::Node<'_>,
        depth: usize,
        parent_is_program: bool,
        parent_is_top_level_export: bool,
        scope: CallSiteScope,
        ancestry: Ancestry,
    ) {
        // ERROR/MISSING subtrees of a partial parse are skipped entirely.
        if node.is_error() || node.is_missing() {
            return;
        }
        if depth > MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return;
        }
        match self.family {
            Family::Ts => self.visit_ts(node, parent_is_program, parent_is_top_level_export, scope),
            Family::Python => self.visit_python(node, scope, ancestry.python_in_class),
            Family::Rust => self.visit_rust(node, scope, ancestry.rust_in_impl_or_trait),
            Family::Go => self.visit_go(node, scope),
        }
        // Thread ancestry through the recursion instead of calling
        // `node.parent()` per node: on comment-heavy files tree-sitter's
        // parent lookup is not O(1), which made extraction quadratic.
        let child_parent_is_program = node.kind() == "program";
        let child_parent_is_top_level_export =
            node.kind() == "export_statement" && parent_is_program;
        let child_scope = if is_scope_node(self.family, node.kind()) {
            CallSiteScope::Nested
        } else {
            scope
        };
        let child_ancestry = Ancestry {
            python_in_class: match node.kind() {
                "class_definition" => true,
                "function_definition" | "lambda" | "module" => false,
                _ => ancestry.python_in_class,
            },
            rust_in_impl_or_trait: match node.kind() {
                "impl_item" | "trait_item" => true,
                "function_item" | "closure_expression" | "source_file" => false,
                _ => ancestry.rust_in_impl_or_trait,
            },
        };
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(
                child,
                depth + 1,
                child_parent_is_program,
                child_parent_is_top_level_export,
                child_scope,
                child_ancestry,
            );
        }
    }

    /// TS/JSX/JS node kinds.
    fn visit_ts(
        &mut self,
        node: tree_sitter::Node<'_>,
        parent_is_program: bool,
        parent_is_top_level_export: bool,
        scope: CallSiteScope,
    ) {
        if matches!(
            node.kind(),
            "import_statement"
                | "export_statement"
                | "function_declaration"
                | "generator_function_declaration"
                | "lexical_declaration"
                | "variable_declaration"
        ) {
            self.record_ts_statement(node, parent_is_program, parent_is_top_level_export);
        }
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
                self.push_callsite(node, kind, callee, scope);
            }
            "new_expression" => {
                let callee = constructor_callee(node, self.bytes);
                self.push_callsite(node, CallKind::ConstructorCall, callee, scope);
            }
            _ => {}
        }
    }

    /// Record TypeScript/JavaScript import/export binding metadata without
    /// changing call/callable extraction.
    fn record_ts_statement(
        &mut self,
        node: tree_sitter::Node<'_>,
        parent_is_program: bool,
        parent_is_top_level_export: bool,
    ) {
        // A declaration directly under a top-level export statement is
        // module-scope; one under a nested export statement is not, even
        // though its immediate parent is also an export statement.
        let module_scope = parent_is_program || parent_is_top_level_export;
        match node.kind() {
            // Import/export statements are module-level declarations; a
            // grammar-recovered or ambient-module nested statement is not a
            // file-level edge.
            "import_statement" if parent_is_program => {
                self.extract_ts_import(node);
            }
            "export_statement" if parent_is_program => {
                self.extract_ts_export(node);
            }
            "function_declaration" | "generator_function_declaration" if module_scope => {
                if let Some(name_node) = node.child_by_field_name("name")
                    && let Some(local_name) = ts_symbol_text(name_node, self.bytes)
                {
                    self.module_bindings
                        .push((local_name, node.start_byte()..node.end_byte()));
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                // Only module-scope bindings can be exported by name; a nested
                // declaration with the same name is a different binding.
                if module_scope {
                    let bindings = self.callable_declarators(node);
                    self.module_bindings.extend(bindings);
                }
            }
            _ => {}
        }
    }

    fn extract_ts_import(&mut self, node: tree_sitter::Node<'_>) {
        if has_unnamed_child(node, "type") {
            return;
        }
        let Some(module) = ts_module_specifier(node, self.bytes) else {
            // Escaped/dynamic specifier: no edge can be recorded, but the
            // local bindings still exist and must poison resolver
            // uniqueness instead of vanishing from the analysis.
            if let Some(clause) = find_child(node, "import_clause") {
                let mut cursor = clause.walk();
                for child in clause.named_children(&mut cursor) {
                    match child.kind() {
                        "identifier" => {
                            if let Some(local) = node_text(&child, self.bytes)
                                && self.unresolved_import_locals_seen.insert(local.to_owned())
                            {
                                self.unresolved_import_locals.push(local.to_owned());
                            }
                        }
                        "named_imports" => {
                            let mut named = child.walk();
                            for specifier in child.named_children(&mut named) {
                                if specifier.kind() != "import_specifier"
                                    || has_unnamed_child(specifier, "type")
                                {
                                    continue;
                                }
                                let Some(name_node) = specifier.child_by_field_name("name") else {
                                    continue;
                                };
                                let Some(exported) = ts_symbol_text(name_node, self.bytes) else {
                                    continue;
                                };
                                let local = specifier
                                    .child_by_field_name("alias")
                                    .and_then(|alias| ts_symbol_text(alias, self.bytes))
                                    .unwrap_or(exported);
                                if self.unresolved_import_locals_seen.insert(local.clone()) {
                                    self.unresolved_import_locals.push(local);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            return;
        };
        let Some(clause) = find_child(node, "import_clause") else {
            self.imports.push(ImportBinding::SideEffect { module });
            return;
        };
        let mut cursor = clause.walk();
        for child in clause.named_children(&mut cursor) {
            match child.kind() {
                "identifier" => {
                    if let Some(local) = node_text(&child, self.bytes) {
                        self.imports.push(ImportBinding::Default {
                            module: module.clone(),
                            local: local.to_owned(),
                        });
                    }
                }
                "namespace_import" => {
                    if let Some(local) =
                        find_child(child, "identifier").and_then(|id| node_text(&id, self.bytes))
                    {
                        self.imports.push(ImportBinding::Namespace {
                            module: module.clone(),
                            local: local.to_owned(),
                        });
                    }
                }
                "named_imports" => {
                    let mut named = child.walk();
                    for specifier in child.named_children(&mut named) {
                        if specifier.kind() != "import_specifier"
                            || has_unnamed_child(specifier, "type")
                        {
                            continue;
                        }
                        let Some(name) = specifier.child_by_field_name("name") else {
                            continue;
                        };
                        let Some(exported) = ts_symbol_text(name, self.bytes) else {
                            continue;
                        };
                        let local = specifier
                            .child_by_field_name("alias")
                            .and_then(|alias| ts_symbol_text(alias, self.bytes))
                            .unwrap_or_else(|| exported.clone());
                        self.imports.push(ImportBinding::Named {
                            module: module.clone(),
                            local,
                            exported,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    /// Record one explicit runtime export name (deduplicated). Explicit
    /// names shadow same-named star re-exports in the resolver, including
    /// non-callable exports that produce no callable edge.
    fn record_explicit_export(&mut self, name: String) {
        if self.explicit_export_names_seen.insert(name.clone()) {
            self.explicit_export_names.push(name);
        }
    }

    /// Record one escaped-source explicit export name (deduplicated) so
    /// export lookup reaching it reports incomplete instead of empty.
    fn record_unresolved_export(&mut self, name: String) {
        if self.unresolved_export_names_seen.insert(name.clone()) {
            self.unresolved_export_names.push(name);
        }
    }

    fn extract_ts_export(&mut self, node: tree_sitter::Node<'_>) {
        if has_unnamed_child(node, "type") {
            return;
        }
        let has_source = node.child_by_field_name("source").is_some();
        let source = ts_module_specifier(node, self.bytes);
        if has_source && source.is_none() {
            // An escaped or otherwise non-static source cannot be followed
            // safely; do not reinterpret this as a local export. The
            // exported names are still explicit runtime names and occupy
            // them against star re-exports, even though no edge is recorded.
            if let Some(clause) = find_child(node, "export_clause") {
                let mut cursor = clause.walk();
                for specifier in clause.named_children(&mut cursor) {
                    if specifier.kind() != "export_specifier"
                        || has_unnamed_child(specifier, "type")
                    {
                        continue;
                    }
                    let Some(name) = specifier.child_by_field_name("name") else {
                        continue;
                    };
                    let Some(source_name) = ts_symbol_text(name, self.bytes) else {
                        continue;
                    };
                    let exported_name = specifier
                        .child_by_field_name("alias")
                        .and_then(|alias| ts_symbol_text(alias, self.bytes))
                        .unwrap_or(source_name);
                    self.record_unresolved_export(exported_name.clone());
                    self.record_explicit_export(exported_name);
                }
            } else if let Some(alias) = namespace_export_alias(node, self.bytes) {
                self.record_unresolved_export(alias.clone());
                self.record_explicit_export(alias);
            } else if has_unnamed_child(node, "*") {
                self.unresolved_star_export = true;
            }
            return;
        }
        if let Some(module) = source {
            if let Some(clause) = find_child(node, "export_clause") {
                let mut cursor = clause.walk();
                for specifier in clause.named_children(&mut cursor) {
                    if specifier.kind() != "export_specifier"
                        || has_unnamed_child(specifier, "type")
                    {
                        continue;
                    }
                    let Some(name) = specifier.child_by_field_name("name") else {
                        continue;
                    };
                    let Some(source_name) = ts_symbol_text(name, self.bytes) else {
                        continue;
                    };
                    let exported_name = specifier
                        .child_by_field_name("alias")
                        .and_then(|alias| ts_symbol_text(alias, self.bytes))
                        .unwrap_or_else(|| source_name.clone());
                    self.record_explicit_export(exported_name.clone());
                    self.pending_exports.push(PendingExport::ReExport {
                        module: module.clone(),
                        exported_name,
                        source_name,
                    });
                }
            } else if find_child(node, "namespace_export").is_some() {
                // `export * as ns from ...` occupies the runtime name `ns`
                // (shadowing any star-provided `ns`) without being a
                // callable edge.
                if let Some(alias) = namespace_export_alias(node, self.bytes) {
                    self.record_explicit_export(alias);
                }
            } else if has_unnamed_child(node, "*") {
                self.pending_exports
                    .push(PendingExport::StarReExport { module });
            }
            // `export * as ns from ...` creates a namespace re-export, not a
            // callable edge; it is intentionally not a candidate source.
            return;
        }

        let default_export = has_unnamed_child(node, "default");
        if default_export {
            self.record_explicit_export("default".to_owned());
            if let Some(declaration) = node.child_by_field_name("declaration") {
                if is_function_like_declaration(declaration.kind()) {
                    self.pending_exports.push(PendingExport::LocalRange {
                        exported_name: "default".to_owned(),
                        range: declaration.start_byte()..declaration.end_byte(),
                    });
                }
            } else if let Some(value) = node.child_by_field_name("value") {
                if value.kind() == "identifier" {
                    if let Some(local) = node_text(&value, self.bytes) {
                        self.pending_exports.push(PendingExport::LocalName {
                            exported_name: "default".to_owned(),
                            local_name: local.to_owned(),
                        });
                    }
                } else if let Some(range) = find_callable_expression(value) {
                    self.pending_exports.push(PendingExport::LocalRange {
                        exported_name: "default".to_owned(),
                        range,
                    });
                }
            }
            return;
        }

        if let Some(mut declaration) = node.child_by_field_name("declaration") {
            // `export declare const f ...` wraps the real declaration in an
            // ambient_declaration; unwrap it so occupancy (and only
            // occupancy -- ambient signatures have no bodies to call) sees
            // the same shapes as a plain declaration.
            while declaration.kind() == "ambient_declaration"
                && let Some(inner) = declaration.named_child(0)
            {
                declaration = inner;
            }
            if is_function_like_declaration(declaration.kind()) {
                if let Some(name_node) = declaration.child_by_field_name("name")
                    && let Some(exported_name) = ts_symbol_text(name_node, self.bytes)
                {
                    self.record_explicit_export(exported_name.clone());
                    self.pending_exports.push(PendingExport::LocalRange {
                        exported_name,
                        range: declaration.start_byte()..declaration.end_byte(),
                    });
                }
            } else if matches!(
                declaration.kind(),
                "lexical_declaration" | "variable_declaration"
            ) {
                // Every declarator name occupies its export name, callable
                // or not; only callable initializers produce an edge.
                for local_name in self.declarator_names(declaration) {
                    self.record_explicit_export(local_name);
                }
                for (local_name, range) in self.callable_declarators(declaration) {
                    self.pending_exports.push(PendingExport::LocalRange {
                        exported_name: local_name,
                        range,
                    });
                }
            } else if matches!(
                declaration.kind(),
                "class_declaration"
                    | "abstract_class_declaration"
                    | "enum_declaration"
                    | "internal_module"
                    | "module"
                    | "function_signature"
            ) && let Some(name_node) = declaration.child_by_field_name("name")
                && let Some(exported_name) = ts_symbol_text(name_node, self.bytes)
            {
                // Other named runtime declarations (for example a class)
                // occupy their export name without producing a callable
                // edge. Type-only declarations (type alias, interface)
                // bind types, not runtime values, and are excluded.
                self.record_explicit_export(exported_name);
            }
            return;
        }

        if let Some(clause) = find_child(node, "export_clause") {
            let mut cursor = clause.walk();
            for specifier in clause.named_children(&mut cursor) {
                if specifier.kind() != "export_specifier" || has_unnamed_child(specifier, "type") {
                    continue;
                }
                let Some(name) = specifier.child_by_field_name("name") else {
                    continue;
                };
                let Some(local_name) = ts_symbol_text(name, self.bytes) else {
                    continue;
                };
                let exported_name = specifier
                    .child_by_field_name("alias")
                    .and_then(|alias| ts_symbol_text(alias, self.bytes))
                    .unwrap_or_else(|| local_name.clone());
                self.record_explicit_export(exported_name.clone());
                self.pending_exports.push(PendingExport::LocalName {
                    exported_name,
                    local_name,
                });
            }
        }
    }

    /// Every bound name in a declaration's declarators, whether or not
    /// its initializer is callable: plain identifiers plus every name a
    /// destructuring pattern binds (`export const { f, g: h } = ...`
    /// occupies both `f` and `h`).
    fn declarator_names(&mut self, node: tree_sitter::Node<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "variable_declarator" {
                continue;
            }
            let Some(name) = child.child_by_field_name("name") else {
                continue;
            };
            self.collect_pattern_names(name, &mut out, 0);
        }
        out
    }

    /// Collect every identifier bound by one binding pattern node. Bounded at
    /// the same depth budget as the main walker; on overflow the remaining
    /// pattern is dropped and the module is marked depth-limited so the parse
    /// is reported as partial rather than silently under-collecting.
    fn collect_pattern_names(
        &mut self,
        node: tree_sitter::Node<'_>,
        out: &mut Vec<String>,
        depth: usize,
    ) {
        if depth >= MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return;
        }
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                if let Some(local) = node_text(&node, self.bytes) {
                    out.push(local.to_owned());
                }
            }
            "object_pattern"
            | "array_pattern"
            | "tuple"
            | "list"
            | "pattern_list"
            | "expression_list"
            | "tuple_pattern"
            | "parenthesized_expression"
            | "list_splat_pattern"
            | "splat_pattern"
            | "capture_pattern"
            | "list_pattern"
            | "as_pattern_target" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_pattern_names(child, out, depth + 1);
                }
            }
            "type" => {
                // A type alias's left side: a plain identifier, or a
                // generic_type whose first identifier is the alias name
                // (type parameters are not runtime bindings).
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    match child.kind() {
                        "identifier" => {
                            if let Some(name) = node_text(&child, self.bytes) {
                                out.push(name.to_owned());
                            }
                        }
                        "generic_type" => {
                            let mut inner = child.walk();
                            for part in child.named_children(&mut inner) {
                                if part.kind() == "identifier" {
                                    if let Some(name) = node_text(&part, self.bytes) {
                                        out.push(name.to_owned());
                                    }
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "pair_pattern" => {
                if let Some(value) = node.child_by_field_name("value") {
                    self.collect_pattern_names(value, out, depth + 1);
                }
            }
            "rest_pattern" => {
                if let Some(inner) = node.named_child(0) {
                    self.collect_pattern_names(inner, out, depth + 1);
                }
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                // `{ f = 1 }` shorthand-default: grammar kind is
                // object_assignment_pattern with @left/@right fields.
                if let Some(left) = node.child_by_field_name("left") {
                    self.collect_pattern_names(left, out, depth + 1);
                }
            }
            _ => {}
        }
    }

    fn callable_declarators(
        &self,
        node: tree_sitter::Node<'_>,
    ) -> Vec<(String, std::ops::Range<usize>)> {
        let mut out = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "variable_declarator" {
                continue;
            }
            let Some(name) = child.child_by_field_name("name") else {
                continue;
            };
            if name.kind() != "identifier" {
                continue;
            }
            let Some(local) = node_text(&name, self.bytes) else {
                continue;
            };
            let Some(value) = child.child_by_field_name("value") else {
                continue;
            };
            if let Some(range) = find_callable_expression(value) {
                out.push((local.to_owned(), range));
            }
        }
        out
    }

    /// Python node kinds.
    fn visit_python(
        &mut self,
        node: tree_sitter::Node<'_>,
        scope: CallSiteScope,
        encloses_class: bool,
    ) {
        match node.kind() {
            "function_definition" => {
                // `async def` is still a function_definition (async is a
                // token); a definition whose nearest enclosing scope is a
                // class body is a method, possibly wrapped in a
                // decorated_definition.
                let kind = if encloses_class {
                    CallableKind::Method
                } else {
                    CallableKind::Function
                };
                self.push_callable(node, kind);
            }
            "lambda" => self.push_callable(node, CallableKind::Closure),
            "call" => {
                let (kind, callee) = classify_python_call(node, self.bytes);
                self.push_callsite(node, kind, callee, scope);
            }
            _ => {}
        }
    }

    /// Record one explicit non-callable Python binding at its source
    /// position: occupancy plus an ordered `Opaque` provider event.
    fn record_python_opaque(&mut self, name: String) {
        self.live_providers.remove(&name);
        self.record_explicit_export(name.clone());
        self.pending_exports.push(PendingExport::Opaque {
            exported_name: name,
        });
    }

    /// Record walrus bindings in evaluation order. A walrus binding carries
    /// its value through the ordinary value-binding path, so a lambda or a
    /// live imported/local name stays callable. `__all__` is never treated as
    /// an ordinary callable binding: it poisons the export list instead.
    fn record_walrus_bindings(&mut self, bindings: Vec<WalrusBinding<'_>>) {
        for binding in bindings {
            match binding {
                WalrusBinding::Value { name, value } => {
                    if name == "__all__" {
                        self.mark_all_unresolved();
                        self.record_python_opaque(name);
                    } else {
                        self.record_python_value_binding(name, value);
                    }
                }
                WalrusBinding::AllMutation => self.mark_all_unresolved(),
            }
        }
    }

    fn record_walrus_in(&mut self, node: tree_sitter::Node<'_>) {
        let mut bindings = Vec::new();
        self.collect_walrus_bindings(node, &mut bindings, 0);
        self.record_walrus_bindings(bindings);
    }

    /// Collect walrus bindings that evaluate at definition time
    /// (parameter defaults, return annotations, base classes, keyword
    /// arguments), excluding the body, which binds in its own scope.
    fn collect_definition_time_bindings<'tree>(
        &mut self,
        node: tree_sitter::Node<'tree>,
        depth: usize,
    ) -> Vec<WalrusBinding<'tree>> {
        let body = node.child_by_field_name("body").map(|child| child.id());
        let mut bindings = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if Some(child.id()) == body {
                continue;
            }
            self.collect_walrus_bindings(child, &mut bindings, depth + 1);
        }
        bindings
    }

    fn collect_definition_time_walrus(
        &mut self,
        node: tree_sitter::Node<'_>,
        depth: usize,
    ) -> Vec<String> {
        self.collect_definition_time_bindings(node, depth)
            .into_iter()
            .map(|binding| binding.name().to_owned())
            .collect()
    }

    fn record_definition_time_walrus(&mut self, node: tree_sitter::Node<'_>) {
        let bindings = self.collect_definition_time_bindings(node, 0);
        self.record_walrus_bindings(bindings);
    }

    /// Whether `node` is the identifier `__all__`, modulo parentheses and
    /// comments. Empty or multi-expression parentheses are not identifiers.
    fn is_all_identifier(&self, node: tree_sitter::Node<'_>) -> bool {
        python_unwrap_parenthesized(node).is_some_and(|current| {
            current.kind() == "identifier" && node_text(&current, self.bytes) == Some("__all__")
        })
    }

    /// Poison `__all__` permanently once a module creates a direct alias for
    /// it. The alias's intervening rebinding is deliberately not modelled:
    /// a conservative unresolved result is preferable to claiming a stale
    /// literal export list.
    fn note_all_alias(&mut self) {
        self.all_alias_seen = true;
        self.mark_all_unresolved();
    }

    fn set_live_provider(&mut self, name: &str, provider: LiveProvider) {
        // One provider per name (the old Vec kept at most one entry per name
        // via retain-then-push); a map insert replaces it in O(log n).
        self.live_providers.insert(name.to_owned(), provider);
    }

    fn mark_all_unresolved(&mut self) {
        self.all_export_names = None;
        self.all_export_unresolved = true;
    }

    fn record_all_value(&mut self, value: tree_sitter::Node<'_>) {
        if !self.all_alias_seen
            && let Some(names) = python_all_literal(value, self.bytes)
        {
            self.all_export_names = Some(names);
            self.all_export_unresolved = false;
            return;
        }
        self.mark_all_unresolved();
    }

    fn record_assignment_target_binding(&mut self, target: String, value: tree_sitter::Node<'_>) {
        if target == "__all__" {
            self.record_all_value(value);
            self.record_python_opaque(target);
        } else {
            self.record_python_value_binding(target, value);
        }
    }

    /// Record one chained target's binding from the terminal value. Bare
    /// identifiers rebind to the whole terminal value; pattern-sourced names
    /// are opaque and poison `__all__` (they unpack one element of the value).
    fn record_chained_target_binding(
        &mut self,
        target: ChainedTarget,
        value: tree_sitter::Node<'_>,
    ) {
        match target {
            ChainedTarget::Identifier(name) => self.record_assignment_target_binding(name, value),
            ChainedTarget::Pattern(name) => {
                if name == "__all__" {
                    self.mark_all_unresolved();
                }
                self.record_python_opaque(name);
            }
        }
    }

    /// Scan the module's direct top-level statements for Python
    /// import/export metadata (S11C). Only direct `module` children bind
    /// module names; conditionally-bound names are recorded opaque, and
    /// nested imports/definitions never become module exports.
    fn extract_python_module(&mut self, root: tree_sitter::Node<'_>) {
        let mut cursor = root.walk();
        for statement in root.named_children(&mut cursor) {
            self.record_python_statement(statement);
        }
    }

    fn record_python_statement(&mut self, node: tree_sitter::Node<'_>) {
        match node.kind() {
            "import_statement" => self.extract_python_import(node),
            "import_from_statement" => self.extract_python_import_from(node),
            "function_definition" => self.record_python_function(node),
            "decorated_definition" => {
                // Decorators are evaluated at definition time, so a walrus
                // in one binds at module scope.
                let def_child = node.child_by_field_name("definition").map(|c| c.id());
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if Some(child.id()) == def_child {
                        continue;
                    }
                    self.record_walrus_in(child);
                }
                if let Some(definition) = node.child_by_field_name("definition") {
                    match definition.kind() {
                        "function_definition" => self.record_python_function(definition),
                        "class_definition" => self.record_python_class(definition),
                        _ => {}
                    }
                }
            }
            "class_definition" => self.record_python_class(node),
            "type_alias_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    let mut names = Vec::new();
                    self.collect_pattern_names(left, &mut names, 0);
                    for name in names {
                        self.record_python_opaque(name);
                    }
                }
            }
            "expression_statement" => {
                if let Some(inner) = node.named_child(0) {
                    self.record_python_expression(inner);
                }
            }
            "delete_statement" => {
                if self.python_statement_mutates_all(node, 0) {
                    self.mark_all_unresolved();
                }
                let mut names = Vec::new();
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_pattern_names(child, &mut names, 0);
                    self.record_walrus_in(child);
                }
                for name in names {
                    if name == "__all__" {
                        self.all_export_names = None;
                        self.all_export_unresolved = false;
                    }
                    self.record_python_opaque(name);
                }
            }
            // `assert` evaluates an expression that can bind names (a walrus)
            // or mutate `__all__`; ignoring it left an earlier `def` claimable.
            "assert_statement" => self.record_walrus_in(node),
            "if_statement" | "for_statement" | "while_statement" | "with_statement"
            | "try_statement" | "match_statement" => {
                let mut names = Vec::new();
                self.collect_python_bound_names(node, &mut names, 0);
                for name in names {
                    if name == "__all__" {
                        self.mark_all_unresolved();
                    }
                    self.record_python_opaque(name);
                }
                if self.python_statement_mutates_all(node, 0) {
                    self.mark_all_unresolved();
                }
                let mut stars = Vec::new();
                self.collect_python_conditional_stars(node, &mut stars, 0);
                for module in stars {
                    self.unresolved_star_export = true;
                    // A conditional star may also have rebound names.
                    self.live_providers.clear();
                    self.pending_exports
                        .push(PendingExport::ConditionalStar { module });
                }
            }
            _ => {}
        }
    }

    fn record_python_function(&mut self, node: tree_sitter::Node<'_>) {
        // Parameter defaults and the return annotation are evaluated at
        // definition time; a walrus there binds at module scope. This runs
        // even for a nameless (error-recovered) definition.
        self.record_definition_time_walrus(node);
        let Some(name) = node
            .child_by_field_name("name")
            .and_then(|name_node| node_text(&name_node, self.bytes))
            .map(str::to_owned)
        else {
            return;
        };
        self.record_explicit_export(name.clone());
        let has_body = node
            .child_by_field_name("body")
            .is_some_and(|body| !body.is_missing() && !body.is_error());
        if has_body {
            let range = node.start_byte()..node.end_byte();
            self.module_bindings.push((name.clone(), range.clone()));
            self.set_live_provider(&name, LiveProvider::Range(range.clone()));
            self.pending_exports.push(PendingExport::LocalRange {
                exported_name: name,
                range,
            });
        } else {
            self.live_providers.remove(&name);
            self.pending_exports.push(PendingExport::Opaque {
                exported_name: name,
            });
        }
    }

    fn record_python_class(&mut self, node: tree_sitter::Node<'_>) {
        // Base classes and keyword arguments (e.g. `metaclass=(m := M)`)
        // are evaluated at definition time; a walrus there binds at module
        // scope. The scan runs before the class name is recorded so def-time
        // bindings precede it in source order.
        self.record_definition_time_walrus(node);
        if let Some(name) = node
            .child_by_field_name("name")
            .and_then(|name_node| node_text(&name_node, self.bytes))
            .map(str::to_owned)
        {
            self.record_python_opaque(name);
        }
    }

    fn extract_python_import(&mut self, node: tree_sitter::Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "dotted_name" => {
                    let Some(module) = node_text(&child, self.bytes).map(str::to_owned) else {
                        continue;
                    };
                    let local = module.split('.').next().unwrap_or(&module).to_owned();
                    self.imports.push(ImportBinding::Namespace {
                        module,
                        local: local.clone(),
                    });
                    self.record_python_opaque(local);
                }
                "aliased_import" => {
                    let Some(module) = child
                        .child_by_field_name("name")
                        .and_then(|name_node| node_text(&name_node, self.bytes))
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let Some(local) = child
                        .child_by_field_name("alias")
                        .and_then(|alias| node_text(&alias, self.bytes))
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    self.imports.push(ImportBinding::Namespace {
                        module,
                        local: local.clone(),
                    });
                    self.record_python_opaque(local);
                }
                _ => {}
            }
        }
    }

    fn extract_python_import_from(&mut self, node: tree_sitter::Node<'_>) {
        let Some(module_node) = node.child_by_field_name("module_name") else {
            return;
        };
        let Some(module) = node_text(&module_node, self.bytes).map(str::to_owned) else {
            return;
        };
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.id() == module_node.id() {
                continue;
            }
            match child.kind() {
                "wildcard_import" => {
                    self.imports.push(ImportBinding::Star {
                        module: module.clone(),
                    });
                    // A star import may rebind any name: every live
                    // provider is potentially stale from here on.
                    self.live_providers.clear();
                    self.pending_exports.push(PendingExport::StarReExport {
                        module: module.clone(),
                    });
                }
                "dotted_name" => {
                    let Some(exported) = node_text(&child, self.bytes).map(str::to_owned) else {
                        continue;
                    };
                    let local = exported.clone();
                    self.imports.push(ImportBinding::Named {
                        module: module.clone(),
                        local: local.clone(),
                        exported: exported.clone(),
                    });
                    self.set_live_provider(
                        &local,
                        LiveProvider::Import {
                            module: module.clone(),
                            exported: exported.clone(),
                        },
                    );
                    self.record_explicit_export(local.clone());
                    self.pending_exports.push(PendingExport::ReExport {
                        module: module.clone(),
                        exported_name: local,
                        source_name: exported,
                    });
                }
                "aliased_import" => {
                    let Some(exported) = child
                        .child_by_field_name("name")
                        .and_then(|name_node| node_text(&name_node, self.bytes))
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let Some(local) = child
                        .child_by_field_name("alias")
                        .and_then(|alias| node_text(&alias, self.bytes))
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    self.imports.push(ImportBinding::Named {
                        module: module.clone(),
                        local: local.clone(),
                        exported: exported.clone(),
                    });
                    self.set_live_provider(
                        &local,
                        LiveProvider::Import {
                            module: module.clone(),
                            exported: exported.clone(),
                        },
                    );
                    self.record_explicit_export(local.clone());
                    self.pending_exports.push(PendingExport::ReExport {
                        module: module.clone(),
                        exported_name: local,
                        source_name: exported,
                    });
                }
                _ => {}
            }
        }
    }

    fn record_python_expression(&mut self, node: tree_sitter::Node<'_>) {
        let Some(node) = python_unwrap_parenthesized(node) else {
            self.record_python_embedded(node);
            return;
        };
        match node.kind() {
            "assignment" => self.record_python_assignment(node),
            "augmented_assignment" => self.record_python_augmented(node),
            "call" => {
                let is_direct_all_call =
                    node.child_by_field_name("function")
                        .is_some_and(|function| {
                            function.kind() == "attribute"
                                && function
                                    .child_by_field_name("object")
                                    .is_some_and(|object| self.is_all_identifier(object))
                        });
                if is_direct_all_call {
                    self.record_python_all_mutation(node);
                } else {
                    // Nested `__all__` mutations / walrus in arguments.
                    self.record_python_embedded(node);
                }
            }
            _ => self.record_python_embedded(node),
        }
    }

    /// Scan a generic top-level expression for embedded walrus bindings
    /// and `__all__` method mutations (`print(__all__.pop())`,
    /// `x = __all__.append(...)` shapes reach here when the call is not
    /// the statement's direct call).
    fn record_python_embedded(&mut self, node: tree_sitter::Node<'_>) {
        self.record_walrus_in(node);
    }

    /// Record walrus bindings (and `__all__` mutations) found in an
    /// assignment's right-hand side.
    fn scan_rhs_walrus(&mut self, node: tree_sitter::Node<'_>) {
        let Some(right) = node.child_by_field_name("right") else {
            return;
        };
        self.record_walrus_in(right);
    }

    /// Record the nested targets of a chained assignment (`a = b = value`,
    /// or a pattern outer target `(a, b) = f = value`) left-to-right against
    /// the terminal value. Every nested target is a rebinding, whichever
    /// outer-target shape the chain starts from. A bare identifier nested
    /// target rebinds to the whole terminal value; grouping parentheses around
    /// it (`(a)`, `((a))`) are not unpacking, so they unwrap to the same
    /// bare-identifier case. A name bound inside a real unpack pattern (a
    /// comma-carrying tuple/list, or a star) receives one element of the
    /// unpacked value, so it is recorded as pattern-sourced and never claims
    /// the terminal value. Each target's own subscript/pattern walrus bindings
    /// evaluate at that target in order, after earlier targets were bound.
    fn record_chained_assignment_targets(
        &mut self,
        node: tree_sitter::Node<'_>,
        terminal: tree_sitter::Node<'_>,
    ) {
        let mut value = node.child_by_field_name("right");
        while let Some(current) = value {
            if current.kind() != "assignment" {
                break;
            }
            let Some(inner_left) = current.child_by_field_name("left") else {
                break;
            };
            self.record_walrus_in(inner_left);
            if self.python_target_mutates_all(inner_left, 0) {
                self.mark_all_unresolved();
                self.record_python_opaque("__all__".to_owned());
            }
            let inner = python_unwrap_grouping_target(inner_left);
            if inner.kind() == "identifier" {
                if let Some(name) = node_text(&inner, self.bytes) {
                    self.record_chained_target_binding(
                        ChainedTarget::Identifier(name.to_owned()),
                        terminal,
                    );
                }
            } else {
                let mut names = Vec::new();
                self.collect_pattern_names(inner_left, &mut names, 0);
                for name in names {
                    self.record_chained_target_binding(ChainedTarget::Pattern(name), terminal);
                }
            }
            value = current.child_by_field_name("right");
        }
    }

    fn record_python_assignment(&mut self, node: tree_sitter::Node<'_>) {
        let terminal = python_terminal_assignment_value(node);
        if terminal.is_some_and(|terminal| python_is_all_alias_value(terminal, self.bytes)) {
            self.note_all_alias();
        }
        let Some(mut left) = node.child_by_field_name("left") else {
            return;
        };
        // Python evaluates the right-hand side before binding any target:
        // `f = [f := lambda: 1]` leaves `f` holding the list (opaque), never
        // the lambda bound by the RHS walrus, and `f = (g := f)` lets the
        // walrus read the provider `f` had before the assignment. In a chain,
        // the terminal RHS evaluates first, then each target with its own
        // walrus bindings binds left-to-right.
        if let Some(terminal) = terminal {
            self.record_walrus_in(terminal);
        }
        // Walrus bindings anywhere in the outer target subtree (subscripted
        // slices such as `d[h := 1] = 'a'`) evaluate after the RHS and bind
        // at module scope too.
        self.record_walrus_in(left);
        if self.python_target_mutates_all(left, 0) {
            self.mark_all_unresolved();
            self.record_python_opaque("__all__".to_owned());
            let mut names = Vec::new();
            self.collect_pattern_names(left, &mut names, 0);
            for name in names {
                if name != "__all__" {
                    self.record_python_opaque(name);
                }
            }
            if let Some(terminal) = terminal {
                self.record_chained_assignment_targets(node, terminal);
            }
            return;
        }
        // Grouping parentheses around a target (`(x)`, `((x))`) are not
        // unpacking; unwrap to the node that actually receives the value. A
        // comma-carrying unpack pattern (`(x,)`, `(x, y)`) is left intact.
        left = python_unwrap_grouping_target(left);
        if left.kind() == "subscript"
            && let Some(object) = left.child_by_field_name("value")
            && self.is_all_identifier(object)
        {
            self.mark_all_unresolved();
            self.record_python_opaque("__all__".to_owned());
            if let Some(terminal) = terminal {
                self.record_chained_assignment_targets(node, terminal);
            }
            return;
        }
        if left.kind() == "identifier" {
            let Some(name) = node_text(&left, self.bytes).map(str::to_owned) else {
                return;
            };
            if name == "__all__" {
                // A bare annotation (`__all__: list[str]`) binds nothing at
                // runtime, exactly like `x: int` below.
                let Some(terminal) = terminal else {
                    if node.child_by_field_name("type").is_some() {
                        return;
                    }
                    self.record_python_opaque(name);
                    return;
                };
                self.record_python_all_assignment(node);
                self.record_python_opaque(name);
                self.record_chained_assignment_targets(node, terminal);
                return;
            }
            let Some(terminal) = terminal else {
                // A bare annotation (`x: int`) binds nothing at runtime.
                if node.child_by_field_name("type").is_some() {
                    return;
                }
                self.record_python_opaque(name);
                return;
            };
            self.record_assignment_target_binding(name, terminal);
            self.record_chained_assignment_targets(node, terminal);
            return;
        }
        let mut names = Vec::new();
        self.collect_pattern_names(left, &mut names, 0);
        for name in names {
            if name == "__all__" {
                // A pattern destructures the RHS, so `__all__` receives one
                // element rather than the whole literal. The contents cannot
                // be inferred from the container's literal shape here.
                self.record_python_opaque(name);
                self.mark_all_unresolved();
            } else {
                self.record_python_opaque(name);
            }
        }
        // A chained assignment whose OUTER target is a pattern still has
        // nested targets (`(a, b) = f = (1, 2)`): bare identifiers rebind
        // with value-binding semantics (a lambda/alias value stays
        // callable), pattern-sourced names unpack one element and are
        // opaque.
        if let Some(terminal) = terminal {
            self.record_chained_assignment_targets(node, terminal);
        }
    }

    fn record_python_value_binding(&mut self, name: String, right: tree_sitter::Node<'_>) {
        let value = python_unwrap_parenthesized(right);
        // Resolve an alias source's live provider BEFORE clearing `name`:
        // `f = f` reads the provider `f` already had. Resolution is
        // point-in-time against LIVE providers only: a def/import recorded
        // earlier but since rebound (opaque event cleared it) must never be
        // claimed for this alias.
        let alias_provider = value.and_then(|value| {
            if value.kind() != "identifier" {
                return None;
            }
            let source = node_text(&value, self.bytes)?;
            // live_providers is a BTreeMap with one provider per name, so a
            // direct lookup is the last (only) binding -- no reverse scan.
            self.live_providers.get(source).cloned()
        });
        // Any value assignment rebinds the name: clear its live provider
        // first (lambda/alias arms re-establish one below). Without this,
        // `f = 42; g = f` would still claim the stale def's range.
        self.live_providers.remove(&name);
        self.record_explicit_export(name.clone());
        let Some(value) = value else {
            self.pending_exports.push(PendingExport::Opaque {
                exported_name: name,
            });
            return;
        };
        if python_is_all_alias_value(value, self.bytes) {
            self.note_all_alias();
        }
        match value.kind() {
            "lambda" => {
                let range = value.start_byte()..value.end_byte();
                self.module_bindings.push((name.clone(), range.clone()));
                self.set_live_provider(&name, LiveProvider::Range(range.clone()));
                self.pending_exports.push(PendingExport::LocalRange {
                    exported_name: name,
                    range,
                });
            }
            "identifier" => {
                if node_text(&value, self.bytes).is_none() {
                    self.pending_exports.push(PendingExport::Opaque {
                        exported_name: name,
                    });
                    return;
                }
                // Positional occupancy is recorded by the match below: a
                // resolvable alias pushes its Local/ReExport edge, an
                // unresolvable one pushes Opaque. Resolution is point-in-time
                // against the alias_provider captured BEFORE `name` was
                // cleared, so `f = f` reads the provider `f` already had.
                match alias_provider {
                    Some(LiveProvider::Range(range)) => {
                        self.module_bindings.push((name.clone(), range.clone()));
                        self.set_live_provider(&name, LiveProvider::Range(range.clone()));
                        self.pending_exports.push(PendingExport::LocalRange {
                            exported_name: name,
                            range,
                        });
                    }
                    Some(LiveProvider::Import { module, exported }) => {
                        self.set_live_provider(
                            &name,
                            LiveProvider::Import {
                                module: module.clone(),
                                exported: exported.clone(),
                            },
                        );
                        self.pending_exports.push(PendingExport::ReExport {
                            module,
                            exported_name: name,
                            source_name: exported,
                        });
                    }
                    None => {
                        // Positional occupancy: an alias that cannot be
                        // resolved to a callable provider stays opaque.
                        self.pending_exports.push(PendingExport::Opaque {
                            exported_name: name,
                        });
                    }
                }
            }
            _ => {
                self.pending_exports.push(PendingExport::Opaque {
                    exported_name: name,
                });
            }
        }
    }

    fn record_python_augmented(&mut self, node: tree_sitter::Node<'_>) {
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        // Walrus bindings anywhere in the target subtree (subscripted slices
        // such as `d[h := 1] += 2`) bind at module scope too.
        self.record_walrus_in(left);
        if self.python_target_mutates_all(left, 0) {
            self.mark_all_unresolved();
            self.record_python_opaque("__all__".to_owned());
            let mut names = Vec::new();
            self.collect_pattern_names(left, &mut names, 0);
            for name in names {
                if name != "__all__" {
                    self.record_python_opaque(name);
                }
            }
            return;
        }
        // Walrus bindings / `__all__` mutations hiding in the RHS bind
        // module names too (`x += (f := 42)`).
        if node.child_by_field_name("right").is_some() {
            self.scan_rhs_walrus(node);
        }
        if left.kind() == "identifier"
            && let Some(name) = node_text(&left, self.bytes).map(str::to_owned)
        {
            if name == "__all__" {
                self.record_python_all_augmented(node);
            } else {
                self.record_python_opaque(name.clone());
            }
            if name == "__all__" {
                self.record_python_opaque(name);
            }
            return;
        }
        if left.kind() == "subscript"
            && let Some(object) = left.child_by_field_name("value")
            && self.is_all_identifier(object)
        {
            self.mark_all_unresolved();
            self.record_python_opaque("__all__".to_owned());
            self.scan_rhs_walrus(node);
            return;
        }
        let mut names = Vec::new();
        self.collect_pattern_names(left, &mut names, 0);
        for name in names {
            if name == "__all__" {
                self.mark_all_unresolved();
            }
            self.record_python_opaque(name);
        }
    }

    fn record_python_all_assignment(&mut self, node: tree_sitter::Node<'_>) {
        if let Some(value) = python_terminal_assignment_value(node) {
            self.record_all_value(value);
        } else {
            self.mark_all_unresolved();
        }
    }

    fn record_python_all_augmented(&mut self, node: tree_sitter::Node<'_>) {
        let mut cursor = node.walk();
        let is_plus_equals = node
            .children(&mut cursor)
            .any(|child| node_text(&child, self.bytes) == Some("+="));
        let names = node
            .child_by_field_name("right")
            .and_then(|right| python_all_literal(right, self.bytes));
        if !is_plus_equals || self.all_export_unresolved || self.all_alias_seen {
            self.mark_all_unresolved();
            return;
        }
        match (self.all_export_names.as_mut(), names) {
            (Some(current), Some(extra)) => {
                for name in extra {
                    if !current.contains(&name) {
                        current.push(name);
                    }
                }
            }
            _ => self.mark_all_unresolved(),
        }
    }

    fn record_python_all_mutation(&mut self, node: tree_sitter::Node<'_>) {
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        if function.kind() != "attribute" {
            return;
        }
        let Some(object) = function.child_by_field_name("object") else {
            return;
        };
        if !self.is_all_identifier(object) {
            return;
        }
        let Some(method) = function
            .child_by_field_name("attribute")
            .and_then(|attribute| node_text(&attribute, self.bytes))
            .map(str::to_owned)
        else {
            return;
        };
        self.record_explicit_export("__all__".to_owned());
        let Some(arguments) = node.child_by_field_name("arguments") else {
            self.mark_all_unresolved();
            return;
        };
        // A walrus inside the arguments binds a module name too
        // (`__all__.append((f := 42))`), and the argument is evaluated before
        // the mutation, so record it first.
        self.record_walrus_in(arguments);
        let mut cursor = arguments.walk();
        let args: Vec<tree_sitter::Node<'_>> = arguments.named_children(&mut cursor).collect();
        let literal_name = |index: usize| -> Option<String> {
            args.get(index)
                .and_then(|arg| python_plain_string(*arg, self.bytes))
        };
        let literal_names = |index: usize| -> Option<Vec<String>> {
            args.get(index)
                .and_then(|arg| python_all_literal(*arg, self.bytes))
        };
        let update: Option<Vec<String>> = match method.as_str() {
            "append" => literal_name(0).map(|name| vec![name]),
            "extend" => literal_names(0),
            "insert" => literal_name(1).map(|name| vec![name]),
            _ => None,
        };
        match update {
            Some(names) if !self.all_export_unresolved && !self.all_alias_seen => {
                if let Some(current) = self.all_export_names.as_mut() {
                    for name in names {
                        if !current.contains(&name) {
                            current.push(name);
                        }
                    }
                } else {
                    self.mark_all_unresolved();
                }
            }
            _ => self.mark_all_unresolved(),
        }
    }

    /// Whether an assignment target (possibly parenthesized or a
    /// destructuring pattern) mutates `__all__` by subscript, as in
    /// `__all__[0] = ...`, `(__all__)[0] = ...`, `__all__[0][1] = ...`, or
    /// `__all__[0], x = ...`. Index expressions and right-hand-side reads of
    /// a `__all__` element are not target positions.
    fn python_target_mutates_all(&mut self, node: tree_sitter::Node<'_>, depth: usize) -> bool {
        if depth >= MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return true;
        }
        let node = python_unwrap_grouping_target(node);
        match node.kind() {
            "subscript" => {
                let Some(value) = node.child_by_field_name("value") else {
                    return false;
                };
                if self.is_all_identifier(value) {
                    return true;
                }
                self.python_target_mutates_all(value, depth + 1)
            }
            "attribute" => node
                .child_by_field_name("object")
                .is_some_and(|object| self.python_target_mutates_all(object, depth + 1)),
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list"
            | "tuple"
            | "expression_list"
            | "parenthesized_expression"
            | "list_splat_pattern"
            | "splat_pattern"
            | "as_pattern_target" => {
                let mut cursor = node.walk();
                let children: Vec<_> = node
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() != "comment")
                    .collect();
                children
                    .into_iter()
                    .any(|child| self.python_target_mutates_all(child, depth + 1))
            }
            _ => false,
        }
    }

    /// Whether a statement subtree contains a subscript mutation of `__all__`
    /// in a target position: assignment and augmented-assignment left sides,
    /// `for` targets, `del` targets, `with ... as` targets, and mutations
    /// nested in compound-statement bodies. Reads such as `if __all__[0]:` or
    /// `x = __all__[0]` do not poison the literal export list. Nested
    /// function/class/lambda scopes are skipped.
    fn python_statement_mutates_all(&mut self, node: tree_sitter::Node<'_>, depth: usize) -> bool {
        if depth >= MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return true;
        }
        match node.kind() {
            "function_definition" | "class_definition" | "lambda" => false,
            "assignment" | "augmented_assignment" => {
                if node
                    .child_by_field_name("left")
                    .is_some_and(|left| self.python_target_mutates_all(left, depth + 1))
                {
                    return true;
                }
                // Chained assignments nest on the right-hand side.
                node.child_by_field_name("right")
                    .is_some_and(|right| self.python_statement_mutates_all(right, depth + 1))
            }
            "for_statement" => {
                if node
                    .child_by_field_name("left")
                    .is_some_and(|left| self.python_target_mutates_all(left, depth + 1))
                {
                    return true;
                }
                ["right", "body", "alternative"].iter().any(|field| {
                    node.child_by_field_name(field)
                        .is_some_and(|child| self.python_statement_mutates_all(child, depth + 1))
                })
            }
            "delete_statement" => {
                let mut cursor = node.walk();
                let children: Vec<_> = node
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() != "comment")
                    .collect();
                children
                    .into_iter()
                    .any(|child| self.python_target_mutates_all(child, depth + 1))
            }
            "as_pattern" => node
                .child_by_field_name("alias")
                .is_some_and(|alias| self.python_target_mutates_all(alias, depth + 1)),
            _ => {
                let mut cursor = node.walk();
                let children: Vec<_> = node
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() != "comment")
                    .collect();
                children
                    .into_iter()
                    .any(|child| self.python_statement_mutates_all(child, depth + 1))
            }
        }
    }

    /// Collect module specifiers of conditional star imports
    /// (`from mod import *` inside a top-level compound statement),
    /// without descending into nested scopes.
    fn collect_python_conditional_stars(
        &mut self,
        node: tree_sitter::Node<'_>,
        out: &mut Vec<String>,
        depth: usize,
    ) {
        if depth >= MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return;
        }
        match node.kind() {
            "function_definition" | "class_definition" | "lambda" | "decorated_definition" => {}
            "import_from_statement" => {
                let has_wildcard = {
                    let mut cursor = node.walk();
                    node.named_children(&mut cursor)
                        .any(|child| child.kind() == "wildcard_import")
                };
                if has_wildcard
                    && let Some(module_node) = node.child_by_field_name("module_name")
                    && let Some(module) = node_text(&module_node, self.bytes)
                {
                    out.push(module.to_owned());
                }
            }
            _ => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_python_conditional_stars(child, out, depth + 1);
                }
            }
        }
    }

    /// Collect names bound by walrus operators (`(x := ...)`) for the
    /// compound-binding collector, whose events are opaque by design. `depth`
    /// is threaded from the caller so nested collectors share one recursion
    /// budget instead of each resetting the cap.
    fn collect_walrus_names(
        &mut self,
        node: tree_sitter::Node<'_>,
        out: &mut Vec<String>,
        depth: usize,
    ) {
        let mut bindings = Vec::new();
        self.collect_walrus_bindings(node, &mut bindings, depth);
        out.extend(
            bindings
                .into_iter()
                .map(|binding| binding.name().to_owned()),
        );
    }

    /// Collect walrus bindings in evaluation order. A lambda's default
    /// parameters are evaluated in the enclosing scope; its body is not.
    fn collect_walrus_bindings<'tree>(
        &mut self,
        node: tree_sitter::Node<'tree>,
        out: &mut Vec<WalrusBinding<'tree>>,
        depth: usize,
    ) {
        if depth >= MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return;
        }
        match node.kind() {
            "function_definition" | "class_definition" | "decorated_definition" => {}
            "lambda" => {
                // A lambda's default parameter values are evaluated in the
                // enclosing scope (`lambda x=(f := 42): x` binds `f` here);
                // its body is a nested scope and is not scanned.
                let body = node.child_by_field_name("body");
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if body.is_some_and(|body| body.id() == child.id()) {
                        continue;
                    }
                    self.collect_walrus_bindings(child, out, depth + 1);
                }
            }
            "named_expression" => {
                if let Some(value) = node.child_by_field_name("value") {
                    self.collect_walrus_bindings(value, out, depth + 1);
                }
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|name_node| node_text(&name_node, self.bytes))
                    .map(str::to_owned)
                    && let Some(value) = node.child_by_field_name("value")
                {
                    out.push(WalrusBinding::Value { name, value });
                }
            }
            "call" => {
                // Arguments are evaluated before the call mutates `__all__`.
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_walrus_bindings(child, out, depth + 1);
                }
                if let Some(function) = node.child_by_field_name("function")
                    && function.kind() == "attribute"
                    && let Some(object) = function.child_by_field_name("object")
                    && self.is_all_identifier(object)
                {
                    out.push(WalrusBinding::AllMutation);
                }
            }
            _ => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_walrus_bindings(child, out, depth + 1);
                }
            }
        }
    }

    /// Collect module names bound anywhere inside a top-level compound
    /// statement (conditional imports,defs, assignments, walrus, loop
    /// targets...), without descending into nested function/class scopes.
    fn collect_python_bound_names(
        &mut self,
        node: tree_sitter::Node<'_>,
        out: &mut Vec<String>,
        depth: usize,
    ) {
        if depth >= MAX_EXTRACTOR_DEPTH {
            self.depth_limited = true;
            return;
        }
        match node.kind() {
            "function_definition" | "class_definition" => {
                // Def-time evaluation (defaults, bases, return annotations,
                // keyword arguments) happens when the compound statement
                // executes, at module scope. Record it before the name.
                out.extend(self.collect_definition_time_walrus(node, depth));
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|name_node| node_text(&name_node, self.bytes))
                {
                    out.push(name.to_owned());
                }
            }
            "decorated_definition" => {
                // Decorators are evaluated before the definition; scan
                // them too, including `@__all__.append((h := 1))` mutations.
                let def_child = node.child_by_field_name("definition").map(|c| c.id());
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if Some(child.id()) == def_child {
                        continue;
                    }
                    self.collect_walrus_names(child, out, depth + 1);
                }
                if let Some(definition) = node.child_by_field_name("definition") {
                    self.collect_python_bound_names(definition, out, depth + 1);
                }
            }
            "lambda" => {
                // A lambda's default parameter values are evaluated in the
                // enclosing scope; its body is a nested scope. Mirror
                // collect_walrus_names.
                let body = node.child_by_field_name("body");
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if body.is_some_and(|body| body.id() == child.id()) {
                        continue;
                    }
                    self.collect_python_bound_names(child, out, depth + 1);
                }
            }
            "import_statement" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    match child.kind() {
                        "dotted_name" => {
                            if let Some(module) = node_text(&child, self.bytes)
                                && let Some(first) = module.split('.').next()
                            {
                                out.push(first.to_owned());
                            }
                        }
                        "aliased_import" => {
                            if let Some(alias) = child
                                .child_by_field_name("alias")
                                .and_then(|alias| node_text(&alias, self.bytes))
                            {
                                out.push(alias.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
            "import_from_statement" => {
                let module_id = node
                    .child_by_field_name("module_name")
                    .map(|module_node| module_node.id());
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if Some(child.id()) == module_id {
                        continue;
                    }
                    match child.kind() {
                        "dotted_name" => {
                            if let Some(name) = node_text(&child, self.bytes) {
                                out.push(name.to_owned());
                            }
                        }
                        "aliased_import" => {
                            if let Some(alias) = child
                                .child_by_field_name("alias")
                                .and_then(|alias| node_text(&alias, self.bytes))
                            {
                                out.push(alias.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
            "assignment" | "augmented_assignment" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.collect_pattern_names(left, out, depth + 1);
                    // Walrus bindings in subscripted targets
                    // (`d[h := 1] = 'a'`) bind at module scope too.
                    self.collect_walrus_names(left, out, depth + 1);
                }
                if python_terminal_assignment_value(node)
                    .is_some_and(|terminal| python_is_all_alias_value(terminal, self.bytes))
                {
                    self.note_all_alias();
                }
                if let Some(right) = node.child_by_field_name("right") {
                    self.collect_python_bound_names(right, out, depth + 1);
                }
            }
            "named_expression" => {
                if let Some(value) = node.child_by_field_name("value") {
                    if python_is_all_alias_value(value, self.bytes) {
                        self.note_all_alias();
                    }
                    self.collect_python_bound_names(value, out, depth + 1);
                }
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|name_node| node_text(&name_node, self.bytes))
                {
                    out.push(name.to_owned());
                }
            }
            "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.collect_pattern_names(left, out, depth + 1);
                    self.collect_walrus_names(left, out, depth + 1);
                }
                for field in ["right", "body", "alternative"] {
                    if let Some(child) = node.child_by_field_name(field) {
                        self.collect_python_bound_names(child, out, depth + 1);
                    }
                }
            }
            "except_clause" => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|name_node| node_text(&name_node, self.bytes))
                {
                    out.push(name.to_owned());
                }
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_python_bound_names(child, out, depth + 1);
                }
            }
            "as_pattern" => {
                // `with ... as x`: alias field is an as_pattern_target
                // (possibly parenthesized). Match `case ... as x`: the
                // alias identifier is the last named child, unfielded.
                if let Some(alias) = node.child_by_field_name("alias") {
                    self.collect_pattern_names(alias, out, depth + 1);
                } else {
                    let mut cursor = node.walk();
                    let children: Vec<tree_sitter::Node<'_>> =
                        node.named_children(&mut cursor).collect();
                    if let Some(last) = children.last()
                        && last.kind() == "identifier"
                        && let Some(name) = node_text(last, self.bytes)
                    {
                        out.push(name.to_owned());
                    }
                }
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() != "identifier" {
                        self.collect_python_bound_names(child, out, depth + 1);
                    }
                }
            }
            "capture_pattern" | "splat_pattern" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() == "identifier"
                        && let Some(name) = node_text(&child, self.bytes)
                    {
                        out.push(name.to_owned());
                    }
                }
            }
            "case_pattern" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() == "dotted_name" {
                        // A bare single-segment dotted name in a pattern
                        // is a capture; a dotted name is a value pattern.
                        if let Some(text) = node_text(&child, self.bytes)
                            && !text.contains('.')
                        {
                            out.push(text.to_owned());
                        }
                    } else {
                        self.collect_python_bound_names(child, out, depth + 1);
                    }
                }
            }
            "class_pattern" => {
                // First child is the class dotted name (not a binding);
                // positional/keyword sub-patterns follow.
                let mut cursor = node.walk();
                let children: Vec<tree_sitter::Node<'_>> =
                    node.named_children(&mut cursor).collect();
                for child in children.iter().skip(1) {
                    self.collect_python_bound_names(*child, out, depth + 1);
                }
            }
            "dict_pattern" => {
                // Keys are literals/value patterns; values and `**rest`
                // splats are the binding positions.
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if matches!(child.kind(), "case_pattern" | "splat_pattern") {
                        self.collect_python_bound_names(child, out, depth + 1);
                    }
                }
            }
            "keyword_pattern" => {
                // (key identifier, value pattern): skip the key. A bare
                // single-segment dotted value is a capture.
                let mut cursor = node.walk();
                let children: Vec<tree_sitter::Node<'_>> =
                    node.named_children(&mut cursor).collect();
                for child in children.iter().skip(1) {
                    if child.kind() == "dotted_name" {
                        if let Some(text) = node_text(child, self.bytes)
                            && !text.contains('.')
                        {
                            out.push(text.to_owned());
                        }
                    } else {
                        self.collect_python_bound_names(*child, out, depth + 1);
                    }
                }
            }
            "type_alias_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.collect_pattern_names(left, out, depth + 1);
                }
            }
            "call" => {
                // `__all__.append(...)` etc. inside a compound statement
                // binds no name but makes `__all__` contents unknowable;
                // surface it as a bound `__all__` for the caller to mark.
                // The arguments are still scanned: `__all__.append((h := 42))`
                // binds `h` at this scope.
                if let Some(function) = node.child_by_field_name("function")
                    && function.kind() == "attribute"
                    && let Some(object) = function.child_by_field_name("object")
                    && self.is_all_identifier(object)
                {
                    out.push("__all__".to_owned());
                }
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_python_bound_names(child, out, depth + 1);
                }
            }
            "delete_statement" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_pattern_names(child, out, depth + 1);
                    self.collect_walrus_names(child, out, depth + 1);
                }
            }
            _ => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_python_bound_names(child, out, depth + 1);
                }
            }
        }
    }

    /// Rust node kinds.
    fn visit_rust(
        &mut self,
        node: tree_sitter::Node<'_>,
        scope: CallSiteScope,
        in_impl_or_trait: bool,
    ) {
        match node.kind() {
            "function_item" => {
                // `async fn` is still a function_item; one declared inside an
                // impl or trait declaration list is a method.
                let kind = if in_impl_or_trait {
                    CallableKind::Method
                } else {
                    CallableKind::Function
                };
                self.push_callable(node, kind);
            }
            "closure_expression" => self.push_callable(node, CallableKind::Closure),
            "call_expression" => {
                let (kind, callee) = classify_rust_call(node, self.bytes);
                self.push_callsite(node, kind, callee, scope);
            }
            _ => {}
        }
    }

    /// Go node kinds.
    fn visit_go(&mut self, node: tree_sitter::Node<'_>, scope: CallSiteScope) {
        match node.kind() {
            "function_declaration" => self.push_callable(node, CallableKind::Function),
            "method_declaration" => self.push_callable(node, CallableKind::Method),
            "func_literal" => self.push_callable(node, CallableKind::Closure),
            "call_expression" => {
                let (kind, callee) = classify_go_call(node, self.bytes);
                self.push_callsite(node, kind, callee, scope);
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
        scope: CallSiteScope,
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
            scope,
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
