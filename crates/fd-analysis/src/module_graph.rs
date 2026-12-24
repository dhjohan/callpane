//! The per-side module graph: the pure cross-file lookup structure the
//! resolution tier consumes (ADR 0010, S11B).
//!
//! A graph is built independently per revision side and holds the syntax
//! results of the changed files plus every module reachable from them
//! through static import/re-export specifiers. It performs no I/O: the
//! engine loads bytes (pinned revisions or the worktree) and hands this
//! module finished [`fd_flow::RevisionAnalysisResult`]s. All storage is
//! `BTreeMap`/`BTreeSet`, so iteration order is deterministic and never
//! reaches output unsorted (invariant 3).
//!
//! TypeScript/JavaScript uses the S11B rules below. Python (S11C) dispatches
//! by the importing file's extension: dotted/relative specifiers resolve
//! package-first (`__init__.py` before the sibling module file, matching
//! CPython), absolute names anchor at the repository root only, and export
//! lookup is last-binding-wins over ordered providers with `__all__`/public
//! eligibility for star imports. Member calls (`mod.g()`) stay
//! `ReceiverUntyped` in both families.
//!
//! Two rules keep lookup honest:
//!
//! - Specifier resolution is lexical over canonical Git path bytes (`/`
//!   separated), never filesystem canonicalization: `./` and `../` fold
//!   against the importing file's directory, a specifier that escapes the
//!   repository root resolves to nothing, and only the ADR 0010 candidate
//!   order (exact, then supported extensions, then directory `index`) is
//!   probed. Bare specifiers produce no candidates in this slice.
//! - Export lookup never scans a target's callables by name: only recorded
//!   export edges (`Local`, `ReExport`, `StarReExport`) can contribute a
//!   candidate, so nested functions, methods, and non-exported callables
//!   can never be claimed as cross-file callees. An explicit runtime
//!   export name (callable or not) shadows every star re-export of the
//!   same name, and `default` is never forwarded through a star.

use std::collections::{BTreeMap, BTreeSet};

use fd_flow::{ExportBinding, NodeId, RevisionAnalysisResult, RevisionSide};

/// The supported TypeScript/JavaScript source extensions, in ADR 0010
/// probe order.
pub const TS_JS_EXTENSIONS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];

/// The graph language family of a canonical path, by trailing extension
/// (case-insensitive, on raw bytes: graph keys may be non-UTF-8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphFamily {
    TypeScript,
    Python,
    Other,
}

pub(crate) fn family_for_path(path: &[u8]) -> GraphFamily {
    let file_name = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let Some(dot) = file_name.iter().rposition(|byte| *byte == b'.') else {
        return GraphFamily::Other;
    };
    if dot == 0 {
        // A leading dot is part of the file name, not an extension
        // separator: `.py` is a dotfile, not a Python module (same rule as
        // fd-git's `language_for_path_bytes`).
        return GraphFamily::Other;
    }
    let extension: Vec<u8> = file_name[dot + 1..]
        .iter()
        .map(|byte| byte.to_ascii_lowercase())
        .collect();
    match extension.as_slice() {
        b"ts" | b"tsx" | b"js" | b"jsx" | b"mts" | b"cts" | b"mjs" | b"cjs" => {
            GraphFamily::TypeScript
        }
        b"py" | b"pyi" => GraphFamily::Python,
        _ => GraphFamily::Other,
    }
}

/// Whether `path` is a Python source path.
pub(crate) fn is_python_module_path(path: &[u8]) -> bool {
    family_for_path(path) == GraphFamily::Python
}

/// Whether `path` is a package `__init__` file (`.py` or `.pyi`).
pub(crate) fn is_package_init_path(path: &[u8]) -> bool {
    path == b"__init__.py"
        || path == b"__init__.pyi"
        || path.ends_with(b"/__init__.py")
        || path.ends_with(b"/__init__.pyi")
}

/// Join a Python from-import (`module`, `member`) into the dotted specifier
/// of the submodule/member itself: `"." + "sub"` is `".sub"`, `"pkg" +
/// "sub"` is `"pkg.sub"`.
pub(crate) fn join_python_specifier(module: &str, member: &str) -> String {
    if module.ends_with('.') {
        format!("{module}{member}")
    } else {
        format!("{module}.{member}")
    }
}

