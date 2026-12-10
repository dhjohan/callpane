//! Changed-range contracts with explicit suppression semantics, plus a
//! cheap worktree staleness fingerprint.
//!
//! Ranges are computed on canonicalized bytes (see
//! [`crate::diff::canonicalize`]) and then re-anchored onto the RAW buffer of
//! their own side by line index: canonicalization only rewrites line
//! terminators, so line indices are identical between canonical and raw, and
//! raw byte offsets are recovered as
//! `start_byte = raw_line_start(start_line - 1)`,
//! `end_byte = raw_line_start(end_line)`, where `raw_line_start(0) = 0` and
//! `raw_line_start(line_count) = raw.len()`. This keeps CRLF worktree content
//! at correct byte offsets instead of canonical-space offsets.
//!
//! Suppression is data, never silence: a [`SideContent::Suppressed`] side
//! suppresses the ranges of BOTH sides, and an available side is never
//! compared against an empty side.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fd_core::{CoreError, RevisionSuppression, SourceRange};

use crate::diff::{TextConversion, canonicalize, diff_lines, raw_line_starts};
use crate::{GitError, RepoContext, worktree_absolute_path};

/// One side of a file comparison. Absent is a normal added/deleted side;
/// Suppressed means analysis was intentionally declined for a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideContent<'a> {
    /// Exact bytes of this side.
    Present(&'a [u8]),
    /// The side does not exist (added or deleted file). NOT suppression.
    Absent,
    /// Analysis was suppressed for the given reason (oversized, budget, unsupported).
    Suppressed(RevisionSuppression),
}

/// The changed-line ranges for one side, or an explicit whole-file suppression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeSet {
    /// Sorted, merged, deterministic changed-line ranges (possibly empty = no changes).
    Ranges(Vec<SourceRange>),
    /// Changed ranges are suppressed for this file for the given reason.
    Suppressed(RevisionSuppression),
}

/// The plan's total manifest revision-byte budget (16 MB).
///
/// This is a MANIFEST-level budget (total bytes across all revision pairs of a
/// session), NOT a per-file budget: per-file diffing is never gated on it.
pub const MAX_MANIFEST_REVISION_BYTES: usize = 16 * 1024 * 1024;

/// Ranges for display, anchored to the new side when both sides are present.
///
/// Added files (old absent) yield one range covering the whole new file in new
/// coordinates. Deleted files (new absent) yield one range covering the whole
/// old file in OLD coordinates. Interior deletion-only hunks (new_range empty)
/// anchor to the neighboring new-side line using the diff engine's empty-range
/// boundary convention. When either side is Suppressed, ranges are suppressed
/// for BOTH sides: never diff an available side against an empty side.
///
/// Re-anchoring rule: when both sides are Present, both sides are
/// canonicalized with `conversion` and the canonical bytes are diffed, but
/// every hunk's byte range is then re-anchored onto the RAW buffer of the new
/// side by line index (`start_byte = raw_line_start(start_line - 1)`,
/// `end_byte = raw_line_start(end_line)`), because canonicalization only
/// rewrites line terminators and therefore preserves line indices. For a
/// deletion-only hunk the engine's empty new_range carries the boundary line
/// (insertion index + 1, one-based), and the same formula re-anchors it onto
/// the raw span of that neighboring new-side line. Internal invariant
/// failures (e.g. line-number overflow) surface as
/// `Suppressed(BudgetExceeded)` instead of panicking, keeping this function
/// total.
pub fn display_ranges(old: SideContent, new: SideContent, conversion: &TextConversion) -> RangeSet {
    match (old, new) {
        // A suppressed side suppresses BOTH sides: an available side is
        // never compared against a suppressed (or empty) side.
        (SideContent::Suppressed(reason), _) | (_, SideContent::Suppressed(reason)) => {
            RangeSet::Suppressed(reason)
        }
        (SideContent::Absent, SideContent::Absent) => RangeSet::Ranges(Vec::new()),
        (SideContent::Absent, SideContent::Present(new_bytes)) => {
            range_set_of(whole_file_range(new_bytes).map(|range| vec![range]))
        }
        (SideContent::Present(old_bytes), SideContent::Absent) => {
            range_set_of(whole_file_range(old_bytes).map(|range| vec![range]))
        }
        (SideContent::Present(old_bytes), SideContent::Present(new_bytes)) => {
            let old_canonical = canonicalize(old_bytes, conversion);
            let new_canonical = canonicalize(new_bytes, conversion);
            let hunks = match diff_lines(&old_canonical, &new_canonical) {
                Ok(hunks) => hunks,
                Err(_) => return RangeSet::Suppressed(RevisionSuppression::BudgetExceeded),
            };
            let new_starts = raw_line_starts(new_bytes);
            let ranges = hunks
                .iter()
                .map(|hunk| reanchor(&hunk.new_range, new_bytes, &new_starts))
                .collect::<Result<Vec<_>, _>>();
            range_set_of(ranges)
        }
    }
}

