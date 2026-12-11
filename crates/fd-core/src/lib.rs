//! Immutable contracts shared across crates: identity, revisions, notices,
//! source ranges, suppression, and the language table. No I/O of any kind.

#![deny(missing_docs)]
// Repository restriction lints: production code here may never crash or swallow
// a failure. `clippy.toml` relaxes them for `#[cfg(test)]` code, and the lints
// are crate-level attributes so integration tests stay free to panic.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::dbg_macro,
    clippy::let_underscore_untyped,
    clippy::let_underscore_must_use
)]

use std::fmt;
use std::path::Path;

/// A typed analysis error for contract violations in this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// A line range was constructed with start after end, or a byte range that is inverted.
    InvalidRange {
        /// Inclusive start of the invalid range.
        start: usize,
        /// Inclusive end of the invalid range.
        end: usize,
        /// Unit measured by the range, such as `line` or `byte`.
        unit: &'static str,
    },
}

impl fmt::Display for CoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRange { start, end, unit } => {
                write!(
                    formatter,
                    "invalid {unit} range: start {start} is after end {end}"
                )
            }
        }
    }
}

impl std::error::Error for CoreError {}

/// Which side of a diff a value belongs to. Old and new sides never resolve
/// against each other; side is part of every revision-scoped identity.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum RevisionSide {
    /// The old side of a diff.
    Old,
    /// The new side of a diff.
    New,
}

impl RevisionSide {
    /// The opposite side. `other(other(x)) == x`.
    pub fn other(self) -> Self {
        match self {
            Self::Old => Self::New,
            Self::New => Self::Old,
        }
    }
}

/// Severity of a user-visible notice. Serialization casing is part of the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NoticeLevel {
    /// Informational context.
    Info,
    /// A condition that may require attention.
    Warning,
    /// A failed operation or invalid result.
    Error,
}

/// A structured, serializable notice surfaced in data rather than hidden in logs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    /// Severity of the notice.
    pub level: NoticeLevel,
    /// User-visible explanation.
    pub message: String,
}

/// Byte-offset plus one-based inclusive-line source range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRange {
    /// Zero-based byte offset of the first byte (inclusive).
    pub start_byte: usize,
    /// Zero-based byte offset one past the last byte (exclusive).
    pub end_byte: usize,
    /// One-based first line (inclusive).
    pub start_line: usize,
    /// One-based last line (inclusive).
    pub end_line: usize,
}

impl SourceRange {
    /// Validated constructor: lines are inclusive (start_line <= end_line) and
    /// start_byte <= end_byte. Returns CoreError::InvalidRange otherwise.
    pub fn new(
        start_byte: usize,
        end_byte: usize,
        start_line: usize,
        end_line: usize,
    ) -> Result<Self, CoreError> {
        if start_line > end_line {
            return Err(CoreError::InvalidRange {
                start: start_line,
                end: end_line,
                unit: "line",
            });
        }
        if start_byte > end_byte {
            return Err(CoreError::InvalidRange {
                start: start_byte,
                end: end_byte,
                unit: "byte",
            });
        }
        Ok(Self {
            start_byte,
            end_byte,
            start_line,
            end_line,
        })
    }

    /// Inclusive line containment: a range 2..=4 contains line 4.
    pub fn contains_line(&self, line: usize) -> bool {
        self.start_line <= line && line <= self.end_line
    }

    /// True when either range contains any line of the other.
    pub fn intersects(&self, other: &SourceRange) -> bool {
        self.start_line <= other.end_line && other.start_line <= self.end_line
    }

    /// Concise lossless label for diagnostics, e.g. "L2-4@0..40".
    pub fn label(&self) -> String {
        format!(
            "L{}-{}@{}..{}",
            self.start_line, self.end_line, self.start_byte, self.end_byte
        )
    }
}

/// Why a file's analysis was suppressed. Suppression is data, never silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RevisionSuppression {
    /// Binary content cannot be analyzed as source text.
    Binary,
    /// The file exceeds its size budget.
    Oversized,
    /// Analysis exceeded a work budget.
    BudgetExceeded,
    /// The requested target is not supported.
    UnsupportedTarget,
}

