//! Tests for the local-change manifest: HEAD-to-index, index-to-worktree,
//! and untracked sources merged into one manifest per canonical path.
//!
//! Repo fixtures use `git init` + `git config` + `git commit` like the other
//! fd-git test suites; the Git CLI is test-only.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fd_core::Language;
use fd_git::local::{LocalFileChange, LocalManifest};
use fd_git::manifest::ChangeStatus;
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

    /// Commit the index as staged, returning the new commit OID. Used for
    /// fixtures that stage a gitlink directly (never `add -A`, which would
    /// stage a deletion when the submodule directory is absent).
    fn commit_staged(&self, message: &str) -> String {
        git(&self.root, &["commit", "-q", "-m", message]);
        git(&self.root, &["rev-parse", "HEAD"])
    }
}

/// Stage a gitlink at `path` pointing at `oid_hex` (the OID need not exist in
/// this object database, exactly like a real submodule's commit).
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

/// Like [`git`], but does not assert success: `git merge` exits non-zero when
/// it stops on a conflict, which is exactly what the conflict fixture needs.
fn git_may_fail(root: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run fixture Git command")
}

fn oid(hex: &str) -> gix::ObjectId {
    gix::ObjectId::from_hex(hex.as_bytes()).expect("valid hex object id")
}

fn entry<'a>(manifest: &'a LocalManifest, path: &[u8]) -> &'a LocalFileChange {
    manifest
        .entries
        .iter()
        .find(|entry| entry.path == path)
        .expect("entry present in local manifest")
}

#[test]
fn staged_and_unstaged_edits_of_one_file_merge_into_one_entry_against_head() {
    let fixture = Fixture::new();
    fixture.write("file.rs", b"fn f() { 1 }\n");
    let head = fixture.commit_all("base");

    // Staged edit, then a further unstaged edit of the same file.
    fixture.write("file.rs", b"fn f() { 2 }\n");
    git(fixture.root(), &["add", "file.rs"]);
    fixture.write("file.rs", b"fn f() { 3 }\n");

    let context = fixture.context();
    let manifest = context
        .local_manifest(None, false)
        .expect("local manifest against HEAD");
    assert_eq!(manifest.base, oid(&head));
    assert_eq!(manifest.entries.len(), 1, "one file appears once");
    let entry = &manifest.entries[0];
    assert_eq!(entry.path, b"file.rs");
    assert_eq!(entry.status, ChangeStatus::Modified);
    assert_eq!(entry.staged_status, Some(ChangeStatus::Modified));
    assert_eq!(entry.worktree_status, Some(ChangeStatus::Modified));
    assert_eq!(entry.old_path, None);
    assert_eq!(entry.language, Language::Rust);
    assert!(!entry.binary);

    // An explicit base commit resolves to the same pinned OID and the same
    // entries.
    let explicit = context
        .local_manifest(Some(&head), false)
        .expect("local manifest against explicit base");
    assert_eq!(explicit.base, manifest.base);
    assert_eq!(explicit.entries, manifest.entries);
}

#[test]
fn staged_add_then_worktree_delete_produces_no_entry() {
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn b() {}\n");
    fixture.commit_all("base");

    fixture.write("new.txt", b"staged\n");
    git(fixture.root(), &["add", "new.txt"]);
    fs::remove_file(fixture.root().join("new.txt")).expect("remove fixture file");

    // Even with untracked files enabled, the index blob must not be
    // resurrected: HEAD absent + worktree absent is not a local change.
    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("local manifest");
    assert!(
        manifest
            .entries
            .iter()
            .all(|entry| entry.path != b"new.txt"),
        "staged-add-then-worktree-delete must not appear: {:?}",
        manifest.entries
    );
    assert!(manifest.entries.is_empty());
}

