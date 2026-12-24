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
//!
//! Worktree reads are byte-safe: [`RepoContext::read_worktree_entry`] distinguishes
//! missing entries, exact file bytes, symlink target bytes, and a size-budget rejection
//! that never materializes more than `max_bytes` of file content, and it propagates I/O
//! errors instead of substituting other content.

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

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

pub mod diff;
pub mod local;
pub mod manifest;
pub mod ranges;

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
    /// A worktree path was absolute or contained a `..` component.
    InvalidPath {
        /// The offending path as supplied by the caller.
        path: String,
    },
    /// Distinct canonical paths collapse to the same lossy display label.
    AmbiguousDisplayPath {
        /// The lossy display label shared by the colliding paths.
        label: String,
        /// The distinct canonical path byte strings sharing `label`, sorted.
        paths: Vec<Vec<u8>>,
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
            Self::InvalidPath { path } => {
                write!(formatter, "invalid worktree-relative path: {path}")
            }
            Self::AmbiguousDisplayPath { label, paths } => write!(
                formatter,
                "distinct paths {paths:?} all collapse to the same display label {label:?}"
            ),
        }
    }
}

impl std::error::Error for GitError {}

/// The plan's worktree/diff size budget for a single worktree entry: 4 MB.
///
/// This budget is contract, not a tuning knob; see the repository invariants.
pub const MAX_WORKTREE_FILE_BYTES: usize = 4 * 1024 * 1024;

/// `O_NOFOLLOW` for `OpenOptionsExt::custom_flags`, per platform. Platforms
/// without a known value degrade to `0`, which keeps the pre-existing
/// behavior (the `symlink_metadata` pre-check still runs) instead of passing
/// an undefined flag to the kernel. `O_NOFOLLOW` only guards the final
/// path component, but that is exactly the race between our `symlink_metadata`
/// check and the open: an attacker who swaps in a symlink cannot redirect the
/// read to another file.
// Linux and Android: O_NOFOLLOW = 00400000 (octal) = 1 << 17.
// (1 << 18 is O_NOATIME, which does NOT refuse symlinks.)
#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NOFOLLOW: i32 = 0o400000;
// macOS and iOS (XNU): O_NOFOLLOW = 0x00000100.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const O_NOFOLLOW: i32 = 0x0000_0100;
// Every other Unix target: no known value, so no flag is added and the
// behavior matches the pre-O_NOFOLLOW code.
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))
))]
const O_NOFOLLOW: i32 = 0;

/// Open `absolute` for reading with `O_NOFOLLOW` on Unix: the final
/// component must be a regular file or opening fails, so a symlink swapped
/// in after the `symlink_metadata` check is rejected instead of followed.
/// Non-Unix platforms open without the flag (no symlink-open race there).
#[cfg(unix)]
fn open_readonly_nofollow(absolute: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options.custom_flags(O_NOFOLLOW);
    options.open(absolute)
}

/// Open `absolute` for reading; see the Unix variant for the contract.
#[cfg(not(unix))]
fn open_readonly_nofollow(absolute: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(absolute)
}

