//! Byte-safe line-level diffing plus Git-style text-conversion canonicalization.
//!
//! The diff engine is `imara-diff` 0.2.0, which tokenizes `&[u8]` directly
//! (`&[u8]` implements `imara_diff::TokenSource` via
//! `imara_diff::sources::byte_lines`), so invalid UTF-8 is diffed as raw bytes
//! and is never lossy-converted first. External filter drivers are refused
//! when a repository is opened (ADR 0001), so canonicalization implements
//! only the built-in `core.autocrlf` / `core.eol` conversions and never spawns
//! an external process.

use std::ops::Range;

use fd_core::{CoreError, SourceRange};

use crate::{GitError, RepoContext};

/// One changed line-region pair. Byte offsets and lines refer to their own side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffHunk {
    /// Old-side range of the hunk (empty range for pure insertions).
    pub old_range: SourceRange,
    /// New-side range of the hunk (empty range for pure deletions).
    pub new_range: SourceRange,
}

/// Number of leading bytes [`is_binary`] inspects (Git's heuristic ballpark).
const BINARY_SNIFF_LEN: usize = 8000;

/// imara-diff panics above `i32::MAX` tokens per side; line counts are checked
/// against this limit before the engine runs, turning its internal `assert!`
/// into a typed error instead of a panic.
const MAX_DIFF_LINES: usize = i32::MAX as usize;

/// Whether file bytes look binary (NUL in the first 8000 bytes, Git's heuristic ballpark).
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_SNIFF_LEN)].contains(&0)
}