/// The work bound for one export-lookup query. Exceeding it makes the
/// lookup incomplete (the resolver then refuses to claim uniqueness)
/// rather than silently returning a partial candidate set.
const MAX_EXPORT_LOOKUP_STEPS: usize = 1024;

/// The maximum number of dot-separated segments a Python specifier may
/// have before it is refused. A pathologically long specifier (tens of
/// thousands of segments in one sub-1 MB file) would otherwise build
/// O(k^2) intermediate/candidate path bytes before any Git probe or
/// deadline check. Over-limit specifiers resolve to `Unavailable` -- never
/// `Missing` -- so uniqueness stays poisoned rather than claimed
/// (invariant 4): an unsearchable specifier is not a proof of absence.
const MAX_PYTHON_SPECIFIER_SEGMENTS: usize = 256;

/// Whether a Python specifier has more dotted segments than
/// [`MAX_PYTHON_SPECIFIER_SEGMENTS`]. The leading-dot import level is not
/// counted as a segment; a dots-only specifier (`.` / `..`) has none.
fn python_specifier_too_long(specifier: &str) -> bool {
    let level = specifier.bytes().take_while(|byte| *byte == b'.').count();
    let remainder = &specifier[level..];
    if remainder.is_empty() {
        return false;
    }
    remainder.split('.').count() > MAX_PYTHON_SPECIFIER_SEGMENTS
}

/// Where one module specifier landed inside a loaded graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecTarget {
    /// A loaded module: the canonical path that won first-hit probing.
    Found(Vec<u8>),
    /// The winning candidate exists but could not be analyzed (oversized,
    /// binary, invalid UTF-8, unsupported, or unreadable). First-hit wins,
    /// so later candidates are not consulted.
    Unavailable,
    /// No candidate exists in the graph: the specifier is bare, escapes
    /// the repository, or no probed file was loaded/found.
    Missing,
}

/// The outcome of resolving one exported name in one module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportLookup {
    /// Every distinct callable candidate found, sorted by NodeId.
    pub candidates: BTreeSet<NodeId>,
    /// Whether the search space was fully explored. `false` when a needed
    /// module was missing/unavailable or the work bound was hit: the
    /// candidate set may then be partial, and uniqueness must not be
    /// claimed from it.
    pub complete: bool,
    /// Whether the name is bound in the module namespace. Python star
    /// resolution uses it to tell "the star binds nothing" (an earlier
    /// binding survives) from "the star rebinds the name" (an earlier
    /// candidate is replaced, even by a non-callable).
    pub bound: bool,
    /// The binding came from the package-submodule terminal (a submodule
    /// file), not from the package namespace.
    pub submodule: bool,
}

/// Internal lookup outcome: the public [`ExportLookup`] plus whether the
/// name is bound in the module namespace (Python star eligibility and the
/// package-submodule fallback need it; TS/JS ignores it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InternalLookup {
    pub candidates: BTreeSet<NodeId>,
    pub complete: bool,
    pub bound: bool,
    /// The binding came from the package-submodule terminal (a submodule
    /// file), not from the package namespace: eligible for explicit
    /// from-imports, but not by itself for no-`__all__` star imports.
    pub submodule: bool,
}

impl InternalLookup {
    fn incomplete() -> Self {
        Self {
            candidates: BTreeSet::new(),
            complete: false,
            bound: false,
            submodule: false,
        }
    }

    fn empty_complete(bound: bool) -> Self {
        Self {
            candidates: BTreeSet::new(),
            complete: true,
            bound,
            submodule: false,
        }
    }
}

impl From<InternalLookup> for ExportLookup {
    fn from(lookup: InternalLookup) -> Self {
        Self {
            candidates: lookup.candidates,
            complete: lookup.complete,
            bound: lookup.bound,
            submodule: lookup.submodule,
        }
    }
}

