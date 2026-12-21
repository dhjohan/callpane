//! Headless output rendering for the local-reader CLI: deterministic text
//! summaries and a serde-serializable JSON view of fd-git manifests.
//!
//! The JSON view is built only from fd-core/fd-git data and the DTOs defined
//! here — never from UI/GUI types — and is rendered with serde_json. Text and
//! JSON are two renderings of the SAME [`ManifestReport`], so their statistics
//! (entry count, per-entry status) always agree.

use fd_core::{DiffTarget, Language, Notice, NoticeLevel};
use fd_git::local::LocalManifest;
use fd_git::manifest::{ChangeStatus, FileChange, Manifest};
use serde::Serialize;

/// camelCase wire label for a [`ChangeStatus`], shared by text and JSON so the
/// two formats agree exactly.
pub fn status_label(status: ChangeStatus) -> &'static str {
    match status {
        ChangeStatus::Added => "added",
        ChangeStatus::Modified => "modified",
        ChangeStatus::Deleted => "deleted",
        ChangeStatus::Renamed => "renamed",
        ChangeStatus::TypeChanged => "typeChanged",
        ChangeStatus::Unmerged => "unmerged",
    }
}

/// One entry of the JSON/text view. `path` is the lossy display string of the
/// canonical path bytes (identity stays byte-exact inside fd-git); `path_hex`
/// and `path_is_lossy` carry the exact bytes and the lossiness flag, matching
/// the flow document's path triple.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryView {
    /// Lossy display string of the canonical Git path bytes.
    pub path: String,
    /// Lowercase hex of the exact path bytes (no `0x` prefix, always present).
    pub path_hex: String,
    /// Whether the display string lost bytes.
    pub path_is_lossy: bool,
    /// camelCase status label (see [`status_label`]).
    pub status: &'static str,
    /// Old path for renames, when the path changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Lowercase hex of the rename-source path bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path_hex: Option<String>,
    /// Whether the rename-source display string lost bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path_is_lossy: Option<bool>,
    /// HEAD-to-index status; only local manifests carry it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_status: Option<&'static str>,
    /// Index-to-worktree status; only local manifests carry it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_status: Option<&'static str>,
    /// Language classification (serialized lowercase by fd-core).
    pub language: Language,
    /// Whether either side's content looks binary (bounded sniff).
    pub binary: bool,
}

impl EntryView {
    fn from_range_change(change: &FileChange) -> Self {
        let (path, path_hex, path_is_lossy) = path_fields(&change.path);
        let (old_path, old_path_hex, old_path_is_lossy) = match &change.old_path {
            Some(old) => {
                let (display, hex, lossy) = path_fields(old);
                (Some(display), Some(hex), Some(lossy))
            }
            None => (None, None, None),
        };
        Self {
            path,
            path_hex,
            path_is_lossy,
            status: status_label(change.status),
            old_path,
            old_path_hex,
            old_path_is_lossy,
            staged_status: None,
            worktree_status: None,
            language: change.language,
            binary: change.binary,
        }
    }

    fn from_local_change(change: &fd_git::local::LocalFileChange) -> Self {
        let (path, path_hex, path_is_lossy) = path_fields(&change.path);
        let (old_path, old_path_hex, old_path_is_lossy) = match &change.old_path {
            Some(old) => {
                let (display, hex, lossy) = path_fields(old);
                (Some(display), Some(hex), Some(lossy))
            }
            None => (None, None, None),
        };
        Self {
            path,
            path_hex,
            path_is_lossy,
            status: status_label(change.status),
            old_path,
            old_path_hex,
            old_path_is_lossy,
            staged_status: change.staged_status.map(status_label),
            worktree_status: change.worktree_status.map(status_label),
            language: change.language,
            binary: change.binary,
        }
    }
}

/// The deterministic manifest view shared by the text and JSON renderings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestReport {
    /// Human-facing target label (never an identity).
    pub target: String,
    /// Pinned start OID of a committed range, hex.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Pinned end OID of a committed range, hex.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Pinned base OID of a local manifest, hex.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Number of entries; identical in text and JSON.
    pub entry_count: usize,
    /// Entries sorted by canonical path bytes (fd-git guarantees the order).
    pub entries: Vec<EntryView>,
    /// Structured notices recorded while building the manifest.
    pub notices: Vec<Notice>,
}

impl ManifestReport {
    /// View of a committed-range manifest.
    pub fn range(target: &DiffTarget, manifest: &Manifest) -> Self {
        Self {
            target: target.label(),
            from: Some(manifest.from.to_string()),
            to: Some(manifest.to.to_string()),
            base: None,
            entry_count: manifest.entries.len(),
            entries: manifest
                .entries
                .iter()
                .map(EntryView::from_range_change)
                .collect(),
            notices: manifest.notices.clone(),
        }
    }

    /// View of a local-change manifest.
    pub fn local(target: &DiffTarget, manifest: &LocalManifest) -> Self {
        Self {
            target: target.label(),
            from: None,
            to: None,
            base: Some(manifest.base.to_string()),
            entry_count: manifest.entries.len(),
            entries: manifest
                .entries
                .iter()
                .map(EntryView::from_local_change)
                .collect(),
            notices: manifest.notices.clone(),
        }
    }
}

