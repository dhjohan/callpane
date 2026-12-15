//! The `callpane flow` wire document (ADR 0009, "Wire contract") and its two
//! renderings.
//!
//! One CLI-owned DTO ([`FlowDocument`]) built from the engine's headless read
//! (`fd_analysis::headless::analyze_flow_headless`); text and JSON render the
//! SAME DTO so they agree on every count. The CLI never names fd-flow types:
//! all evidence arrives already projected by the engine (`SideProjection`)
//! with per-side indices, and this module only re-encodes it.
//!
//! Wire rules (ADR 0009): `schemaVersion` is numeric 1; `generation` is not
//! serialized; `target` is fd-core's structured `DiffTarget`; every path
//! carries `path`, lowercase-hex `pathHex` (no `0x` prefix, always present),
//! and `pathIsLossy`; renames add the `oldPath` triple; an analyzed side
//! carries `outcome`, `present`, `parseStatus`, `changed`, `impacted`,
//! `boundaries`, `nodes`; a skipped side carries only `outcome` and
//! `suppression`; a node always carries all fourteen fields with explicit
//! `null` for `name`, `callee`, `callableKind`, `callKind` when inapplicable.
//! Notices are manifest first, then flow. Counts are computed here.
//!
//! Additive optional JSON object fields may stay within version 1; removing,
//! renaming, or changing field or evidence-reference semantics requires a new
//! version.

use fd_analysis::headless::HeadlessFlow;
use fd_analysis::projection::ProjectedNode;
use fd_analysis::{FileImpact, SideOutcome};
use fd_core::{DiffTarget, Language, NoticeLevel, RevisionSide};
use fd_git::manifest::SessionManifest;
use serde::Serialize;

use crate::output::status_label;

/// The wire schema version (`schemaVersion` in JSON).
pub const SCHEMA_VERSION: u32 = 1;

/// The one CLI-owned DTO both renderings read. Field order is the JSON key
/// order and the text layout order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowDocument {
    /// Always 1 in this version of the wire.
    pub schema_version: u32,
    /// fd-core's structured diff target.
    pub target: DiffTarget,
    /// Pinned `from` OID hex for a committed range; absent for local.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Pinned `to` OID hex for a committed range; absent for local.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Pinned base OID hex for a local target; absent for a range.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// One entry per manifest entry, in manifest order.
    pub files: Vec<FlowFile>,
    /// Manifest notices first, then flow notices.
    pub notices: Vec<FlowNotice>,
    /// Counts computed by the CLI from the same DTO.
    pub counts: FlowCounts,
}

/// One analyzed file: its identity triple(s), language, status, and both
/// sides (old then new).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowFile {
    /// Lossy display string of the canonical path bytes.
    pub path: String,
    /// Lowercase hex of the exact path bytes (always present).
    pub path_hex: String,
    /// Whether the display string lost bytes.
    pub path_is_lossy: bool,
    /// Rename source display string; absent unless the file was renamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Lowercase hex of the rename-source bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path_hex: Option<String>,
    /// Whether the rename-source display string lost bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path_is_lossy: Option<bool>,
    /// Language classification (serialized lowercase by fd-core).
    pub language: Language,
    /// camelCase change status, shared with the manifest output.
    pub status: &'static str,
    /// The old side of the file.
    pub old: FlowSide,
    /// The new side of the file.
    pub new: FlowSide,
}

/// One file side: analyzed (with evidence) or skipped (with its one reason).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum FlowSide {
    /// The side was analyzed; evidence references are per-side node indices.
    Analyzed {
        /// Always "analyzed".
        outcome: &'static str,
        /// Whether the side exists in the source tree.
        present: bool,
        /// "clean" or "partialParse".
        parse_status: &'static str,
        /// Indices into `nodes` of the changed seed, in raw evidence order.
        changed: Vec<usize>,
        /// Impacted callables with their evidence chains (indices).
        impacted: Vec<FlowImpacted>,
        /// Boundaries the rail refused to cross, kept visible (indices).
        boundaries: Vec<FlowBoundary>,
        /// Referenced-only nodes, in NodeId order.
        nodes: Vec<FlowNode>,
    },
    /// The side was not analyzed, for a stated reason. Absence alone is never
    /// a suppression reason; it is analyzed with `present: false` instead.
    Skipped {
        /// Always "skipped".
        outcome: &'static str,
        /// fd-core's stable suppression code.
        suppression: &'static str,
    },
}

