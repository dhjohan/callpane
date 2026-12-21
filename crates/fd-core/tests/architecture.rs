//! Workspace architectural guardrails.
//!
//! These live in `fd-core` because `fd-core` is the dependency root of the
//! workspace: every other crate depends on it, so these tests always build and
//! always run. Each rule below encodes an error this project already made, or a
//! boundary that only review used to police; see `docs/guardrails.md`.
//!
//! Workspace membership and dependency edges come from `cargo metadata`, so a
//! new crate, a renamed dependency, or a target-specific path dependency cannot
//! enter the graph quietly. The source scans are textual heuristics and are
//! documented as such; they are not a Rust parser.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One workspace package discovered by Cargo, with the paths these rules scan.
#[derive(Debug, Clone)]
struct WorkspacePackage {
    /// Cargo package name (the resolved package, not a `package =` alias).
    name: String,
    /// The crate root compiled into production code.
    root: PathBuf,
    /// Directory containing production source, scanned for source rules.
    source_dir: PathBuf,
    /// Dependency names that resolve to workspace path dependencies.
    workspace_dependencies: Vec<String>,
}

/// `cargo metadata` shape used here: workspace membership and per-package
/// dependency edges. Registry metadata is not needed (`--no-deps`).
#[derive(Debug, serde::Deserialize)]
struct CargoMetadata {
    workspace_root: String,
    packages: Vec<MetadataPackage>,
}

#[derive(Debug, serde::Deserialize)]
struct MetadataPackage {
    name: String,
    manifest_path: String,
    #[serde(default)]
    dependencies: Vec<MetadataDependency>,
}

#[derive(Debug, serde::Deserialize)]
struct MetadataDependency {
    /// The resolved package name. An alias (`package = "fd-flow"`) appears here,
    /// not in `rename`.
    name: String,
    /// Dependency kind: normal, dev, or build. Parsed so the shape documents
    /// the graph even though every kind is treated as a workspace edge.
    #[serde(default)]
    #[allow(dead_code)]
    kind: Option<String>,
    /// Absolute path for a workspace path dependency; absent for registry deps.
    #[serde(default)]
    path: Option<String>,
    /// Present for renamed dependencies; ignored because `name` already carries
    /// the resolved package name.
    #[serde(default)]
    #[allow(dead_code)]
    rename: Option<String>,
}

/// Direct workspace dependencies each member may declare.
///
/// Every dependency kind counts (normal, dev, and build), including
/// target-specific ones, because all of them place crates on the build graph.
///
/// This is the dependency direction from AGENTS.md, checked by tooling:
///
/// ```text
/// bin/callpane -> fd-analysis                (manifest workflow)
/// bin/callpane -> fd-git                     (discovery, typed errors, DTOs)
/// bin/callpane -> fd-core
/// bin/callpane -> fd-ui -> fd-core
/// fd-ui -> fd-core only          (renders immutable snapshots; sends commands)
/// fd-git, fd-grammars -> fd-core
/// fd-flow -> { fd-core, fd-grammars }
/// fd-analysis -> { fd-core, fd-git, fd-flow }
/// fd-core: no workspace dependency
/// ```
///
/// `fd-flow` reads its compiled grammars through the `fd-grammars` registry,
/// which is why it is the one analysis crate with an edge past `fd-core`.
///
/// The binary may never depend on `fd-flow`: flow analysis is reached through
/// the engine, never as a second analysis path.
const ALLOWED_DEPENDENCIES: &[(&str, &[&str])] = &[
    ("fd-core", &[]),
    ("fd-git", &["fd-core"]),
    ("fd-flow", &["fd-core", "fd-grammars"]),
    ("fd-grammars", &["fd-core"]),
    ("fd-analysis", &["fd-core", "fd-git", "fd-flow"]),
    ("fd-ui", &["fd-core"]),
    ("callpane", &["fd-core", "fd-git", "fd-analysis", "fd-ui"]),
];