/// Deterministic text summary: target, from/to or base OIDs, entry count,
/// notices, and one `status path` line per entry (entries are already sorted
/// by canonical path bytes), followed by the exact `pathHex`/`pathIsLossy`
/// triple matching the flow text rendering. Renames add the old-path triple.
pub fn render_manifest_text(report: &ManifestReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("target: {}\n", report.target));
    if let Some(from) = &report.from {
        out.push_str(&format!("from: {from}\n"));
    }
    if let Some(to) = &report.to {
        out.push_str(&format!("to: {to}\n"));
    }
    if let Some(base) = &report.base {
        out.push_str(&format!("base: {base}\n"));
    }
    out.push_str(&format!("entries: {}\n", report.entry_count));
    if report.notices.is_empty() {
        out.push_str("notices: none\n");
    } else {
        out.push_str("notices:\n");
        for notice in &report.notices {
            out.push_str(&format!(
                "  [manifest] {}: {}\n",
                level_label(notice.level),
                notice.message
            ));
        }
    }
    for entry in &report.entries {
        out.push_str(&format!("{} {}\n", entry.status, entry.path));
        out.push_str(&format!(
            "  pathHex: {} pathIsLossy: {}\n",
            entry.path_hex, entry.path_is_lossy
        ));
        if let (Some(old_path), Some(old_hex), Some(old_lossy)) = (
            &entry.old_path,
            &entry.old_path_hex,
            &entry.old_path_is_lossy,
        ) {
            out.push_str(&format!(
                "  oldPath: {old_path} (pathHex: {old_hex} pathIsLossy: {old_lossy})\n"
            ));
        }
    }
    out
}

/// Deterministic JSON rendering of the same report.
pub fn render_manifest_json(report: &ManifestReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report).map(|json| format!("{json}\n"))
}

/// Repository detection view for `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryView {
    /// Working-directory root of the discovered repository.
    pub path: String,
    /// The repository's Git directory.
    pub git_dir: String,
}

/// gh CLI presence view for `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GhView {
    /// Whether the `gh` executable was found and answered `--version`.
    pub found: bool,
    /// First line of `gh --version` output when found.
    pub version: Option<String>,
}

/// The `doctor` report: repository detection, pinned HEAD, gh CLI presence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    /// Repository detection (path and git dir).
    pub repository: RepositoryView,
    /// Pinned HEAD OID (hex) when resolvable, else `None`.
    pub head: Option<String>,
    /// gh CLI presence.
    pub gh: GhView,
}

/// Deterministic text rendering of the doctor report.
pub fn render_doctor_text(report: &DoctorReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("repository: {}\n", report.repository.path));
    out.push_str(&format!("git dir: {}\n", report.repository.git_dir));
    match &report.head {
        Some(head) => out.push_str(&format!("head: {head}\n")),
        None => out.push_str("head: unresolvable\n"),
    }
    match &report.gh.version {
        Some(version) => out.push_str(&format!("gh: {version}\n")),
        None => out.push_str("gh: not found\n"),
    }
    out
}

/// Deterministic JSON rendering of the doctor report.
pub fn render_doctor_json(report: &DoctorReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report).map(|json| format!("{json}\n"))
}

/// Lossy display string, exact lowercase hex, and lossiness flag for one path.
pub(crate) fn path_fields(bytes: &[u8]) -> (String, String, bool) {
    (
        String::from_utf8_lossy(bytes).into_owned(),
        hex_encode(bytes),
        std::str::from_utf8(bytes).is_err(),
    )
}