/// Exact per-side revision ranges: (old, new).
///
/// exact_old collects every non-empty hunk.old_range; exact_new collects every
/// non-empty hunk.new_range. Both are sorted by (start_line, start_byte) and
/// merged when overlapping OR contiguous (touching lines merge). Deterministic:
/// no HashMap anywhere. Absent on both sides yields empty Ranges, not an error.
///
/// Like [`display_ranges`], hunks are computed on canonical bytes and every
/// collected range is re-anchored onto the raw buffer of its OWN side by line
/// index, so old-side deletions keep old coordinates and new-side additions
/// keep new coordinates with raw byte offsets. A suppressed side suppresses
/// BOTH sides' ranges.
pub fn revision_ranges(
    old: SideContent,
    new: SideContent,
    conversion: &TextConversion,
) -> (RangeSet, RangeSet) {
    match (old, new) {
        // A suppressed side suppresses BOTH sides' ranges.
        (SideContent::Suppressed(reason), _) | (_, SideContent::Suppressed(reason)) => {
            (RangeSet::Suppressed(reason), RangeSet::Suppressed(reason))
        }
        (SideContent::Absent, SideContent::Absent) => {
            (RangeSet::Ranges(Vec::new()), RangeSet::Ranges(Vec::new()))
        }
        (SideContent::Absent, SideContent::Present(new_bytes)) => (
            RangeSet::Ranges(Vec::new()),
            range_set_of(whole_file_range(new_bytes).map(|range| vec![range])),
        ),
        (SideContent::Present(old_bytes), SideContent::Absent) => (
            range_set_of(whole_file_range(old_bytes).map(|range| vec![range])),
            RangeSet::Ranges(Vec::new()),
        ),
        (SideContent::Present(old_bytes), SideContent::Present(new_bytes)) => {
            let old_canonical = canonicalize(old_bytes, conversion);
            let new_canonical = canonicalize(new_bytes, conversion);
            let hunks = match diff_lines(&old_canonical, &new_canonical) {
                Ok(hunks) => hunks,
                Err(_) => {
                    return (
                        RangeSet::Suppressed(RevisionSuppression::BudgetExceeded),
                        RangeSet::Suppressed(RevisionSuppression::BudgetExceeded),
                    );
                }
            };
            let old_starts = raw_line_starts(old_bytes);
            let new_starts = raw_line_starts(new_bytes);
            let old_ranges = hunks
                .iter()
                .filter(|hunk| !is_empty_range(&hunk.old_range))
                .map(|hunk| reanchor(&hunk.old_range, old_bytes, &old_starts))
                .collect::<Result<Vec<_>, _>>();
            let new_ranges = hunks
                .iter()
                .filter(|hunk| !is_empty_range(&hunk.new_range))
                .map(|hunk| reanchor(&hunk.new_range, new_bytes, &new_starts))
                .collect::<Result<Vec<_>, _>>();
            (range_set_of(old_ranges), range_set_of(new_ranges))
        }
    }
}

