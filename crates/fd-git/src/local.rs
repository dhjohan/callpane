//! The LOCAL-change manifest: HEAD-to-index, index-to-worktree, and untracked
//! sources merged into ONE logical manifest keyed by canonical path bytes.
//!
//! [`RepoContext::local_manifest`] builds its maps WITHOUT writing any Git
//! objects (no index-to-tree write): the pinned base commit's committed tree
//! is flattened recursively from `Tree::decode()` entries, index entries are
//! grouped by path with their conflict stages (`gix::index::Entry::stage_raw`),
//! and — when requested — untracked-but-not-ignored worktree files come from a
//! gix directory walk (`Repository::dirwalk`, which honors `.gitignore`).
//! Worktree file content is hashed in memory as a blob OID with
//! `gix::objs::compute_hash`, so content identity is compared by OID without
//! persisting anything.
//!
//! Merge semantics: each canonical path yields at most one entry whose
//! `staged_status` (HEAD vs index) and `worktree_status` (index vs worktree)
//! are set independently, while `status` is the EFFECTIVE worktree-vs-HEAD
//! comparison. Identical worktree and HEAD content/mode produces no entry at
//! all, and a staged addition later deleted from the worktree is NOT
//! resurrected from the index blob (HEAD absent + worktree absent => no
//! entry). Index entries with stage != 0 are conflicts: they report
//! [`ChangeStatus::Unmerged`] with no fabricated content.
//!
//! Rename detection is the exact-blob rule: an entry whose worktree blob OID
//! also exists in the HEAD tree at path A, where A is absent from the worktree
//! and the new path B is absent from HEAD, is reported as `Renamed` with
//! `old_path = A` (the smallest such A in path-byte order wins). The rename
//! merge keeps the new path's per-side statuses and drops the old path's own
//! entry.
//!
//! Binary detection sniffs at most the first 8000 bytes: of the worktree file
//! when present (files beyond the worktree budget are prefix-read for the
//! sniff only, with a structured notice, and their content hash is left
//! unknown), else of the HEAD blob through the same bounded preflight read as
//! the committed-range manifest.
//!
//! Entries are sorted by canonical path bytes (BTreeMap construction, no
//! HashMap anywhere in output construction), and two distinct non-UTF-8 paths
//! that would collapse to the same lossy display label are a typed error
//! ([`GitError::AmbiguousDisplayPath`]), never a silent merge.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use fd_core::{Notice, NoticeLevel};

use crate::diff::is_binary;
use crate::manifest::{
    ChangeStatus, check_path_display_labels, is_git_path, language_for_path_bytes,
    sniff_blob_binary,
};
use crate::{GitError, RepoContext, WorktreeContent, worktree_absolute_path};

/// Leading content bytes sniffed for binary detection, the same window as
/// [`crate::diff::is_binary`].
const BINARY_SNIFF_LEN: usize = 8000;

/// Recursion guard while flattening the base commit's tree (the plan's
/// recursion-depth budget).
const MAX_TREE_DEPTH: usize = 2048;

/// One entry of the local-change manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFileChange {
    /// Canonical Git path bytes (identity, not display).
    pub path: Vec<u8>,
    /// Old path for renames, when the path changed.
    pub old_path: Option<Vec<u8>>,
    /// What the HEAD-to-index comparison says (staged change), if any.
    pub staged_status: Option<crate::manifest::ChangeStatus>,
    /// What the index-to-worktree comparison says, if any.
    pub worktree_status: Option<crate::manifest::ChangeStatus>,
    /// The effective combined status of this file in the local diff.
    pub status: crate::manifest::ChangeStatus,
    /// Language classification from fd-core's extension table.
    pub language: fd_core::Language,
    /// Whether either side's content looks binary (bounded sniff).
    pub binary: bool,
    /// The worktree fingerprint captured at manifest-build time.
    pub fingerprint: crate::ranges::WorktreeFingerprint,
}