/// One impacted callable: its node index and the evidence chain (indices).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowImpacted {
    /// Index of the impacted callable in the side's `nodes`.
    pub callable: usize,
    /// Indices forming the evidence chain, in raw evidence order.
    pub via: Vec<usize>,
}

/// One boundary the rail refused to cross, at a site index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowBoundary {
    /// Index of the call site in the side's `nodes`.
    pub site: usize,
    /// Stable truth-level label ("possibleCall" | "ambiguous" | "unresolved").
    pub level: &'static str,
    /// Stable reason label for unresolved boundaries; `null` otherwise.
    pub reason: Option<&'static str>,
}

/// One projected node. All fourteen fields are always present; `name`,
/// `callee`, `callableKind`, and `callKind` are explicitly `null` when
/// inapplicable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowNode {
    /// Lossy display string of the node's own path bytes.
    pub path: String,
    /// Lowercase hex of the node's exact path bytes (always present).
    pub path_hex: String,
    /// Whether the node's display string lost bytes.
    pub path_is_lossy: bool,
    /// "old" or "new".
    pub side: RevisionSide,
    /// "module" | "callable" | "call".
    pub kind: &'static str,
    /// Callable subtype when `kind` is "callable"; otherwise `null`.
    pub callable_kind: Option<&'static str>,
    /// Call subtype when `kind` is "call"; otherwise `null`.
    pub call_kind: Option<&'static str>,
    /// Zero-based inclusive byte offset.
    pub start_byte: usize,
    /// Zero-based exclusive byte offset.
    pub end_byte: usize,
    /// Ordinal assigned by fd-flow for this node kind and byte range.
    pub ordinal: u32,
    /// Whether this node was parsed from partial input.
    pub partial: bool,
    /// Callable name when the syntax node has one; `null` otherwise.
    pub name: Option<String>,
    /// Call-site callee text when fd-flow extracted one; `null` otherwise.
    pub callee: Option<String>,
}

/// One notice: manifest notices come first, then flow notices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowNotice {
    /// "manifest" or "flow".
    pub source: &'static str,
    /// Severity (serialized camelCase by fd-core).
    pub level: NoticeLevel,
    /// User-visible explanation.
    pub message: String,
}

/// Counts computed by the CLI from the same DTO both formats render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowCounts {
    /// Number of files in the report.
    pub file_count: usize,
    /// Sides analyzed (present or absent).
    pub analyzed_sides: usize,
    /// Analyzed sides whose bytes exist.
    pub present_sides: usize,
    /// Sides skipped for a stated reason.
    pub skipped_sides: usize,
    /// Analyzed sides with parseStatus "partialParse" only.
    pub partial_sides: usize,
    /// Total changed evidence entries across analyzed sides.
    pub changed_count: usize,
    /// Total impacted entries across analyzed sides.
    pub impacted_count: usize,
    /// Total boundary entries across analyzed sides.
    pub boundary_count: usize,
    /// Manifest + flow notices.
    pub notice_count: usize,
}

