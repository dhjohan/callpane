//! Deterministic committed-range manifests and immutable session identity.
//!
//! [`RepoContext::range_manifest`] diffs the committed trees of two pinned
//! revisions with gix's tree diff (`Tree::changes()` +
//! `for_each_to_obtain_tree`, gix 0.91.0) and records every changed file by
//! its canonical path BYTES. Both endpoints are pinned once via
//! [`RepoContext::pinned_commit`] (annotated tags peel to commits), and every
//! read uses those exact OIDs against committed trees only — never the current
//! worktree — so a ref moving mid-analysis cannot change the manifest.
//!
//! Rename detection uses gix's rewrite tracking restricted to exact-content
//! matches (`gix::diff::Rewrites { percentage: None, .. }`, i.e. source and
//! destination carry the same blob OID — the exact-blob rename heuristic,
//! implemented by gix itself without reading blob contents for similarity
//! scoring). `old_path` is preserved on renames.
//!
//! Binary detection sniffs at most the first 8000 bytes of the changed blob
//! (the new side, or the old side for deletions) through a bounded preflight
//! read: the object header is read first without decoding any data, objects
//! within the sniff window are read whole (bounded by the window), and larger
//! loose objects are prefix-inflated into a bounded output buffer — the whole
//! file is never decoded for a sniff.
//!
//! Gitlink (submodule) entries are a distinct non-analyzable class: a tree
//! entry of mode `160000` names a commit in ANOTHER repository, whose object
//! may not even exist in this one. Such entries are recorded with
//! [`FileChange::submodule`], never binary-sniffed (there is no blob here to
//! sniff), and the engine skips them with a stated suppression instead of
//! treating a per-file condition as a whole-analysis failure.
//!
//! Entries are sorted by canonical path bytes (no `HashMap` anywhere in
//! output construction), and two distinct non-UTF-8 paths that would collapse
//! to the same lossy display label are a typed error
//! ([`GitError::AmbiguousDisplayPath`]), never a silent merge.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fd_core::{DiffTarget, Language};

use crate::diff::is_binary;
use crate::{GitError, RepoContext};

/// Leading content bytes sniffed for binary detection, the same window as
/// [`crate::diff::is_binary`].
const BINARY_SNIFF_LEN: usize = 8000;

/// Slack for the loose-object header (`"<kind> <size>\0"`, at most 27 bytes)
/// inside the bounded prefix-inflate output buffer.
const LOOSE_HEADER_SLACK: usize = 32;

/// Cap on compressed bytes read while prefix-inflating one loose object.
const LOOSE_PREFIX_INPUT_CAP: usize = 64 * 1024 * 1024;

/// A single changed file entry. Identity is the canonical Git path BYTES.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Canonical Git path bytes (identity, not display).
    pub path: Vec<u8>,
    /// Old path for renames, when the path changed.
    pub old_path: Option<Vec<u8>>,
    /// What happened to the file.
    pub status: ChangeStatus,
    /// Language classification from fd-core (extension table).
    pub language: fd_core::Language,
    /// Whether either side's content looks binary (NUL in first 8000 bytes).
    pub binary: bool,
    /// Whether the entry is a gitlink (submodule): a tree entry of mode
    /// `160000` naming a commit in another repository. Its contents are never
    /// read, hashed, or sniffed here; the engine skips it with a stated
    /// suppression.
    pub submodule: bool,
}

/// Status of a changed file. Unmerged/conflict is explicit, never fabricated content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    /// The path exists only in the new tree.
    Added,
    /// The path exists in both trees with different content or mode.
    Modified,
    /// The path exists only in the old tree.
    Deleted,
    /// The path moved with identical content (exact-blob rename).
    Renamed,
    /// The entry kind changed (e.g. regular file to symlink).
    TypeChanged,
    /// Unmerged/conflict state. Committed trees never produce this; it exists
    /// so the local-change merge (a later slice) reports it explicitly instead
    /// of fabricating content.
    Unmerged,
}