#[test]
fn staged_rename_then_worktree_rename_edit_preserves_old_path() {
    let fixture = Fixture::new();
    fixture.write("old.rs", b"fn r() {}\n");
    fixture.commit_all("base");

    // Staged rename old.rs -> mid.rs (index and worktree move together)...
    git(fixture.root(), &["mv", "old.rs", "mid.rs"]);
    // ...then a worktree-only rename edit mid.rs -> new.rs (index untouched).
    fs::rename(fixture.root().join("mid.rs"), fixture.root().join("new.rs"))
        .expect("worktree rename");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("local manifest");
    assert_eq!(
        manifest.entries.len(),
        1,
        "the staged-add path mid.rs must not be resurrected either: {:?}",
        manifest.entries
    );
    let entry = &manifest.entries[0];
    assert_eq!(entry.path, b"new.rs");
    assert_eq!(entry.old_path.as_deref(), Some(b"old.rs".as_slice()));
    assert_eq!(entry.status, ChangeStatus::Renamed);
    // The rename merge keeps the NEW path's per-side statuses: new.rs is not
    // in the index and is untracked in the worktree.
    assert_eq!(entry.staged_status, None);
    assert_eq!(entry.worktree_status, Some(ChangeStatus::Added));
}

#[test]
fn two_added_entries_sharing_a_blob_do_not_both_claim_one_rename_source() {
    let fixture = Fixture::new();
    fixture.write("a.txt", b"same content\n");
    fixture.commit_all("base");

    // Delete the committed file and add two untracked files with identical
    // content: only one of them may claim a.txt as a rename source. Without
    // the one-claim-per-source rule both b.txt and c.txt would be Renamed from
    // a.txt, and a.txt (a single path) could not be the source of two renames.
    fs::remove_file(fixture.root().join("a.txt")).expect("remove committed file");
    fixture.write("b.txt", b"same content\n");
    fixture.write("c.txt", b"same content\n");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("local manifest");

    let claiming: Vec<&LocalFileChange> = manifest
        .entries
        .iter()
        .filter(|entry| entry.old_path.as_deref() == Some(b"a.txt".as_slice()))
        .collect();
    assert_eq!(
        claiming.len(),
        1,
        "exactly one entry may claim a.txt as its rename source: {:?}",
        manifest.entries
    );
    assert!(
        manifest.entries.iter().all(|entry| entry.path != b"a.txt"),
        "the rename source is consumed by the rename"
    );
    // The first Added path in path-byte order (b.txt) wins the source; the
    // twin (c.txt) has no unclaimed source left and stays a plain addition.
    let b = entry(&manifest, b"b.txt");
    assert_eq!(b.status, ChangeStatus::Renamed);
    assert_eq!(b.old_path.as_deref(), Some(b"a.txt".as_slice()));
    let c = entry(&manifest, b"c.txt");
    assert_eq!(c.status, ChangeStatus::Added);
    assert_eq!(c.old_path, None);
}

#[test]
fn a_deleted_symlink_and_an_added_file_with_the_same_bytes_are_not_a_rename() {
    let fixture = Fixture::new();
    // HEAD contains a symlink `old.ts` whose blob is the bytes "foo"; the
    // worktree then deletes it and adds a REGULAR file `new.ts` with those
    // same bytes. The two hash identically but are distinct entry kinds, so
    // they are not a rename (M10: the exact-blob merge must match kinds).
    fixture.write("payload.txt", b"foo");
    let blob = git(fixture.root(), &["hash-object", "-w", "payload.txt"]);
    git(
        fixture.root(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{blob},old.ts"),
        ],
    );
    fixture.commit_staged("c1");
    fixture.write("new.ts", b"foo");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("local manifest");

    let new_entry = entry(&manifest, b"new.ts");
    assert_eq!(
        new_entry.status,
        ChangeStatus::Added,
        "a kind mismatch must not pair a rename: {:?}",
        manifest.entries
    );
    assert_eq!(new_entry.old_path, None);
    let old_entry = entry(&manifest, b"old.ts");
    assert_eq!(
        old_entry.status,
        ChangeStatus::Deleted,
        "the symlink source stays deleted: {:?}",
        manifest.entries
    );
}