impl FlowDocument {
    /// Build the wire document for one headless read: the snapshot supplies
    /// the pinned OIDs, the target identity, and the manifest notices; the
    /// report supplies the files and flow notices.
    pub fn from_headless(flow: &HeadlessFlow) -> Self {
        let mut notices: Vec<FlowNotice> = Vec::new();
        let (from, to, base) = match &*flow.snapshot.manifest {
            SessionManifest::Range(manifest) => {
                notices.extend(manifest.notices.iter().map(|notice| FlowNotice {
                    source: "manifest",
                    level: notice.level,
                    message: notice.message.clone(),
                }));
                (
                    Some(manifest.from.to_string()),
                    Some(manifest.to.to_string()),
                    None,
                )
            }
            SessionManifest::Local(manifest) => {
                notices.extend(manifest.notices.iter().map(|notice| FlowNotice {
                    source: "manifest",
                    level: notice.level,
                    message: notice.message.clone(),
                }));
                (None, None, Some(manifest.base.to_string()))
            }
        };
        notices.extend(flow.report.notices.iter().map(|notice| FlowNotice {
            source: "flow",
            level: notice.level,
            message: notice.message.clone(),
        }));

        let files: Vec<FlowFile> = flow
            .report
            .files
            .iter()
            .map(FlowFile::from_impact)
            .collect();
        let counts = FlowCounts::computed(&files, notices.len());
        Self {
            schema_version: SCHEMA_VERSION,
            target: flow.snapshot.target.clone(),
            from,
            to,
            base,
            files,
            notices,
            counts,
        }
    }

    /// Render the JSON document: pretty JSON plus a trailing newline.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self).map(|json| format!("{json}\n"))
    }

    /// Render the deterministic text document: the same DTO, human-readable.
    ///
    /// Files are in manifest order; sides are old then new; nodes print once
    /// as `#0`, `#1`, ... with changed/impacted/boundary evidence and the
    /// complete `via` chains referencing those indices. Text labels are
    /// `<module>`, `<anonymous>`, and `<unknown>`; JSON keeps `null`.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("schemaVersion: {}\n", self.schema_version));
        out.push_str(&format!("target: {}\n", self.target.label()));
        if let Some(from) = &self.from {
            out.push_str(&format!("from: {from}\n"));
        }
        if let Some(to) = &self.to {
            out.push_str(&format!("to: {to}\n"));
        }
        if let Some(base) = &self.base {
            out.push_str(&format!("base: {base}\n"));
        }
        out.push_str(&format!("counts: {}\n", self.counts.summary()));
        if self.notices.is_empty() {
            out.push_str("notices: none\n");
        } else {
            out.push_str("notices:\n");
            for notice in &self.notices {
                out.push_str(&format!(
                    "  [{}] {}: {}\n",
                    notice.source,
                    level_label(notice.level),
                    notice.message
                ));
            }
        }
        for file in &self.files {
            render_file_text(file, &mut out);
        }
        out
    }
}

impl FlowCounts {
    fn computed(files: &[FlowFile], notice_count: usize) -> Self {
        let mut counts = FlowCounts {
            file_count: files.len(),
            analyzed_sides: 0,
            present_sides: 0,
            skipped_sides: 0,
            partial_sides: 0,
            changed_count: 0,
            impacted_count: 0,
            boundary_count: 0,
            notice_count,
        };
        for file in files {
            for side in [&file.old, &file.new] {
                match side {
                    FlowSide::Analyzed {
                        present,
                        parse_status,
                        changed,
                        impacted,
                        boundaries,
                        ..
                    } => {
                        counts.analyzed_sides += 1;
                        if *present {
                            counts.present_sides += 1;
                        }
                        if *parse_status == "partialParse" {
                            counts.partial_sides += 1;
                        }
                        counts.changed_count += changed.len();
                        counts.impacted_count += impacted.len();
                        counts.boundary_count += boundaries.len();
                    }
                    FlowSide::Skipped { .. } => {
                        counts.skipped_sides += 1;
                    }
                }
            }
        }
        counts
    }

    /// The one-line counts summary shared by the text header.
    fn summary(&self) -> String {
        format!(
            "fileCount={} analyzedSides={} presentSides={} skippedSides={} partialSides={} \
             changedCount={} impactedCount={} boundaryCount={} noticeCount={}",
            self.file_count,
            self.analyzed_sides,
            self.present_sides,
            self.skipped_sides,
            self.partial_sides,
            self.changed_count,
            self.impacted_count,
            self.boundary_count,
            self.notice_count
        )
    }
}