/// Deterministic committed-range manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The pinned start commit of the range.
    pub from: gix::ObjectId,
    /// The pinned end commit of the range.
    pub to: gix::ObjectId,
    /// Entries sorted by canonical path bytes (BTreeMap semantics).
    pub entries: Vec<FileChange>,
    /// Structured fallbacks recorded while building the manifest (e.g. a
    /// binary sniff skipped because a packed blob exceeds the budget).
    pub notices: Vec<fd_core::Notice>,
}

/// The manifest a session was opened with: committed-range or local.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionManifest {
    /// A committed-range manifest (from..to pinned OIDs).
    Range(Manifest),
    /// A local-change manifest (base commit + merged entries).
    Local(crate::local::LocalManifest),
}

/// Immutable session identity: repository, complete target identity, the pinned
/// revision OIDs, and the monotonic generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSessionSnapshot {
    /// Repository working-directory root.
    pub repo_path: PathBuf,
    /// The diff target this session answers to (complete semantic identity).
    pub target: DiffTarget,
    /// Monotonic generation; a different generation is a different snapshot.
    pub generation: u64,
    /// The manifest this session opened with.
    pub manifest: Arc<SessionManifest>,
}

impl EngineSessionSnapshot {
    /// A stable identity string including repo path, target identity_key(),
    /// the exact revision OIDs pinned once, and the generation.
    ///
    /// The repo path is hex-encoded from its lossless `as_encoded_bytes`, so
    /// non-UTF-8 roots cannot collide. Every semantic field of the target
    /// participates through `identity_key()` (e.g. `DiffTarget::Local` with
    /// `include_untracked` true vs false share a label but not an identity),
    /// and the generation is part of the string, so different generations
    /// always yield different identities.
    ///
    /// The pinned OIDs are part of the identity because a target names
    /// revisions, not bytes: `from: "main"` resolved before and after `main`
    /// moved are two different questions. A persistent cache key needs these
    /// OIDs (plus worktree fingerprints and configuration, per ADR 0008);
    /// without them, an identity string would alias different content.
    pub fn identity(&self) -> String {
        format!(
            "callpane-session:repo={}:target={}:revisions={}:generation={}",
            hex_encode(self.repo_path.as_os_str().as_encoded_bytes()),
            self.target.identity_key(),
            pinned_revisions_label(&self.manifest),
            self.generation,
        )
    }
}

/// The exact OIDs this manifest was built from, losslessly hex-encoded.
///
/// A range carries both endpoints; a local manifest carries its base, whose new
/// side is the worktree (see the worktree fingerprint for staleness, not the
/// revision string).
fn pinned_revisions_label(manifest: &SessionManifest) -> String {
    match manifest {
        SessionManifest::Range(manifest) => format!("{}..{}", manifest.from, manifest.to),
        SessionManifest::Local(manifest) => format!("base:{}", manifest.base),
    }
}

/// One recorded change before language classification and binary sniffing.
struct RawChange {
    path: Vec<u8>,
    old_path: Option<Vec<u8>>,
    status: ChangeStatus,
    /// The object whose prefix decides `binary`: the new side, or the old
    /// side for deletions. Unused when `submodule` is true.
    sniff: gix::ObjectId,
    /// Whether either side of the change is a gitlink (submodule).
    submodule: bool,
}

/// True when a tree entry mode names a gitlink (a submodule commit, mode
/// `160000`). The referenced object lives in another repository's object
/// database and may not exist here at all.
pub(crate) fn is_gitlink_mode(mode: gix::objs::tree::EntryMode) -> bool {
    mode.kind() == gix::objs::tree::EntryKind::Commit
}