/// One revision side's loaded modules plus its unavailable targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleGraph {
    side: RevisionSide,
    modules: BTreeMap<Vec<u8>, RevisionAnalysisResult>,
    unavailable: BTreeSet<Vec<u8>>,
}

impl ModuleGraph {
    /// An empty graph for one revision side.
    pub fn new(side: RevisionSide) -> Self {
        Self {
            side,
            modules: BTreeMap::new(),
            unavailable: BTreeSet::new(),
        }
    }

    /// The side this graph belongs to. Cross-side lookup is impossible by
    /// construction: results are only ever inserted into their own side's
    /// graph (invariant 2).
    pub fn side(&self) -> RevisionSide {
        self.side
    }

    /// Insert one analyzed module, keyed by its own module path bytes. A
    /// result from the other revision side is refused (fail closed): a
    /// foreign-side module in this graph could otherwise produce
    /// cross-side candidates that no later check would attribute.
    pub fn insert(&mut self, result: RevisionAnalysisResult) {
        if result.module.id.side != self.side {
            return;
        }
        let path = result.module.id.path.clone();
        self.unavailable.remove(&path);
        self.modules.insert(path, result);
    }

    /// Record that the file at `path` exists but yielded no analyzable
    /// result. Recorded once per side; the resolver treats lookups through
    /// it as incomplete, never as empty-but-complete.
    pub fn mark_unavailable(&mut self, path: &[u8]) {
        if !self.modules.contains_key(path) {
            self.unavailable.insert(path.to_vec());
        }
    }

    /// Whether `path` was recorded unavailable.
    pub fn is_unavailable(&self, path: &[u8]) -> bool {
        self.unavailable.contains(path)
    }

    /// Every loaded module, keyed by canonical path bytes.
    pub fn modules(&self) -> &BTreeMap<Vec<u8>, RevisionAnalysisResult> {
        &self.modules
    }

    /// One loaded module by canonical path bytes.
    pub fn get(&self, path: &[u8]) -> Option<&RevisionAnalysisResult> {
        self.modules.get(path)
    }

    /// Every module-container and callable NodeId in the graph. Used to
    /// validate graph-resolution pairings (F5-style fail-closed checks)
    /// without accepting arbitrary externally supplied ids.
    pub(crate) fn node_ids(&self) -> BTreeSet<NodeId> {
        let mut ids = BTreeSet::new();
        for result in self.modules.values() {
            ids.insert(result.module.id.clone());
            ids.extend(result.callables.iter().map(|callable| callable.id.clone()));
        }
        ids
    }

    /// Resolve `specifier` as written in the module at `importer_path`
    /// against the loaded graph, first-hit in ADR probe order. The graph
    /// is expected to be loader-built (every existing candidate probed in
    /// order); a hand-assembled graph that simply omits an earlier
    /// existing candidate cannot be distinguished from a missing one.
    pub fn resolve_spec(&self, importer_path: &[u8], specifier: &str) -> SpecTarget {
        let importer_family = family_for_path(importer_path);
        if importer_family == GraphFamily::Python && python_specifier_too_long(specifier) {
            // Refuse a pathologically long specifier as unavailable (never
            // missing): uniqueness stays poisoned and the O(k^2)
            // intermediate/candidate paths are never built.
            return SpecTarget::Unavailable;
        }
        if importer_family == GraphFamily::Python
            && let Some(base) = python_base_components(importer_path, specifier)
        {
            // Intermediate shadowing: a proper prefix that resolves to a
            // plain module file (present in the graph) without a sibling
            // `__init__.py` is not a package, so the whole specifier
            // fails in CPython. First-hit unavailable, never fall-through.
            for end in 1..base.len() {
                let prefix = base[..end].join(&b'/');
                let mut init = prefix.clone();
                init.extend_from_slice(b"/__init__.py");
                let mut module_file = prefix;
                module_file.extend_from_slice(b".py");
                let init_present =
                    self.modules.contains_key(&init) || self.unavailable.contains(&init);
                let module_present = self.modules.contains_key(&module_file)
                    || self.unavailable.contains(&module_file);
                if module_present && !init_present {
                    return SpecTarget::Unavailable;
                }
            }
        }
        for candidate in specifier_candidates(importer_path, specifier) {
            if self.modules.contains_key(&candidate) {
                // Cross-family defense: a hand-seeded or changed-seed module
                // of the wrong family is a first-hit unavailable target,
                // never a callable source for this importer.
                if family_for_path(&candidate) != importer_family {
                    return SpecTarget::Unavailable;
                }
                return SpecTarget::Found(candidate);
            }
            if self.unavailable.contains(&candidate) {
                return SpecTarget::Unavailable;
            }
        }
        SpecTarget::Missing
    }