/// Production code that must never touch I/O, the environment, or an external
/// process, with what each member may not even name.
///
/// `fd-core` holds contracts only, so it may not name `gix::` or `tree_sitter`
/// either. `fd-flow` and `fd-grammars` are pure *syntax* tiers over supplied
/// bytes or registry lookups: parsing those bytes in-process with tree-sitter
/// is exactly what "pure" means here (no I/O, network, environment, or
/// external process), so only real I/O is forbidden there.
const NO_IO_MEMBERS: &[(&str, &[&str])] = &[
    (
        "fd-core",
        &[
            "std::fs",
            "std::io",
            "std::net",
            "std::process",
            "std::env",
            "Command::new",
            "gix::",
            "tree_sitter",
        ],
    ),
    (
        "fd-flow",
        &[
            "std::fs",
            "std::io",
            "std::net",
            "std::process",
            "std::env",
            "Command::new",
        ],
    ),
    (
        "fd-grammars",
        &[
            "std::fs",
            "std::io",
            "std::net",
            "std::process",
            "std::env",
            "Command::new",
        ],
    ),
];

/// Crates whose production code must never spawn an external process. Opening
/// an untrusted repository must not execute code (ADR 0001).
const NO_PROCESS_MEMBERS: &[&str] = &["fd-core", "fd-git", "fd-flow", "fd-grammars", "fd-analysis"];

/// Ban on hash collections in production code: every iteration order that
/// reaches output, layout, or statistics must be sorted.
const HASH_COLLECTIONS: &[&str] = &["HashMap", "HashSet"];

/// Repository restriction lints every production crate root must deny. They
/// turn "no panic, no unwrap, no silent discard in src/" from a review rule
/// into a build failure.
const REQUIRED_LINTS: &[&str] = &[
    "clippy::unwrap_used",
    "clippy::expect_used",
    "clippy::panic",
    "clippy::todo",
    "clippy::unimplemented",
    "clippy::dbg_macro",
    "clippy::let_underscore_untyped",
    "clippy::let_underscore_must_use",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("fd-core must live at <workspace>/crates/fd-core")
        .to_path_buf()
}

/// Run Cargo metadata for this workspace. Cargo is available under `cargo test`
/// and the command is read-only; the source scans below must not depend on the
/// current working directory or on a repository being present.
fn cargo_metadata() -> CargoMetadata {
    let output = Command::new(env!("CARGO"))
        .arg("metadata")
        .args([
            "--locked",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(workspace_root())
        .output()
        .unwrap_or_else(|error| panic!("run cargo metadata: {error}"));
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("parse cargo metadata output: {error}"))
}

/// The crate root compiled into production code: `src/lib.rs` for libraries,
/// `src/main.rs` for a binary.
fn crate_root(package_dir: &Path) -> PathBuf {
    let library = package_dir.join("src/lib.rs");
    let binary = package_dir.join("src/main.rs");
    if library.exists() {
        library
    } else if binary.exists() {
        binary
    } else {
        // Absence is a finding; `read_path` reports it with the exact path.
        binary
    }
}

/// Whether a dependency path points inside this workspace.
fn is_workspace_dependency(path: &str, metadata_root: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let dependency = Path::new(path);
    let root = Path::new(metadata_root);
    dependency.starts_with(root) || dependency.starts_with(workspace_root())
}

/// Every workspace package, discovered by Cargo and sorted for stable output.
fn workspace_packages(metadata: &CargoMetadata) -> Vec<WorkspacePackage> {
    let mut packages: Vec<WorkspacePackage> = metadata
        .packages
        .iter()
        .map(|package| {
            let manifest_path = PathBuf::from(package.manifest_path.as_str());
            let package_dir = manifest_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(workspace_root);
            WorkspacePackage {
                name: package.name.clone(),
                root: crate_root(&package_dir),
                source_dir: package_dir.join("src"),
                workspace_dependencies: package
                    .dependencies
                    .iter()
                    .filter(|dependency| {
                        dependency.path.as_deref().is_some_and(|path| {
                            is_workspace_dependency(path, &metadata.workspace_root)
                        })
                    })
                    .map(|dependency| dependency.name.clone())
                    .collect(),
            }
        })
        .collect();
    packages.sort_by(|left, right| left.name.cmp(&right.name));
    packages
}

/// Production code of every member that currently exists.
fn existing_members(metadata: &CargoMetadata) -> Vec<WorkspacePackage> {
    workspace_packages(metadata)
}

/// Read an already-resolved file path. A missing production file is itself a
/// finding, so the path is named in the failure.
fn read_path(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Strip `//` line comments and `/* ... */` block comments, so a rule about code
/// does not fire on documentation that merely names the forbidden symbol.
///
/// The scanner is textual, not a Rust parser: it does not understand string
/// literals. A forbidden symbol inside a string is still a finding, and `//`
/// inside a string can hide the rest of that line. The checks are therefore
/// simple heuristics, not proof.
fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("//") {
            let line_end = after.find('\n').unwrap_or(after.len());
            rest = &after[line_end..];
            out.push('\n');
        } else if let Some(after) = rest.strip_prefix("/*") {
            let end = after.find("*/").unwrap_or(after.len());
            rest = &after[end..];
        } else {
            let next_comment = [rest.find("//"), rest.find("/*")]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(rest.len());
            let (chunk, tail) = rest.split_at(next_comment);
            out.push_str(chunk);
            rest = tail;
        }
    }
    out
}