#[test]
fn each_deleted_source_is_claimed_by_a_distinct_added_entry() {
    let fixture = Fixture::new();
    fixture.write("a.txt", b"same content\n");
    fixture.write("d.txt", b"same content\n");
    fixture.commit_all("base");

    // Two deleted files and two added files, all with the same content: each
    // deleted source is claimed by a distinct added entry instead of piling
    // every rename onto one source.
    fs::remove_file(fixture.root().join("a.txt")).expect("remove a.txt");
    fs::remove_file(fixture.root().join("d.txt")).expect("remove d.txt");
    fixture.write("b.txt", b"same content\n");
    fixture.write("c.txt", b"same content\n");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("local manifest");

    let b = entry(&manifest, b"b.txt");
    assert_eq!(b.status, ChangeStatus::Renamed);
    assert_eq!(b.old_path.as_deref(), Some(b"a.txt".as_slice()));
    let c = entry(&manifest, b"c.txt");
    assert_eq!(c.status, ChangeStatus::Renamed);
    assert_eq!(c.old_path.as_deref(), Some(b"d.txt".as_slice()));
    assert!(
        manifest
            .entries
            .iter()
            .all(|entry| entry.path != b"a.txt" && entry.path != b"d.txt"),
        "both rename sources are consumed"
    );
}

#[test]
fn untracked_files_appear_only_when_enabled_and_ignored_files_never_appear() {
    let fixture = Fixture::new();
    fixture.write(".gitignore", b"ignored.txt\n");
    fixture.write("tracked.rs", b"fn t() {}\n");
    fixture.commit_all("base");

    fixture.write("ignored.txt", b"ignored\n");
    fixture.write("untracked.py", b"print(1)\n");
    fixture.write("tracked.rs", b"fn t() { 1 }\n");

    let context = fixture.context();
    let with_untracked = context
        .local_manifest(None, true)
        .expect("local manifest with untracked");
    let without_untracked = context
        .local_manifest(None, false)
        .expect("local manifest without untracked");

    let with_paths: Vec<&[u8]> = with_untracked
        .entries
        .iter()
        .map(|entry| entry.path.as_slice())
        .collect();
    assert_eq!(
        with_paths,
        vec![b"tracked.rs".as_slice(), b"untracked.py".as_slice()]
    );
    assert!(
        !with_untracked
            .entries
            .iter()
            .any(|entry| entry.path == b"ignored.txt"),
        "ignored files never appear"
    );
    let untracked = entry(&with_untracked, b"untracked.py");
    assert_eq!(untracked.status, ChangeStatus::Added);
    assert_eq!(untracked.staged_status, None);
    assert_eq!(untracked.worktree_status, Some(ChangeStatus::Added));
    assert_eq!(untracked.language, Language::Python);

    let without_paths: Vec<&[u8]> = without_untracked
        .entries
        .iter()
        .map(|entry| entry.path.as_slice())
        .collect();
    assert_eq!(without_paths, vec![b"tracked.rs".as_slice()]);
    let tracked = entry(&without_untracked, b"tracked.rs");
    assert_eq!(tracked.status, ChangeStatus::Modified);
    assert_eq!(tracked.staged_status, None);
    assert_eq!(tracked.worktree_status, Some(ChangeStatus::Modified));
}

#[test]
fn unsupported_base_commit_is_a_typed_revision_not_found() {
    let fixture = Fixture::new();
    fixture.write("file.rs", b"fn f() {}\n");
    fixture.commit_all("base");

    let result = fixture
        .context()
        .local_manifest(Some("no-such-revision"), false);
    match result {
        Err(GitError::RevisionNotFound { revspec, .. }) => {
            assert_eq!(revspec, "no-such-revision");
        }
        other => panic!("expected RevisionNotFound, got {other:?}"),
    }
}

