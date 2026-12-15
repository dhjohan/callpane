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

fn callable_at(result: &fd_flow::RevisionAnalysisResult, src: &str, needle: &str) -> NodeId {
    let start = src
        .find(needle)
        .unwrap_or_else(|| panic!("fixture must contain {needle:?}"));
    result
        .callables
        .iter()
        .find(|callable| callable.id.byte_range.start == start)
        .unwrap_or_else(|| panic!("callable at {needle:?} must be extracted: {result:?}"))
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
    let src = concat!(
        "export function named() { return 1; }\n",
        "export const arrow = () => 2;\n",
        "const listed = () => 3;\n",
        "export { listed as alias };\n",
        "export function* generated() { yield 1; }\n",
        "export default function chosen() { return chosenLeftUndisturbed(); }\n",
        "function chosenLeftUndisturbed() { return 0; }\n",
    );
    let result = analyze(&ts_input("src/exports.ts", src)).expect("fixture must analyze");

    assert_eq!(
        result.exports,
        vec![
            ExportBinding::Local {
                exported_name: "named".to_owned(),
                callable: callable_id(&result, "named"),
            },
            ExportBinding::Local {
                exported_name: "arrow".to_owned(),
                callable: callable_at(&result, src, "() => 2"),
            },
            ExportBinding::Local {
                exported_name: "alias".to_owned(),
                callable: callable_at(&result, src, "() => 3"),
            },
            ExportBinding::Local {
                exported_name: "generated".to_owned(),
                callable: callable_id(&result, "generated"),
            },
            ExportBinding::Local {
                exported_name: "default".to_owned(),
                callable: callable_id(&result, "chosen"),
            },
        ]
    );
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
    assert_eq!(
        named.exports,
        vec![
            ExportBinding::Local {
                exported_name: "chosen".to_owned(),
                callable: chosen.clone(),
            },
            ExportBinding::Local {
                exported_name: "default".to_owned(),
                callable: chosen,
            },
        ]
    );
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
        concat!(
            "export { h } from \"./h\\u0069\";\n",
            "function h() { return 1; }\n",
            "export function local() { return 2; }\n",
        ),
    ))
    .expect("fixture must analyze");
    assert_eq!(
        escaped_reexport.exports,
        vec![ExportBinding::Local {
            exported_name: "local".to_owned(),
            callable: callable_id(&escaped_reexport, "local"),
        }],
        "an escaped re-export source must not be reinterpreted as a local export: {:?}",
        escaped_reexport.exports
    );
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
fn export_lists_resolve_only_module_scope_bindings() {
    let src = concat!(
        "const listed = () => 3;\n",
        "export { listed as alias };\n",
        "function outer() { function listed() { return 4; } return listed(); }\n",
        "class C { listed() { return 5; } }\n",
        "const obj = { listed() { return 6; } };\n",
    );
    let result = analyze(&ts_input("src/scope.ts", src)).expect("fixture must analyze");

    assert_eq!(
        result.exports,
        vec![ExportBinding::Local {
            exported_name: "alias".to_owned(),
            callable: callable_at(&result, src, "() => 3"),
        }],
        "only the module-scope listed binding may be exported"
    );
}

#[test]
fn a_method_name_alone_is_not_a_module_export() {
    let result = analyze(&ts_input(
        "src/method.ts",
        "class C { m() { return 1; } }\nexport { m };\n",
    ))
    .expect("fixture must analyze");

    assert_eq!(result.exports, Vec::<ExportBinding>::new());
}

