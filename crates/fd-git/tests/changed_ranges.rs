//! Tests for changed-range contracts (display/exact revision ranges with
//! suppression semantics and raw-vs-canonical re-anchoring) and for worktree
//! staleness fingerprints.
//!
//! Line/byte expectations are pinned exactly: display ranges anchor to the
//! new side, interior deletion-only hunks anchor to the neighboring new-side
//! line, and hunks computed on canonical (autocrlf) bytes are re-anchored
//! onto raw bytes by line index so CRLF content keeps raw byte offsets.
//!
//! The Git CLI is used only for fixture setup (`git init`); CI has Git
//! installed, and these test-only processes are not part of the shipped
//! library.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use fd_core::{RevisionSuppression, SourceRange};
use fd_git::diff::{EolStyle, TextConversion, diff_lines};
use fd_git::ranges::{
    MAX_MANIFEST_REVISION_BYTES, RangeSet, SideContent, display_ranges, revision_ranges,
};
use fd_git::{GitError, RepoContext};
use tempfile::TempDir;

fn range(start_byte: usize, end_byte: usize, start_line: usize, end_line: usize) -> SourceRange {
    SourceRange::new(start_byte, end_byte, start_line, end_line).expect("valid test range")
}

fn ranges(list: &[(usize, usize, usize, usize)]) -> Vec<SourceRange> {
    list.iter()
        .map(|&(sb, eb, sl, el)| range(sb, eb, sl, el))
        .collect()
}

fn no_conversion() -> TextConversion {
    TextConversion::default()
}

fn autocrlf() -> TextConversion {
    TextConversion {
        autocrlf: true,
        eol: EolStyle::Native,
    }
}

#[test]
fn manifest_revision_byte_budget_is_16_mb() {
    assert_eq!(MAX_MANIFEST_REVISION_BYTES, 16 * 1024 * 1024);
}

#[test]
fn both_sides_changed_yield_exact_new_side_display_and_exact_revision_ranges() {
    // Line 1 and line 3 changed; line 2 is untouched, so the hunks stay
    // separate. Old and new byte spans differ because the changed lines have
    // different lengths on each side.
    let old = b"aa\nx\nbb\n";
    let new = b"a\nx\nb\n";
    let display = display_ranges(
        SideContent::Present(old),
        SideContent::Present(new),
        &no_conversion(),
    );
    assert_eq!(
        display,
        RangeSet::Ranges(ranges(&[(0, 2, 1, 1), (4, 6, 3, 3)])),
        "display ranges anchor to the NEW side"
    );
    let (exact_old, exact_new) = revision_ranges(
        SideContent::Present(old),
        SideContent::Present(new),
        &no_conversion(),
    );
    assert_eq!(
        exact_old,
        RangeSet::Ranges(ranges(&[(0, 3, 1, 1), (5, 8, 3, 3)])),
        "old revision ranges use OLD coordinates"
    );
    assert_eq!(
        exact_new,
        RangeSet::Ranges(ranges(&[(0, 2, 1, 1), (4, 6, 3, 3)])),
        "new revision ranges use NEW coordinates"
    );
}

#[test]
fn deletion_only_hunk_anchors_display_to_the_neighboring_new_line() {
    // old "a\nb\nc\n" -> new "a\nc\n": one hunk, old_range covers line 2
    // (bytes 2..4), new_range is the engine's empty range at line 2
    // (insertion index 1, one-based line 2, byte boundary 2).
    let old = b"a\nb\nc\n";
    let new = b"a\nc\n";
    let hunks = diff_lines(old, new).expect("diff succeeds");
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].old_range, range(2, 4, 2, 2));
    assert_eq!(hunks[0].new_range, range(2, 2, 2, 2));

    let display = display_ranges(
        SideContent::Present(old),
        SideContent::Present(new),
        &no_conversion(),
    );
    // Re-anchored by line index onto raw new bytes: line 2 of "a\nc\n" is
    // bytes 2..4 ("c\n"), the neighboring new-side line after the deletion.
    assert_eq!(display, RangeSet::Ranges(ranges(&[(2, 4, 2, 2)])));
    assert_eq!(&new[2..4], b"c\n");

    let (exact_old, exact_new) = revision_ranges(
        SideContent::Present(old),
        SideContent::Present(new),
        &no_conversion(),
    );
    assert_eq!(exact_old, RangeSet::Ranges(ranges(&[(2, 4, 2, 2)])));
    assert_eq!(
        exact_new,
        RangeSet::Ranges(Vec::new()),
        "an empty new_range is not collected as an exact new-side range"
    );
}

#[test]
fn added_file_yields_one_whole_new_file_range_not_suppressed() {
    let new = b"one\ntwo\n";
    let display = display_ranges(
        SideContent::Absent,
        SideContent::Present(new),
        &no_conversion(),
    );
    assert_eq!(display, RangeSet::Ranges(ranges(&[(0, 8, 1, 2)])));
    let (exact_old, exact_new) = revision_ranges(
        SideContent::Absent,
        SideContent::Present(new),
        &no_conversion(),
    );
    assert_eq!(exact_old, RangeSet::Ranges(Vec::new()));
    assert_eq!(exact_new, RangeSet::Ranges(ranges(&[(0, 8, 1, 2)])));
}