#[test]
fn real_merge_conflict_reports_unmerged_without_fabricated_content() {
    let fixture = Fixture::new();
    fixture.write("conflict.txt", b"base\n");
    fixture.commit_all("base");
    let main_branch = git(fixture.root(), &["branch", "--show-current"]);

    git(fixture.root(), &["checkout", "-q", "-b", "topic"]);
    fixture.write("conflict.txt", b"topic\n");
    fixture.commit_all("topic change");
    git(fixture.root(), &["checkout", "-q", &main_branch]);
    fixture.write("conflict.txt", b"main\n");
    fixture.commit_all("main change");

    let merge = git_may_fail(fixture.root(), &["merge", "topic"]);
    assert!(
        !merge.status.success(),
        "the fixture merge must stop on a conflict"
    );

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("local manifest during conflict");
    assert_eq!(manifest.entries.len(), 1);
    let entry = &manifest.entries[0];
    assert_eq!(entry.path, b"conflict.txt");
    assert_eq!(entry.status, ChangeStatus::Unmerged);
    assert_eq!(entry.staged_status, Some(ChangeStatus::Unmerged));
    assert_eq!(entry.worktree_status, Some(ChangeStatus::Unmerged));
    assert!(
        entry.fingerprint.present,
        "the conflicted worktree file exists"
    );
}

#[test]
fn binary_untracked_file_is_visible_with_binary_metadata() {
    let fixture = Fixture::new();
    fixture.write("base.rs", b"fn b() {}\n");
    fixture.commit_all("base");
    fixture.write("blob.bin", b"\x00\x89PNG\r\n\x1a\n");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("local manifest");
    let entry = entry(&manifest, b"blob.bin");
    assert_eq!(entry.status, ChangeStatus::Added);
    assert_eq!(entry.worktree_status, Some(ChangeStatus::Added));
    assert_eq!(entry.staged_status, None);
    assert!(entry.binary, "NUL in the first bytes means binary");
    assert_eq!(entry.language, Language::Unknown);
    assert!(entry.fingerprint.present);
}

#[test]
fn local_manifest_is_deterministic_across_runs_and_sorted_by_path_bytes() {
    let fixture = Fixture::new();
    fixture.write("b.rs", b"fn b() {}\n");
    fixture.write("a.rs", b"fn a() {}\n");
    fixture.write("sub/c.py", b"def c(): pass\n");
    fixture.write("del.rs", b"fn d() {}\n");
    fixture.commit_all("base");

    fixture.write("a.rs", b"fn a() { 1 }\n"); // unstaged modification
    fs::remove_file(fixture.root().join("del.rs")).expect("remove fixture file"); // unstaged deletion
    fixture.write("new.go", b"package main\n");
    git(fixture.root(), &["add", "new.go"]); // staged addition
    fixture.write("untracked.ts", b"const x = 1;\n"); // untracked

    let context = fixture.context();
    let first = context
        .local_manifest(None, true)
        .expect("first local manifest");
    let second = context
        .local_manifest(None, true)
        .expect("second local manifest");
    assert_eq!(first, second, "repeated builds are identical");

    let paths: Vec<&[u8]> = first
        .entries
        .iter()
        .map(|entry| entry.path.as_slice())
        .collect();
    assert_eq!(
        paths,
        vec![
            b"a.rs".as_slice(),
            b"del.rs".as_slice(),
            b"new.go".as_slice(),
            b"untracked.ts".as_slice(),
        ]
    );
    assert!(
        paths.windows(2).all(|pair| pair[0] < pair[1]),
        "entries are sorted by canonical path bytes: {paths:?}"
    );
    assert_eq!(entry(&first, b"a.rs").status, ChangeStatus::Modified);
    assert_eq!(entry(&first, b"del.rs").status, ChangeStatus::Deleted);
    assert_eq!(entry(&first, b"new.go").status, ChangeStatus::Added);
    assert_eq!(
        entry(&first, b"new.go").staged_status,
        Some(ChangeStatus::Added)
    );
    assert_eq!(entry(&first, b"untracked.ts").status, ChangeStatus::Added);
    assert!(
        !first
            .entries
            .iter()
            .any(|entry| entry.path == b"b.rs" || entry.path == b"sub/c.py"),
        "unchanged files do not appear"
    );
}