/// Cheap staleness signal for a worktree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeFingerprint {
    /// Worktree-relative path this fingerprint describes.
    pub path: PathBuf,
    /// Whether the entry existed when the fingerprint was taken.
    pub present: bool,
    /// Metadata length in bytes (0 when absent).
    pub length: u64,
    /// Modification timestamp if available.
    pub modified: Option<SystemTime>,
    /// Content hash when bytes were read; None until the BLAKE3 slice (S11).
    pub content_hash: Option<[u8; 32]>,
}

impl WorktreeFingerprint {
    /// True when presence, length, mtime, or (when present) the content hash
    /// differ. Best-effort until the BLAKE3 slice: a content change preserving
    /// length and mtime is undetectable, so callers reload on any difference
    /// and never use this as identity.
    pub fn is_stale(&self, current: &WorktreeFingerprint) -> bool {
        self.present != current.present
            || self.length != current.length
            || self.modified != current.modified
            || self.content_hash != current.content_hash
    }
}

impl RepoContext {
    /// Fingerprint a worktree entry without following symlinks or reading
    /// content. Path validation is the same as read_worktree_entry: absolute,
    /// rooted, or `..` paths are rejected with GitError::InvalidPath.
    ///
    /// The entry is inspected with `symlink_metadata`, so a symlink is
    /// fingerprinted as the link itself. A missing entry yields a fingerprint
    /// with `present: false`; stat failures other than NotFound propagate as
    /// [`GitError::Io`]. `content_hash` stays None until the BLAKE3 slice.
    pub fn fingerprint(&self, relative: &Path) -> Result<WorktreeFingerprint, GitError> {
        let absolute = worktree_absolute_path(self.path(), relative)?;
        let metadata = match std::fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(WorktreeFingerprint {
                    path: relative.to_path_buf(),
                    present: false,
                    length: 0,
                    modified: None,
                    content_hash: None,
                });
            }
            Err(error) => {
                return Err(GitError::Io(format!(
                    "stat {} failed: {error}",
                    relative.display()
                )));
            }
        };
        Ok(WorktreeFingerprint {
            path: relative.to_path_buf(),
            present: true,
            length: metadata.len(),
            modified: metadata.modified().ok(),
            content_hash: None,
        })
    }
}

/// True for the diff engine's empty boundary range (start == end in lines and
/// bytes), which marks a pure insertion/deletion side of a hunk.
fn is_empty_range(range: &SourceRange) -> bool {
    range.start_line == range.end_line && range.start_byte == range.end_byte
}

/// One range covering the whole buffer: bytes `0..len`, lines `1..=line_count`
/// (line count clamped to at least 1 so an empty file still yields a valid
/// one-line range at the origin).
fn whole_file_range(bytes: &[u8]) -> Result<SourceRange, CoreError> {
    let line_count = raw_line_starts(bytes).len().max(1);
    SourceRange::new(0, bytes.len(), 1, line_count)
}

/// Re-anchor a range computed on canonical bytes onto the raw buffer of the
/// same side. Canonicalization only rewrites line terminators, so line indices
/// are identical between canonical and raw; byte offsets are recovered by
/// line index: `start_byte = raw_line_start(start_line - 1)`,
/// `end_byte = raw_line_start(end_line)`.
fn reanchor(range: &SourceRange, raw: &[u8], starts: &[usize]) -> Result<SourceRange, CoreError> {
    let start_byte = raw_line_start(starts, raw.len(), range.start_line.saturating_sub(1));
    let end_byte = raw_line_start(starts, raw.len(), range.end_line);
    SourceRange::new(start_byte, end_byte, range.start_line, range.end_line)
}

/// Byte offset at which zero-based line `index` starts in a raw buffer whose
/// line starts are `starts`: `raw_line_start(0) == 0` and
/// `raw_line_start(line_count) == total` (the one-past-the-end boundary).
fn raw_line_start(starts: &[usize], total: usize, index: usize) -> usize {
    starts.get(index).copied().unwrap_or(total)
}

