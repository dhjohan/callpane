//! TypeScript/JavaScript import/export metadata extraction tests.
//!
//! The extraction tier is deliberately metadata-only in this slice: the
//! engine graph is built on top of these records in S11B. These tests assert
//! the exact bindings and callable identities the graph will consume.

use std::path::Path;

use fd_core::Language;
use fd_flow::{ExportBinding, ImportBinding, NodeId, RevisionAnalysisInput, RevisionSide, analyze};

fn ts_input(path: &str, src: &str) -> RevisionAnalysisInput {
    RevisionAnalysisInput {
        side: RevisionSide::New,
        path: path.as_bytes().to_vec(),
        language: Language::from_path(Path::new(path)),
        bytes: src.as_bytes().to_vec(),
        changed_ranges: Vec::new(),
        present: true,
        suppression: None,
    }
}

fn callable_id(result: &fd_flow::RevisionAnalysisResult, name: &str) -> NodeId {
    result
        .callables
        .iter()
        .find(|callable| callable.name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("callable {name} must be extracted: {result:?}"))
        .id
        .clone()
}

#[test]
fn extracts_named_default_namespace_and_side_effect_imports() {
    let result = analyze(&ts_input(
        "src/main.ts",
        concat!(
            "import { g, h as localH } from \"./g\";\n",
            "import fallback from \"./fallback\";\n",
            "import * as ns from \"./namespace\";\n",
            "import \"./side-effect\";\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.imports,
        vec![
            ImportBinding::Named {
                module: "./g".to_owned(),
                local: "g".to_owned(),
                exported: "g".to_owned(),
            },
            ImportBinding::Named {
                module: "./g".to_owned(),
                local: "localH".to_owned(),
                exported: "h".to_owned(),
            },
            ImportBinding::Default {
                module: "./fallback".to_owned(),
                local: "fallback".to_owned(),
            },
            ImportBinding::Namespace {
                module: "./namespace".to_owned(),
                local: "ns".to_owned(),
            },
            ImportBinding::SideEffect {
                module: "./side-effect".to_owned(),
            },
        ]
    );
}

#[test]
fn extracts_local_named_default_and_function_value_exports() {
    let result = analyze(&ts_input(
        "src/exports.ts",
        concat!(
            "export function named() { return 1; }\n",
            "export const arrow = () => 2;\n",
            "const listed = () => 3;\n",
            "export { listed as alias };\n",
            "export function* generated() { yield 1; }\n",
            "export default function chosen() { return chosenLeftUndisturbed(); }\n",
            "function chosenLeftUndisturbed() { return 0; }\n",
        ),
    ))
    .expect("fixture must analyze");

    let named = callable_id(&result, "named");
    // const arrow callables have no name field; find their ids by excluded names
    // through the export bindings themselves below.
    let listed = result
        .callables
        .iter()
        .filter(|callable| callable.name.is_none())
        .map(|callable| callable.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        listed.len(),
        2,
        "arrow const and listed const are anonymous callables"
    );
    let generated = callable_id(&result, "generated");
    let chosen = callable_id(&result, "chosen");

    assert!(result.exports.contains(&ExportBinding::Local {
        exported_name: "named".to_owned(),
        callable: named,
    }));
    assert!(result.exports.contains(&ExportBinding::Local {
        exported_name: "generated".to_owned(),
        callable: generated,
    }));
    assert!(result.exports.contains(&ExportBinding::Local {
        exported_name: "default".to_owned(),
        callable: chosen,
    }));
    let local_names: Vec<&ExportBinding> = result
        .exports
        .iter()
        .filter(|binding| matches!(binding, ExportBinding::Local { .. }))
        .collect();
    assert!(local_names.iter().any(|binding| matches!(
        binding,
        ExportBinding::Local { exported_name, callable }
            if exported_name == "arrow" && listed.contains(callable)
    )));
    assert!(local_names.iter().any(|binding| matches!(
        binding,
        ExportBinding::Local { exported_name, callable }
            if exported_name == "alias" && listed.contains(callable)
    )));
}

#[test]
fn extracts_reexports_with_source_and_external_names() {
    let result = analyze(&ts_input(
        "src/barrel.ts",
        concat!(
            "export { g as renamed } from \"./g\";\n",
            "export { default as fallback } from \"./fallback\";\n",
            "export * from \"./star\";\n",
            "export * as ns from \"./namespace\";\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.exports,
        vec![
            ExportBinding::ReExport {
                module: "./g".to_owned(),
                exported_name: "renamed".to_owned(),
                source_name: "g".to_owned(),
            },
            ExportBinding::ReExport {
                module: "./fallback".to_owned(),
                exported_name: "fallback".to_owned(),
                source_name: "default".to_owned(),
            },
            ExportBinding::StarReExport {
                module: "./star".to_owned(),
            },
        ]
    );
}

#[test]
fn extracts_default_anonymous_and_identifier_exports() {
    let anonymous = analyze(&ts_input("src/anonymous.ts", "export default () => 1;\n"))
        .expect("fixture must analyze");
    let arrow = anonymous
        .callables
        .iter()
        .find(|callable| callable.name.is_none())
        .expect("anonymous default callable")
        .id
        .clone();
    assert_eq!(
        anonymous.exports,
        vec![ExportBinding::Local {
            exported_name: "default".to_owned(),
            callable: arrow,
        }]
    );

    let named = analyze(&ts_input(
        "src/named-default.ts",
        "export function chosen() { return 1; }\nexport default chosen;\n",
    ))
    .expect("fixture must analyze");
    let chosen = callable_id(&named, "chosen");
    assert!(named.exports.contains(&ExportBinding::Local {
        exported_name: "default".to_owned(),
        callable: chosen,
    }));
}

#[test]
fn escaped_specifiers_produce_no_import_edge() {
    let result = analyze(&ts_input(
        "src/escaped.ts",
        "import { g } from \"./g\\u0069\";\nimport h from \"./h\";\n",
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.imports,
        vec![ImportBinding::Default {
            module: "./h".to_owned(),
            local: "h".to_owned(),
        }],
        "the escaped specifier must not invent an edge, while the plain one still does: {:?}",
        result.imports
    );

    let escaped_reexport = analyze(&ts_input(
        "src/escaped-export.ts",
        "export { h } from \"./h\\u0069\";\nexport function local() { return 1; }\n",
    ))
    .expect("fixture must analyze");
    assert!(
        !escaped_reexport
            .exports
            .iter()
            .any(|binding| matches!(binding, ExportBinding::ReExport { .. })),
        "an escaped re-export source must not be reinterpreted as a local export: {:?}",
        escaped_reexport.exports
    );
    let local = callable_id(&escaped_reexport, "local");
    assert!(escaped_reexport.exports.contains(&ExportBinding::Local {
        exported_name: "local".to_owned(),
        callable: local,
    }));
}

#[test]
fn valid_imports_survive_an_unrelated_parse_error() {
    let result = analyze(&ts_input(
        "src/partial.ts",
        concat!(
            "import { g } from \"./g\";\n",
            "export function h() { return g(); }\n",
            "const broken = ;\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.imports,
        vec![ImportBinding::Named {
            module: "./g".to_owned(),
            local: "g".to_owned(),
            exported: "g".to_owned(),
        }]
    );
    let h = callable_id(&result, "h");
    assert!(result.exports.contains(&ExportBinding::Local {
        exported_name: "h".to_owned(),
        callable: h,
    }));
    assert_eq!(
        result.parse_status,
        fd_flow::ParseStatus::PartialParse,
        "the unrelated syntax error still makes the file partial"
    );
}

#[test]
fn type_only_imports_and_exports_are_not_callable_edges() {
    let result = analyze(&ts_input(
        "src/types.ts",
        concat!(
            "import type { G } from \"./g\";\n",
            "import { type H, h } from \"./h\";\n",
            "export type { T } from \"./t\";\n",
            "export { type U, u as v } from \"./u\";\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.imports,
        vec![ImportBinding::Named {
            module: "./h".to_owned(),
            local: "h".to_owned(),
            exported: "h".to_owned(),
        }]
    );
    assert_eq!(
        result.exports,
        vec![ExportBinding::ReExport {
            module: "./u".to_owned(),
            exported_name: "v".to_owned(),
            source_name: "u".to_owned(),
        }]
    );
}

#[test]
fn non_ts_families_extract_no_import_or_export_metadata() {
    let src = "def g():\n    return 1\n\ndef f():\n    return g()\n";
    let result = analyze(&RevisionAnalysisInput {
        side: RevisionSide::New,
        path: b"src/main.py".to_vec(),
        language: Language::Python,
        bytes: src.as_bytes().to_vec(),
        changed_ranges: Vec::new(),
        present: true,
        suppression: None,
    })
    .expect("fixture must analyze");

    assert!(result.imports.is_empty());
    assert!(result.exports.is_empty());
}