    /// Resolve one exported name in the module at `module_path`, following
    /// explicit exports first and star re-exports only when the name is
    /// not explicitly occupied (and never for `default`).
    pub fn resolve_export(&self, module_path: &[u8], exported_name: &str) -> ExportLookup {
        let mut active: BTreeSet<(Vec<u8>, String)> = BTreeSet::new();
        let mut steps: usize = 0;
        self.resolve_export_rec(module_path, exported_name, &mut active, &mut steps)
            .into()
    }

    /// Resolve a Python `from module import member` against the graph:
    /// attribute lookup in the target module (package `__init__` included),
    /// with the submodule terminal when the module spec itself is missing
    /// (namespace package) -- loading of the joined submodule file is the
    /// engine's combined-probe job; this lookup only reads the graph.
    pub fn resolve_python_import(
        &self,
        importer_path: &[u8],
        module_specifier: &str,
        member: &str,
    ) -> ExportLookup {
        let mut active: BTreeSet<(Vec<u8>, String)> = BTreeSet::new();
        let mut steps: usize = 0;
        self.resolve_python_import_rec(
            importer_path,
            module_specifier,
            member,
            &mut active,
            &mut steps,
        )
        .into()
    }

    /// Resolve a Python star import (`from module import *`) of `name` in
    /// the already-resolved target module: `__all__` gates when present,
    /// otherwise only public namespace-bound names are eligible.
    pub fn resolve_star_import(&self, module_path: &[u8], exported_name: &str) -> ExportLookup {
        if !is_python_module_path(module_path) {
            return self.resolve_export(module_path, exported_name);
        }
        let mut active: BTreeSet<(Vec<u8>, String)> = BTreeSet::new();
        let mut steps: usize = 0;
        self.python_star_in_target(module_path, exported_name, &mut active, &mut steps)
            .into()
    }

