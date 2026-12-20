//! Tests for the deterministic committed-range manifest and session identity.
//!
//! Repo fixtures use `git init` + `git config` + `git commit` like the other
//! fd-git test suites; the Git CLI is test-only. Trees with non-UTF-8 or
//! `.git` entry names are crafted from raw bytes fed to `git hash-object -t
//! tree -w --stdin`, because the Windows Git CLI cannot create such file
//! names itself; `git commit-tree` then references the crafted tree.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use fd_core::{DiffTarget, Language};
use fd_git::manifest::{ChangeStatus, EngineSessionSnapshot, FileChange, Manifest};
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
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        Self { _temp: temp, root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn context(&self) -> RepoContext {
        RepoContext::discover(self.root()).expect("discover fixture repository")
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(path, bytes).expect("write fixture file");
    }

    /// Stage everything and commit, returning the new commit OID.
    fn commit_all(&self, message: &str) -> String {
        git(&self.root, &["add", "-A"]);
        self.commit_staged(message)
    }

    /// Commit the index as staged, returning the new commit OID.
    fn commit_staged(&self, message: &str) -> String {
        git(&self.root, &["commit", "-q", "-m", message]);
        git(&self.root, &["rev-parse", "HEAD"])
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

/// Like [`git`], but feeds raw bytes to the command's stdin (used for
/// `hash-object -w --stdin`, so non-UTF-8 tree bytes never pass through a
/// file name or a shell).
fn git_stdin(root: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fixture Git command");
    child
        .stdin
        .take()
        .expect("open fixture stdin")
        .write_all(input)
        .expect("write fixture stdin");
    let output = child.wait_with_output().expect("wait for fixture Git");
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

/// Encode one raw tree entry: `<mode> SP <name> NUL <20-byte object id>`.
fn tree_entry_bytes(mode: &[u8], name: &[u8], oid_hex: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(mode);
    out.push(b' ');
    out.extend_from_slice(name);
    out.push(0);
    out.extend_from_slice(&hex_bytes(oid_hex));
    out
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("valid hex pair"))
        .collect()
}

fn oid(hex: &str) -> gix::ObjectId {
    gix::ObjectId::from_hex(hex.as_bytes()).expect("valid hex object id")
}

fn entry<'a>(manifest: &'a Manifest, path: &[u8]) -> &'a FileChange {
    manifest
        .entries
        .iter()
        .find(|entry| entry.path == path)
        .expect("entry present in manifest")
}

#[test]
fn changed_files_are_reported_with_status_language_and_rename_old_path() {
    let fixture = Fixture::new();
    fixture.write("mod.rs", b"fn a() {}\n");
    fixture.write("del.rs", b"fn d() {}\n");
    fixture.write("ren.rs", b"fn r() {}\n");
    fixture.write("typ.rs", b"fn t() {}\n");
    fixture.write("keep.rs", b"fn k() {}\n");
    let c1 = fixture.commit_all("base");

    fixture.write("mod.rs", b"fn a() { 1 }\n");
    git(fixture.root(), &["rm", "-q", "del.rs"]);
    git(fixture.root(), &["mv", "ren.rs", "moved.rs"]);
    // Turn typ.rs into a symlink entry in the index (no worktree symlink
    // needed, which keeps the fixture portable to Windows). The commit must
    // not run `git add -A`, or the worktree file would replace the entry.
    let link_blob = git_stdin(
        fixture.root(),
        &["hash-object", "-w", "--stdin"],
        b"keep.rs",
    );
    git(fixture.root(), &["rm", "-q", "--cached", "typ.rs"]);
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{link_blob},typ.rs"),
        ],
    );
    fixture.write("new.py", b"def f():\n    pass\n");
    git(fixture.root(), &["add", "mod.rs", "new.py"]);
    let c2 = fixture.commit_staged("change");

    let manifest = fixture
        .context()
        .range_manifest(&c1, &c2)
        .expect("range manifest");
    assert_eq!(manifest.from, oid(&c1));
    assert_eq!(manifest.to, oid(&c2));

    // Deterministic order: canonical path bytes.
    let paths: Vec<&[u8]> = manifest.entries.iter().map(|e| e.path.as_slice()).collect();
    assert!(
        paths.windows(2).all(|pair| pair[0] < pair[1]),
        "entries must be sorted by path bytes: {paths:?}"
    );

    assert_eq!(manifest.entries.len(), 5);
    let moved = entry(&manifest, b"moved.rs");
    assert_eq!(moved.status, ChangeStatus::Renamed);
    assert_eq!(moved.old_path.as_deref(), Some(b"ren.rs".as_slice()));
    assert_eq!(moved.language, Language::Rust);
    assert!(!moved.binary);
    assert_eq!(entry(&manifest, b"mod.rs").status, ChangeStatus::Modified);
    assert_eq!(entry(&manifest, b"del.rs").status, ChangeStatus::Deleted);
    assert_eq!(
        entry(&manifest, b"typ.rs").status,
        ChangeStatus::TypeChanged
    );
    let added = entry(&manifest, b"new.py");
    assert_eq!(added.status, ChangeStatus::Added);
    assert_eq!(added.old_path, None);
    assert_eq!(added.language, Language::Python);
    assert!(
        !manifest.entries.iter().any(|e| e.path == b"keep.rs"),
        "unchanged files do not appear"
    );
}

