//! Git repository access with fail-closed repository-opening hygiene.
//!
//! Opening an untrusted repository must not execute repository-controlled commands.
//! Every repository is opened with [`gix::open::Options::isolated`], which permits
//! repository-local configuration only and denies environment configuration. Strict
//! configuration handling makes unreadable or malformed configuration an error.
//! Non-empty `filter.<name>.clean`, `smudge`, `process`, and `required` values are
//! rejected before a handle is returned, because those settings can select external
//! commands. Built-in text conversion settings such as `core.autocrlf` and `core.eol`
//! remain available.
//!
//! [`RepoContext`] deliberately stores paths only. A `gix::Repository` is thread-local
//! and not `Sync`, so each operation reopens a fresh handle instead of sharing or
//! caching one. Besides making the ownership boundary explicit, this ensures sequential
//! operations observe commits made between them.

#![deny(missing_docs)]

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

pub mod diff;

/// A typed failure while discovering, opening, or resolving a repository revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitError {
    /// Opening or reading repository data failed.
    Io(String),
    /// No repository was found at or above the starting directory.
    RepositoryNotFound {
        /// The directory from which discovery started.
        start: String,
    },
    /// Repository-local configuration declares one or more external filter drivers.
    UnsafeRepositoryConfig {
        /// Sorted, deduplicated full configuration key names.
        offending: Vec<String>,
    },
    /// The discovered repository has no working directory (bare repository).
    BareRepository,
    /// A revision could not be resolved to a commit.
    RevisionNotFound {
        /// The revision specification supplied by the caller.
        revspec: String,
        /// The revision parser, object lookup, or peeling failure.
        reason: String,
    },
    /// Another Git operation failed.
    Git {
        /// Diagnostic supplied by gix or by repository validation.
        source: String,
    },
}

impl fmt::Display for GitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "repository I/O failed: {message}"),
            Self::RepositoryNotFound { start } => {
                write!(formatter, "no Git repository found from {start}")
            }
            Self::UnsafeRepositoryConfig { offending } => write!(
                formatter,
                "unsafe external Git filter configuration: {}",
                offending.join(", ")
            ),
            Self::BareRepository => write!(formatter, "repository has no working directory"),
            Self::RevisionNotFound { revspec, reason } => {
                write!(formatter, "revision {revspec:?} did not resolve: {reason}")
            }
            Self::Git { source } => write!(formatter, "Git operation failed: {source}"),
        }
    }
}

impl std::error::Error for GitError {}

/// Paths identifying a repository, with no cached repository handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoContext {
    path: PathBuf,
    git_dir: PathBuf,
}

impl RepoContext {
    /// Discover a repository upward from `start` and validate its opening policy.
    ///
    /// The temporary discovery handle is dropped before this function returns.
    pub fn discover(start: &Path) -> Result<Self, GitError> {
        let repository = gix::discover_opts(
            start,
            gix::discover::upwards::Options::default(),
            open_options(),
        )
        .map_err(|error| {
            if error.is_not_found() {
                GitError::RepositoryNotFound {
                    start: start.display().to_string(),
                }
            } else {
                GitError::Git {
                    source: format!("{error:#}"),
                }
            }
        })?;
        enforce_filter_policy(&repository)?;
        let path = repository
            .workdir()
            .ok_or(GitError::BareRepository)?
            .to_path_buf();
        let git_dir = repository.git_dir().to_path_buf();
        Ok(Self { path, git_dir })
    }

    /// Return the working-directory root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the repository's Git directory.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Open a fresh, policy-checked repository handle.
    ///
    /// Configuration is restricted to repository-local sources. No handle or
    /// revision state is cached in this context.
    pub fn open(&self) -> Result<gix::Repository, GitError> {
        let repository = gix::open_opts(&self.path, open_options())
            .map_err(|error| GitError::Io(format!("{error:#}")))?;
        enforce_filter_policy(&repository)?;
        Ok(repository)
    }

    /// Resolve one revision specification and peel it to a commit object ID.
    ///
    /// Full object IDs, references, relative specifications, and annotated tags
    /// are accepted. Any parse, lookup, or peeling failure is a revision error.
    pub fn pinned_commit(&self, revspec: &str) -> Result<gix::ObjectId, GitError> {
        let repository = self.open()?;
        let resolve = || -> Result<gix::ObjectId, gix::Error> {
            let id = repository.rev_parse_single(revspec)?;
            let commit = id.object()?.peel_to_commit()?;
            Ok(commit.id)
        };
        resolve().map_err(|error| GitError::RevisionNotFound {
            revspec: revspec.to_owned(),
            reason: format!("{error:#}"),
        })
    }
}

fn open_options() -> gix::open::Options {
    gix::open::Options::isolated().strict_config(true)
}

fn enforce_filter_policy(repository: &gix::Repository) -> Result<(), GitError> {
    const DRIVER_KEYS: [&str; 4] = ["clean", "smudge", "process", "required"];

    let snapshot = repository.config_snapshot();
    let mut offending = BTreeSet::new();
    for section in snapshot.sections() {
        let header = section.header();
        let section_name: &[u8] = header.name().as_ref();
        if !section_name.eq_ignore_ascii_case(b"filter") {
            continue;
        }
        let Some(name) = header.subsection_name() else {
            continue;
        };
        let name = std::str::from_utf8(name.as_ref()).map_err(|error| GitError::Git {
            source: format!("filter name is not valid UTF-8: {error}"),
        })?;
        for key in DRIVER_KEYS {
            if section.values(key).iter().any(|value| !value.is_empty()) {
                offending.insert(format!("filter.{name}.{key}"));
            }
        }
    }

    if offending.is_empty() {
        Ok(())
    } else {
        Err(GitError::UnsafeRepositoryConfig {
            offending: offending.into_iter().collect(),
        })
    }
}