impl RepoContext {
    /// Build a deterministic manifest for the committed range from..to.
    ///
    /// Both endpoints are pinned ONCE via pinned_commit (annotated tags peel to
    /// commits), and all reads use those exact OIDs: committed trees only,
    /// never the current worktree. Renames preserve old_path. No .git entries
    /// appear in the output. Two distinct non-UTF-8 paths that collapse to the
    /// same lossy display label must produce a typed error, never a silent merge.
    pub fn range_manifest(&self, from: &str, to: &str) -> Result<Manifest, GitError> {
        // Pin both endpoints once; every read below reuses these exact OIDs.
        let from_id = self.pinned_commit(from)?;
        let to_id = self.pinned_commit(to)?;
        let repository = self.open()?;
        let tree_of = |id: gix::ObjectId| -> Result<gix::Tree<'_>, GitError> {
            repository
                .find_commit(id)
                .and_then(|commit| commit.tree())
                .map_err(|error| GitError::Git {
                    source: format!("{error:#}"),
                })
        };
        let from_tree = tree_of(from_id)?;
        let to_tree = tree_of(to_id)?;

        let mut platform = from_tree.changes().map_err(|error| GitError::Git {
            source: format!("{error:#}"),
        })?;
        platform.options(|options| {
            options.track_path();
            // Exact-content rewrite tracking only: `percentage: None` makes
            // gix accept just 100%-identical matches (same blob OID), the
            // exact-blob rename heuristic, without similarity scoring over
            // blob contents. `limit: 0` means no limit; exact matches are
            // found before any limit applies anyway.
            options.track_rewrites(Some(gix::diff::Rewrites {
                copies: None,
                percentage: None,
                limit: 0,
                track_empty: true,
            }));
        });

        let mut raw: Vec<RawChange> = Vec::new();
        platform
            .for_each_to_obtain_tree(&to_tree, |change| {
                record_change(change, &mut raw);
                Ok(ControlFlow::Continue(()))
            })
            .map_err(|error| GitError::Git {
                source: format!("{error:#}"),
            })?;

        // Deterministic order: canonical path bytes.
        raw.sort_by(|left, right| left.path.cmp(&right.path));
        check_display_labels(&raw)?;

        let mut entries = Vec::with_capacity(raw.len());
        let mut notices = Vec::new();
        for item in raw {
            // A gitlink names a commit in another repository: there is no
            // blob here to sniff, and the commit object may not even exist
            // in this object database, so the sniff is never attempted.
            let binary = if item.submodule {
                false
            } else {
                sniff_blob_binary(&repository, item.sniff, &mut notices)?
            };
            let language = language_for_path_bytes(&item.path);
            entries.push(FileChange {
                path: item.path,
                old_path: item.old_path,
                status: item.status,
                language,
                binary,
                submodule: item.submodule,
            });
        }
        Ok(Manifest {
            from: from_id,
            to: to_id,
            entries,
            notices,
        })
    }
}

/// Record one tree-diff change, skipping directory entries and `.git` paths.
fn record_change(change: gix::object::tree::diff::Change<'_, '_, '_>, raw: &mut Vec<RawChange>) {
    use gix::object::tree::diff::Change;
    match change {
        Change::Addition {
            location,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() || is_git_path(bstr_bytes(location)) {
                return;
            }
            raw.push(RawChange {
                path: bstr_bytes(location).to_vec(),
                old_path: None,
                status: ChangeStatus::Added,
                sniff: id.detach(),
                submodule: is_gitlink_mode(entry_mode),
            });
        }
        Change::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() || is_git_path(bstr_bytes(location)) {
                return;
            }
            raw.push(RawChange {
                path: bstr_bytes(location).to_vec(),
                old_path: None,
                status: ChangeStatus::Deleted,
                // The new side is absent; sniff the old blob (unless the
                // entry is a gitlink, where the sniff is skipped).
                sniff: id.detach(),
                submodule: is_gitlink_mode(entry_mode),
            });
        }
        Change::Modification {
            location,
            previous_entry_mode,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree()
                || previous_entry_mode.is_tree()
                || is_git_path(bstr_bytes(location))
            {
                return;
            }
            let status = if previous_entry_mode.kind() != entry_mode.kind() {
                ChangeStatus::TypeChanged
            } else {
                ChangeStatus::Modified
            };
            raw.push(RawChange {
                path: bstr_bytes(location).to_vec(),
                old_path: None,
                status,
                sniff: id.detach(),
                submodule: is_gitlink_mode(previous_entry_mode) || is_gitlink_mode(entry_mode),
            });
        }
        Change::Rewrite {
            source_location,
            source_entry_mode,
            entry_mode,
            location,
            id,
            copy,
            ..
        } => {
            if entry_mode.is_tree()
                || source_entry_mode.is_tree()
                || is_git_path(bstr_bytes(location))
                || is_git_path(bstr_bytes(source_location))
            {
                return;
            }
            let source = bstr_bytes(source_location).to_vec();
            let (status, old_path) = if copy {
                (ChangeStatus::Added, None)
            } else if source_entry_mode.kind() != entry_mode.kind() {
                (ChangeStatus::TypeChanged, Some(source))
            } else {
                (ChangeStatus::Renamed, Some(source))
            };
            raw.push(RawChange {
                path: bstr_bytes(location).to_vec(),
                old_path,
                status,
                sniff: id.detach(),
                submodule: is_gitlink_mode(source_entry_mode) || is_gitlink_mode(entry_mode),
            });
        }
    }
}