#[test]
fn rename_with_content_change_is_delete_plus_add_not_renamed() {
    // Rename detection is exact-blob only (gix Rewrites with percentage:
    // None): a moved file whose content also changed is NOT a rename.
    let fixture = Fixture::new();
    fixture.write("ren2.rs", b"same\n");
    let c1 = fixture.commit_all("base");
    git(fixture.root(), &["mv", "ren2.rs", "moved2.rs"]);
    fixture.write("moved2.rs", b"same but changed\n");
    let c2 = fixture.commit_all("change");

    let manifest = fixture
        .context()
        .range_manifest(&c1, &c2)
        .expect("range manifest");
    assert_eq!(manifest.entries.len(), 2);
    assert_eq!(entry(&manifest, b"moved2.rs").status, ChangeStatus::Added);
    assert_eq!(entry(&manifest, b"moved2.rs").old_path, None);
    assert_eq!(entry(&manifest, b"ren2.rs").status, ChangeStatus::Deleted);
    assert!(
        !manifest
            .entries
            .iter()
            .any(|e| e.status == ChangeStatus::Renamed)
    );
}

#[test]
fn manifest_is_deterministic_across_repeated_builds() {
    let fixture = Fixture::new();
    fixture.write("Z.rs", b"fn z() {}\n");
    fixture.write("a.rs", b"fn a() {}\n");
    fixture.write("sub/dir.rs", b"fn d() {}\n");
    fixture.write("sub/b.py", b"def b(): pass\n");
    let c1 = fixture.commit_all("base");
    fixture.write("a.rs", b"fn a() { 2 }\n");
    fixture.write("sub/new.go", b"package sub\n");
    fs::remove_file(fixture.root().join("Z.rs")).expect("remove fixture file");
    let c2 = fixture.commit_all("change");

    let context = fixture.context();
    let first = context.range_manifest(&c1, &c2).expect("first manifest");
    let second = context.range_manifest(&c1, &c2).expect("second manifest");
    assert_eq!(first, second);
    let paths: Vec<&[u8]> = first.entries.iter().map(|e| e.path.as_slice()).collect();
    assert_eq!(
        paths,
        vec![
            b"Z.rs".as_slice(),
            b"a.rs".as_slice(),
            b"sub/new.go".as_slice(),
        ],
        "byte ordering puts uppercase before lowercase; only changed files appear"
    );
}

#[test]
fn annotated_tag_endpoint_peels_to_its_commit() {
    let fixture = Fixture::new();
    fixture.write("file.rs", b"fn f() {}\n");
    let c1 = fixture.commit_all("base");
    git(fixture.root(), &["tag", "-a", "-m", "release", "v1"]);
    fixture.write("file.rs", b"fn f() { 1 }\n");
    let c2 = fixture.commit_all("change");

    let manifest = fixture
        .context()
        .range_manifest("v1", "HEAD")
        .expect("range manifest");
    let peeled = git(fixture.root(), &["rev-parse", "v1^{commit}"]);
    assert_eq!(manifest.from, oid(&peeled));
    assert_eq!(manifest.from, oid(&c1));
    assert_eq!(manifest.to, oid(&c2));
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(entry(&manifest, b"file.rs").status, ChangeStatus::Modified);
}