impl FlowFile {
    fn from_impact(impact: &FileImpact) -> Self {
        let (path, path_hex, path_is_lossy) = path_fields(&impact.path);
        let (old_path, old_path_hex, old_path_is_lossy) = match &impact.old_path {
            Some(bytes) => {
                let (display, hex, lossy) = path_fields(bytes);
                (Some(display), Some(hex), Some(lossy))
            }
            None => (None, None, None),
        };
        Self {
            path,
            path_hex,
            path_is_lossy,
            old_path,
            old_path_hex,
            old_path_is_lossy,
            language: impact.language,
            status: status_label(impact.status),
            old: FlowSide::from_outcome(&impact.old),
            new: FlowSide::from_outcome(&impact.new),
        }
    }
}

impl FlowSide {
    fn from_outcome(outcome: &SideOutcome) -> Self {
        match outcome {
            SideOutcome::Analyzed {
                projection,
                present,
                ..
            } => Self::Analyzed {
                outcome: "analyzed",
                present: *present,
                parse_status: projection.parse_status,
                changed: projection.changed.clone(),
                impacted: projection
                    .impacted
                    .iter()
                    .map(|impacted| FlowImpacted {
                        callable: impacted.callable,
                        via: impacted.via.clone(),
                    })
                    .collect(),
                boundaries: projection
                    .boundaries
                    .iter()
                    .map(|boundary| FlowBoundary {
                        site: boundary.site,
                        level: boundary.level,
                        reason: boundary.reason,
                    })
                    .collect(),
                nodes: projection
                    .nodes
                    .iter()
                    .map(FlowNode::from_projected)
                    .collect(),
            },
            SideOutcome::Skipped { suppression } => Self::Skipped {
                outcome: "skipped",
                suppression: suppression.code(),
            },
        }
    }
}

impl FlowNode {
    fn from_projected(node: &ProjectedNode) -> Self {
        let (path, path_hex, path_is_lossy) = path_fields(&node.path);
        Self {
            path,
            path_hex,
            path_is_lossy,
            side: node.side,
            kind: node.kind,
            callable_kind: node.callable_kind,
            call_kind: node.call_kind,
            start_byte: node.start_byte,
            end_byte: node.end_byte,
            ordinal: node.ordinal,
            partial: node.partial,
            name: node.name.clone(),
            callee: node.callee.clone(),
        }
    }

    /// The text label for a node's name: `<module>`, `<anonymous>`, the name,
    /// or `<unknown>`.
    fn name_label(&self) -> &str {
        if self.kind == "module" {
            "<module>"
        } else if let Some(name) = &self.name {
            name
        } else if self.kind == "callable" {
            "<anonymous>"
        } else {
            "<unknown>"
        }
    }

    /// The text label for a node's callee: the callee text or `<unknown>`.
    fn callee_label(&self) -> &str {
        self.callee.as_deref().unwrap_or("<unknown>")
    }

    /// The text subtype label: the callable kind, the call kind, or
    /// `<unknown>` when neither is recorded.
    fn subtype_label(&self) -> &str {
        self.callable_kind.or(self.call_kind).unwrap_or("<unknown>")
    }
}