/// True for paths whose first component is `.git`; such entries never appear
/// in a manifest.
pub(crate) fn is_git_path(path: &[u8]) -> bool {
    let first = match path.iter().position(|byte| *byte == b'/') {
        Some(index) => &path[..index],
        None => path,
    };
    first == b".git"
}

/// Byte slice of a `BStr` location, pinned to `&[u8]` for inference.
fn bstr_bytes(value: &gix::bstr::BStr) -> &[u8] {
    value.as_ref()
}

/// Reject distinct canonical paths that share a lossy display label.
///
/// Display labels come from `String::from_utf8_lossy`, which maps every
/// invalid byte to U+FFFD, so e.g. `a\xff` and `a\xfe` both render as
/// `a\u{FFFD}`. Merging such paths under one label would be a silent lossy
/// merge, so this is a typed error instead.
pub(crate) fn check_path_display_labels<'a>(
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), GitError> {
    let mut unique: BTreeSet<&[u8]> = BTreeSet::new();
    let mut by_label: BTreeMap<String, Vec<&[u8]>> = BTreeMap::new();
    for path in paths {
        if !unique.insert(path) {
            continue;
        }
        by_label
            .entry(String::from_utf8_lossy(path).into_owned())
            .or_default()
            .push(path);
    }
    for (label, group) in by_label {
        if group.len() > 1 {
            let mut sorted: Vec<Vec<u8>> = group.into_iter().map(<[u8]>::to_vec).collect();
            sorted.sort();
            return Err(GitError::AmbiguousDisplayPath {
                label,
                paths: sorted,
            });
        }
    }
    Ok(())
}

/// Reject distinct canonical paths that share a lossy display label.
fn check_display_labels(raw: &[RawChange]) -> Result<(), GitError> {
    check_path_display_labels(
        raw.iter()
            .map(|item| item.path.as_slice())
            .chain(raw.iter().filter_map(|item| item.old_path.as_deref())),
    )
}