#[test]
fn every_entry_carries_a_fingerprint_and_deleted_files_are_absent() {
    let fixture = Fixture::new();
    fixture.write("keep.rs", b"k\n");
    fixture.write("del.rs", b"d\n");
    fixture.write("mod.rs", b"m1\n");
    let head = fixture.commit_all("base");

    fs::remove_file(fixture.root().join("del.rs")).expect("remove fixture file");
    fixture.write("mod.rs", b"m2\n");

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("local manifest");
    assert_eq!(manifest.base, oid(&head));
    assert_eq!(manifest.entries.len(), 2);

    let deleted = entry(&manifest, b"del.rs");
    assert_eq!(deleted.status, ChangeStatus::Deleted);
    assert!(
        !deleted.fingerprint.present,
        "a deleted worktree file fingerprints as absent"
    );
    assert_eq!(deleted.fingerprint.path, Path::new("del.rs"));
    assert_eq!(deleted.fingerprint.length, 0);

    let modified = entry(&manifest, b"mod.rs");
    assert_eq!(modified.status, ChangeStatus::Modified);
    assert!(modified.fingerprint.present);
    assert_eq!(modified.fingerprint.path, Path::new("mod.rs"));
    assert_eq!(modified.fingerprint.length, 3, "\"m2\\n\" is three bytes");
    assert!(modified.fingerprint.modified.is_some());

    assert!(
        !manifest
            .entries
            .iter()
            .any(|entry| entry.path == b"keep.rs"),
        "unchanged files do not appear"
    );
}

#[test]
fn oversized_worktree_file_yields_a_notice_and_never_an_identical_content_claim() {
    let fixture = Fixture::new();
    fs::write(fixture.root().join("fixture.txt"), "initial\n").expect("write initial fixture");
    git(fixture.root(), &["add", "fixture.txt"]);
    git(fixture.root(), &["commit", "-q", "-m", "initial commit"]);
    // A worktree file beyond the 4 MB budget: the content hash is
    // unavailable, so the entry can never be considered identical, and a
    // structured notice explains the degradation.
    let big = vec![0x41u8; 5 * 1024 * 1024];
    fs::write(fixture.root().join("big.txt"), &big).expect("write oversized fixture");

    let manifest = RepoContext::discover(fixture.root())
        .expect("discover fixture")
        .local_manifest(None, true)
        .expect("build local manifest");

    let entry = manifest
        .entries
        .iter()
        .find(|entry| entry.path == b"big.txt")
        .expect("oversized file is still visible in the manifest");
    assert_eq!(entry.status, ChangeStatus::Added);
    assert!(manifest.notices.iter().any(|notice| {
        notice.level == fd_core::NoticeLevel::Warning
            && notice.message.contains("content hash is unavailable")
    }));
}

#[test]
fn manifest_fingerprints_bracket_their_content_read_and_stay_fresh_after_build() {
    // The local manifest brackets every worktree read with before/after
    // fingerprints that must agree, so an entry's stored fingerprint provably
    // describes the same state its content was read from. On a stable tree
    // that means no entry is stale against a fingerprint taken right after
    // the build.
    let fixture = Fixture::new();
    fixture.write("keep.rs", b"k\n");
    fixture.write("del.rs", b"d\n");
    fixture.write("mod.rs", b"m1\n");
    fixture.commit_all("base");

    fs::remove_file(fixture.root().join("del.rs")).expect("remove fixture file");
    fixture.write("mod.rs", b"m2\n");
    fixture.write("new.rs", b"n\n");

    let context = fixture.context();
    let manifest = context
        .local_manifest(None, true)
        .expect("local manifest must build on a stable tree");
    assert_eq!(manifest.entries.len(), 3, "deleted + modified + added");

    for entry in &manifest.entries {
        let relative =
            Path::new(std::str::from_utf8(&entry.path).expect("fixture paths are UTF-8"));
        let fresh = context
            .fingerprint(relative)
            .expect("fingerprint fixture entry");
        assert!(
            !entry.fingerprint.is_stale(&fresh),
            "entry {} must be fresh immediately after the build: stored {:?}, fresh {:?}",
            String::from_utf8_lossy(&entry.path),
            entry.fingerprint,
            fresh
        );
    }
}

// A gitlink (submodule) path's worktree side is a nested repository whose
// contents are never read, hashed, or sniffed, and whose commit object may
// not exist in the parent's object database at all. These fixtures stage the
// gitlink with `update-index --cacheinfo` (the referenced OID is deliberately
// absent) and never run `add -A`, so the absent directory never stages a
// deletion. Before the fix, the binary sniff tried to read the absent commit
// object and failed the WHOLE manifest with "object not found".