/// A local manifest: base commit + merged entries + structured notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalManifest {
    /// The pinned base commit (HEAD or an explicitly resolved base).
    pub base: gix::ObjectId,
    /// Merged entries sorted by canonical path bytes.
    pub entries: Vec<LocalFileChange>,
    /// Structured fallbacks recorded while building (limitations in data, not logs).
    pub notices: Vec<fd_core::Notice>,
}

/// One entry of the pinned base commit's flattened tree.
struct HeadEntry {
    mode: gix::objs::tree::EntryMode,
    id: gix::ObjectId,
}

/// One index entry, i.e. one stage of one path.
struct IndexEntry {
    stage_raw: u32,
    mode: gix::index::entry::Mode,
    id: gix::ObjectId,
}

/// The worktree side of one path.
enum WorktreeState {
    /// The path does not exist as a file or symlink in the worktree.
    Absent,
    /// The path exists; `blob` is its in-memory blob OID (`None` when the file
    /// exceeded the budget and only `sniff` could be read), and `sniff` holds
    /// the bytes binary detection may look at (at most the whole bounded read,
    /// which `is_binary` itself limits to the first 8000 bytes).
    Present {
        mode: gix::objs::tree::EntryMode,
        blob: Option<gix::ObjectId>,
        sniff: Vec<u8>,
    },
}

/// One side of a comparison: the entry-mode kind plus the blob OID (`None`
/// means the content is unknown, e.g. an oversized worktree file). The whole
/// pair is `None` when the side is absent.
type Side = Option<(gix::objs::tree::EntryKind, Option<gix::ObjectId>)>;