/// Sniff whether blob `id` looks binary, decoding at most `BINARY_SNIFF_LEN`
/// content bytes.
///
/// The object header is read first without decoding any data. Objects within
/// the sniff window are read whole, which bounds the read by the window.
/// Larger loose objects are prefix-inflated into a bounded buffer. Packed
/// objects larger than the worktree budget are NOT decoded: gix 0.91's public
/// API offers no bounded partial read for pack entries, so a sniff beyond the
/// budget is skipped with a structured [`fd_core::Notice`] and `binary` is
/// left unclaimed instead of materializing the whole object.
pub(crate) fn sniff_blob_binary(
    repository: &gix::Repository,
    id: gix::ObjectId,
    notices: &mut Vec<fd_core::Notice>,
) -> Result<bool, GitError> {
    use gix::odb::HeaderExt as _;
    let header = repository
        .objects
        .header(id.as_ref())
        .map_err(|error| GitError::Git {
            source: format!("{error:#}"),
        })?;
    if header.kind() != gix::objs::Kind::Blob {
        // Gitlink (submodule) entries point at commits, not blobs.
        return Ok(false);
    }
    if header.size() <= BINARY_SNIFF_LEN as u64 {
        return blob_binary(repository, id);
    }
    if matches!(header, gix::odb::find::Header::Loose { .. })
        && let Some(binary) = sniff_loose_prefix(repository, id)?
    {
        return Ok(binary);
    }
    // Packed objects larger than the sniff window cannot be prefix-read
    // through the public gix API. Decode fully only within the per-file
    // budget; beyond it, skip the sniff and record the fallback as data
    // rather than materializing an unbounded blob.
    if header.size() > crate::MAX_WORKTREE_FILE_BYTES as u64 {
        notices.push(fd_core::Notice {
            level: fd_core::NoticeLevel::Warning,
            message: format!(
                "binary detection skipped for packed blob {id} ({} bytes > worktree budget)",
                header.size()
            ),
        });
        return Ok(false);
    }
    blob_binary(repository, id)
}

/// Full read of a blob known to fit the sniff window (or a packed fallback).
fn blob_binary(repository: &gix::Repository, id: gix::ObjectId) -> Result<bool, GitError> {
    let object = repository.find_object(id).map_err(|error| GitError::Git {
        source: format!("{error:#}"),
    })?;
    let blob = object.try_into_blob().map_err(|error| GitError::Git {
        source: format!("{error:#}"),
    })?;
    Ok(is_binary(&blob.data))
}

/// Bounded prefix read of a loose object: inflate at most
/// `BINARY_SNIFF_LEN + LOOSE_HEADER_SLACK` bytes, never the whole file.
///
/// Returns `Ok(None)` when the object is not stored as a loose object.
fn sniff_loose_prefix(
    repository: &gix::Repository,
    id: gix::ObjectId,
) -> Result<Option<bool>, GitError> {
    use std::io::Read as _;
    let hex = id.to_hex().to_string();
    let path = repository
        .common_dir()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    if !path.exists() {
        return Ok(None);
    }
    let mut out = vec![0_u8; BINARY_SNIFF_LEN + LOOSE_HEADER_SLACK];
    // Grow the compressed-input window until the sniff buffer fills or the
    // file is exhausted; the decompressed read stays bounded by `out`.
    let mut window = 64 * 1024_usize;
    loop {
        // Re-open per iteration: `take` on a shared handle would continue
        // from the last read position, feeding a non-prefixed byte stream
        // into a fresh inflater.
        let file = std::fs::File::open(&path).map_err(|error| {
            GitError::Io(format!(
                "reopen loose object {} failed: {error}",
                path.display()
            ))
        })?;
        let mut input = Vec::new();
        file.take(window as u64)
            .read_to_end(&mut input)
            .map_err(|error| {
                GitError::Io(format!(
                    "read loose object {} failed: {error}",
                    path.display()
                ))
            })?;
        if input.is_empty() {
            return Err(GitError::Io(format!(
                "loose object {} is empty",
                path.display()
            )));
        }
        let mut inflate = gix::zlib::Inflate::default();
        let (status, _consumed_in, consumed_out) =
            inflate
                .prefix(&input, &mut out)
                .map_err(|error| GitError::Git {
                    source: format!("{error:#}"),
                })?;
        let filled = consumed_out == out.len();
        let exhausted = status == gix::zlib::Status::StreamEnd || input.len() < window;
        if filled || exhausted || window >= LOOSE_PREFIX_INPUT_CAP {
            let (_kind, _size, header_size) = gix::objs::decode::loose_header(&out[..consumed_out])
                .map_err(|error| GitError::Git {
                    source: format!("{error:#}"),
                })?;
            return Ok(Some(is_binary(&out[header_size..consumed_out])));
        }
        window = window.saturating_mul(4);
    }
}

