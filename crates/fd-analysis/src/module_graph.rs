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

/// The work bound for one export-lookup query. Exceeding it makes the
/// lookup incomplete (the resolver then refuses to claim uniqueness)
/// rather than silently returning a partial candidate set.
const MAX_EXPORT_LOOKUP_STEPS: usize = 1024;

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
        for candidate in specifier_candidates(importer_path, specifier) {
            if self.modules.contains_key(&candidate) {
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
    }

    fn resolve_export_rec(
        &self,
        module_path: &[u8],
        exported_name: &str,
        active: &mut BTreeSet<(Vec<u8>, String)>,
        steps: &mut usize,
    ) -> ExportLookup {
        *steps += 1;
        if *steps > MAX_EXPORT_LOOKUP_STEPS {
            return ExportLookup {
                candidates: BTreeSet::new(),
                complete: false,
            };
        }
        let key = (module_path.to_vec(), exported_name.to_owned());
        if !active.insert(key.clone()) {
            // A cyclic branch contributes nothing; sibling branches are
            // unaffected because the key is removed below on unwind.
            return ExportLookup {
                candidates: BTreeSet::new(),
                complete: true,
            };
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
    ) -> ExportLookup {
        let Some(module) = self.modules.get(module_path) else {
            return ExportLookup {
                candidates: BTreeSet::new(),
                complete: false,
            };
        };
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
            return ExportLookup {
                candidates,
                complete,
            };
        }
        if exported_name == "default" {
            // `default` is never forwarded through a star re-export.
            return ExportLookup {
                candidates: BTreeSet::new(),
                complete: true,
            };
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
        ExportLookup {
            candidates,
            complete,
        }
    }
}

/// The ordered candidate paths for one relative specifier, or an empty
/// list when the specifier is bare, absolute, or escapes the repository
/// root. Probing order is the ADR 0010 order: the exact path, each
/// supported extension, then a directory `index` with each extension.
/// Pure and lexical: no filesystem is consulted and no path is
/// canonicalized through the host. `importer_path` is the canonical Git
/// path bytes of the importing file.
pub fn specifier_candidates(importer_path: &[u8], specifier: &str) -> Vec<Vec<u8>> {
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
