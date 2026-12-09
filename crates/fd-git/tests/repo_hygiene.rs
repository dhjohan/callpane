use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use fd_git::{GitError, RepoContext};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().to_path_buf();
        gix::init(&root).expect("initialize fixture in process");
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        let fixture = Self { _temp: temp, root };
        fixture.commit("initial\n", "initial commit");
        fixture
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn commit(&self, contents: &str, message: &str) -> gix::ObjectId {
        fs::write(self.root.join("fixture.txt"), contents).expect("write fixture file");
        git(self.root(), &["add", "fixture.txt"]);
        git(self.root(), &["commit", "-m", message]);
        let hex = git(self.root(), &["rev-parse", "HEAD"]);
        gix::ObjectId::from_hex(hex.as_bytes()).expect("parse fixture commit ID")
    }
}

// The Git CLI is used only for fixture commits, tags, and config ergonomics. CI has
// Git installed, and these test-only processes are not part of the shipped library.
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

fn assert_refused(root: &Path, expected: &[&str]) {
    let error = match RepoContext::discover(root) {
        Err(error) => error,
        Ok(context) => context
            .open()
            .expect_err("external filter configuration must be refused"),
    };
    assert_eq!(
        error,
        GitError::UnsafeRepositoryConfig {
            offending: expected.iter().map(|key| (*key).to_owned()).collect(),
        }
    );
}

#[test]
fn normal_repository_opens() {
    let fixture = Fixture::new();
    let context = RepoContext::discover(fixture.root()).expect("discover normal repository");
    context.open().expect("open normal repository");
    assert_eq!(context.path(), fixture.root());
    assert_eq!(context.git_dir(), fixture.root().join(".git"));
}

#[test]
fn built_in_text_conversion_is_allowed() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "true"]);
    git(fixture.root(), &["config", "core.eol", "lf"]);
    fs::write(fixture.root().join(".gitattributes"), "* text=auto\n")
        .expect("write built-in text attributes");
    RepoContext::discover(fixture.root())
        .and_then(|context| context.open())
        .expect("built-in text conversion must remain allowed");
}

#[test]
fn lfs_clean_driver_is_refused() {
    let fixture = Fixture::new();
    git(
        fixture.root(),
        &["config", "filter.lfs.clean", "git-lfs clean -- %f"],
    );
    assert_refused(fixture.root(), &["filter.lfs.clean"]);
}

#[test]
fn process_driver_is_refused() {
    let fixture = Fixture::new();
    git(
        fixture.root(),
        &["config", "filter.x.process", "inert-filter-process"],
    );
    assert_refused(fixture.root(), &["filter.x.process"]);
}

#[test]
fn all_offending_driver_keys_are_sorted() {
    let fixture = Fixture::new();
    git(
        fixture.root(),
        &["config", "filter.x.smudge", "inert-filter-smudge"],
    );
    git(
        fixture.root(),
        &["config", "filter.x.clean", "inert-filter-clean"],
    );
    assert_refused(fixture.root(), &["filter.x.clean", "filter.x.smudge"]);
}

#[test]
fn revisions_pin_to_peeled_commit_ids() {
    let fixture = Fixture::new();
    let first = gix::ObjectId::from_hex(git(fixture.root(), &["rev-parse", "HEAD"]).as_bytes())
        .expect("parse first commit ID");
    let head = fixture.commit("second\n", "second commit");
    git(fixture.root(), &["tag", "-a", "v1", "-m", "version 1"]);
    let context = RepoContext::discover(fixture.root()).expect("discover repository");

    assert_eq!(context.pinned_commit("HEAD"), Ok(head));
    assert_eq!(context.pinned_commit(&head.to_string()), Ok(head));
    assert_eq!(context.pinned_commit("v1"), Ok(head));
    assert_eq!(context.pinned_commit("HEAD~1"), Ok(first));
    assert_eq!(context.pinned_commit("HEAD^"), Ok(first));
}

#[test]
fn unknown_revision_is_typed_error() {
    let fixture = Fixture::new();
    let context = RepoContext::discover(fixture.root()).expect("discover repository");
    match context.pinned_commit("does-not-exist") {
        Err(GitError::RevisionNotFound { revspec, reason }) => {
            assert_eq!(revspec, "does-not-exist");
            assert!(!reason.is_empty());
        }
        other => panic!("unexpected revision result: {other:?}"),
    }
}

#[test]
fn discovery_from_nested_directory_finds_root() {
    let fixture = Fixture::new();
    let nested = fixture.root().join("one/two/three");
    fs::create_dir_all(&nested).expect("create nested directories");
    let context = RepoContext::discover(&nested).expect("discover from nested directory");
    assert_eq!(context.path(), fixture.root());
}

#[test]
fn missing_repository_is_typed_error() {
    let temp = tempfile::tempdir().expect("create non-repository directory");
    match RepoContext::discover(temp.path()) {
        Err(GitError::RepositoryNotFound { start }) => {
            assert_eq!(start, temp.path().display().to_string());
        }
        other => panic!("unexpected discovery result: {other:?}"),
    }
}

#[test]
fn reopen_observes_external_commit() {
    let fixture = Fixture::new();
    let context = RepoContext::discover(fixture.root()).expect("discover repository");
    let first_handle = context.open().expect("first open");
    let first = first_handle
        .rev_parse_single("HEAD")
        .expect("resolve first HEAD")
        .detach();
    drop(first_handle);

    let second = fixture.commit("external\n", "external commit");
    let second_handle = context.open().expect("second open");
    let observed = second_handle
        .rev_parse_single("HEAD")
        .expect("resolve second HEAD")
        .detach();
    assert_ne!(first, second);
    assert_eq!(observed, second);
    assert_eq!(context.pinned_commit("HEAD"), Ok(second));
}

#[test]
fn uninspectable_configuration_fails_closed() {
    let fixture = Fixture::new();
    let context = RepoContext::discover(fixture.root()).expect("discover valid repository");
    fs::write(context.git_dir().join("config"), "[core\n").expect("corrupt fixture configuration");
    let error = context
        .open()
        .expect_err("malformed configuration must not silently open");
    assert!(
        matches!(error, GitError::Io(_)),
        "strict config failure must be a typed Io error, got {error:?}"
    );
}

#[test]
fn corrupt_configuration_fails_closed_even_at_discovery() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join(".git/config"), "[core\n").expect("corrupt fixture config");
    assert!(
        RepoContext::discover(fixture.root()).is_err(),
        "malformed configuration must fail closed during discovery too"
    );
}