impl RepoContext {
    /// Build the local manifest for the working tree against a base commit.
    ///
    /// `base_commit`: `None` means HEAD; an explicit value is resolved via
    /// [`RepoContext::pinned_commit`] (annotated tags peel to commits) and any
    /// failure is a typed [`GitError::RevisionNotFound`] — never a silent
    /// assumption of HEAD. `include_untracked` adds untracked-but-not-ignored
    /// files. No Git objects are written during the analysis.
    pub fn local_manifest(
        &self,
        base_commit: Option<&str>,
        include_untracked: bool,
    ) -> Result<LocalManifest, GitError> {
        // Pin the base once; every read below reuses this exact OID.
        let base = match base_commit {
            Some(revspec) => self.pinned_commit(revspec)?,
            None => self.pinned_commit("HEAD")?,
        };
        let repository = self.open()?;

        // The base commit's committed tree, flattened to canonical path bytes.
        let mut head_map: BTreeMap<Vec<u8>, HeadEntry> = BTreeMap::new();
        {
            let commit = repository
                .find_commit(base)
                .map_err(|error| GitError::Git {
                    source: format!("{error:#}"),
                })?;
            let tree = commit.tree().map_err(|error| GitError::Git {
                source: format!("{error:#}"),
            })?;
            flatten_tree(&repository, &tree, &mut Vec::new(), 0, &mut head_map)?;
        }

        // Index entries grouped by path, conflict stages preserved. No
        // index-to-tree write happens anywhere: the index is only read.
        let index = repository.index_or_empty().map_err(|error| GitError::Git {
            source: format!("{error:#}"),
        })?;
        let state: &gix::index::State = &index;
        let mut index_map: BTreeMap<Vec<u8>, Vec<IndexEntry>> = BTreeMap::new();
        for entry in state.entries() {
            let path: &[u8] = entry.path(state).as_ref();
            index_map
                .entry(path.to_vec())
                .or_default()
                .push(IndexEntry {
                    stage_raw: entry.stage_raw(),
                    mode: entry.mode,
                    id: entry.id,
                });
        }

        // Untracked-but-not-ignored worktree files (gitignore respected by the
        // walk itself).
        let untracked = if include_untracked {
            untracked_paths(&repository, state)?
        } else {
            BTreeSet::new()
        };

        // One pass over the union of all path sources, in path-byte order.
        let mut paths: BTreeSet<Vec<u8>> = BTreeSet::new();
        paths.extend(head_map.keys().cloned());
        paths.extend(index_map.keys().cloned());
        paths.extend(untracked);

        let mut notices: Vec<Notice> = Vec::new();
        let mut entries: BTreeMap<Vec<u8>, LocalFileChange> = BTreeMap::new();
        let mut worktree_blobs: BTreeMap<Vec<u8>, Option<gix::ObjectId>> = BTreeMap::new();
        for path in paths {
            let head = head_map.get(&path);
            let index_entries = index_map.get(&path);
            let conflict =
                index_entries.is_some_and(|list| list.iter().any(|entry| entry.stage_raw != 0));
            let stage0 =
                index_entries.and_then(|list| list.iter().find(|entry| entry.stage_raw == 0));
            let relative =
                gix::path::from_byte_slice(&path).map_err(|error| GitError::Git {
                    source: format!(
                        "canonical path is not representable as a worktree path on this platform: {error:#}"
                    ),
                })?;
            let worktree = self.inspect_worktree(&repository, relative, &mut notices)?;

            let head_side: Side = head.map(|head| (head.mode.kind(), Some(head.id)));
            let index_side: Side = stage0.map(|entry| {
                // An index mode that maps to no tree mode (sparse-checkout
                // directory) can never match a worktree file kind.
                let kind = entry
                    .mode
                    .to_tree_entry_mode()
                    .map_or(gix::objs::tree::EntryKind::Tree, |mode| mode.kind());
                (kind, Some(entry.id))
            });
            let (worktree_side, worktree_blob): (Side, Option<gix::ObjectId>) = match &worktree {
                WorktreeState::Absent => (None, None),
                WorktreeState::Present { mode, blob, .. } => (Some((mode.kind(), *blob)), *blob),
            };

            // The effective status is worktree content vs HEAD content. HEAD
            // absent + worktree absent (e.g. a staged addition later deleted
            // from the worktree) is not a local change: no entry, the index
            // blob is never resurrected. Identical content/mode is no entry
            // either.
            let status = if conflict {
                Some(ChangeStatus::Unmerged)
            } else {
                compare(head_side, worktree_side)
            };
            let Some(status) = status else {
                continue;
            };
            let staged_status = if conflict {
                Some(ChangeStatus::Unmerged)
            } else {
                compare(head_side, index_side)
            };
            let worktree_status = if conflict {
                Some(ChangeStatus::Unmerged)
            } else {
                compare(index_side, worktree_side)
            };

            let binary = match &worktree {
                WorktreeState::Present { sniff, .. } => is_binary(sniff),
                WorktreeState::Absent => match head {
                    Some(head) => sniff_blob_binary(&repository, head.id, &mut notices)?,
                    None => false,
                },
            };
            let language = language_for_path_bytes(&path);
            let fingerprint = self.fingerprint(relative)?;
            worktree_blobs.insert(path.clone(), worktree_blob);
            entries.insert(
                path.clone(),
                LocalFileChange {
                    path,
                    old_path: None,
                    staged_status,
                    worktree_status,
                    status,
                    language,
                    binary,
                    fingerprint,
                },
            );
        }

        // Exact-blob rename merge: an Added entry B whose worktree blob OID
        // exists in the HEAD tree at path A — with A absent from the worktree
        // (a Deleted entry) and B absent from HEAD — becomes Renamed with
        // old_path = A. The smallest such A in path-byte order wins; the new
        // path's per-side statuses are kept and the old path's entry is
        // dropped.
        let mut renames: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (path, entry) in &entries {
            if entry.status != ChangeStatus::Added {
                continue;
            }
            let Some(blob) = worktree_blobs.get(path).copied().flatten() else {
                continue;
            };
            let Some((old_path, _)) = entries.iter().find(|(candidate, candidate_entry)| {
                candidate_entry.status == ChangeStatus::Deleted
                    && head_map.get(*candidate).is_some_and(|head| head.id == blob)
            }) else {
                continue;
            };
            renames.push((path.clone(), old_path.clone()));
        }
        for (new_path, old_path) in renames {
            if let Some(entry) = entries.get_mut(&new_path) {
                entry.old_path = Some(old_path.clone());
                entry.status = ChangeStatus::Renamed;
            }
            entries.remove(&old_path);
        }

        check_path_display_labels(
            entries.values().map(|entry| entry.path.as_slice()).chain(
                entries
                    .values()
                    .filter_map(|entry| entry.old_path.as_deref()),
            ),
        )?;
        let entries = entries.into_values().collect();
        Ok(LocalManifest {
            base,
            entries,
            notices,
        })
    }

