//! Workspace architectural guardrails.
//!
//! These live in `fd-core` because `fd-core` is the dependency root of the
//! workspace: every other crate depends on it, so these tests always build and
//! always run. Each rule below encodes an error this project already made, or a
//! boundary that only review used to police; see `docs/guardrails.md`.
//!
//! The checks are source- and manifest-level on purpose: an architecture that
//! can only be checked by reading the code is an architecture that drifts.

use std::fs;
use std::path::{Path, PathBuf};

/// One workspace member and where its production code lives.
struct Member {
    /// Cargo package name.
    package: &'static str,
    /// `Cargo.toml`, relative to the workspace root.
    manifest: &'static str,
    /// Crate root compiled into production code, relative to the workspace root.
    root: &'static str,
    /// Directory of production code to scan.
    source_dir: &'static str,
}

const MEMBERS: &[Member] = &[
    Member {
        package: "fd-core",
        manifest: "crates/fd-core/Cargo.toml",
        root: "crates/fd-core/src/lib.rs",
        source_dir: "crates/fd-core/src",
    },
    Member {
        package: "fd-git",
        manifest: "crates/fd-git/Cargo.toml",
        root: "crates/fd-git/src/lib.rs",
        source_dir: "crates/fd-git/src",
    },
    Member {
        package: "fd-flow",
        manifest: "crates/fd-flow/Cargo.toml",
        root: "crates/fd-flow/src/lib.rs",
        source_dir: "crates/fd-flow/src",
    },
    Member {
        package: "fd-grammars",
        manifest: "crates/fd-grammars/Cargo.toml",
        root: "crates/fd-grammars/src/lib.rs",
        source_dir: "crates/fd-grammars/src",
    },
    Member {
        package: "fd-analysis",
        manifest: "crates/fd-analysis/Cargo.toml",
        root: "crates/fd-analysis/src/lib.rs",
        source_dir: "crates/fd-analysis/src",
    },
    Member {
        package: "fd-ui",
        manifest: "crates/fd-ui/Cargo.toml",
        root: "crates/fd-ui/src/lib.rs",
        source_dir: "crates/fd-ui/src",
    },
    Member {
        package: "callpane",
        manifest: "bin/callpane/Cargo.toml",
        root: "bin/callpane/src/main.rs",
        source_dir: "bin/callpane/src",
    },
];

/// Direct workspace dependencies each member may declare (production and dev).
///
/// This is the dependency direction from AGENTS.md, checked by tooling:
///
/// ```text
/// bin/callpane -> fd-analysis -> { fd-git, fd-flow }
/// bin/callpane -> fd-ui -> fd-core
/// fd-ui -> fd-core only
/// fd-git, fd-grammars -> fd-core
/// fd-flow -> { fd-core, fd-grammars }
/// fd-core: no workspace dependency
/// ```
///
/// `fd-flow` reads its compiled grammars through the `fd-grammars` registry,
/// which is why it is the one analysis crate with an edge past `fd-core`.
///
/// A member is checked against this table only while it exists, so future
/// crates are constrained the moment they appear.
const ALLOWED_DEPENDENCIES: &[(&str, &[&str])] = &[
    ("fd-core", &[]),
    ("fd-git", &["fd-core"]),
    ("fd-flow", &["fd-core", "fd-grammars"]),
    ("fd-grammars", &["fd-core"]),
    ("fd-analysis", &["fd-core", "fd-git", "fd-flow"]),
    ("fd-ui", &["fd-core"]),
    (
        "callpane",
        &["fd-core", "fd-git", "fd-analysis", "fd-flow", "fd-ui"],
    ),
];

/// Production code that must never touch I/O, the environment, or an external
/// process, with what each member may not even name.
///
/// `fd-core` holds contracts only, so it may not name `gix::` or `tree_sitter`
/// either. `fd-flow` is pure *syntax* analysis over supplied bytes: parsing
/// those bytes in-process with tree-sitter is exactly what "pure" means here
/// (no I/O, network, environment, or external process), so only real I/O is
/// forbidden there.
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
];

/// Crates whose production code must never spawn an external process. Opening
/// an untrusted repository must not execute code (ADR 0001).
const NO_PROCESS_MEMBERS: &[&str] = &["fd-core", "fd-git", "fd-flow", "fd-analysis"];

/// Ban on hash collections in production code: every iteration order that
/// reaches output, layout, or statistics must be sorted.
const HASH_COLLECTIONS: &[&str] = &["HashMap", "HashSet"];

/// Repository restriction lints every production crate root must deny. They
/// turn "no panic, no unwrap, no silent discard in src/" from a review rule
/// into a build failure.
const REQUIRED_LINTS: &[&str] = &["clippy::unwrap_used", "clippy::expect_used"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("fd-core must live at <workspace>/crates/fd-core")
        .to_path_buf()
}

/// Production code of every member that currently exists.
fn existing_members() -> Vec<&'static Member> {
    MEMBERS
        .iter()
        .filter(|member| workspace_root().join(member.manifest).exists())
        .collect()
}