#[test]
fn worktree_mutation_after_pinning_does_not_change_the_range_manifest() {
    let fixture = Fixture::new();
    fixture.write("mod.rs", b"v1\n");
    let c1 = fixture.commit_all("base");
    fixture.write("mod.rs", b"v2\n");
    let c2 = fixture.commit_all("change");

    let context = fixture.context();
    let pinned = context.range_manifest(&c1, &c2).expect("pinned manifest");

    // Move HEAD and dirty the worktree AFTER the range was opened.
    fixture.write("mod.rs", b"v3\n");
    fixture.write("untracked.txt", b"noise\n");
    let c3 = fixture.commit_all("later");

    let again = context
        .range_manifest(&c1, &c2)
        .expect("same range rebuilt");
    assert_eq!(
        pinned, again,
        "committed-range manifests are pinned to their OIDs"
    );

    let later = context.range_manifest(&c2, &c3).expect("later range");
    assert_eq!(later.from, oid(&c2));
    assert_eq!(later.to, oid(&c3));
    assert_eq!(entry(&later, b"mod.rs").status, ChangeStatus::Modified);
}

#[test]
fn no_git_entries_appear_in_output() {
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn b() {}\n");
    let c0 = fixture.commit_all("base");

    // Craft a tree containing a `.git` entry plus one normal file, fed as
    // raw bytes so no `.git` file name ever exists on disk.
    let dot_git_blob = git_stdin(fixture.root(), &["hash-object", "-w", "--stdin"], b"fake\n");
    let added_blob = git_stdin(
        fixture.root(),
        &["hash-object", "-w", "--stdin"],
        b"added\n",
    );
    let mut tree = tree_entry_bytes(b"100644", b".git", &dot_git_blob);
    tree.extend_from_slice(&tree_entry_bytes(b"100644", b"added.txt", &added_blob));
    // `--literally` writes the tree despite fsck's hasDotgit check; a real
    // checkout would never contain a `.git` entry, but a crafted tree can.
    let tree_oid = git_stdin(
        fixture.root(),
        &["hash-object", "--literally", "-w", "-t", "tree", "--stdin"],
        &tree,
    );
    let c1 = git(
        fixture.root(),
        &["commit-tree", &tree_oid, "-p", &c0, "-m", "crafted"],
    );

    let manifest = fixture
        .context()
        .range_manifest(&c0, &c1)
        .expect("range manifest");
    // base.rs is deleted and added.txt is added; the crafted `.git` entry
    // must not appear.
    assert_eq!(manifest.entries.len(), 2);
    assert_eq!(manifest.entries[0].path, b"added.txt");
    assert_eq!(manifest.entries[0].status, ChangeStatus::Added);
    assert_eq!(manifest.entries[1].path, b"base.rs");
    assert_eq!(manifest.entries[1].status, ChangeStatus::Deleted);
    assert!(
        manifest
            .entries
            .iter()
            .all(|e| !e.path.starts_with(b".git"))
    );
}

#[test]
fn non_utf8_paths_sharing_a_lossy_label_are_a_typed_error() {
    // b"a\xfe" and b"a\xff" are distinct canonical paths but both render
    // lossily as "a\u{FFFD}". The tree is crafted from raw bytes because the
    // Windows Git CLI cannot create non-UTF-8 file names.
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn b() {}\n");
    let c0 = fixture.commit_all("base");

    let blob = git_stdin(
        fixture.root(),
        &["hash-object", "-w", "--stdin"],
        b"content\n",
    );
    let mut tree = tree_entry_bytes(b"100644", b"a\xfe", &blob);
    tree.extend_from_slice(&tree_entry_bytes(b"100644", b"a\xff", &blob));
    let tree_oid = git_stdin(
        fixture.root(),
        &["hash-object", "-w", "-t", "tree", "--stdin"],
        &tree,
    );
    let c1 = git(
        fixture.root(),
        &["commit-tree", &tree_oid, "-p", &c0, "-m", "crafted"],
    );

    let result = fixture.context().range_manifest(&c0, &c1);
    match result {
        Err(GitError::AmbiguousDisplayPath { label, paths }) => {
            assert_eq!(label, "a\u{FFFD}");
            assert_eq!(paths, vec![b"a\xfe".to_vec(), b"a\xff".to_vec()]);
        }
        other => panic!("expected AmbiguousDisplayPath, got {other:?}"),
    }
}