/// Lowercase hex without separators or a `0x` prefix.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// The camelCase text label for a notice level, matching its JSON form.
pub(crate) fn level_label(level: NoticeLevel) -> &'static str {
    match level {
        NoticeLevel::Info => "info",
        NoticeLevel::Warning => "warning",
        NoticeLevel::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fd_core::NoticeLevel;

    fn report() -> ManifestReport {
        ManifestReport {
            target: "main..HEAD".to_owned(),
            from: Some("a".repeat(40)),
            to: Some("b".repeat(40)),
            base: None,
            entry_count: 2,
            entries: vec![
                EntryView {
                    path: "old.rs".to_owned(),
                    path_hex: "6f6c642e7273".to_owned(),
                    path_is_lossy: false,
                    status: status_label(ChangeStatus::Renamed),
                    old_path: Some("older.rs".to_owned()),
                    old_path_hex: Some("6f6c6465722e7273".to_owned()),
                    old_path_is_lossy: Some(false),
                    staged_status: None,
                    worktree_status: None,
                    language: Language::Rust,
                    binary: false,
                },
                EntryView {
                    path: "new.rs".to_owned(),
                    path_hex: "6e65772e7273".to_owned(),
                    path_is_lossy: false,
                    status: status_label(ChangeStatus::Added),
                    old_path: None,
                    old_path_hex: None,
                    old_path_is_lossy: None,
                    staged_status: None,
                    worktree_status: None,
                    language: Language::Rust,
                    binary: true,
                },
            ],
            notices: vec![Notice {
                level: NoticeLevel::Warning,
                message: "sniff skipped".to_owned(),
            }],
        }
    }

    #[test]
    fn text_summary_is_deterministic_and_carries_statistics() {
        let report = report();
        let text = render_manifest_text(&report);
        assert_eq!(
            text,
            format!(
                "target: main..HEAD\nfrom: {}\nto: {}\nentries: 2\nnotices:\n  [manifest] warning: \
                 sniff skipped\nrenamed old.rs\n  pathHex: 6f6c642e7273 pathIsLossy: false\n  \
                 oldPath: older.rs (pathHex: 6f6c6465722e7273 pathIsLossy: false)\nadded \
                 new.rs\n  pathHex: 6e65772e7273 pathIsLossy: false\n",
                "a".repeat(40),
                "b".repeat(40)
            )
        );
    }

    #[test]
    fn json_and_text_statistics_agree() {
        let report = report();
        let json = render_manifest_json(&report).expect("JSON rendering is infallible here");
        let value: serde_json::Value =
            serde_json::from_str(&json).expect("rendered JSON parses back");
        assert_eq!(value["entryCount"], 2);
        assert_eq!(value["entries"].as_array().map(Vec::len), Some(2));
        assert_eq!(value["entries"][0]["status"], "renamed");
        assert_eq!(value["entries"][0]["path"], "old.rs");
        assert_eq!(value["entries"][0]["pathHex"], "6f6c642e7273");
        assert_eq!(value["entries"][0]["pathIsLossy"], false);
        assert_eq!(value["entries"][0]["oldPath"], "older.rs");
        assert_eq!(value["entries"][0]["oldPathHex"], "6f6c6465722e7273");
        assert_eq!(value["entries"][0]["oldPathIsLossy"], false);
        assert_eq!(value["entries"][0]["language"], "rust");
        assert_eq!(value["entries"][1]["binary"], true);
        // Range entries never carry the local-only staged/worktree statuses.
        assert!(value["entries"][0].get("stagedStatus").is_none());
        assert!(value["entries"][0].get("worktreeStatus").is_none());
        // An entry without a rename source omits the old-path triple.
        assert!(value["entries"][1].get("oldPath").is_none());
        assert!(value["entries"][1].get("oldPathHex").is_none());
        assert!(value["entries"][1].get("oldPathIsLossy").is_none());
        // Notice levels serialize camelCase (locked contract), and text carries
        // the same notice and path triple as JSON.
        assert_eq!(value["notices"][0]["level"], "warning");
        assert_eq!(value["notices"][0]["message"], "sniff skipped");
        let text = render_manifest_text(&report);
        assert!(text.contains("entries: 2\n"));
        assert!(text.contains("  [manifest] warning: sniff skipped\n"));
        assert!(text.contains("  pathHex: 6f6c642e7273 pathIsLossy: false\n"));
    }

    #[test]
    fn path_fields_flags_lossy_bytes_and_hex_encodes_exactly() {
        let (display, hex, lossy) = path_fields(b"brok\xff.ts");
        assert!(lossy, "invalid UTF-8 must be flagged lossy");
        assert_eq!(display, "brok\u{fffd}.ts");
        assert_eq!(hex, "62726f6bff2e7473");
    }

    #[test]
    fn a_notice_free_manifest_renders_notices_none() {
        let mut report = report();
        report.notices.clear();
        let text = render_manifest_text(&report);
        assert!(text.contains("entries: 2\nnotices: none\n"));
        assert!(!text.contains("[manifest]"));
    }

    #[test]
    fn status_labels_are_camel_case() {
        assert_eq!(status_label(ChangeStatus::Added), "added");
        assert_eq!(status_label(ChangeStatus::Modified), "modified");
        assert_eq!(status_label(ChangeStatus::Deleted), "deleted");
        assert_eq!(status_label(ChangeStatus::Renamed), "renamed");
        assert_eq!(status_label(ChangeStatus::TypeChanged), "typeChanged");
        assert_eq!(status_label(ChangeStatus::Unmerged), "unmerged");
    }

    #[test]
    fn doctor_text_reports_detection_head_and_gh() {
        let report = DoctorReport {
            repository: RepositoryView {
                path: "/repo".to_owned(),
                git_dir: "/repo/.git".to_owned(),
            },
            head: Some("c".repeat(40)),
            gh: GhView {
                found: false,
                version: None,
            },
        };
        assert_eq!(
            render_doctor_text(&report),
            format!(
                "repository: /repo\ngit dir: /repo/.git\nhead: {}\ngh: not found\n",
                "c".repeat(40)
            )
        );
        let json = render_doctor_json(&report).expect("JSON rendering is infallible here");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parses back");
        assert_eq!(value["repository"]["gitDir"], "/repo/.git");
        assert_eq!(value["gh"]["found"], false);
    }
}