#[test]
fn deleted_file_yields_one_whole_old_file_range_in_old_coordinates() {
    let old = b"one\ntwo\n";
    let display = display_ranges(
        SideContent::Present(old),
        SideContent::Absent,
        &no_conversion(),
    );
    assert_eq!(display, RangeSet::Ranges(ranges(&[(0, 8, 1, 2)])));
    let (exact_old, exact_new) = revision_ranges(
        SideContent::Present(old),
        SideContent::Absent,
        &no_conversion(),
    );
    assert_eq!(exact_old, RangeSet::Ranges(ranges(&[(0, 8, 1, 2)])));
    assert_eq!(exact_new, RangeSet::Ranges(Vec::new()));
}

#[test]
fn both_sides_absent_yield_empty_ranges_not_suppression() {
    assert_eq!(
        display_ranges(SideContent::Absent, SideContent::Absent, &no_conversion()),
        RangeSet::Ranges(Vec::new())
    );
    assert_eq!(
        revision_ranges(SideContent::Absent, SideContent::Absent, &no_conversion()),
        (RangeSet::Ranges(Vec::new()), RangeSet::Ranges(Vec::new()))
    );
}

#[test]
fn one_suppressed_side_suppresses_both_sides_without_comparing() {
    let present = SideContent::Present(b"a\nb\n");
    let oversized = SideContent::Suppressed(RevisionSuppression::Oversized);

    assert_eq!(
        display_ranges(oversized, present, &no_conversion()),
        RangeSet::Suppressed(RevisionSuppression::Oversized)
    );
    assert_eq!(
        display_ranges(present, oversized, &no_conversion()),
        RangeSet::Suppressed(RevisionSuppression::Oversized)
    );
    assert_eq!(
        revision_ranges(oversized, present, &no_conversion()),
        (
            RangeSet::Suppressed(RevisionSuppression::Oversized),
            RangeSet::Suppressed(RevisionSuppression::Oversized)
        )
    );
    assert_eq!(
        revision_ranges(present, oversized, &no_conversion()),
        (
            RangeSet::Suppressed(RevisionSuppression::Oversized),
            RangeSet::Suppressed(RevisionSuppression::Oversized)
        )
    );

    // A different reason propagates as data; the available side is never
    // diffed against the suppressed one (which would produce ranges instead).
    let binary = SideContent::Suppressed(RevisionSuppression::Binary);
    assert_eq!(
        display_ranges(binary, SideContent::Absent, &no_conversion()),
        RangeSet::Suppressed(RevisionSuppression::Binary)
    );
    assert_eq!(
        revision_ranges(SideContent::Absent, binary, &no_conversion()),
        (
            RangeSet::Suppressed(RevisionSuppression::Binary),
            RangeSet::Suppressed(RevisionSuppression::Binary)
        )
    );
}

#[test]
fn crlf_display_range_is_reanchored_to_raw_bytes_not_canonical_space() {
    // Under autocrlf both sides canonicalize to LF, so the diff reports line 2
    // in CANONICAL byte offsets; the display range must instead span the RAW
    // bytes of line 2 in the CRLF worktree buffer.
    let old = b"aaa\r\nbb\r\nccc\r\n";
    let new = b"aaa\r\nbbbb\r\nccc\r\n";
    let conversion = autocrlf();

    let old_canonical = fd_git::diff::canonicalize(old, &conversion);
    let new_canonical = fd_git::diff::canonicalize(new, &conversion);
    let hunks = diff_lines(&old_canonical, &new_canonical).expect("diff succeeds");
    assert_eq!(hunks.len(), 1);
    assert_eq!(
        hunks[0].new_range,
        range(4, 9, 2, 2),
        "canonical-space range of line 2 in the LF view"
    );

    let display = display_ranges(
        SideContent::Present(old),
        SideContent::Present(new),
        &conversion,
    );
    // Raw new buffer: line 1 "aaa\r\n" = 0..5, line 2 "bbbb\r\n" = 5..11,
    // line 3 "ccc\r\n" = 11..16. The display range must be the RAW span.
    assert_eq!(display, RangeSet::Ranges(ranges(&[(5, 11, 2, 2)])));
    assert_eq!(&new[5..11], b"bbbb\r\n");

    let (exact_old, exact_new) = revision_ranges(
        SideContent::Present(old),
        SideContent::Present(new),
        &conversion,
    );
    // Raw old buffer: line 2 "bb\r\n" = 5..9.
    assert_eq!(exact_old, RangeSet::Ranges(ranges(&[(5, 9, 2, 2)])));
    assert_eq!(&old[5..9], b"bb\r\n");
    assert_eq!(exact_new, RangeSet::Ranges(ranges(&[(5, 11, 2, 2)])));
}