#[test]
fn binary_flag_sniffs_the_new_side_and_the_old_side_of_deletions() {
    let fixture = Fixture::new();
    fixture.write("bin.dat", b"\x00\x01\x02binary");
    fixture.write("text.rs", b"hello\n");
    fixture.write("gone.dat", b"\x00gone");
    let c1 = fixture.commit_all("base");
    fixture.write("bin.dat", b"\x00\xffstill binary");
    fixture.write("text.rs", b"hello again\n");
    fs::remove_file(fixture.root().join("gone.dat")).expect("remove fixture file");
    let c2 = fixture.commit_all("change");

    let manifest = fixture
        .context()
        .range_manifest(&c1, &c2)
        .expect("range manifest");
    assert_eq!(entry(&manifest, b"bin.dat").status, ChangeStatus::Modified);
    assert!(entry(&manifest, b"bin.dat").binary);
    assert!(!entry(&manifest, b"text.rs").binary);
    let gone = entry(&manifest, b"gone.dat");
    assert_eq!(gone.status, ChangeStatus::Deleted);
    assert!(gone.binary, "deletions sniff the old blob");
}

#[test]
fn identical_endpoints_produce_an_empty_manifest() {
    let fixture = Fixture::new();
    fixture.write("file.rs", b"fn f() {}\n");
    let c1 = fixture.commit_all("base");

    let manifest = fixture
        .context()
        .range_manifest(&c1, &c1)
        .expect("range manifest");
    assert_eq!(manifest.from, oid(&c1));
    assert_eq!(manifest.to, oid(&c1));
    assert!(manifest.entries.is_empty());
}

#[test]
fn snapshot_identity_distinguishes_generation_and_complete_target_identity() {
    let manifest = Arc::new(fd_git::manifest::SessionManifest::Range(Manifest {
        from: oid("1111111111111111111111111111111111111111"),
        to: oid("2222222222222222222222222222222222222222"),
        entries: Vec::new(),
        notices: Vec::new(),
    }));
    let make = |target: DiffTarget, generation: u64| EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo"),
        target,
        generation,
        manifest: Arc::clone(&manifest),
    };
    let local_untracked = make(
        DiffTarget::Local {
            base_commit: None,
            include_untracked: true,
        },
        1,
    );
    let local_no_untracked = make(
        DiffTarget::Local {
            base_commit: None,
            include_untracked: false,
        },
        1,
    );
    assert_ne!(
        local_untracked.identity(),
        local_no_untracked.identity(),
        "include_untracked true vs false must differ in identity"
    );
    // Canary: same human label, different semantic fields.
    let local_default_base = make(
        DiffTarget::Local {
            base_commit: None,
            include_untracked: false,
        },
        1,
    );
    let local_explicit_head = make(
        DiffTarget::Local {
            base_commit: Some("HEAD".to_owned()),
            include_untracked: false,
        },
        1,
    );
    assert_eq!(
        local_default_base.target.label(),
        local_explicit_head.target.label()
    );
    assert_ne!(
        local_default_base.identity(),
        local_explicit_head.identity(),
        "same label but base_commit None vs Some(\"HEAD\") must differ in identity"
    );

    let next_generation = make(
        DiffTarget::Local {
            base_commit: None,
            include_untracked: true,
        },
        2,
    );
    assert_ne!(
        local_untracked.identity(),
        next_generation.identity(),
        "different generations must yield different identities"
    );

    let range = make(
        DiffTarget::Range {
            from: "a".to_owned(),
            to: "b".to_owned(),
        },
        1,
    );
    assert_ne!(local_untracked.identity(), range.identity());

    let identity = local_untracked.identity();
    assert!(identity.contains(&local_untracked.target.identity_key()));
    assert!(identity.contains("generation=1"));
}

