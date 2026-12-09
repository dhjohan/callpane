//! Adversarial regression tests for repository-opening hygiene.
//!
//! These exist because the security question is not "does the happy path
//! work" but "can an untrusted repository sneak a filter driver past the
//! policy, or make an unusable revision panic". Each test writes the exact
//! bytes into `.git/config` so casing and multi-valued keys are controlled.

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
    /// A repository whose config is extended with the given literal INI
    /// fragments (written directly, so casing and value shape are exact).
    fn new(config_fragments: &[&str]) -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let root = temp.path().to_path_buf();
        let status = Command::new("git")
            .current_dir(&root)
            .args(["init", "-q"])
            .status()
            .expect("initialize fixture in process");
        assert!(status.success(), "git init must succeed");
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        fs::write(root.join("fixture.txt"), "one\n").expect("write fixture file");
        git(&root, &["add", "fixture.txt"]);
        git(&root, &["commit", "-q", "-m", "initial commit"]);
        for fragment in config_fragments {
            let mut config =
                fs::read_to_string(root.join(".git/config")).expect("read fixture config");
            config.push_str(fragment);
            config.push('\n');
            fs::write(root.join(".git/config"), config).expect("extend fixture config");
        }
        Self { _temp: temp, root }
    }

    fn root(&self) -> &Path {
        &self.root
    }
}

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
fn upper_case_section_and_key_names_cannot_evade_the_policy() {
    let fixture = Fixture::new(&[
        "[FILTER \"upper\"]\n\tCLEAN = /bin/echo hi\n",
        "[Filter \"mixed\"]\n\tSmUdGe = /bin/echo hi\n",
    ]);

    let error = match RepoContext::discover(fixture.root()) {
        Err(error) => error,
        Ok(_) => panic!("upper-case filter declaration must be refused, not opened"),
    };

    assert_eq!(
        error,
        GitError::UnsafeRepositoryConfig {
            offending: vec![
                "filter.mixed.smudge".to_owned(),
                "filter.upper.clean".to_owned(),
            ],
        }
    );
}

#[test]
fn multi_valued_driver_keys_are_refused() {
    let fixture =
        Fixture::new(&["[filter \"multi\"]\n\tclean = /bin/echo one\n\tclean = /bin/echo two\n"]);

    let error = RepoContext::discover(fixture.root())
        .expect_err("multi-valued filter driver must be refused");

    assert_eq!(
        error,
        GitError::UnsafeRepositoryConfig {
            offending: vec!["filter.multi.clean".to_owned()],
        }
    );
}

#[test]
fn empty_driver_values_select_no_command_and_stay_allowed() {
    let fixture = Fixture::new(&["[filter \"empty\"]\n\tclean =\n"]);

    RepoContext::discover(fixture.root())
        .and_then(|context| context.open())
        .expect("an empty filter value selects no command and must not be refused");
}

#[test]
fn non_commit_revisions_error_instead_of_panicking() {
    let fixture = Fixture::new(&[]);
    let context = RepoContext::discover(fixture.root()).expect("discover fixture");

    for revspec in ["HEAD^{tree}", "HEAD:fixture.txt"] {
        match context.pinned_commit(revspec) {
            Err(GitError::RevisionNotFound {
                revspec: reported, ..
            }) => {
                assert_eq!(reported, revspec);
            }
            other => panic!("revision {revspec:?} produced {other:?}"),
        }
    }
}

#[test]
fn required_driver_key_is_refused() {
    let fixture = Fixture::new(&["[filter \"req\"]\n\trequired = true\n"]);

    assert_eq!(
        RepoContext::discover(fixture.root()).expect_err("filter.required must be refused"),
        GitError::UnsafeRepositoryConfig {
            offending: vec!["filter.req.required".to_owned()],
        }
    );
}

#[test]
fn legacy_dotted_filter_header_is_refused() {
    let fixture = Fixture::new(&["[filter.dotted]\n\tclean = /bin/echo hi\n"]);

    assert_eq!(
        RepoContext::discover(fixture.root())
            .expect_err("legacy dotted filter header must be refused"),
        GitError::UnsafeRepositoryConfig {
            offending: vec!["filter.dotted.clean".to_owned()],
        }
    );
}

#[test]
fn included_config_cannot_hide_a_driver_because_includes_are_not_followed() {
    let included = Fixture::new(&["[filter \"hidden\"]\n\tprocess = /bin/echo hi\n"]);
    let temp = tempfile::tempdir().expect("create fixture directory");
    let root = temp.path().to_path_buf();
    let status = Command::new("git")
        .current_dir(&root)
        .args(["init", "-q"])
        .status()
        .expect("initialize fixture in process");
    assert!(status.success(), "git init must succeed");
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(root.join("fixture.txt"), "one\n").expect("write fixture file");
    git(&root, &["add", "fixture.txt"]);
    git(&root, &["commit", "-q", "-m", "initial"]);
    // Point at a config file that declares an external driver. gix opens with
    // includes disabled (no_follow), so this declaration is never loaded and
    // never executable: the repository opens. If gix ever starts following
    // includes, this test fails and the safety argument must be revisited.
    let included_path = included.root().join(".git/config");
    git(
        &root,
        &[
            "config",
            "include.path",
            included_path.to_string_lossy().as_ref(),
        ],
    );

    RepoContext::discover(&root)
        .and_then(|context| context.open())
        .expect("an unfollowed include cannot execute or hide a driver; the repo must open");
}

#[test]
fn non_utf8_filter_subsection_name_fails_closed() {
    let temp = tempfile::tempdir().expect("create fixture directory");
    let root = temp.path().to_path_buf();
    let status = Command::new("git")
        .current_dir(&root)
        .args(["init", "-q"])
        .status()
        .expect("initialize fixture in process");
    assert!(status.success(), "git init must succeed");
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(root.join("fixture.txt"), "one\n").expect("write fixture file");
    git(&root, &["add", "fixture.txt"]);
    git(&root, &["commit", "-q", "-m", "initial"]);
    // Raw non-UTF-8 bytes in a quoted subsection name: the policy must fail
    // closed rather than skip the section.
    let mut config = fs::read(root.join(".git/config")).expect("read config");
    config.extend_from_slice(b"[filter \"\xff\xfe\"]\n\tclean = /bin/echo hi\n");
    fs::write(root.join(".git/config"), config).expect("write config");

    RepoContext::discover(&root).expect_err("non-UTF-8 filter subsection must fail closed");
}

#[test]
fn bare_repository_is_a_typed_error() {
    let temp = tempfile::tempdir().expect("create fixture directory");
    let root = temp.path().to_path_buf();
    let status = Command::new("git")
        .current_dir(&root)
        .args(["init", "--bare", "-q"])
        .status()
        .expect("initialize bare fixture in process");
    assert!(status.success(), "git init --bare must succeed");

    assert_eq!(
        RepoContext::discover(&root).expect_err("bare repository has no worktree"),
        GitError::BareRepository
    );
}