    /// Inspect one worktree path for the local manifest: presence, entry mode,
    /// an in-memory blob OID (never written to the object database), and a
    /// bounded sniff buffer for binary detection. Symlinks are never followed.
    fn inspect_worktree(
        &self,
        repository: &gix::Repository,
        relative: &Path,
        notices: &mut Vec<Notice>,
    ) -> Result<WorktreeState, GitError> {
        let absolute = worktree_absolute_path(self.path(), relative)?;
        let metadata = match std::fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(WorktreeState::Absent);
            }
            Err(error) => {
                return Err(GitError::Io(format!(
                    "stat {} failed: {error}",
                    relative.display()
                )));
            }
        };
        if !metadata.is_file() && !metadata.file_type().is_symlink() {
            // A directory or other non-file replaced the path: there is no
            // file-level worktree entry for it.
            return Ok(WorktreeState::Absent);
        }
        match self.read_worktree_entry(relative, crate::MAX_WORKTREE_FILE_BYTES)? {
            WorktreeContent::Missing => Ok(WorktreeState::Absent),
            WorktreeContent::File(bytes) => {
                let blob = blob_oid(repository, &bytes)?;
                Ok(WorktreeState::Present {
                    mode: file_entry_mode(&metadata),
                    blob: Some(blob),
                    sniff: bytes,
                })
            }
            WorktreeContent::Symlink(target) => {
                let blob = blob_oid(repository, &target)?;
                Ok(WorktreeState::Present {
                    mode: gix::objs::tree::EntryMode::from(gix::objs::tree::EntryKind::Link),
                    blob: Some(blob),
                    sniff: target,
                })
            }
            WorktreeContent::TooLarge => {
                // Never read the whole oversized file: the content hash is
                // unavailable (recorded as a notice) and only the sniff window
                // is read.
                notices.push(Notice {
                    level: NoticeLevel::Warning,
                    message: format!(
                        "worktree file {} exceeds the {} byte budget; its content hash is unavailable",
                        relative.display(),
                        crate::MAX_WORKTREE_FILE_BYTES
                    ),
                });
                let mut sniff = Vec::new();
                std::fs::File::open(&absolute)
                    .and_then(|file| {
                        use std::io::Read as _;
                        file.take(BINARY_SNIFF_LEN as u64).read_to_end(&mut sniff)
                    })
                    .map_err(|error| {
                        GitError::Io(format!("sniff read {} failed: {error}", relative.display()))
                    })?;
                Ok(WorktreeState::Present {
                    mode: file_entry_mode(&metadata),
                    blob: None,
                    sniff,
                })
            }
        }
    }
}