/// Every `.rs` file under a directory, recursively, in sorted order.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rust_files(dir, &mut files);
    files.sort();
    files
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn allowed_dependencies(package: &str) -> Option<&'static [&'static str]> {
    ALLOWED_DEPENDENCIES
        .iter()
        .find(|(name, _)| *name == package)
        .map(|(_, allowed)| *allowed)
}

#[test]
fn dependency_direction_matches_the_documented_graph() {
    let metadata = cargo_metadata();
    for package in existing_members(&metadata) {
        let allowed = allowed_dependencies(&package.name)
            .unwrap_or_else(|| panic!("{} is not in ALLOWED_DEPENDENCIES", package.name));
        for dependency in &package.workspace_dependencies {
            assert!(
                allowed.contains(&dependency.as_str()),
                "{} must not depend on {dependency}; the documented graph allows only {allowed:?}",
                package.name
            );
        }
    }

    // Every visible member must be known: a new crate enters the graph with an
    // explicit rule discovered by Cargo, not by default.
    for package in existing_members(&metadata) {
        assert!(
            allowed_dependencies(&package.name).is_some(),
            "{} exists but has no ALLOWED_DEPENDENCIES entry",
            package.name
        );
    }
}

#[test]
fn production_code_never_iterates_a_hash_collection() {
    let metadata = cargo_metadata();
    for package in existing_members(&metadata) {
        for file in rust_files(&package.source_dir) {
            let source = strip_comments(&read_path(&file));
            for collection in HASH_COLLECTIONS {
                assert!(
                    !source.contains(collection),
                    "{}: a hash collection in production code breaks deterministic output; \
                     use BTreeMap/BTreeSet ({} mentions {collection})",
                    package.name,
                    file.display()
                );
            }
        }
    }
}

#[test]
fn contract_crates_have_no_io_environment_or_external_process() {
    let metadata = cargo_metadata();
    for package in existing_members(&metadata) {
        let Some((_, forbidden)) = NO_IO_MEMBERS
            .iter()
            .find(|(package_name, _)| *package_name == package.name)
        else {
            continue;
        };
        for file in rust_files(&package.source_dir) {
            let source = strip_comments(&read_path(&file));
            for forbidden in *forbidden {
                assert!(
                    !source.contains(forbidden),
                    "{} keeps no I/O, environment, or external process but {} uses {forbidden}",
                    package.name,
                    file.display()
                );
            }
        }
    }
}

#[test]
fn analysis_code_never_spawns_an_external_process() {
    let metadata = cargo_metadata();
    for package in existing_members(&metadata) {
        if !NO_PROCESS_MEMBERS.contains(&package.name.as_str()) {
            continue;
        }
        for file in rust_files(&package.source_dir) {
            let source = strip_comments(&read_path(&file));
            for forbidden in ["std::process", "Command::new"] {
                assert!(
                    !source.contains(forbidden),
                    "{}: opening or analyzing a repository must not execute code; \
                     {} uses {forbidden}",
                    package.name,
                    file.display()
                );
            }
        }
    }
}