#[test]
fn revision_ranges_are_sorted_merged_and_deterministic_across_calls() {
    let old = b"a\nb\nc\nd\ne\n";
    let new = b"a\nB\nc\nd\nE\n";
    let expected_old = RangeSet::Ranges(ranges(&[(2, 4, 2, 2), (8, 10, 5, 5)]));
    let expected_new = expected_old.clone();
    for _ in 0..3 {
        let (exact_old, exact_new) = revision_ranges(
            SideContent::Present(old),
            SideContent::Present(new),
            &no_conversion(),
        );
        assert_eq!(
            exact_old, expected_old,
            "disjoint hunks stay separate and sorted"
        );
        assert_eq!(exact_new, expected_new);
        assert_eq!(
            display_ranges(
                SideContent::Present(old),
                SideContent::Present(new),
                &no_conversion()
            ),
            expected_new
        );
    }
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    context: RepoContext,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().to_path_buf();
        git(&root, &["init"]);
        let context = RepoContext::discover(&root).expect("discover fixture repository");
        Self {
            _temp: temp,
            root,
            context,
        }
    }

    fn root(&self) -> &Path {
        &self.root
    }
}

// The Git CLI is used only for fixture setup. CI has Git installed, and these
// test-only processes are not part of the shipped library.
fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run fixture Git command");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("fixture Git output is UTF-8")
        .trim()
        .to_owned()
}

#[test]
fn fingerprint_steady_state_is_not_stale_and_has_no_content_hash_yet() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("file.txt"), b"hello\n").expect("write fixture file");
    let first = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint");
    let second = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint again");
    assert_eq!(first.path, PathBuf::from("file.txt"));
    assert!(first.present);
    assert_eq!(first.length, 6);
    assert!(first.modified.is_some());
    assert_eq!(first.content_hash, None, "BLAKE3 slice (S11) is not in yet");
    assert!(
        !first.is_stale(&second),
        "identical steady state is not stale"
    );
    assert!(!second.is_stale(&first));
}

#[test]
fn fingerprint_length_change_is_stale() {
    let fixture = Fixture::new();
    let path = fixture.root().join("file.txt");
    fs::write(&path, b"abc").expect("write fixture file");
    let before = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint");
    fs::write(&path, b"abcd").expect("rewrite fixture file");
    let after = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint");
    assert!(before.is_stale(&after));
    assert!(after.is_stale(&before));
}

#[test]
fn fingerprint_presence_flip_is_stale() {
    let fixture = Fixture::new();
    let absent = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint absent entry");
    assert!(!absent.present);
    assert_eq!(absent.length, 0);
    assert_eq!(absent.modified, None);

    fs::write(fixture.root().join("file.txt"), b"now present\n").expect("create fixture file");
    let present = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint present entry");
    assert!(absent.is_stale(&present), "absent -> present is stale");
    assert!(present.is_stale(&absent), "present -> absent is stale");

    fs::remove_file(fixture.root().join("file.txt")).expect("remove fixture file");
    let gone = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint removed entry");
    assert!(present.is_stale(&gone));
    assert!(!absent.is_stale(&gone), "absent == absent is not stale");
}

#[test]
fn fingerprint_mtime_only_touch_is_stale() {
    let fixture = Fixture::new();
    let path = fixture.root().join("file.txt");
    fs::write(&path, b"same length").expect("write fixture file");
    let early = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let late = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open fixture file")
        .set_modified(early)
        .expect("set mtime");
    let before = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint");
    assert_eq!(before.modified, Some(early));
    assert_eq!(before.length, 11);

    // Same content, same length: only the mtime moves.
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open fixture file")
        .set_modified(late)
        .expect("set mtime");
    let after = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint");
    assert_eq!(after.length, before.length, "length unchanged");
    assert!(before.is_stale(&after), "mtime-only touch is stale");

    // Control: re-setting the same mtime is not stale.
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open fixture file")
        .set_modified(early)
        .expect("reset mtime");
    let reset = fixture
        .context
        .fingerprint(Path::new("file.txt"))
        .expect("fingerprint");
    assert!(!before.is_stale(&reset));
}

#[test]
fn fingerprint_rejects_absolute_rooted_and_parent_dir_paths() {
    let fixture = Fixture::new();
    for invalid in ["/abs/path.txt", "../outside.txt", "a/../../b.txt"] {
        let result = fixture.context.fingerprint(Path::new(invalid));
        assert!(
            matches!(result, Err(GitError::InvalidPath { .. })),
            "path {invalid:?} must be rejected with InvalidPath, got {result:?}"
        );
    }
    #[cfg(windows)]
    {
        let result = fixture
            .context
            .fingerprint(Path::new("C:\\absolute\\path.txt"));
        assert!(
            matches!(result, Err(GitError::InvalidPath { .. })),
            "Windows absolute path must be rejected, got {result:?}"
        );
        let result = fixture.context.fingerprint(Path::new("C:relative.txt"));
        assert!(
            matches!(result, Err(GitError::InvalidPath { .. })),
            "Windows prefix-only path must be rejected, got {result:?}"
        );
    }
}
