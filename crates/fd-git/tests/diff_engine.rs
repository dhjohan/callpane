//! Tests for the byte-safe line diff engine and text-conversion canonicalization.
//!
//! Line semantics are pinned here: lines split on `\n` only, a trailing `\n`
//! is not a change, a bare `\r` is not a separator, and CRLF vs LF is equal
//! only after `canonicalize` with autocrlf. Repo fixtures use `git init` +
//! `git config` like the other fd-git test suites; the Git CLI is test-only.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use fd_core::SourceRange;
use fd_git::diff::{DiffHunk, EolStyle, TextConversion, canonicalize, diff_lines, is_binary};
use fd_git::{GitError, RepoContext};
use tempfile::TempDir;

fn range(start_byte: usize, end_byte: usize, start_line: usize, end_line: usize) -> SourceRange {
    SourceRange::new(start_byte, end_byte, start_line, end_line).expect("valid test range")
}

#[test]
fn identical_inputs_produce_no_hunks() {
    assert_eq!(
        diff_lines(b"a\nb\n", b"a\nb\n").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
    assert_eq!(
        diff_lines(b"", b"").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
}

#[test]
fn single_changed_line_is_one_hunk_with_exact_ranges() {
    let hunks = diff_lines(b"a\nb\n", b"a\nc\n").expect("diff succeeds");
    assert_eq!(
        hunks,
        vec![DiffHunk {
            old_range: range(2, 4, 2, 2),
            new_range: range(2, 4, 2, 2),
        }]
    );
}

#[test]
fn pure_insertion_between_lines_has_empty_old_range() {
    let hunks = diff_lines(b"a\nc\n", b"a\nb\nc\n").expect("diff succeeds");
    assert_eq!(
        hunks,
        vec![DiffHunk {
            old_range: range(2, 2, 2, 2),
            new_range: range(2, 4, 2, 2),
        }]
    );
}

#[test]
fn pure_deletion_between_lines_has_empty_new_range() {
    let hunks = diff_lines(b"a\nb\nc\n", b"a\nc\n").expect("diff succeeds");
    assert_eq!(
        hunks,
        vec![DiffHunk {
            old_range: range(2, 4, 2, 2),
            new_range: range(2, 2, 2, 2),
        }]
    );
}

#[test]
fn insertion_at_file_boundaries_pins_empty_range_lines() {
    let at_start = diff_lines(b"", b"x\n").expect("diff succeeds");
    assert_eq!(
        at_start,
        vec![DiffHunk {
            old_range: range(0, 0, 1, 1),
            new_range: range(0, 2, 1, 1),
        }]
    );
    let at_end = diff_lines(b"a\n", b"a\nb\n").expect("diff succeeds");
    assert_eq!(
        at_end,
        vec![DiffHunk {
            old_range: range(2, 2, 2, 2),
            new_range: range(2, 4, 2, 2),
        }]
    );
}

#[test]
fn multiple_hunks_are_sorted_and_non_overlapping() {
    let hunks = diff_lines(b"a\nb\nc\nd\ne\n", b"a\nB\nc\nd\nE\n").expect("diff succeeds");
    assert_eq!(
        hunks,
        vec![
            DiffHunk {
                old_range: range(2, 4, 2, 2),
                new_range: range(2, 4, 2, 2),
            },
            DiffHunk {
                old_range: range(8, 10, 5, 5),
                new_range: range(8, 10, 5, 5),
            },
        ]
    );
    for pair in hunks.windows(2) {
        assert!(pair[0].old_range.end_line < pair[1].old_range.start_line);
        assert!(pair[0].new_range.end_line < pair[1].new_range.start_line);
    }
}

#[test]
fn trailing_newline_is_not_a_change() {
    assert_eq!(
        diff_lines(b"a\n", b"a").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
    assert_eq!(
        diff_lines(b"a", b"a\n").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
    assert_eq!(
        diff_lines(b"a\nb\n", b"a\nb").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
}

#[test]
fn bare_carriage_return_is_not_a_line_separator() {
    assert_eq!(
        diff_lines(b"a\rb", b"a\rb").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
    // "a\rb" is ONE line; "a\nb" is TWO lines.
    let hunks = diff_lines(b"a\rb", b"a\nb").expect("diff succeeds");
    assert_eq!(
        hunks,
        vec![DiffHunk {
            old_range: range(0, 3, 1, 1),
            new_range: range(0, 3, 1, 2),
        }]
    );
}

#[test]
fn crlf_vs_lf_is_empty_only_after_canonicalization() {
    let conversion = TextConversion {
        autocrlf: true,
        eol: EolStyle::Native,
    };
    let old = canonicalize(b"a\r\nb\r\n", &conversion);
    let new = canonicalize(b"a\nb\n", &conversion);
    assert_eq!(old, b"a\nb\n");
    assert_eq!(new, b"a\nb\n");
    assert_eq!(
        diff_lines(&old, &new).expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
    // Without canonicalization the CR bytes are line content and differ.
    let raw = diff_lines(b"a\r\nb\r\n", b"a\nb\n").expect("diff succeeds");
    assert_eq!(
        raw,
        vec![DiffHunk {
            old_range: range(0, 6, 1, 2),
            new_range: range(0, 4, 1, 2),
        }]
    );
}

#[test]
fn non_utf8_bytes_diff_on_the_byte_path() {
    assert_eq!(
        diff_lines(b"\xff\xfe\n", b"\xff\xfe\n").expect("diff succeeds"),
        Vec::<DiffHunk>::new()
    );
    // b"\xff\xfe\n" is one 3-byte line; the whole line is the hunk.
    let hunks = diff_lines(b"\xff\xfe\n", b"\xff\xfd\n").expect("diff succeeds");
    assert_eq!(
        hunks,
        vec![DiffHunk {
            old_range: range(0, 3, 1, 1),
            new_range: range(0, 3, 1, 1),
        }]
    );
}

#[test]
fn nul_in_the_first_8000_bytes_is_binary() {
    assert!(is_binary(b"\x00"));
    assert!(is_binary(b"abc\x00def"));
    assert!(!is_binary(b"plain text\n"));
    assert!(!is_binary(b""));
    let mut early_nul = vec![b'a'; 7999];
    early_nul.push(0);
    assert!(is_binary(&early_nul));
    let mut late_nul = vec![b'a'; 8000];
    late_nul.push(0);
    assert!(!is_binary(&late_nul));
}

#[test]
fn binary_content_is_never_converted() {
    let binary = b"a\x00b\r\n";
    assert!(is_binary(binary));
    for conversion in [
        TextConversion::default(),
        TextConversion {
            autocrlf: true,
            eol: EolStyle::Native,
        },
        TextConversion {
            autocrlf: false,
            eol: EolStyle::Lf,
        },
        TextConversion {
            autocrlf: false,
            eol: EolStyle::Crlf,
        },
    ] {
        assert_eq!(canonicalize(binary, &conversion), binary);
    }
}

#[test]
fn eol_lf_without_autocrlf_converts_nothing_and_autocrlf_does() {
    let eol_lf = TextConversion {
        autocrlf: false,
        eol: EolStyle::Lf,
    };
    assert_eq!(
        canonicalize(b"a\r\nb\r\n", &eol_lf),
        b"a\r\nb\r\n".to_vec(),
        "core.eol alone is not a comparison conversion"
    );

    let autocrlf = TextConversion {
        autocrlf: true,
        eol: EolStyle::Lf,
    };
    assert_eq!(
        canonicalize(b"a\r\nb\r\n", &autocrlf),
        b"a\nb\n".to_vec(),
        "autocrlf converts CRLF->LF on every platform"
    );
    assert_eq!(
        canonicalize(b"a\nb\n", &autocrlf),
        b"a\nb\n".to_vec(),
        "LF stays LF under autocrlf"
    );
    assert_eq!(
        canonicalize(b"a\rb\n", &autocrlf),
        b"a\rb\n".to_vec(),
        "bare CR is line content and is never touched"
    );
}

#[test]
fn eol_crlf_without_autocrlf_converts_nothing() {
    // core.eol steers the working directory only and is not a comparison
    // trigger, so autocrlf=false with eol=crlf compares bytes raw.
    let conversion = TextConversion {
        autocrlf: false,
        eol: EolStyle::Crlf,
    };
    assert_eq!(canonicalize(b"a\rb\n", &conversion), b"a\rb\n".to_vec());
    assert_eq!(canonicalize(b"a\r\nb\n", &conversion), b"a\r\nb\n".to_vec());
}

#[test]
fn native_eol_without_autocrlf_converts_nothing_on_either_platform() {
    // The default (no config) is autocrlf=false + native. Comparison must be
    // the identity on both platforms: an OS-dependent conversion here would
    // make default-repo diffs depend on where the tool runs.
    let conversion = TextConversion::default();
    assert!(!conversion.autocrlf);
    assert_eq!(conversion.eol, EolStyle::Native);
    assert_eq!(canonicalize(b"a\r\nb\n", &conversion), b"a\r\nb\n".to_vec());
    assert_eq!(canonicalize(b"a\nb\n", &conversion), b"a\nb\n".to_vec());
}

#[test]
fn autocrlf_converts_crlf_to_lf_on_every_platform() {
    let conversion = TextConversion {
        autocrlf: true,
        eol: EolStyle::Native,
    };
    assert_eq!(canonicalize(b"a\r\nb\n", &conversion), b"a\nb\n".to_vec());
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().to_path_buf();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        Self { _temp: temp, root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    /// Extend the repo-local config with a literal INI fragment (exact casing
    /// and value shape), like the adversarial-config suite does.
    fn extend_config(&self, fragment: &str) {
        let mut config = fs::read_to_string(self.root.join(".git/config")).expect("read config");
        config.push_str(fragment);
        config.push('\n');
        fs::write(self.root.join(".git/config"), config).expect("write config");
    }
}

// The Git CLI is used only for fixture init/config ergonomics. CI has Git
// installed, and these test-only processes are not part of the shipped library.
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
fn repo_without_text_config_uses_defaults() {
    let fixture = Fixture::new();
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert_eq!(
        context.text_conversion().expect("read conversion"),
        TextConversion::default()
    );
}

#[test]
fn valueless_autocrlf_boolean_means_true() {
    let fixture = Fixture::new();
    // A valueless key (an implicit boolean) is true in Git. gix's
    // string_implicit reports it as Some(None), which parses as true.
    let mut config =
        fs::read_to_string(fixture.root().join(".git/config")).expect("read fixture config");
    config.push_str("[core]\nautocrlf\n");
    fs::write(fixture.root().join(".git/config"), config).expect("extend fixture config");

    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert_eq!(
        context.text_conversion().expect("read conversion"),
        TextConversion {
            autocrlf: true,
            ..TextConversion::default()
        }
    );
}

#[test]
fn autocrlf_and_eol_are_both_read_from_repo_config() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "true"]);
    git(fixture.root(), &["config", "core.eol", "lf"]);
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert_eq!(
        context.text_conversion().expect("read conversion"),
        TextConversion {
            autocrlf: true,
            eol: EolStyle::Lf,
        }
    );
}

#[test]
fn autocrlf_input_counts_as_true_and_eol_crlf_is_read() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "input"]);
    git(fixture.root(), &["config", "core.eol", "crlf"]);
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert_eq!(
        context.text_conversion().expect("read conversion"),
        TextConversion {
            autocrlf: true,
            eol: EolStyle::Crlf,
        }
    );
}

#[test]
fn autocrlf_false_with_native_eol_is_read_verbatim() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "false"]);
    git(fixture.root(), &["config", "core.eol", "native"]);
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert_eq!(
        context.text_conversion().expect("read conversion"),
        TextConversion {
            autocrlf: false,
            eol: EolStyle::Native,
        }
    );
}

#[test]
fn unknown_eol_value_fails_closed() {
    let fixture = Fixture::new();
    fixture.extend_config("[core]\n\teol = not-a-real-eol\n");
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert!(
        matches!(context.text_conversion(), Err(GitError::Git { .. })),
        "an unrecognized core.eol must fail closed"
    );
}

#[test]
fn unknown_autocrlf_value_fails_closed() {
    let fixture = Fixture::new();
    fixture.extend_config("[core]\n\tautocrlf = maybe\n");
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");
    assert!(
        matches!(context.text_conversion(), Err(GitError::Git { .. })),
        "an unrecognized core.autocrlf must fail closed"
    );
}