#[test]
fn every_production_crate_root_denies_the_repository_restriction_lints() {
    let metadata = cargo_metadata();
    for package in existing_members(&metadata) {
        let root = read_path(&package.root);
        for lint in REQUIRED_LINTS {
            assert!(
                root.contains(lint),
                "{} must deny {lint} in {} (production code may not panic, unwrap, \
                 or discard a result)",
                package.name,
                package.root.display()
            );
        }
    }
}

/// Lead bytes whose Windows-1252 rendering starts a double-encoded UTF-8
/// sequence. A correct file never contains them, because correct UTF-8 uses
/// multi-byte sequences, not the single-byte CP1252 renderings.
const MOJIBAKE_LEADS: &[char] = &['\u{00e2}', '\u{00c2}', '\u{00c3}'];

/// Continuation characters that Windows-1252 maps the 0x80..=0x9F range to.
/// They exist in a UTF-8 file only as the second character of a mojibake pair,
/// so any of them following a lead byte is double-encoded text.
const MOJIBAKE_CONTINUATIONS: &[char] = &[
    '\u{20ac}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{02c6}',
    '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{017d}', '\u{2018}', '\u{2019}', '\u{201c}',
    '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}',
    '\u{0153}', '\u{017e}', '\u{0178}',
];

/// Whether the text carries a CP1252 rendering of UTF-8 bytes: a lead byte
/// directly followed by a continuation character. Correct UTF-8 has no such
/// pair, so this is exact for the defect and blind to legitimate non-ASCII.
fn is_mojibake(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(mut previous) = chars.next() else {
        return false;
    };
    for current in chars {
        if MOJIBAKE_LEADS.contains(&previous) && MOJIBAKE_CONTINUATIONS.contains(&current) {
            return true;
        }
        previous = current;
    }
    false
}

#[test]
fn the_local_handoff_file_is_git_ignored() {
    // HANDOFF.md carries local handoff state (repo paths, PR numbers, session
    // notes) that must never reach public history. The `.gitignore` rule is the
    // only thing between it and a stray `git add -A`, and nothing else checks
    // that the rule survives. Ask Git itself whether the path is ignored, so
    // removing or weakening the rule (or adding a re-including negation) fails
    // the build instead of leaking local state. `git check-ignore` evaluates
    // the path against the ignore rules whether or not the file exists, so this
    // also holds in a checkout where the ignored file was never committed.
    let output = Command::new("git")
        .args(["check-ignore", "HANDOFF.md"])
        .current_dir(workspace_root())
        .output()
        .unwrap_or_else(|error| panic!("run git check-ignore: {error}"));
    assert!(
        output.status.success(),
        "HANDOFF.md is not git-ignored; local handoff state could reach public history"
    );
}

#[test]
fn the_local_plan_file_is_git_ignored() {
    // PLAN.md carries the local implementation plan (unreleased phase notes and
    // strategy). Like HANDOFF.md it must never reach public history; the
    // `.gitignore` rule is the only thing keeping a stray `git add -A` from
    // publishing it, so this test pins the rule the same way.
    let output = Command::new("git")
        .args(["check-ignore", "PLAN.md"])
        .current_dir(workspace_root())
        .output()
        .unwrap_or_else(|error| panic!("run git check-ignore: {error}"));
    assert!(
        output.status.success(),
        "PLAN.md is not git-ignored; local plan notes could reach public history"
    );
}

#[test]
fn rust_files_carry_no_double_encoded_utf8() {
    // A file written by a tool that encodes UTF-8 bytes as Windows-1252 comes
    // back as mojibake (an em-dash becomes "a-circumflex, euro, quote"), which
    // compiles, lints, and reads as garbage. Only a byte-level scan catches it,
    // so this rule is the guardrail. Correct non-ASCII (an em-dash, a union
    // sign) is legitimate and stays allowed: the detection needs the pair.
    let root = workspace_root();
    for directory in ["crates", "bin"] {
        for file in rust_files(&root.join(directory)) {
            let source = read_path(&file);
            assert!(
                !is_mojibake(&source),
                "{} carries double-encoded UTF-8 (mojibake): a UTF-8 sequence was \
                 written as Windows-1252. Write ASCII-only text; the repository \
                 permits deliberate non-ASCII, but never a mangled sequence.",
                file.display()
            );
        }
    }
}