impl RevisionSuppression {
    /// Stable single-word code used in JSON and text output.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Oversized => "oversized",
            Self::BudgetExceeded => "budgetExceeded",
            Self::UnsupportedTarget => "unsupportedTarget",
        }
    }
}

/// The single source of truth mapping file paths to analyzable grammars.
/// Anything not listed here is `Unknown` and must never claim to be analyzed.
///
/// The analyzable families are TypeScript (`.ts`, `.mts`, `.cts`), TSX
/// (`.tsx`), JavaScript (`.js`, `.mjs`, `.cjs`), JSX (`.jsx`), Python
/// (`.py`, `.pyi`), Rust (`.rs`), and Go (`.go`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// TypeScript: `.ts`, `.mts`, `.cts`
    TypeScript,
    /// TypeScript with JSX: `.tsx`
    Tsx,
    /// JavaScript: `.js`, `.mjs`, `.cjs`
    JavaScript,
    /// JavaScript with JSX: `.jsx`
    Jsx,
    /// Python: `.py`, `.pyi`
    Python,
    /// Rust: `.rs`
    Rust,
    /// Go: `.go`
    Go,
    /// Extension not in the table.
    Unknown,
}

impl Language {
    /// Classify by file path (extension only; no filesystem access).
    /// Extensions are matched case-insensitively.
    pub fn from_path(path: &Path) -> Self {
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            return Self::Unknown;
        };
        match extension.to_ascii_lowercase().as_str() {
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "js" | "mjs" | "cjs" => Self::JavaScript,
            "jsx" => Self::Jsx,
            "py" | "pyi" => Self::Python,
            "rs" => Self::Rust,
            "go" => Self::Go,
            _ => Self::Unknown,
        }
    }

    /// True for every language with a supported structural grammar.
    pub fn supports_flow_analysis(&self) -> bool {
        !matches!(self, Self::Unknown)
    }

    /// Stable lowercase grammar id for diagnostics.
    pub fn grammar_id(&self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::JavaScript => "javascript",
            Self::Jsx => "jsx",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Go => "go",
            Self::Unknown => "unknown",
        }
    }
}

/// What the user asked to diff. A human label is NOT an identity: `identity_key`
/// covers every semantic field, and never the reverse.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DiffTarget {
    /// Uncommitted changes against a base commit (default HEAD) plus optional untracked files.
    Local {
        /// None means the repository default base (HEAD).
        base_commit: Option<String>,
        /// Whether untracked files participate in the diff.
        include_untracked: bool,
    },
    /// A committed range from..to (endpoints pinned before any loading).
    Range {
        /// Starting revision of the range.
        from: String,
        /// Ending revision of the range.
        to: String,
    },
}

impl DiffTarget {
    /// Canonical semantic identity. Every semantic field participates:
    /// `local:head:true`, `local:HEAD:true` are different strings only because
    /// base_commit was given explicitly; `None` canonicalizes to "head"
    /// (documented default base). Different base, include_untracked, from, or
    /// to MUST produce different keys. Range fields are length-prefixed so
    /// revision strings containing `:` cannot alias another target's identity
    /// (`range:3:a:b:1:c` cannot collide with `range:1:a:3:b:c`).
    pub fn identity_key(&self) -> String {
        match self {
            Self::Local {
                base_commit,
                include_untracked,
            } => format!(
                "local:{}:{}",
                base_commit.as_deref().unwrap_or("head"),
                include_untracked
            ),
            Self::Range { from, to } => {
                format!("range:{}:{}:{}:{}", from.len(), from, to.len(), to)
            }
        }
    }

    /// Human-facing label for status bars. Never use as identity: two distinct
    /// targets can share a label, and one target's label can be rendered differently.
    pub fn label(&self) -> String {
        match self {
            Self::Local {
                include_untracked: true,
                ..
            } => "local changes (+untracked)".to_owned(),
            Self::Local { .. } => "local changes".to_owned(),
            Self::Range { from, to } => format!("{from}..{to}"),
        }
    }
}