/// The byte-safe outcome of reading one worktree entry.
///
/// The entry's own metadata decides the variant: symlinks are never followed,
/// and file contents are returned as exact bytes with no lossy conversion, so
/// non-UTF-8 content stays byte-identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeContent {
    /// The path does not exist in the worktree.
    Missing,
    /// Exact bytes of a regular file; never lossy-converted.
    File(Vec<u8>),
    /// The symlink's own target bytes, matching Git's symlink blob
    /// representation; never the linked file's content.
    Symlink(Vec<u8>),
    /// The entry is a regular file whose length exceeded the budget. The size
    /// is checked on the opened handle and the read itself is capped at the
    /// budget plus one byte, so a file that grows mid-read still materializes
    /// at most `max_bytes`.
    TooLarge,
}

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

    /// Whether the worktree entry at `relative` is a directory (without
    /// following symlinks: a symlink to a directory is not a directory
    /// here). A missing entry is `false`. Path validation is the same as
    /// [`RepoContext::read_worktree_entry`]. Module-target probing uses
    /// this to distinguish a directory candidate (fall through to the
    /// next candidate) from a read failure (first-hit unavailable).
    pub fn worktree_is_directory(&self, relative: &Path) -> Result<bool, GitError> {
        let absolute = worktree_absolute_path(&self.path, relative)?;
        match std::fs::symlink_metadata(&absolute) {
            Ok(metadata) => Ok(metadata.is_dir()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(GitError::Io(format!(
                "stat {} failed: {error}",
                relative.display()
            ))),
        }
    }

    /// Read one worktree entry byte-safely, relative to the working-directory root.
    ///
    /// `relative` must be a worktree-relative path: absolute paths and paths
    /// containing a `..` component are rejected with
    /// [`GitError::InvalidPath`]. The entry is inspected with
    /// `symlink_metadata`, so symlinks are never followed. A regular file is
    /// read through a bounded handle opened for reading: the size is checked on
    /// the open handle (not just on the pre-open `symlink_metadata`, which could
    /// be stale) and the read itself is capped at `max_bytes` plus one, so a
    /// file that grows between the two observations can never materialize more
    /// than `max_bytes` (the extra byte only detects the growth). A file whose
    /// size exceeds the budget yields [`WorktreeContent::TooLarge`]. Read and
    /// stat failures propagate as [`GitError::Io`]; no other content (HEAD,
    /// index) is ever substituted. Nothing is cached between calls.
    pub fn read_worktree_entry(
        &self,
        relative: &Path,
        max_bytes: usize,
    ) -> Result<WorktreeContent, GitError> {
        let absolute = worktree_absolute_path(&self.path, relative)?;
        let metadata = match std::fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(WorktreeContent::Missing);
            }
            Err(error) => {
                return Err(GitError::Io(format!(
                    "stat {} failed: {error}",
                    relative.display()
                )));
            }
        };

        if metadata.is_file() {
            if metadata.len() > max_bytes as u64 {
                return Ok(WorktreeContent::TooLarge);
            }
            // O_NOFOLLOW on Unix: the pre-open stat cannot close the race
            // between the check and the open, so the kernel rejects a symlink
            // swapped in in between instead of following it.
            let file = open_readonly_nofollow(&absolute).map_err(|error| {
                GitError::Io(format!("open {} failed: {error}", relative.display()))
            })?;
            opened_file_content(file, relative, max_bytes)
        } else if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&absolute).map_err(|error| {
                GitError::Io(format!(
                    "read symlink target of {} failed: {error}",
                    relative.display()
                ))
            })?;
            Ok(WorktreeContent::Symlink(symlink_target_bytes(
                target.as_os_str(),
            )))
        } else {
            Err(GitError::Io(format!(
                "{} is not a file or symlink",
                relative.display()
            )))
        }
    }
}

/// Read at most `max_bytes` + 1 bytes from `reader`.
///
/// The extra byte exists so the caller can distinguish "exactly at budget"
/// from "over budget" without ever materializing more than one byte past the
/// limit, no matter how much data the reader actually holds.
fn read_capped(reader: impl std::io::Read, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Read an already-opened regular file within the byte budget.
///
/// The size is re-checked on the open handle (not just the pre-open
/// `symlink_metadata`, which could be stale) and the read itself is capped at
/// `max_bytes` plus one, so a file that grows between the two observations
/// still yields [`WorktreeContent::TooLarge`] instead of materializing more
/// than `max_bytes`. Extracted from [`RepoContext::read_worktree_entry`] so
/// the open-handle re-check is directly testable.
fn opened_file_content(
    file: std::fs::File,
    relative: &Path,
    max_bytes: usize,
) -> Result<WorktreeContent, GitError> {
    let open_metadata = file
        .metadata()
        .map_err(|error| GitError::Io(format!("stat {} failed: {error}", relative.display())))?;
    if open_metadata.len() > max_bytes as u64 {
        return Ok(WorktreeContent::TooLarge);
    }
    let bytes = read_capped(file, max_bytes)
        .map_err(|error| GitError::Io(format!("read {} failed: {error}", relative.display())))?;
    if bytes.len() > max_bytes {
        // The file grew between the open and the read; the cap held.
        return Ok(WorktreeContent::TooLarge);
    }
    Ok(WorktreeContent::File(bytes))
}

/// Validate a worktree-relative path and join it onto the worktree root.
///
/// Absolute paths, rooted paths, and paths containing a `..` component are
/// rejected with [`GitError::InvalidPath`]. Windows prefix-only paths such as
/// `C:foo` are neither absolute nor rooted, but `Path::join` replaces the
/// whole base with them, which would read outside the worktree; they are
/// rejected on Windows. Other platforms have no prefix component, and a colon
/// is legal in a Unix file name.
pub(crate) fn worktree_absolute_path(root: &Path, relative: &Path) -> Result<PathBuf, GitError> {
    #[cfg(windows)]
    let has_prefix = relative
        .components()
        .any(|component| matches!(component, Component::Prefix(_)));
    #[cfg(not(windows))]
    let has_prefix = false;

    if relative.is_absolute()
        || relative.has_root()
        || has_prefix
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(GitError::InvalidPath {
            path: relative.display().to_string(),
        });
    }
    Ok(root.join(relative))
}