#[test]
fn snapshot_identity_names_the_exact_pinned_oids() {
    let make_manifest = |from: &str, to: &str| {
        Arc::new(fd_git::manifest::SessionManifest::Range(Manifest {
            from: oid(from),
            to: oid(to),
            entries: Vec::new(),
            notices: Vec::new(),
        }))
    };
    let range_target = DiffTarget::Range {
        from: "a".to_owned(),
        to: "b".to_owned(),
    };
    let range = EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo"),
        target: range_target,
        generation: 1,
        manifest: make_manifest(
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
        ),
    };
    let moved_range = EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo"),
        target: range.target.clone(),
        generation: 1,
        manifest: make_manifest(
            "3333333333333333333333333333333333333333",
            "4444444444444444444444444444444444444444",
        ),
    };
    assert_ne!(
        range.identity(),
        moved_range.identity(),
        "the same revision names resolving to different OIDs must not share identity"
    );
    assert!(range.identity().contains(
        "revisions=1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
    ));

    let local_target = DiffTarget::Local {
        base_commit: None,
        include_untracked: true,
    };
    let local = EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo"),
        target: local_target.clone(),
        generation: 1,
        manifest: Arc::new(fd_git::manifest::SessionManifest::Local(
            fd_git::local::LocalManifest {
                base: oid("1111111111111111111111111111111111111111"),
                entries: Vec::new(),
                notices: Vec::new(),
            },
        )),
    };
    let moved_local = EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo"),
        target: local_target,
        generation: 1,
        manifest: Arc::new(fd_git::manifest::SessionManifest::Local(
            fd_git::local::LocalManifest {
                base: oid("3333333333333333333333333333333333333333"),
                entries: Vec::new(),
                notices: Vec::new(),
            },
        )),
    };
    assert_ne!(
        local.identity(),
        moved_local.identity(),
        "a moved base commit must not share identity across snapshots"
    );
    assert!(
        local
            .identity()
            .contains("revisions=base:1111111111111111111111111111111111111111")
    );
}

#[test]
fn snapshot_identity_distinguishes_repo_paths() {
    let manifest = Arc::new(fd_git::manifest::SessionManifest::Range(Manifest {
        from: oid("1111111111111111111111111111111111111111"),
        to: oid("2222222222222222222222222222222222222222"),
        entries: Vec::new(),
        notices: Vec::new(),
    }));
    let target = DiffTarget::Range {
        from: "a".to_owned(),
        to: "b".to_owned(),
    };
    let first = EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo-a"),
        target: target.clone(),
        generation: 1,
        manifest: Arc::clone(&manifest),
    };
    let second = EngineSessionSnapshot {
        repo_path: PathBuf::from(r"C:\repo-b"),
        target,
        generation: 1,
        manifest,
    };
    assert_ne!(first.identity(), second.identity());
}

#[test]
fn packed_blob_beyond_budget_is_skipped_with_a_notice_not_a_full_decode() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("fixture.txt"), "initial\n").expect("write initial fixture");
    git(fixture.root(), &["add", "fixture.txt"]);
    git(fixture.root(), &["commit", "-q", "-m", "initial commit"]);
    // A packed blob larger than the worktree budget cannot be prefix-read via
    // the public gix API; it must be skipped with a structured notice instead
    // of being fully decoded.
    let mut big = Vec::with_capacity(5 * 1024 * 1024);
    big.extend_from_slice(b"\x00\xff\xfe\xfd");
    big.resize(5 * 1024 * 1024, 0x41);
    fs::write(fixture.root().join("big.bin"), &big).expect("write big binary fixture");
    git(fixture.root(), &["add", "big.bin"]);
    git(fixture.root(), &["commit", "-q", "-m", "add big binary"]);
    // Pack the objects so the blob is no longer a loose object.
    git(fixture.root(), &["gc", "--aggressive", "--prune=now"]);

    let manifest = RepoContext::discover(fixture.root())
        .expect("discover fixture")
        .range_manifest("HEAD~1", "HEAD")
        .expect("build range manifest");

    assert!(
        manifest
            .notices
            .iter()
            .any(|notice| notice.message.contains("binary detection skipped")),
        "a packed blob beyond budget must produce a notice, got {:?}",
        manifest.notices
    );
    let entry = manifest
        .entries
        .iter()
        .find(|entry| entry.path == b"big.bin")
        .expect("big.bin is in the manifest");
    assert!(
        !entry.binary,
        "binary detection is skipped, not falsely claimed"
    );
}

