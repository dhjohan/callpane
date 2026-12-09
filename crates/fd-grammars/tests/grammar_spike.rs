use std::path::Path;

use fd_core::Language;
use fd_grammars::{language_for, supported_languages};
use tree_sitter::{Node, Parser, Tree};

struct GrammarCase {
    path: &'static str,
    language: Language,
    root_kind: &'static str,
    construct_kind: &'static str,
    source: &'static str,
    invalid_source: &'static str,
}

const CASES: &[GrammarCase] = &[
    GrammarCase {
        path: "source.ts",
        language: Language::TypeScript,
        root_kind: "program",
        construct_kind: "function_declaration",
        source: "export function greet(name: string): string { return `Hello ${name}`; }\n",
        invalid_source: "function (",
    },
    GrammarCase {
        path: "source.tsx",
        language: Language::Tsx,
        root_kind: "program",
        construct_kind: "jsx_element",
        source: "export function Greeting({ name }: { name: string }) { return <h1>Hello {name}</h1>; }\n",
        invalid_source: "function (",
    },
    GrammarCase {
        path: "source.js",
        language: Language::JavaScript,
        root_kind: "program",
        construct_kind: "function_declaration",
        source: "export function greet(name) { return `Hello ${name}`; }\n",
        invalid_source: "function (",
    },
    GrammarCase {
        path: "source.jsx",
        language: Language::Jsx,
        root_kind: "program",
        construct_kind: "jsx_element",
        source: "export function Greeting({ name }) { return <h1>Hello {name}</h1>; }\n",
        invalid_source: "function (",
    },
    GrammarCase {
        path: "source.py",
        language: Language::Python,
        root_kind: "module",
        construct_kind: "function_definition",
        source: "def greet(name: str) -> str:\n    return f\"Hello {name}\"\n",
        invalid_source: "def (",
    },
    GrammarCase {
        path: "source.rs",
        language: Language::Rust,
        root_kind: "source_file",
        construct_kind: "function_item",
        source: "pub fn greet(name: &str) -> String {\n    format!(\"Hello {name}\")\n}\n",
        invalid_source: "fn (",
    },
    GrammarCase {
        path: "source.go",
        language: Language::Go,
        root_kind: "source_file",
        construct_kind: "function_declaration",
        source: "package main\n\nfunc greet(name string) string {\n\treturn \"Hello \" + name\n}\n",
        invalid_source: "func (",
    },
];

fn parse(case: &GrammarCase, source: &str) -> Tree {
    let language = Language::from_path(Path::new(case.path));
    assert_eq!(language, case.language);
    assert!(language.supports_flow_analysis());

    let grammar = language_for(language).unwrap_or_else(|| {
        panic!(
            "{} should have a compiled grammar in the default build",
            language.grammar_id()
        )
    });
    let mut parser = Parser::new();
    parser
        .set_language(&grammar)
        .unwrap_or_else(|error| panic!("failed to load {}: {error}", language.grammar_id()));
    parser
        .parse(source, None)
        .unwrap_or_else(|| panic!("failed to parse {}", case.path))
}

fn contains_named_kind(node: Node<'_>, expected: &str) -> bool {
    if node.is_named() && node.kind() == expected {
        return true;
    }

    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .any(|child| contains_named_kind(child, expected))
}

fn contains_error(node: Node<'_>) -> bool {
    if node.is_error() {
        return true;
    }

    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| contains_error(child))
}

#[test]
fn every_analyzable_family_parses_with_its_compiled_grammar() {
    let expected_languages = CASES.iter().map(|case| case.language).collect::<Vec<_>>();
    assert_eq!(supported_languages(), expected_languages);
    assert_eq!(language_for(Language::Unknown), None);

    for case in CASES {
        let tree = parse(case, case.source);
        let root = tree.root_node();
        assert_eq!(root.kind(), case.root_kind, "{}", case.path);
        assert!(!root.has_error(), "{}", case.path);
        assert!(
            contains_named_kind(root, case.construct_kind),
            "{} should contain a named {} node",
            case.path,
            case.construct_kind
        );
    }
}

#[test]
fn every_compiled_grammar_returns_a_partial_tree_for_syntax_errors() {
    for case in CASES {
        let tree = parse(case, case.invalid_source);
        let root = tree.root_node();
        assert!(root.has_error(), "{}", case.path);
        assert!(
            contains_error(root),
            "{} should contain an ERROR node",
            case.path
        );
    }
}
