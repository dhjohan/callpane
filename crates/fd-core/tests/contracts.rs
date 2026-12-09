use std::path::Path;

use fd_core::{
    CoreError, DiffTarget, Language, Notice, NoticeLevel, RevisionSide, RevisionSuppression,
    SourceRange,
};

fn local(base_commit: Option<&str>, include_untracked: bool) -> DiffTarget {
    DiffTarget::Local {
        base_commit: base_commit.map(str::to_owned),
        include_untracked,
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum ContractValue {
    Target(DiffTarget),
    Notice(Notice),
    SourceRange(SourceRange),
    RevisionSide(RevisionSide),
    Language(Language),
    Suppression(RevisionSuppression),
}

#[test]
fn identity_key_covers_every_semantic_field() {
    assert_ne!(
        local(Some("HEAD~1"), false).identity_key(),
        local(Some("HEAD~2"), false).identity_key()
    );
    assert_ne!(
        local(Some("HEAD"), false).identity_key(),
        local(Some("HEAD"), true).identity_key()
    );
    assert_ne!(
        DiffTarget::Range {
            from: "A".into(),
            to: "B".into(),
        }
        .identity_key(),
        DiffTarget::Range {
            from: "B".into(),
            to: "A".into(),
        }
        .identity_key()
    );
    assert_ne!(
        DiffTarget::Range {
            from: "A".into(),
            to: "B".into(),
        }
        .identity_key(),
        DiffTarget::Range {
            from: "A".into(),
            to: "C".into(),
        }
        .identity_key()
    );
    assert_ne!(
        local(Some("HEAD"), false).identity_key(),
        DiffTarget::Range {
            from: "HEAD".into(),
            to: "false".into(),
        }
        .identity_key()
    );
    // Revision strings may contain ':' (legal in ref names); identity must not alias.
    assert_ne!(
        DiffTarget::Range {
            from: "a:b".into(),
            to: "c".into(),
        }
        .identity_key(),
        DiffTarget::Range {
            from: "a".into(),
            to: "b:c".into(),
        }
        .identity_key(),
    );
}

#[test]
fn identity_key_canonicalizes_the_default_base() {
    assert_eq!(
        local(None, false).identity_key(),
        local(Some("head"), false).identity_key()
    );
}

#[test]
fn label_equality_does_not_imply_identity_equality() {
    let default_base = local(None, true);
    let explicit_base = local(Some("HEAD"), true);

    assert_eq!(default_base.label(), explicit_base.label());
    assert_ne!(default_base.identity_key(), explicit_base.identity_key());
}

#[test]
fn revision_side_other_is_an_involution() {
    for side in [RevisionSide::Old, RevisionSide::New] {
        assert_eq!(side.other().other(), side);
    }
}

#[test]
fn source_range_rejects_inverted_lines_and_bytes() {
    assert_eq!(
        SourceRange::new(0, 10, 4, 2),
        Err(CoreError::InvalidRange {
            start: 4,
            end: 2,
            unit: "line",
        })
    );
    assert_eq!(
        SourceRange::new(10, 0, 2, 4),
        Err(CoreError::InvalidRange {
            start: 10,
            end: 0,
            unit: "byte",
        })
    );
}

#[test]
fn source_range_line_containment_is_inclusive() {
    let range = SourceRange::new(0, 10, 2, 4).expect("valid source range");

    assert!(range.contains_line(4));
    assert!(!range.contains_line(1));
    assert!(range.contains_line(2));
}

#[test]
fn source_range_intersection_uses_inclusive_lines() {
    let first = SourceRange::new(0, 10, 2, 4).expect("valid first range");
    let touching = SourceRange::new(10, 20, 4, 6).expect("valid touching range");
    let disjoint = SourceRange::new(10, 20, 5, 6).expect("valid disjoint range");

    assert!(first.intersects(&touching));
    assert!(!first.intersects(&disjoint));
    assert!(first.intersects(&first));
}

#[test]
fn language_classifies_every_supported_extension_case_insensitively() {
    for (path, expected) in [
        ("source.ts", Language::TypeScript),
        ("source.mts", Language::TypeScript),
        ("source.cts", Language::TypeScript),
        ("source.tsx", Language::Tsx),
        ("source.js", Language::JavaScript),
        ("source.mjs", Language::JavaScript),
        ("source.cjs", Language::JavaScript),
        ("source.jsx", Language::Jsx),
        ("source.py", Language::Python),
        ("source.PY", Language::Python),
        ("source.pyi", Language::Python),
        ("source.rs", Language::Rust),
        ("source.RS", Language::Rust),
        ("source.go", Language::Go),
        ("source.GO", Language::Go),
        ("source.TS", Language::TypeScript),
    ] {
        assert_eq!(Language::from_path(Path::new(path)), expected, "{path}");
    }

    for path in ["source.pyc", "source.json", "source"] {
        assert_eq!(Language::from_path(Path::new(path)), Language::Unknown);
    }
}

#[test]
fn only_unknown_language_does_not_support_flow_analysis() {
    for language in [
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Jsx,
        Language::Python,
        Language::Rust,
        Language::Go,
    ] {
        assert!(language.supports_flow_analysis());
    }
    assert!(!Language::Unknown.supports_flow_analysis());
}

#[test]
fn serialized_enum_casing_is_stable() {
    assert_eq!(
        serde_json::to_string(&RevisionSuppression::BudgetExceeded).unwrap(),
        "\"budgetExceeded\""
    );
    assert_eq!(
        serde_json::to_string(&RevisionSuppression::Binary).unwrap(),
        "\"binary\""
    );
    assert_eq!(
        serde_json::to_string(&NoticeLevel::Warning).unwrap(),
        "\"warning\""
    );
    assert_eq!(
        serde_json::to_string(&RevisionSide::Old).unwrap(),
        "\"old\""
    );
    assert_eq!(
        serde_json::to_string(&Language::Python).unwrap(),
        "\"python\""
    );
    assert_eq!(serde_json::to_string(&Language::Rust).unwrap(), "\"rust\"");
    assert_eq!(serde_json::to_string(&Language::Go).unwrap(), "\"go\"");
}

#[test]
fn golden_json_locks_the_contract() {
    let values = vec![
        ContractValue::Target(local(Some("HEAD"), true)),
        ContractValue::Target(DiffTarget::Range {
            from: "HEAD~1".into(),
            to: "HEAD".into(),
        }),
        ContractValue::Notice(Notice {
            level: NoticeLevel::Warning,
            message: "sample".into(),
        }),
        ContractValue::SourceRange(SourceRange::new(0, 40, 2, 4).expect("valid source range")),
        ContractValue::RevisionSide(RevisionSide::New),
        ContractValue::Language(Language::Tsx),
        ContractValue::Suppression(RevisionSuppression::UnsupportedTarget),
    ];
    let actual = serde_json::to_string_pretty(&values).unwrap();
    let expected = r#"[
  {
    "kind": "local",
    "baseCommit": "HEAD",
    "includeUntracked": true
  },
  {
    "kind": "range",
    "from": "HEAD~1",
    "to": "HEAD"
  },
  {
    "level": "warning",
    "message": "sample"
  },
  {
    "startByte": 0,
    "endByte": 40,
    "startLine": 2,
    "endLine": 4
  },
  "new",
  "tsx",
  "unsupportedTarget"
]"#;

    assert_eq!(actual, expected);
}