/// Read a file, or panic with the path (a missing production file is itself a
/// finding). Absolute paths are used as given.
fn read(relative: &str) -> String {
    let path = workspace_root().join(relative);
    let bytes = fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Read an already-resolved file path.
fn read_path(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Strip `//` line comments and `/* ... */` block comments, so a rule about code
/// does not fire on documentation that merely names the forbidden symbol.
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
fn rust_files(relative_dir: &str) -> Vec<PathBuf> {
    let root = workspace_root().join(relative_dir);
    let mut files = Vec::new();
    collect_rust_files(&root, &mut files);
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

/// Direct workspace (path) dependencies declared by a manifest, from both
/// `[dependencies]` and `[dev-dependencies]`.
///
/// Only path dependencies count as workspace edges: a versioned registry
/// dependency (`tree-sitter = "=0.27.2"`, `[dependencies.foo] version = ...`)
/// is external, even when its name looks like a crate of ours.
fn declared_dependencies(manifest: &str) -> Vec<String> {
    let source = read(manifest);
    let mut section = String::new();
    // Set while inside `[dependencies.<name>]`, when that table declares a path.
    let mut table: Option<(String, bool)> = None;
    let mut dependencies = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(header) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if let Some((name, has_path)) = table.take()
                && has_path
            {
                dependencies.push(name);
            }
            section = header.trim().to_owned();
            table = section
                .strip_prefix("dependencies.")
                .or_else(|| section.strip_prefix("dev-dependencies."))
                .filter(|name| !name.is_empty())
                .map(|name| (name.to_owned(), false));
            continue;
        }
        if let Some((_, has_path)) = table.as_mut() {
            *has_path |= trimmed.contains("path =");
            continue;
        }
        if section != "dependencies" && section != "dev-dependencies" {
            continue;
        }
        // `name = { path = "../crate", ... }`: a workspace edge is a path
        // dependency, never a versioned registry one.
        if !trimmed.contains("path =") {
            continue;
        }
        if let Some(name) = trimmed.split('=').next() {
            let name = name.trim().to_owned();
            if !name.is_empty() {
                dependencies.push(name);
            }
        }
    }
    if let Some((name, has_path)) = table
        && has_path
    {
        dependencies.push(name);
    }
    dependencies.sort();
    dependencies.dedup();
    dependencies
}

fn allowed_dependencies(package: &str) -> Option<&'static [&'static str]> {
    ALLOWED_DEPENDENCIES
        .iter()
        .find(|(name, _)| *name == package)
        .map(|(_, allowed)| *allowed)
}

#[test]
fn dependency_direction_matches_the_documented_graph() {
    for member in existing_members() {
        let allowed = allowed_dependencies(member.package)
            .unwrap_or_else(|| panic!("{} is not in ALLOWED_DEPENDENCIES", member.package));
        for dependency in declared_dependencies(member.manifest) {
            assert!(
                allowed.contains(&dependency.as_str()),
                "{} must not depend on {dependency}; the documented graph allows only {allowed:?}",
                member.package
            );
        }
    }

    // Every visible member must be known: a new crate enters the graph with an
    // explicit rule, not by default.
    for member in MEMBERS {
        let manifest = workspace_root().join(member.manifest);
        if manifest.exists() {
            assert!(
                allowed_dependencies(member.package).is_some(),
                "{} exists but has no ALLOWED_DEPENDENCIES entry",
                member.package
            );
        }
    }
}

#[test]
fn production_code_never_iterates_a_hash_collection() {
    for member in existing_members() {
        for file in rust_files(member.source_dir) {
            let source = strip_comments(&read_path(&file));
            for collection in HASH_COLLECTIONS {
                assert!(
                    !source.contains(collection),
                    "{}: a hash collection in production code breaks deterministic output; \
                     use BTreeMap/BTreeSet ({} mentions {collection})",
                    member.package,
                    file.display()
                );
            }
        }
    }
}

#[test]
fn contract_crates_have_no_io_environment_or_external_process() {
    for member in existing_members() {
        let Some((_, forbidden)) = NO_IO_MEMBERS
            .iter()
            .find(|(package, _)| *package == member.package)
        else {
            continue;
        };
        for file in rust_files(member.source_dir) {
            let source = strip_comments(&read_path(&file));
            for forbidden in *forbidden {
                assert!(
                    !source.contains(forbidden),
                    "{} keeps no I/O, environment, or external process but {} uses {forbidden}",
                    member.package,
                    file.display()
                );
            }
        }
    }
}

#[test]
fn analysis_code_never_spawns_an_external_process() {
    for member in existing_members() {
        if !NO_PROCESS_MEMBERS.contains(&member.package) {
            continue;
        }
        for file in rust_files(member.source_dir) {
            let source = strip_comments(&read_path(&file));
            for forbidden in ["std::process", "Command::new"] {
                assert!(
                    !source.contains(forbidden),
                    "{}: opening or analyzing a repository must not execute code; \
                     {} uses {forbidden}",
                    member.package,
                    file.display()
                );
            }
        }
    }
}

#[test]
fn every_production_crate_root_denies_the_repository_restriction_lints() {
    for member in existing_members() {
        let root = read(member.root);
        for lint in REQUIRED_LINTS {
            assert!(
                root.contains(lint),
                "{} must deny {lint} in {} (production code may not panic, unwrap, \
                 or discard a result)",
                member.package,
                member.root
            );
        }
    }
}