    fn resolve_export_rec(
        &self,
        module_path: &[u8],
        exported_name: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> InternalLookup {
        *steps += 1;
        if *steps > MAX_EXPORT_LOOKUP_STEPS {
            return InternalLookup::incomplete();
        }
        let key = (module_path.to_vec(), exported_name.to_owned());
        if !active.insert(key.clone()) {
            // A cyclic branch contributes nothing; sibling branches are
            // unaffected because the key is removed below on unwind.
            return InternalLookup::empty_complete(false);
        }
        let lookup = self.lookup_in_module(module_path, exported_name, active, steps);
        active.remove(&key);
        lookup
    }

    fn lookup_in_module(
        &self,
        module_path: &[u8],
        exported_name: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> InternalLookup {
        let Some(module) = self.modules.get(module_path) else {
            return InternalLookup::incomplete();
        };
        if is_python_module_path(module_path) {
            return self.lookup_python_in_module(module, module_path, exported_name, active, steps);
        }
        let explicitly_occupied = module
            .explicit_export_names
            .iter()
            .any(|name| name == exported_name)
            || module.exports.iter().any(|binding| {
                matches!(
                    binding,
                    ExportBinding::Local { exported_name: name, .. }
                        | ExportBinding::ReExport { exported_name: name, .. }
                    if name == exported_name
                )
            });
        if explicitly_occupied {
            let mut candidates: BTreeSet<NodeId> = BTreeSet::new();
            // An escaped re-export source for this very name was never
            // searchable: incomplete, never complete-empty.
            let mut complete = !module
                .unresolved_export_names
                .iter()
                .any(|name| name == exported_name);
            for binding in &module.exports {
                match binding {
                    ExportBinding::Local {
                        exported_name: name,
                        callable,
                    } if name == exported_name => {
                        candidates.insert(callable.clone());
                    }
                    ExportBinding::ReExport {
                        module: source,
                        exported_name: name,
                        source_name,
                    } if name == exported_name => match self.resolve_spec(module_path, source) {
                        SpecTarget::Found(target) => {
                            let found =
                                self.resolve_export_rec(&target, source_name, active, steps);
                            candidates.extend(found.candidates);
                            complete = complete && found.complete;
                        }
                        SpecTarget::Unavailable | SpecTarget::Missing => {
                            complete = false;
                        }
                    },
                    _ => {}
                }
            }
            let bound = explicitly_occupied || !candidates.is_empty();
            return InternalLookup {
                candidates,
                complete,
                bound,
                submodule: false,
            };
        }
        if exported_name == "default" {
            // `default` is never forwarded through a star re-export.
            return InternalLookup::empty_complete(false);
        }
        let mut candidates: BTreeSet<NodeId> = BTreeSet::new();
        let mut complete = true;
        for binding in &module.exports {
            if let ExportBinding::StarReExport { module: source } = binding {
                match self.resolve_spec(module_path, source) {
                    SpecTarget::Found(target) => {
                        let found = self.resolve_export_rec(&target, exported_name, active, steps);
                        candidates.extend(found.candidates);
                        complete = complete && found.complete;
                    }
                    SpecTarget::Unavailable | SpecTarget::Missing => {
                        complete = false;
                    }
                }
            }
        }
        if module.unresolved_star_export {
            // An escaped star source was never searched, so absence of a
            // candidate here does not prove the name is unexported.
            complete = false;
        }
        let bound = !candidates.is_empty();
        InternalLookup {
            candidates,
            complete,
            bound,
            submodule: false,
        }
    }

    fn resolve_python_import_rec(
        &self,
        importer_path: &[u8],
        module_specifier: &str,
        member: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> InternalLookup {
        match self.resolve_spec(importer_path, module_specifier) {
            SpecTarget::Found(target) => self.resolve_export_rec(&target, member, active, steps),
            SpecTarget::Unavailable => InternalLookup::incomplete(),
            SpecTarget::Missing => {
                // Namespace package (no `__init__.py`): the member itself
                // may be a submodule file. A module binding is never a
                // callable candidate, but it is bound in the namespace.
                let joined = join_python_specifier(module_specifier, member);
                match self.resolve_spec(importer_path, &joined) {
                    SpecTarget::Found(_) => InternalLookup {
                        candidates: BTreeSet::new(),
                        complete: true,
                        bound: true,
                        submodule: true,
                    },
                    SpecTarget::Unavailable => InternalLookup {
                        candidates: BTreeSet::new(),
                        complete: false,
                        bound: true,
                        submodule: true,
                    },
                    SpecTarget::Missing => InternalLookup::incomplete(),
                }
            }
        }
    }

    fn lookup_python_in_module(
        &self,
        module: &RevisionAnalysisResult,
        module_path: &[u8],
        exported_name: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> InternalLookup {
        let mut complete = !module
            .unresolved_export_names
            .iter()
            .any(|name| name == exported_name);
        let mut union: BTreeSet<NodeId> = BTreeSet::new();
        let mut current: Option<InternalLookup> = None;
        for binding in &module.exports {
            match binding {
                ExportBinding::Local {
                    exported_name: name,
                    callable,
                } if name == exported_name => {
                    union.insert(callable.clone());
                    current = Some(InternalLookup {
                        candidates: [callable.clone()].into_iter().collect(),
                        complete: true,
                        bound: true,
                        submodule: false,
                    });
                }
                ExportBinding::Opaque {
                    exported_name: name,
                } if name == exported_name => {
                    current = Some(InternalLookup::empty_complete(true));
                }
                ExportBinding::ReExport {
                    module: source,
                    exported_name: name,
                    source_name,
                } if name == exported_name => {
                    let found = self.resolve_python_import_rec(
                        module_path,
                        source,
                        source_name,
                        active,
                        steps,
                    );
                    union.extend(found.candidates.iter().cloned());
                    if found.complete && !found.bound {
                        // `from source import name` against a module that
                        // does not bind the name raises ImportError at
                        // runtime: this is not a complete binding. Recording
                        // it as the current binding would report the name as
                        // bound (masking an earlier star or local provider),
                        // so the lookup stays incomplete and unbound.
                        current = Some(found);
                        complete = false;
                    } else if found.complete {
                        current = Some(found);
                    } else {
                        complete = false;
                    }
                }
                ExportBinding::StarReExport { module: source } => {
                    let found =
                        self.python_star_member(module_path, source, exported_name, active, steps);
                    union.extend(found.candidates.iter().cloned());
                    if found.bound && found.complete {
                        current = Some(found);
                    } else if !found.complete {
                        complete = false;
                    }
                }
                ExportBinding::ConditionalStar { module: source } => {
                    // May or may not have executed: if it could bind this
                    // name, neither the earlier provider nor the star's
                    // candidate may be claimed -- poison completeness.
                    let found =
                        self.python_star_member(module_path, source, exported_name, active, steps);
                    union.extend(found.candidates.iter().cloned());
                    if found.bound {
                        current = None;
                        complete = false;
                    } else if !found.complete {
                        complete = false;
                    }
                }
                _ => {}
            }
        }
        if let Some(current) = current {
            let submodule = current.submodule;
            return InternalLookup {
                candidates: if complete { current.candidates } else { union },
                complete: complete && current.complete,
                // Propagate the last binding's own flag: a re-export to a
                // module that does not bind the name (ImportError at runtime)
                // must not report the name as bound.
                bound: current.bound,
                submodule,
            };
        }
        if is_package_init_path(module_path) {
            // `from pkg import member`: attribute lookup in `__init__`
            // found no binding, so the submodule terminal applies.
            let mut sub = self.python_submodule_lookup(module_path, exported_name);
            if !complete {
                sub.complete = false;
            }
            return sub;
        }
        InternalLookup {
            candidates: union,
            complete,
            bound: false,
            submodule: false,
        }
    }

    fn python_star_member(
        &self,
        importer_path: &[u8],
        source_specifier: &str,
        exported_name: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> InternalLookup {
        match self.resolve_spec(importer_path, source_specifier) {
            SpecTarget::Found(target) => {
                self.python_star_in_target(&target, exported_name, active, steps)
            }
            SpecTarget::Unavailable | SpecTarget::Missing => InternalLookup::incomplete(),
        }
    }

    fn python_star_in_target(
        &self,
        module_path: &[u8],
        exported_name: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> InternalLookup {
        let Some(module) = self.modules.get(module_path) else {
            return InternalLookup::incomplete();
        };
        if module.all_export_unresolved {
            return InternalLookup::incomplete();
        }
        let nested = self.resolve_export_rec(module_path, exported_name, active, steps);
        let eligible = match &module.all_export_names {
            Some(all) => all.iter().any(|name| name == exported_name),
            // No `__all__`: only public namespace bindings star-bind. A
            // submodule file that was never imported into the namespace
            // does not (CPython does not auto-import submodules on star).
            None => !exported_name.starts_with('_') && nested.bound && !nested.submodule,
        };
        if eligible {
            if !nested.bound {
                // Listed in `__all__` (or public) but not bound in the
                // namespace: the runtime star import would fail, so the
                // lookup is incomplete rather than complete-empty.
                return InternalLookup {
                    candidates: nested.candidates,
                    complete: false,
                    bound: false,
                    submodule: false,
                };
            }
            nested
        } else {
            // Not star-eligible, so the star binds nothing here -- but the
            // nested search may still be incomplete (an unsearchable source
            // behind the name). Returning complete-empty would let a caller
            // claim a local candidate the star could have rebound.
            InternalLookup {
                candidates: BTreeSet::new(),
                complete: nested.complete,
                bound: false,
                submodule: false,
            }
        }
    }

    fn python_submodule_lookup(&self, module_path: &[u8], member: &str) -> InternalLookup {
        if member.is_empty() || member.contains('.') || member.contains('/') {
            return InternalLookup::incomplete();
        }
        let mut parts: Vec<Vec<u8>> = module_path
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        parts.pop();
        parts.push(member.as_bytes().to_vec());
        let base = parts.join(&b'/');
        let mut init = base.clone();
        init.extend_from_slice(b"/__init__.py");
        let mut module_file = base;
        module_file.extend_from_slice(b".py");
        for candidate in [init, module_file] {
            if self.modules.contains_key(&candidate) {
                return InternalLookup {
                    candidates: BTreeSet::new(),
                    complete: true,
                    bound: true,
                    submodule: true,
                };
            }
            if self.unavailable.contains(&candidate) {
                return InternalLookup {
                    candidates: BTreeSet::new(),
                    complete: false,
                    bound: true,
                    submodule: true,
                };
            }
        }
        InternalLookup::incomplete()
    }
}

/// The ordered candidate paths for one module specifier as written in
/// `importer_path`, dispatched by the importer's family: TS/JS relative
/// specifiers use the ADR 0010 order below; Python dotted/relative
/// specifiers use package-first candidates (see
/// [`python_specifier_candidates`]). Pure and lexical: no filesystem is
/// consulted and no path is canonicalized through the host.
pub fn specifier_candidates(importer_path: &[u8], specifier: &str) -> Vec<Vec<u8>> {
    match family_for_path(importer_path) {
        GraphFamily::Python => python_specifier_candidates(importer_path, specifier),
        GraphFamily::TypeScript => ts_specifier_candidates(importer_path, specifier),
        GraphFamily::Other => Vec::new(),
    }
}

/// The resolved base path components of a Python dotted specifier as
/// written in `importer_path`, or `None` when the specifier is invalid,
/// escapes the top-level package, or (for a non-package importer) has no
/// package anchor. A root-level `__init__.py` importer yields an empty
/// base: its package directory is the repository root itself.
fn python_base_components(importer_path: &[u8], specifier: &str) -> Option<Vec<Vec<u8>>> {
    let level = specifier.bytes().take_while(|byte| *byte == b'.').count();
    let remainder = &specifier[level..];
    let segments: Vec<&str> = if remainder.is_empty() {
        Vec::new()
    } else {
        remainder.split('.').collect()
    };
    let valid_identifier = |segment: &str| {
        let mut chars = segment.chars();
        match chars.next() {
            Some(first) if first.is_alphabetic() || first == '_' => {
                chars.all(|ch| ch.is_alphanumeric() || ch == '_')
            }
            _ => false,
        }
    };
    if segments.iter().any(|segment| !valid_identifier(segment)) {
        return None;
    }
    let parts: Vec<&[u8]> = importer_path.split(|byte| *byte == b'/').collect();
    let dir_len = parts.len().saturating_sub(1);
    let mut base: Vec<Vec<u8>> = parts[..dir_len.min(parts.len())]
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| part.to_vec())
        .collect();
    if level > 1 {
        for _ in 1..level {
            base.pop()?;
        }
        if base.is_empty() {
            return None;
        }
    }
    if level == 1 && base.is_empty() && !is_package_init_path(importer_path) {
        return None;
    }
    if level == 0 {
        base.clear();
    }
    for segment in &segments {
        base.push(segment.as_bytes().to_vec());
    }
    if base.is_empty() && !(level == 1 && is_package_init_path(importer_path)) {
        return None;
    }
    Some(base)
}

/// The intermediate probe pairs for every proper prefix of the resolved
/// base: `(prefix/__init__.py, prefix.py)`. A prefix that is a package
/// (`__init__.py` present, loaded or unavailable) is not shadowed by a
/// sibling `prefix.py`; a prefix that is only a plain module file shadows
/// the whole dotted specifier (CPython: an intermediate segment that is not
/// a package makes the import fail). The engine probes these silently,
/// `__init__.py` first, so the graph can apply the rule.
pub(crate) fn python_intermediate_module_paths(
    importer_path: &[u8],
    specifier: &str,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    if python_specifier_too_long(specifier) {
        return Vec::new();
    }
    let Some(base) = python_base_components(importer_path, specifier) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for end in 1..base.len() {
        let mut init = base[..end].join(&b'/');
        init.extend_from_slice(b"/__init__.py");
        let mut module_file = base[..end].join(&b'/');
        module_file.extend_from_slice(b".py");
        out.push((init, module_file));
    }
    out
}

/// Python candidates for one dotted specifier (`pkg.mod`, `.mod`, `..pkg`,
/// `.`): package-first (`base/__init__.py`, then `base.py`), matching
/// CPython's precedence when both exist. Relative specifiers anchor at the
/// importer's package directory (an `__init__.py` importer's directory is
/// the package itself); a root-level non-package importer resolves
/// nowhere. Absolute specifiers anchor at the repository root only --
/// external modules simply probe missing there. `.pyi` stubs are never
/// probe targets: they carry no runtime callables.
pub(crate) fn python_specifier_candidates(importer_path: &[u8], specifier: &str) -> Vec<Vec<u8>> {
    if python_specifier_too_long(specifier) {
        return Vec::new();
    }
    let Some(base) = python_base_components(importer_path, specifier) else {
        return Vec::new();
    };
    let level = specifier.bytes().take_while(|byte| *byte == b'.').count();
    let segments_empty = specifier[level..].is_empty();
    let joined = base.join(&b'/');
    let mut init = joined.clone();
    if joined.is_empty() {
        init.extend_from_slice(b"__init__.py");
    } else {
        init.extend_from_slice(b"/__init__.py");
    }
    if segments_empty {
        // A dots-only specifier names the package itself: only its
        // `__init__.py` can be that module (a sibling `pkg.py` is a
        // different, top-level module).
        return vec![init];
    }
    let mut module_file = joined;
    module_file.extend_from_slice(b".py");
    vec![init, module_file]
}

/// The ordered TS/JS candidate paths for one relative specifier, or an
/// empty list when the specifier is bare, absolute, or escapes the
/// repository root. Probing order is the ADR 0010 order: the exact path,
/// each supported extension, then a directory `index` with each extension.
fn ts_specifier_candidates(importer_path: &[u8], specifier: &str) -> Vec<Vec<u8>> {
    if !(specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier == "."
        || specifier == "..")
    {
        return Vec::new();
    }
    // The importing file's directory components.
    let mut components: Vec<&[u8]> = Vec::new();
    let importer_parts: Vec<&[u8]> = importer_path.split(|byte| *byte == b'/').collect();
    // Drop the file name component (an empty path has none).
    let dir_len = importer_parts.len().saturating_sub(1);
    components.extend_from_slice(&importer_parts[..dir_len.min(importer_parts.len())]);
    // A trailing empty component from a leading slash cannot occur in
    // canonical Git paths, but stay defensive: empty components carry no
    // name and are skipped when folding.
    let mut folded: Vec<Vec<u8>> = components
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| part.to_vec())
        .collect();
    for component in specifier.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if folded.pop().is_none() {
                    // Escaping above the repository root: unresolved.
                    return Vec::new();
                }
            }
            name => folded.push(name.as_bytes().to_vec()),
        }
    }
    let base = folded.join(&b'/');
    let mut candidates: Vec<Vec<u8>> = Vec::with_capacity(1 + 2 * TS_JS_EXTENSIONS.len());
    // Exact bytes first.
    candidates.push(base.clone());
    let mut push_with_suffix = |suffix: &[u8]| {
        let mut candidate = base.clone();
        candidate.extend_from_slice(suffix);
        candidates.push(candidate);
    };
    for extension in TS_JS_EXTENSIONS {
        let mut suffix = Vec::with_capacity(extension.len() + 1);
        suffix.push(b'.');
        suffix.extend_from_slice(extension.as_bytes());
        push_with_suffix(&suffix);
    }
    for extension in TS_JS_EXTENSIONS {
        let mut suffix = Vec::with_capacity(extension.len() + 7);
        if !base.is_empty() {
            suffix.push(b'/');
        }
        suffix.extend_from_slice(b"index.");
        suffix.extend_from_slice(extension.as_bytes());
        push_with_suffix(&suffix);
    }
    candidates
}