/// Line-level diff of two byte slices.
///
/// Byte-safe: never lossy-converts input. imara-diff's byte tokenizer diffs
/// the raw lines, so invalid UTF-8 takes exactly the same path as valid text.
/// Ranges use one-based inclusive lines and byte offsets within their own
/// side. Lines split on `\n` only: a trailing `\n` does not create an extra
/// empty line (`"a\n"` is 1 line, `"a"` is 1 line, `"a\nb"` is 2 lines) and is
/// not a change by itself (`"a\n"` vs `"a"` yields no hunks); `\r\n` is one
/// line ending whose `\r` belongs to the line content; a bare `\r` is not a
/// separator (`"a\rb"` is 1 line). Non-empty hunk ranges span whole lines
/// including their terminating `\n`; an empty side (pure insertion/deletion)
/// is the empty range at the boundary where it occurs. Returns Err only for
/// internal invariant violations (e.g. line-number overflow ->
/// [`CoreError::InvalidRange`]).
pub fn diff_lines(old: &[u8], new: &[u8]) -> Result<Vec<DiffHunk>, CoreError> {
    let old_index = LineIndex::new(old);
    let new_index = LineIndex::new(new);
    if old_index.len() >= MAX_DIFF_LINES || new_index.len() >= MAX_DIFF_LINES {
        return Err(CoreError::InvalidRange {
            start: old_index.len().max(new_index.len()),
            end: MAX_DIFF_LINES,
            unit: "line",
        });
    }
    let mut input: imara_diff::InternedInput<&[u8]> = imara_diff::InternedInput::default();
    input.update_before(imara_diff::sources::byte_lines(old).map(strip_line_ending));
    input.update_after(imara_diff::sources::byte_lines(new).map(strip_line_ending));
    let mut diff = imara_diff::Diff::compute(imara_diff::Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks()
        .map(|hunk| -> Result<DiffHunk, CoreError> {
            Ok(DiffHunk {
                old_range: old_index.source_range(hunk.before)?,
                new_range: new_index.source_range(hunk.after)?,
            })
        })
        .collect()
}

/// Byte offsets at which each line starts, built from the same `\n` split
/// that `imara_diff::sources::byte_lines` tokenizes. The returned vec has one
/// entry per line (so `raw_line_starts(b"a\nb").len() == 2`); the
/// one-past-the-end boundary (line index == line count) is the input length
/// and is recovered by callers as `starts.get(i).copied().unwrap_or(len)`.
pub(crate) fn raw_line_starts(bytes: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in imara_diff::sources::byte_lines(bytes) {
        starts.push(offset);
        offset += line.len();
    }
    starts
}

/// Strip the single `\n` line terminator from a line token so that a trailing
/// newline on the final line is not a change (`"a\n"` vs `"a"` -> no hunks).
/// The `\r` of a `\r\n` ending stays part of the line content.
fn strip_line_ending(line: &[u8]) -> &[u8] {
    match line.split_last() {
        Some((b'\n', rest)) => rest,
        _ => line,
    }
}

/// One-based line number for a zero-based line index.
///
/// The `+1` is checked so a crafted index near `usize::MAX` becomes a typed
/// error instead of wrapping around.
fn one_based_line(index: usize) -> Result<usize, CoreError> {
    index.checked_add(1).ok_or(CoreError::InvalidRange {
        start: index,
        end: usize::MAX,
        unit: "line",
    })
}

/// Byte offset where each line starts, built from the same `\n` split that
/// `imara_diff::sources::byte_lines` tokenizes, so token indices and byte
/// ranges always agree by construction.
struct LineIndex {
    starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    fn new(bytes: &[u8]) -> Self {
        let mut starts = Vec::new();
        let mut offset = 0;
        for line in imara_diff::sources::byte_lines(bytes) {
            starts.push(offset);
            offset += line.len();
        }
        Self {
            starts,
            len: bytes.len(),
        }
    }

    fn len(&self) -> usize {
        self.starts.len()
    }

    /// Byte offset at which zero-based line `index` starts; one past the end
    /// of the input when `index` equals the line count (insertion at EOF).
    fn line_start(&self, index: usize) -> usize {
        self.starts.get(index).copied().unwrap_or(self.len)
    }

    /// Map a zero-based, half-open line range (as produced by the diff engine)
    /// to a [`SourceRange`] with one-based inclusive lines and per-side byte
    /// offsets. Non-empty ranges span whole lines including their terminating
    /// `\n`; an empty range maps to the empty range at its boundary.
    fn source_range(&self, lines: Range<u32>) -> Result<SourceRange, CoreError> {
        let start = lines.start as usize;
        let end = lines.end as usize;
        if lines.is_empty() {
            let byte = self.line_start(start);
            let line = one_based_line(start)?;
            SourceRange::new(byte, byte, line, line)
        } else {
            let start_byte = self.line_start(start);
            // Line `end - 1` ends exactly where line `end` starts.
            let end_byte = self.line_start(end);
            let start_line = one_based_line(start)?;
            let end_line = one_based_line(end - 1)?;
            SourceRange::new(start_byte, end_byte, start_line, end_line)
        }
    }
}

/// The built-in text conversion settings this project honors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EolStyle {
    /// OS-dependent line ending. Working-directory information only:
    /// [`canonicalize`] ignores eol unless autocrlf is set.
    #[default]
    Native,
    /// `core.eol=lf`: LF line endings.
    Lf,
    /// `core.eol=crlf`: CRLF line endings.
    Crlf,
}

/// Effective built-in conversion settings for a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextConversion {
    /// core.autocrlf as understood here: convert CRLF->LF on comparison.
    pub autocrlf: bool,
    /// core.eol style for checkout conversion.
    pub eol: EolStyle,
}

impl RepoContext {
    /// Read core.autocrlf / core.eol from the repo-local config snapshot
    /// (the same isolated, filter-policy-checked open path as everything else).
    ///
    /// `core.autocrlf` accepts the Git boolean spellings plus `input`, which
    /// is treated as `true` because canonicalization is comparison-only and
    /// never converts LF->CRLF on the clean side. `core.eol` accepts
    /// `lf`/`crlf`/`native`; `native` stays OS-dependent (see
    /// [`EolStyle::Native`]). Unrecognized or non-UTF-8 values fail closed.
    pub fn text_conversion(&self) -> Result<TextConversion, GitError> {
        let repository = self.open()?;
        let snapshot = repository.config_snapshot();
        let autocrlf = match snapshot.string_implicit("core.autocrlf") {
            // A valueless boolean key means true, as in Git.
            Some(None) => true,
            Some(Some(value)) => parse_autocrlf(value)?,
            None => false,
        };
        let eol = match snapshot.string_implicit("core.eol") {
            Some(Some(value)) => parse_eol(value)?,
            Some(None) => {
                return Err(GitError::Git {
                    source: "core.eol has no value".to_owned(),
                });
            }
            None => EolStyle::Native,
        };
        Ok(TextConversion { autocrlf, eol })
    }
}