/// Return a symlink target as raw bytes.
///
/// On Unix this is the exact byte sequence Git stores in a symlink blob. Other
/// platforms expose no byte-oriented `OsStr` in stable std: a UTF-8 target is
/// returned as its UTF-8 bytes (identical to Git's blob bytes for the targets
/// Git actually stores as UTF-8), and a non-UTF-8 target is encoded losslessly
/// as wide characters rather than lossily. Exact blob bytes on those platforms
/// require reading the tree/index entry instead of the worktree, which a later
/// slice implements.
#[cfg(unix)]
fn symlink_target_bytes(target: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    target.as_bytes().to_vec()
}

/// Return a symlink target as raw bytes; see the Unix variant for the contract.
#[cfg(not(unix))]
fn symlink_target_bytes(target: &std::ffi::OsStr) -> Vec<u8> {
    if let Some(text) = target.to_str() {
        return text.as_bytes().to_vec();
    }
    use std::os::windows::ffi::OsStrExt;
    target
        .encode_wide()
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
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

#[cfg(test)]
mod tests {
    use super::{WorktreeContent, read_capped};

    #[test]
    fn read_capped_never_reads_past_the_budget_plus_one() {
        let source = vec![b'x'; 1024];
        let bytes = read_capped(&source[..], 4).expect("read from memory");
        assert_eq!(
            bytes,
            vec![b'x'; 5],
            "the cap is max_bytes + 1, however much the reader holds"
        );
    }

    #[test]
    fn read_capped_returns_everything_below_the_budget() {
        let source = b"abc".to_vec();
        let bytes = read_capped(&source[..], 4).expect("read from memory");
        assert_eq!(bytes, b"abc");
    }

    #[test]
    fn read_capped_at_exactly_budget_reads_all_bytes() {
        let source = vec![b'y'; 4];
        let bytes = read_capped(&source[..], 4).expect("read from memory");
        assert_eq!(bytes, source);
    }

    #[test]
    fn the_open_handle_recheck_rejects_a_file_over_budget() {
        // The pre-open `symlink_metadata` check is bypassed by calling the
        // post-open helper directly, so the open-handle re-check is what
        // rejects an over-budget file (the growth-between-stat-and-open race).
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("big.txt");
        std::fs::write(&path, vec![b'x'; 100]).expect("write fixture");
        let file = std::fs::File::open(&path).expect("open fixture");
        let result = super::opened_file_content(file, &path, 10).expect("read");
        assert_eq!(result, WorktreeContent::TooLarge);
    }

    #[test]
    fn the_open_handle_reads_a_file_within_budget() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("small.txt");
        std::fs::write(&path, b"hello").expect("write fixture");
        let file = std::fs::File::open(&path).expect("open fixture");
        let result = super::opened_file_content(file, &path, 10).expect("read");
        assert_eq!(result, WorktreeContent::File(b"hello".to_vec()));
    }

    #[cfg(unix)]
    #[test]
    fn open_readonly_nofollow_refuses_a_symlink_and_reads_a_regular_file() {
        use super::open_readonly_nofollow;
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target.txt");
        std::fs::write(&target, b"payload").expect("write target");
        let link = temp.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        let mut file = open_readonly_nofollow(&target).expect("regular file opens");
        use std::io::Read as _;
        let mut buffer = Vec::new();
        file.read_to_end(&mut buffer).expect("read target");
        assert_eq!(buffer, b"payload");

        let error = open_readonly_nofollow(&link).expect_err("symlink must be refused");
        // The refusal is ELOOP at the OS level (open with O_NOFOLLOW on a
        // symlink never follows it). The matching `ErrorKind::FilesystemLoop`
        // is an unstable library feature, so assert only that the open failed
        // with an OS error rather than checking the (unstable) kind mapping.
        assert!(
            error.raw_os_error().is_some(),
            "the refusal must carry an OS error: {error:?}"
        );
    }
}