/// Flatten `tree` recursively into `out`, keyed by canonical path bytes.
/// `.git` entries never appear. Recursion beyond [`MAX_TREE_DEPTH`] is a typed
/// error, not a stack overflow.
fn flatten_tree(
    repository: &gix::Repository,
    tree: &gix::Tree<'_>,
    prefix: &mut Vec<u8>,
    depth: usize,
    out: &mut BTreeMap<Vec<u8>, HeadEntry>,
) -> Result<(), GitError> {
    if depth > MAX_TREE_DEPTH {
        return Err(GitError::Git {
            source: format!("base commit tree recursion exceeded depth {MAX_TREE_DEPTH}"),
        });
    }
    let decoded = tree.decode().map_err(|error| GitError::Git {
        source: format!("{error:#}"),
    })?;
    for entry in &decoded.entries {
        let saved = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(entry.filename.as_ref());
        if is_git_path(prefix) {
            prefix.truncate(saved);
            continue;
        }
        if entry.mode.is_tree() {
            let sub_tree = repository
                .find_tree(gix::ObjectId::from(entry.oid))
                .map_err(|error| GitError::Git {
                    source: format!("{error:#}"),
                })?;
            flatten_tree(repository, &sub_tree, prefix, depth + 1, out)?;
        } else {
            out.insert(
                prefix.clone(),
                HeadEntry {
                    mode: entry.mode,
                    id: gix::ObjectId::from(entry.oid),
                },
            );
        }
        prefix.truncate(saved);
    }
    Ok(())
}

/// Collect untracked-but-not-ignored worktree files through gix's directory
/// walk, which honors `.gitignore` and friends. Ignored entries are never
/// emitted by this configuration, and only plain files and symlinks are
/// returned (directories, nested repositories, and untrackable entries are
/// skipped).
fn untracked_paths(
    repository: &gix::Repository,
    index: &gix::index::State,
) -> Result<BTreeSet<Vec<u8>>, GitError> {
    let mut delegate = gix::dir::walk::delegate::Collect::default();
    let interrupt = AtomicBool::new(false);
    let options = repository
        .dirwalk_options()
        .map_err(|error| GitError::Git {
            source: format!("{error:#}"),
        })?
        .emit_untracked(gix::dir::walk::EmissionMode::Matching);
    repository
        .dirwalk(
            index,
            std::iter::empty::<&gix::bstr::BStr>(),
            &interrupt,
            options,
            &mut delegate,
        )
        .map_err(|error| GitError::Git {
            source: format!("{error:#}"),
        })?;
    let mut out = BTreeSet::new();
    for (entry, _dir_status) in delegate.into_entries_by_path() {
        if entry.status != gix::dir::entry::Status::Untracked {
            continue;
        }
        match entry.disk_kind {
            Some(gix::dir::entry::Kind::File) | Some(gix::dir::entry::Kind::Symlink) => {
                let rela_path: &[u8] = entry.rela_path.as_ref();
                out.insert(rela_path.to_vec());
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Hash `bytes` as a Git blob OID in memory. Nothing is written to the object
/// database.
fn blob_oid(repository: &gix::Repository, bytes: &[u8]) -> Result<gix::ObjectId, GitError> {
    gix::objs::compute_hash(repository.object_hash(), gix::objs::Kind::Blob, bytes).map_err(
        |error| GitError::Git {
            source: format!("{error:#}"),
        },
    )
}

/// The tree entry mode a worktree regular file maps to: executable bit where
/// the platform exposes it, plain blob otherwise.
fn file_entry_mode(metadata: &std::fs::Metadata) -> gix::objs::tree::EntryMode {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 != 0 {
            return gix::objs::tree::EntryMode::from(gix::objs::tree::EntryKind::BlobExecutable);
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;
    gix::objs::tree::EntryMode::from(gix::objs::tree::EntryKind::Blob)
}

/// Compare an old side against a new side of one path. Returns `None` when
/// both sides are absent, or when both are present with identical mode kind
/// and blob OID (an unknown new-side blob is never "identical").
fn compare(old: Side, new: Side) -> Option<ChangeStatus> {
    match (old, new) {
        (None, None) => None,
        (Some(_), None) => Some(ChangeStatus::Deleted),
        (None, Some(_)) => Some(ChangeStatus::Added),
        (Some((old_kind, old_id)), Some((new_kind, new_id))) => {
            if old_kind == new_kind && old_id.is_some() && old_id == new_id {
                None
            } else if old_kind != new_kind {
                Some(ChangeStatus::TypeChanged)
            } else {
                Some(ChangeStatus::Modified)
            }
        }
    }
}