#[test]
fn a_committed_submodule_with_a_worktree_directory_reports_modified_and_a_notice() {
    let fixture = Fixture::new();
    fixture.write("main.rs", b"fn a() {}\n");
    fixture.commit_all("base");
    stage_gitlink(
        &fixture,
        "vendor",
        "0123456789abcdef0123456789abcdef01234567",
    );
    fixture.commit_staged("submodule");
    // The checked-out submodule directory is present. Its contents are never
    // read; only its presence is recorded.
    fs::create_dir(fixture.root().join("vendor")).expect("create submodule directory");

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("a submodule must not fail the local manifest build");
    let vendor = entry(&manifest, b"vendor");
    assert!(vendor.submodule, "the gitlink entry is a submodule");
    assert_eq!(
        vendor.status,
        ChangeStatus::Modified,
        "a present submodule checkout reports as Modified: its own HEAD is never compared"
    );
    assert!(!vendor.binary, "a gitlink has no blob here to sniff");
    assert_eq!(
        vendor.staged_status, None,
        "HEAD and index carry the same gitlink"
    );
    assert_eq!(
        vendor.worktree_status, None,
        "the index-to-worktree comparison is never computed for a submodule"
    );
    assert!(
        manifest.notices.iter().any(|notice| {
            notice.level == fd_core::NoticeLevel::Warning
                && notice.message.contains("vendor")
                && notice.message.contains("submodule")
        }),
        "a structured notice must record the skip, got {:?}",
        manifest.notices
    );
    assert!(
        !manifest.entries.iter().any(|e| e.path == b"main.rs"),
        "unchanged files do not appear"
    );
}

#[test]
fn a_committed_submodule_absent_from_the_worktree_reports_deleted() {
    let fixture = Fixture::new();
    fixture.write("main.rs", b"fn a() {}\n");
    fixture.commit_all("base");
    stage_gitlink(
        &fixture,
        "vendor",
        "0123456789abcdef0123456789abcdef01234567",
    );
    fixture.commit_staged("submodule");
    // The submodule directory is NOT created: the worktree side is absent.

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("an absent submodule must not fail the local manifest build");
    let vendor = entry(&manifest, b"vendor");
    assert!(vendor.submodule);
    assert_eq!(
        vendor.status,
        ChangeStatus::Deleted,
        "HEAD has the gitlink, the worktree does not"
    );
    assert!(!vendor.binary);
    assert!(manifest.notices.iter().any(|notice| notice
        .message
        .contains("vendor")
        && notice.message.contains("submodule")));
}

#[test]
fn a_newly_staged_submodule_directory_reports_added() {
    let fixture = Fixture::new();
    fixture.write("main.rs", b"fn a() {}\n");
    fixture.commit_all("base");
    // Stage a gitlink WITHOUT committing: HEAD has no gitlink, the index does.
    stage_gitlink(
        &fixture,
        "vendor",
        "0123456789abcdef0123456789abcdef01234567",
    );
    fs::create_dir(fixture.root().join("vendor")).expect("create submodule directory");

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("a staged submodule must not fail the local manifest build");
    let vendor = entry(&manifest, b"vendor");
    assert!(vendor.submodule);
    assert_eq!(
        vendor.status,
        ChangeStatus::Added,
        "HEAD lacks the gitlink, the index and worktree have it"
    );
    assert!(!vendor.binary);
    assert_eq!(
        vendor.staged_status,
        Some(ChangeStatus::Added),
        "HEAD absent + index gitlink is a staged addition"
    );
    assert!(manifest.notices.iter().any(|notice| notice
        .message
        .contains("vendor")
        && notice.message.contains("submodule")));
}