/// Sort by (start_line, start_byte) and merge ranges that overlap or are
/// contiguous (touching lines merge). Deterministic: plain Vec ordering, no
/// HashMap anywhere.
fn merge_ranges(mut ranges: Vec<SourceRange>) -> Vec<SourceRange> {
    ranges.sort_by_key(|range| (range.start_line, range.start_byte));
    let mut merged: Vec<SourceRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start_line <= last.end_line.saturating_add(1) => {
                last.end_line = last.end_line.max(range.end_line);
                last.end_byte = last.end_byte.max(range.end_byte);
            }
            _ => merged.push(range),
        }
    }
    merged
}

/// Turn a fallible range list into a [`RangeSet`], merging on success and
/// mapping an internal invariant failure to an explicit suppression so the
/// public functions stay total (no panic, no hidden error).
fn range_set_of(ranges: Result<Vec<SourceRange>, CoreError>) -> RangeSet {
    match ranges {
        Ok(ranges) => RangeSet::Ranges(merge_ranges(ranges)),
        Err(_) => RangeSet::Suppressed(RevisionSuppression::BudgetExceeded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(
        start_byte: usize,
        end_byte: usize,
        start_line: usize,
        end_line: usize,
    ) -> SourceRange {
        SourceRange::new(start_byte, end_byte, start_line, end_line).expect("valid test range")
    }

    #[test]
    fn raw_line_starts_match_the_byte_line_split() {
        assert_eq!(raw_line_starts(b""), Vec::<usize>::new());
        assert_eq!(raw_line_starts(b"a\nb\nc"), vec![0, 2, 4]);
        assert_eq!(raw_line_starts(b"a\r\nb\r\n"), vec![0, 3]);
        let starts = raw_line_starts(b"a\nb");
        assert_eq!(raw_line_start(&starts, 3, 0), 0);
        assert_eq!(raw_line_start(&starts, 3, 2), 3);
        assert_eq!(raw_line_start(&starts, 3, 5), 3);
    }

    #[test]
    fn merge_ranges_sorts_and_merges_overlapping_contiguous_and_keeps_disjoint() {
        let a = range(0, 2, 1, 1);
        let b = range(2, 4, 2, 2); // contiguous with a
        let c = range(4, 6, 3, 3); // overlapping/touching chain via b
        let d = range(10, 12, 6, 6); // disjoint
        assert_eq!(merge_ranges(vec![d, c, b, a]), vec![range(0, 6, 1, 3), d]);
        // Overlapping in lines merges even when byte order differs.
        assert_eq!(
            merge_ranges(vec![range(4, 8, 2, 3), range(0, 2, 1, 2)]),
            vec![range(0, 8, 1, 3)]
        );
        assert_eq!(merge_ranges(vec![a, d]), vec![a, d]);
        assert_eq!(merge_ranges(Vec::new()), Vec::new());
    }

    #[test]
    fn merge_ranges_is_deterministic_under_shuffles_and_rotations() {
        let ranges = vec![
            range(0, 2, 1, 1),
            range(2, 4, 2, 2),
            range(8, 10, 5, 5),
            range(12, 14, 7, 7),
            range(20, 22, 10, 10),
        ];
        let expected = merge_ranges(ranges.clone());
        // Every rotation of the input merges to the identical output.
        for rotation in 0..ranges.len() {
            let mut rotated = ranges[rotation..].to_vec();
            rotated.extend_from_slice(&ranges[..rotation]);
            assert_eq!(merge_ranges(rotated), expected, "rotation {rotation}");
        }
        // Reverse order merges identically as well.
        let mut reversed = ranges.clone();
        reversed.reverse();
        assert_eq!(merge_ranges(reversed), expected);
    }

    #[test]
    fn reanchor_recovers_raw_bytes_from_canonical_line_indices() {
        // Canonical (autocrlf) view of a CRLF buffer: "a\nbb\n" has line 2 at
        // bytes 2..6; the raw buffer "a\r\nbb\r\n" has line 2 at bytes 3..7.
        let raw = b"a\r\nbb\r\n";
        let starts = raw_line_starts(raw);
        let canonical_range = range(2, 6, 2, 2);
        assert_eq!(
            reanchor(&canonical_range, raw, &starts).expect("valid reanchored range"),
            range(3, 7, 2, 2)
        );
        assert_eq!(&raw[3..7], b"bb\r\n");
    }
}