// A gitlink (submodule) entry is mode 160000 and names a commit in ANOTHER
// repository; that commit object typically does not exist in the parent's
// object database. These fixtures stage the gitlink with `update-index
// --cacheinfo` and commit WITHOUT `add -A`, so the absent worktree directory
// never stages a deletion. The referenced OID is deliberately not present in
// the ODB: the manifest must never try to read or sniff it.

/// Stage a gitlink at `path` pointing at `oid_hex`, then commit the index.
fn stage_gitlink(fixture: &Fixture, path: &str, oid_hex: &str) {
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{oid_hex},{path}"),
        ],
    );
    fixture.commit_staged("gitlink");
}

#[test]
fn a_gitlink_entry_is_reported_as_a_submodule_without_any_blob_read() {
    let fixture = Fixture::new();
    fixture.write("main.rs", b"fn a() {}\n");
    let c1 = fixture.commit_all("base");
    // An OID that does not exist in this object database: a real submodule's
    // commit lives in the submodule's own ODB.
    stage_gitlink(
        &fixture,
        "vendor",
        "0123456789abcdef0123456789abcdef01234567",
    );
    let c2 = git(fixture.root(), &["rev-parse", "HEAD"]);

    let manifest = fixture
        .context()
        .range_manifest(&c1, &c2)
        .expect("a gitlink must not fail the manifest build");
    assert_eq!(manifest.entries.len(), 1);
    let vendor = entry(&manifest, b"vendor");
    assert!(vendor.submodule, "the gitlink entry is a submodule");
    assert_eq!(vendor.status, ChangeStatus::Added);
    assert!(
        !vendor.binary,
        "a gitlink has no blob here to sniff, so binary stays unclaimed"
    );
    assert_eq!(
        vendor.language,
        Language::Unknown,
        "a gitlink path carries no analyzable language"
    );
}

#[test]
fn gitlink_pointer_changes_and_deletions_are_submodule_status_changes() {
    let fixture = Fixture::new();
    fixture.write("main.rs", b"fn a() {}\n");
    fixture.commit_all("base");
    stage_gitlink(
        &fixture,
        "vendor",
        "1111111111111111111111111111111111111111",
    );
    let c_added = git(fixture.root(), &["rev-parse", "HEAD"]);
    // Bump the gitlink pointer to a different (still absent) commit.
    stage_gitlink(
        &fixture,
        "vendor",
        "2222222222222222222222222222222222222222",
    );
    let c_bumped = git(fixture.root(), &["rev-parse", "HEAD"]);
    // Remove the gitlink from the index.
    git(fixture.root(), &["rm", "-q", "--cached", "vendor"]);
    fixture.commit_staged("remove gitlink");
    let c_removed = git(fixture.root(), &["rev-parse", "HEAD"]);

    let context = fixture.context();

    let bumped = context
        .range_manifest(&c_added, &c_bumped)
        .expect("gitlink bump manifest");
    let bumped_entry = entry(&bumped, b"vendor");
    assert!(bumped_entry.submodule);
    assert_eq!(bumped_entry.status, ChangeStatus::Modified);
    assert!(!bumped_entry.binary);

    let removed = context
        .range_manifest(&c_bumped, &c_removed)
        .expect("gitlink removal manifest");
    let removed_entry = entry(&removed, b"vendor");
    assert!(removed_entry.submodule);
    assert_eq!(removed_entry.status, ChangeStatus::Deleted);
    assert!(!removed_entry.binary);
}