/// Lossy display string, exact lowercase hex, and lossiness flag for one path.
fn path_fields(bytes: &[u8]) -> (String, String, bool) {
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

fn render_file_text(file: &FlowFile, out: &mut String) {
    out.push_str(&format!(
        "file: {} ({}, {})\n",
        file.path,
        file.status,
        file.language.grammar_id()
    ));
    out.push_str(&format!(
        "  pathHex: {} pathIsLossy: {}\n",
        file.path_hex, file.path_is_lossy
    ));
    if let (Some(old_path), Some(old_hex), Some(old_lossy)) =
        (&file.old_path, &file.old_path_hex, &file.old_path_is_lossy)
    {
        out.push_str(&format!(
            "  oldPath: {old_path} (pathHex: {old_hex} pathIsLossy: {old_lossy})\n"
        ));
    }
    render_side_text("old", &file.old, out);
    render_side_text("new", &file.new, out);
}

fn render_side_text(label: &str, side: &FlowSide, out: &mut String) {
    out.push_str(&format!("  {label}:\n"));
    match side {
        FlowSide::Analyzed {
            outcome,
            present,
            parse_status,
            changed,
            impacted,
            boundaries,
            nodes,
        } => {
            out.push_str(&format!("    outcome: {outcome}\n"));
            out.push_str(&format!("    present: {present}\n"));
            out.push_str(&format!("    parseStatus: {parse_status}\n"));
            out.push_str("    nodes:\n");
            for (index, node) in nodes.iter().enumerate() {
                let side_label = match node.side {
                    RevisionSide::Old => "old",
                    RevisionSide::New => "new",
                };
                out.push_str(&format!(
                    "      #{index} {side_label} {} {} {}..{} ordinal={} partial={} name={} callee={}\n",
                    node.kind,
                    node.subtype_label(),
                    node.start_byte,
                    node.end_byte,
                    node.ordinal,
                    node.partial,
                    node.name_label(),
                    node.callee_label()
                ));
            }
            out.push_str(&format!("    changed: {}\n", index_list(changed)));
            let impacted_text: Vec<String> = impacted
                .iter()
                .map(|entry| format!("#{} via [{}]", entry.callable, index_list(&entry.via)))
                .collect();
            out.push_str(&format!(
                "    impacted: {}\n",
                if impacted_text.is_empty() {
                    "none".to_owned()
                } else {
                    impacted_text.join(", ")
                }
            ));
            let boundary_text: Vec<String> = boundaries
                .iter()
                .map(|boundary| match boundary.reason {
                    Some(reason) => format!("#{} ({}, {})", boundary.site, boundary.level, reason),
                    None => format!("#{} ({})", boundary.site, boundary.level),
                })
                .collect();
            out.push_str(&format!(
                "    boundaries: {}\n",
                if boundary_text.is_empty() {
                    "none".to_owned()
                } else {
                    boundary_text.join(", ")
                }
            ));
        }
        FlowSide::Skipped {
            outcome,
            suppression,
        } => {
            out.push_str(&format!("    outcome: {outcome} ({suppression})\n"));
        }
    }
}

/// `#0 #2 #5` for a projection index list, or `none` when empty.
fn index_list(indices: &[usize]) -> String {
    if indices.is_empty() {
        "none".to_owned()
    } else {
        indices
            .iter()
            .map(|index| format!("#{index}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The camelCase text label for a notice level, matching its JSON form.
fn level_label(level: NoticeLevel) -> &'static str {
    match level {
        NoticeLevel::Info => "info",
        NoticeLevel::Warning => "warning",
        NoticeLevel::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::path_fields;

    #[test]
    fn a_valid_utf8_path_is_not_lossy_and_hex_encodes_exactly() {
        let (path, hex, lossy) = path_fields(b"src/main.ts");
        assert_eq!(path, "src/main.ts");
        assert_eq!(hex, "7372632f6d61696e2e7473");
        assert!(!lossy);
    }

    #[test]
    fn an_invalid_utf8_path_is_marked_lossy_with_exact_hex() {
        let (path, hex, lossy) = path_fields(b"brok\xff.ts");
        assert!(lossy, "invalid UTF-8 must be flagged lossy");
        assert_eq!(
            hex, "62726f6bff2e7473",
            "hex is the exact bytes, lowercase, no prefix"
        );
        assert!(
            path.contains('\u{fffd}'),
            "display shows the replacement marker: {path}"
        );
    }
}