#[test]
fn nested_import_and_export_statements_are_not_file_level_edges() {
    let result = analyze(&ts_input(
        "src/nested.ts",
        concat!(
            "namespace N { export function f() { return 1; } export const g = () => 2; }\n",
            "declare module \"x\" { export function h() { return 3; } }\n",
            "function outer() { import { i } from \"./i\"; return i; }\n",
            "export { f, g, h };\n",
            "export default f;\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(result.imports, Vec::<ImportBinding>::new());
    assert_eq!(result.exports, Vec::<ExportBinding>::new());
}

#[test]
fn duplicate_local_exports_are_deduplicated() {
    let result = analyze(&ts_input(
        "src/duplicate.ts",
        "export function f() { return 1; }\nexport { f };\n",
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.exports,
        vec![ExportBinding::Local {
            exported_name: "f".to_owned(),
            callable: callable_id(&result, "f"),
        }]
    );
}

#[test]
fn suppressed_inputs_extract_no_import_or_export_metadata() {
    let mut input = ts_input(
        "src/suppressed.ts",
        "import { g } from \"./g\";\nexport function h() { return g(); }\n",
    );
    input.suppression = Some(fd_core::RevisionSuppression::Binary);
    let result = analyze(&input).expect("fixture must analyze");

    assert!(result.imports.is_empty());
    assert!(result.exports.is_empty());
}

#[test]
fn explicit_export_names_include_non_callable_and_namespace_exports() {
    let result = analyze(&ts_input(
        "src/occupancy.ts",
        concat!(
            "export const value = 1;\n",
            "export function callable() { return 1; }\n",
            "export const arrow = () => 2;\n",
            "export * as ns from \"./ns\";\n",
            "export default 42;\n",
            "export type OnlyType = string;\n",
        ),
    ))
    .expect("fixture must analyze");

    // Non-callable, namespace, and even non-callable default exports occupy
    // their runtime names (shadowing stars); a type-only export does not.
    assert_eq!(
        result.explicit_export_names,
        vec![
            "value".to_owned(),
            "callable".to_owned(),
            "arrow".to_owned(),
            "ns".to_owned(),
            "default".to_owned(),
        ]
    );
    // Only the callable exports produce callable edges.
    assert_eq!(result.exports.len(), 2, "{:?}", result.exports);
}

#[test]
fn an_imported_binding_in_an_export_list_becomes_a_reexport_edge() {
    let result = analyze(&ts_input(
        "src/indirect.ts",
        concat!(
            "import { g, h as localH } from \"./g\";\n",
            "import fallback from \"./fallback\";\n",
            "import * as ns from \"./ns\";\n",
            "export { g, localH as renamed, fallback, ns };\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.exports,
        vec![
            ExportBinding::ReExport {
                module: "./g".to_owned(),
                exported_name: "g".to_owned(),
                source_name: "g".to_owned(),
            },
            ExportBinding::ReExport {
                module: "./g".to_owned(),
                exported_name: "renamed".to_owned(),
                source_name: "h".to_owned(),
            },
            ExportBinding::ReExport {
                module: "./fallback".to_owned(),
                exported_name: "fallback".to_owned(),
                source_name: "default".to_owned(),
            },
        ]
    );
    assert_eq!(
        result.explicit_export_names,
        vec![
            "g".to_owned(),
            "renamed".to_owned(),
            "fallback".to_owned(),
            "ns".to_owned(),
        ]
    );
}

#[test]
fn destructured_namespace_and_declare_exports_occupy_their_names() {
    let result = analyze(&ts_input(
        "src/occupancy2.ts",
        concat!(
            "export const { f, g: h, ...rest } = obj;\n",
            "export const { shorthand = 1 } = obj;\n",
            "export const [i, , j] = arr;\n",
            "export namespace ns { export function inner() { return 0; } }\n",
            "export declare const declared: () => void;\n",
            "export declare function declaredFn(): void;\n",
            "export declare class DeclaredClass {}\n",
            "export * as \"strange-name\" from \"./x\";\n",
        ),
    ))
    .expect("fixture must analyze");

    for name in [
        "f",
        "h",
        "rest",
        "shorthand",
        "i",
        "j",
        "ns",
        "declared",
        "declaredFn",
        "DeclaredClass",
        "strange-name",
    ] {
        assert!(
            result.explicit_export_names.iter().any(|n| n == name),
            "{name} must occupy its export name: {:?}",
            result.explicit_export_names
        );
    }
    // None of these is a callable edge (destructured values are not direct
    // callable expressions; declare signatures have no bodies; namespace
    // inner functions are not module exports).
    assert_eq!(
        result.exports,
        Vec::<ExportBinding>::new(),
        "{:?}",
        result.exports
    );
}

#[test]
fn escaped_specifiers_record_poisoning_locals_and_occupancy() {
    let result = analyze(&ts_input(
        "src/escaped.ts",
        concat!(
            "import { g } from \"./b\\u0067\";\n",
            "import fallback from \"./x\\u0079\";\n",
            "export { f } from \"./x\\u0079\";\n",
            "export * as ns from \"./y\\u0079\";\n",
        ),
    ))
    .expect("fixture must analyze");

    // No edges are recorded for escaped specifiers...
    assert_eq!(result.imports, Vec::<ImportBinding>::new());
    assert_eq!(result.exports, Vec::<ExportBinding>::new());
    // ...but the import locals are recorded so resolution must poison
    // uniqueness for calls to them instead of claiming a local candidate.
    assert_eq!(
        result.unresolved_import_locals,
        vec!["g".to_owned(), "fallback".to_owned()]
    );
    // And the escaped re-export names still occupy against stars.
    assert_eq!(
        result.explicit_export_names,
        vec!["f".to_owned(), "ns".to_owned()]
    );
    // Their sources were unsearchable: lookup must report incomplete.
    assert_eq!(
        result.unresolved_export_names,
        vec!["f".to_owned(), "ns".to_owned()]
    );
    assert!(!result.unresolved_star_export);
}

#[test]
fn an_escaped_star_reexport_records_incompleteness() {
    let result = analyze(&ts_input(
        "src/escaped-star.ts",
        "export * from \"./b\\u0067\";\n",
    ))
    .expect("fixture must analyze");

    assert_eq!(result.exports, Vec::<ExportBinding>::new());
    assert!(result.explicit_export_names.is_empty());
    assert!(result.unresolved_star_export);
    assert!(result.unresolved_export_names.is_empty());
}

#[test]
fn non_ts_families_extract_no_import_or_export_metadata() {
    // Go has no cross-file slice yet (S11E); Python does (S11C, see
    // py_imports_exports.rs). This pins that Go extraction stays empty.
    let src = "package main\n\nfunc g() int { return 1 }\nfunc f() { g() }\n";
    let result = analyze(&RevisionAnalysisInput {
        side: RevisionSide::New,
        path: b"src/main.go".to_vec(),
        language: Language::Go,
        bytes: src.as_bytes().to_vec(),
        changed_ranges: Vec::new(),
        present: true,
        suppression: None,
    })
    .expect("fixture must analyze");

    assert!(result.imports.is_empty());
    assert!(result.exports.is_empty());
    assert!(result.explicit_export_names.is_empty());
    assert!(result.all_export_names.is_none());
    assert!(!result.all_export_unresolved);
}
