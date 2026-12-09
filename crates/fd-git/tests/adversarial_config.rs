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