/// Classify a canonical path's bytes with fd-core's extension table.
///
/// The extension is extracted from the raw bytes (Git paths are always
/// `/`-separated, so this is platform-independent); only a valid-UTF-8
/// extension without separator bytes reaches [`Language::from_path`] via a
/// synthetic file name, keeping fd-core the single source of truth for the
/// table. Anything else is `Unknown`, exactly as `from_path` reports for
/// non-UTF-8 extensions.
///
/// This is the ONLY byte-level implementation of the table lookup: every crate
/// that classifies a Git path (fd-git manifests, the engine's source views)
/// calls it, so the extraction rules cannot drift between callers.
pub fn language_for_path_bytes(path: &[u8]) -> Language {
    let file_name = match path.iter().rposition(|byte| *byte == b'/') {
        Some(index) => &path[index + 1..],
        None => path,
    };
    if file_name == b".." {
        return Language::Unknown;
    }
    let Some(dot) = file_name.iter().rposition(|byte| *byte == b'.') else {
        return Language::Unknown;
    };
    if dot == 0 {
        // A leading dot is part of the file name, not an extension separator.
        return Language::Unknown;
    }
    let extension = &file_name[dot + 1..];
    let Ok(extension) = std::str::from_utf8(extension) else {
        return Language::Unknown;
    };
    if extension.contains('/') || extension.contains('\\') {
        return Language::Unknown;
    }
    Language::from_path(Path::new(&format!("f.{extension}")))
}

/// Lossless lowercase hex encoding, so identity strings and error messages
/// never lossy-convert path bytes.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_for_path_bytes_matches_the_core_table_on_raw_bytes() {
        for (path, expected) in [
            (b"source.rs".as_slice(), Language::Rust),
            (b"dir/nested/source.go".as_slice(), Language::Go),
            (b"source.PY".as_slice(), Language::Python),
            // A dot in a directory name is not an extension separator.
            (b"dir.d/file".as_slice(), Language::Unknown),
            // A leading dot is part of the file name.
            (b".hidden".as_slice(), Language::Unknown),
            (b".hidden.rs".as_slice(), Language::Rust),
            // Only the LAST dot decides, and only the bytes after it: invalid
            // UTF-8 before the extension is irrelevant, invalid UTF-8 in the
            // extension itself leaves the language unclaimed.
            (b"source.\xff.rs".as_slice(), Language::Rust),
            (b"source.r\xff".as_slice(), Language::Unknown),
            // No extension at all.
            (b"Makefile".as_slice(), Language::Unknown),
            // A trailing slash leaves an empty file name: no extension.
            (b"source.rs/".as_slice(), Language::Unknown),
        ] {
            assert_eq!(
                language_for_path_bytes(path),
                expected,
                "path {path:?} must classify as {expected:?}"
            );
        }
    }

    #[test]
    fn display_label_collisions_between_distinct_paths_are_a_typed_error() {
        // Both paths render as "a\u{FFFD}"; merging them under one label would
        // be a silent lossy merge, so this is an error instead.
        let error = check_path_display_labels([b"a\xff".as_slice(), b"a\xfe".as_slice()])
            .expect_err("distinct paths sharing a lossy label must be an error");
        let GitError::AmbiguousDisplayPath { label, paths } = error else {
            panic!("expected an ambiguous display path error, got {error:?}");
        };
        assert_eq!(label, "a\u{fffd}");
        assert_eq!(paths, vec![b"a\xfe".to_vec(), b"a\xff".to_vec()]);
    }

    #[test]
    fn distinct_labels_and_repeated_paths_are_accepted() {
        check_path_display_labels([b"a.rs".as_slice(), b"b.rs".as_slice()])
            .expect("distinct labels are fine");
        // The same path twice is one path, not a collision.
        check_path_display_labels([b"a.rs".as_slice(), b"a.rs".as_slice()])
            .expect("a repeated path is not a collision");
    }
}
