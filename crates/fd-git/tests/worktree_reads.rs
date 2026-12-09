//! Integration tests for byte-safe worktree reads.
//!
//! The Git CLI is used only for fixture setup (`git init`); CI has Git
//! installed, and these test-only processes are not part of the shipped
//! library.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use fd_git::{GitError, MAX_WORKTREE_FILE_BYTES, RepoContext, WorktreeContent};
use tempfile::TempDir;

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

#[cfg(unix)]
fn symlink(original: &Path, link: &Path) {
    std::os::unix::fs::symlink(original, link).expect("create fixture symlink");
}

#[cfg(windows)]
fn symlink(original: &Path, link: &Path) {
    std::os::windows::fs::symlink_file(original, link).expect("create fixture symlink");
}

#[test]
fn regular_file_returns_exact_bytes() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("file.txt"), b"hello worktree\n").expect("write fixture file");
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("file.txt"), MAX_WORKTREE_FILE_BYTES),
        Ok(WorktreeContent::File(b"hello worktree\n".to_vec()))
    );
}

#[test]
fn non_utf8_file_bytes_stay_byte_identical() {
    let fixture = Fixture::new();
    let bytes: &[u8] = &[0x66, 0x6f, 0x80, 0xff, 0xfe, 0x00, 0x61];
    fs::write(fixture.root().join("blob.bin"), bytes).expect("write non-UTF-8 fixture file");
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("blob.bin"), MAX_WORKTREE_FILE_BYTES),
        Ok(WorktreeContent::File(bytes.to_vec()))
    );
}

#[test]
fn missing_file_is_missing() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("absent.txt"), MAX_WORKTREE_FILE_BYTES),
        Ok(WorktreeContent::Missing)
    );
}

#[test]
fn missing_file_inside_missing_directory_is_missing() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.context.read_worktree_entry(
            Path::new("no/such/directory/file.txt"),
            MAX_WORKTREE_FILE_BYTES
        ),
        Ok(WorktreeContent::Missing)
    );
}

#[test]
fn symlink_returns_target_bytes_not_linked_content() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("target.txt"), b"target content")
        .expect("write symlink target file");
    symlink(Path::new("target.txt"), &fixture.root().join("link"));
    let result = fixture
        .context
        .read_worktree_entry(Path::new("link"), MAX_WORKTREE_FILE_BYTES);
    assert_eq!(
        result,
        Ok(WorktreeContent::Symlink(b"target.txt".to_vec())),
        "a symlink must yield its own target bytes, not the linked file's content"
    );
    assert_ne!(
        result,
        Ok(WorktreeContent::File(b"target content".to_vec()))
    );
}

#[test]
fn broken_symlink_returns_target_bytes() {
    let fixture = Fixture::new();
    symlink(
        Path::new("missing-target.txt"),
        &fixture.root().join("broken"),
    );
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("broken"), MAX_WORKTREE_FILE_BYTES),
        Ok(WorktreeContent::Symlink(b"missing-target.txt".to_vec()))
    );
}

#[test]
fn oversized_file_is_too_large_without_reading() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("big.bin"), b"12345").expect("write oversized fixture file");
    assert_eq!(
        fixture.context.read_worktree_entry(Path::new("big.bin"), 4),
        Ok(WorktreeContent::TooLarge),
        "the budget is checked from metadata before any read, so no bytes are materialized"
    );
}

#[test]
fn budget_equal_to_file_size_still_reads() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("exact.bin"), b"abcd").expect("write boundary fixture file");
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("exact.bin"), 4),
        Ok(WorktreeContent::File(b"abcd".to_vec())),
        "only a length strictly greater than the budget is too large"
    );
}

#[test]
fn directory_is_a_typed_io_error() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root().join("subdir")).expect("create fixture directory");
    let error = fixture
        .context
        .read_worktree_entry(Path::new("subdir"), MAX_WORKTREE_FILE_BYTES)
        .expect_err("a directory is not a file or symlink");
    assert!(
        matches!(error, GitError::Io(ref message) if message.contains("not a file or symlink")),
        "expected a typed Io error, got {error:?}"
    );
}

#[test]
fn parent_dir_component_is_invalid_path() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("../escape.txt"), MAX_WORKTREE_FILE_BYTES),
        Err(GitError::InvalidPath {
            path: "../escape.txt".to_owned()
        })
    );
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(Path::new("sub/../../escape.txt"), MAX_WORKTREE_FILE_BYTES),
        Err(GitError::InvalidPath {
            path: Path::new("sub/../../escape.txt").display().to_string()
        })
    );
}

#[test]
fn absolute_path_is_invalid_path() {
    let fixture = Fixture::new();
    let absolute = fixture.root().join("file.txt");
    assert!(absolute.is_absolute());
    assert_eq!(
        fixture
            .context
            .read_worktree_entry(&absolute, MAX_WORKTREE_FILE_BYTES),
        Err(GitError::InvalidPath {
            path: absolute.display().to_string()
        })
    );
}

// Permission failures must propagate as typed errors; no HEAD or index content
// may be substituted. Only Unix can reliably produce EACCES via chmod 000, so
// this test does not exist on Windows.
#[cfg(unix)]
#[test]
fn unreadable_file_propagates_io_error() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let file = fixture.root().join("secret.txt");
    fs::write(&file, b"secret").expect("write protected fixture file");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).expect("chmod fixture file");
    let result = fixture
        .context
        .read_worktree_entry(Path::new("secret.txt"), MAX_WORKTREE_FILE_BYTES);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644))
        .expect("restore fixture file permissions");
    assert!(
        matches!(result, Err(GitError::Io(_))),
        "a permission-denied read must propagate as Io, got {result:?}"
    );
}

#[cfg(windows)]
#[test]
fn rooted_and_prefix_paths_are_invalid_path() {
    // `\foo` is rooted but not absolute, and `C:foo` carries a prefix
    // without a root: both make `Path::join` discard the worktree base,
    // so both must be rejected. Neither form can appear in a Git-derived
    // path, but the validation's claim is 'worktree-relative', and a
    // caller-supplied string must not be able to escape it.
    let fixture = Fixture::new();
    for path in [Path::new("\\foo"), Path::new("C:foo")] {
        let error = fixture
            .context
            .read_worktree_entry(path, MAX_WORKTREE_FILE_BYTES)
            .expect_err("rooted and prefix-only paths must be rejected");
        assert_eq!(
            error,
            GitError::InvalidPath {
                path: path.display().to_string(),
            },
            "{path:?}"
        );
    }
}