#[test]
fn a_staged_gitlink_over_a_tracked_regular_file_is_reported_as_a_submodule() {
    let fixture = Fixture::new();
    fixture.write("tracked.rs", b"fn t() {}\n");
    fixture.commit_all("base");
    // Stage a gitlink over the tracked regular file. Without the gitlink
    // branch this path would fall through to the ordinary file comparison:
    // worktree content identical to HEAD means no entry at all, or an
    // ordinary one — never a flagged submodule.
    stage_gitlink(
        &fixture,
        "tracked.rs",
        "0123456789abcdef0123456789abcdef01234567",
    );

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("local manifest");
    let tracked = entry(&manifest, b"tracked.rs");
    assert!(
        tracked.submodule,
        "a staged gitlink over a tracked file must be flagged as a submodule"
    );
    assert_eq!(
        tracked.status,
        ChangeStatus::TypeChanged,
        "a tracked regular file replaced by a gitlink is a type change: {tracked:?}"
    );
    assert_eq!(
        tracked.staged_status,
        Some(ChangeStatus::TypeChanged),
        "HEAD regular file vs staged gitlink is a staged type change"
    );
}

#[test]
fn a_committed_gitlink_replaced_by_a_regular_file_is_a_type_change() {
    let fixture = Fixture::new();
    // HEAD contains a gitlink at app.ts.
    stage_gitlink(
        &fixture,
        "app.ts",
        "0123456789abcdef0123456789abcdef01234567",
    );
    fixture.commit_staged("submodule");
    // Replace the index entry with a regular file and materialize the file
    // in the worktree: HEAD keeps the gitlink, the index and worktree now
    // hold a regular file.
    fixture.write("payload.txt", b"payload\n");
    let blob = git(fixture.root(), &["hash-object", "-w", "payload.txt"]);
    git(
        fixture.root(),
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{blob},app.ts"),
        ],
    );
    fixture.write("app.ts", b"payload\n");

    let manifest = fixture
        .context()
        .local_manifest(None, false)
        .expect("local manifest");
    let entry = entry(&manifest, b"app.ts");
    assert_eq!(
        entry.status,
        ChangeStatus::TypeChanged,
        "a HEAD gitlink replaced by a regular file is a type change: {entry:?}"
    );
    assert!(entry.submodule);
}

#[test]
fn autocrlf_checkout_of_untouched_file_is_not_reported_modified() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "true"]);
    fixture.write("a.txt", b"line one\nline two\n");
    fixture.commit_all("initial");
    // Simulate the working tree as Git materializes it under
    // core.autocrlf=true: the same logical text with CRLF endings, which
    // hashes differently from the committed LF blob unless the read path
    // canonicalizes exactly like Git's clean filter.
    fixture.write("a.txt", b"line one\r\nline two\r\n");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("manifest builds");
    assert!(
        manifest.entries.iter().all(|entry| entry.path != b"a.txt"),
        "an untouched CRLF worktree under core.autocrlf=true must not be reported: {:?}",
        manifest.entries
    );
}

#[test]
fn autocrlf_real_edit_is_reported_modified() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "true"]);
    fixture.write("a.txt", b"line one\nline two\n");
    fixture.commit_all("initial");
    fixture.write("a.txt", b"line one\r\nline two changed\r\n");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("manifest builds");
    let entry = entry(&manifest, b"a.txt");
    assert_eq!(entry.status, ChangeStatus::Modified);
    assert_eq!(entry.worktree_status, Some(ChangeStatus::Modified));
}

#[test]
fn autocrlf_exact_rename_is_detected_from_canonical_bytes() {
    let fixture = Fixture::new();
    git(fixture.root(), &["config", "core.autocrlf", "true"]);
    fixture.write("a.txt", b"same content\n");
    fixture.commit_all("initial");
    // A CRLF copy under a new name: identical after the clean filter, so the
    // rename must be detected even though the raw bytes differ from HEAD.
    fixture.write("b.txt", b"same content\r\n");
    fs::remove_file(fixture.root().join("a.txt")).expect("remove a.txt");

    let manifest = fixture
        .context()
        .local_manifest(None, true)
        .expect("manifest builds");
    let entry = entry(&manifest, b"b.txt");
    assert_eq!(entry.status, ChangeStatus::Renamed);
    assert_eq!(entry.old_path.as_deref(), Some(b"a.txt".as_slice()));
    assert!(
        manifest.entries.iter().all(|entry| entry.path != b"a.txt"),
        "the rename source is consumed by the rename"
    );
}