/// Parse a `core.autocrlf` value: Git boolean spellings plus `input` (treated
/// as `true` for comparison-only canonicalization). Anything else fails closed.
fn parse_autocrlf(value: impl AsRef<[u8]>) -> Result<bool, GitError> {
    let text = std::str::from_utf8(value.as_ref()).map_err(|error| GitError::Git {
        source: format!("core.autocrlf is not valid UTF-8: {error}"),
    })?;
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" | "input" => Ok(true),
        "false" | "no" | "off" | "0" | "" => Ok(false),
        other => Err(GitError::Git {
            source: format!("core.autocrlf has an unsupported value: {other:?}"),
        }),
    }
}

/// Parse a `core.eol` value: `lf`, `crlf`, or `native`. Anything else fails closed.
fn parse_eol(value: impl AsRef<[u8]>) -> Result<EolStyle, GitError> {
    let text = std::str::from_utf8(value.as_ref()).map_err(|error| GitError::Git {
        source: format!("core.eol is not valid UTF-8: {error}"),
    })?;
    match text.trim().to_ascii_lowercase().as_str() {
        "lf" => Ok(EolStyle::Lf),
        "crlf" => Ok(EolStyle::Crlf),
        "native" => Ok(EolStyle::Native),
        other => Err(GitError::Git {
            source: format!("core.eol has an unsupported value: {other:?}"),
        }),
    }
}

/// Canonicalize worktree bytes for comparison against a committed blob.
///
/// Per the Git configuration documentation: `core.autocrlf` (true or
/// `input`) makes Git treat every file as text, and the clean direction
/// converts CRLF->LF. `core.eol` sets the line ending used in the
/// *working directory* for files that are already text, is ignored when
/// autocrlf is set, and never governs the comparison direction. So when
/// autocrlf is false, canonicalization is the identity: bytes compare
/// raw. Per-path `text` / `text=auto` attributes are not honored yet (a
/// later slice); until then autocrlf is the only conversion trigger.
///
/// Binary content ([`is_binary`]) is NEVER converted.
pub fn canonicalize(bytes: &[u8], conversion: &TextConversion) -> Vec<u8> {
    if is_binary(bytes) {
        return bytes.to_vec();
    }
    if conversion.autocrlf {
        return crlf_to_lf(bytes);
    }
    bytes.to_vec()
}

/// Replace every CRLF with LF, leaving bare CR and lone LF untouched.
fn crlf_to_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            out.push(b'\n');
            index += 2;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_based_line_converts_and_overflows() {
        assert_eq!(one_based_line(0), Ok(1));
        assert_eq!(one_based_line(usize::MAX - 1), Ok(usize::MAX));
        assert_eq!(
            one_based_line(usize::MAX),
            Err(CoreError::InvalidRange {
                start: usize::MAX,
                end: usize::MAX,
                unit: "line",
            })
        );
    }

    #[test]
    fn strip_line_ending_removes_one_trailing_newline() {
        assert_eq!(strip_line_ending(b"a\n"), b"a".as_slice());
        assert_eq!(strip_line_ending(b"a"), b"a".as_slice());
        assert_eq!(strip_line_ending(b"a\r\n"), b"a\r".as_slice());
        assert_eq!(strip_line_ending(b"\n"), b"".as_slice());
        assert_eq!(strip_line_ending(b""), b"".as_slice());
    }

    #[test]
    fn line_index_matches_the_byte_line_split() {
        let index = LineIndex::new(b"a\nb\nc");
        assert_eq!(index.len(), 3);
        assert_eq!(index.line_start(0), 0);
        assert_eq!(index.line_start(3), 5);
        assert_eq!(
            index.source_range(1..2).expect("range"),
            SourceRange::new(2, 4, 2, 2).expect("valid range")
        );
        assert_eq!(
            index.source_range(2..2).expect("empty range"),
            SourceRange::new(4, 4, 3, 3).expect("valid range")
        );
    }
}
