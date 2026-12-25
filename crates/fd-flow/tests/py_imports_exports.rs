//! Python import/export metadata extraction tests (S11C, ADR 0010).
//! The extraction tier records module-level bindings only; conditional
//! and nested bindings never become module exports.

use std::path::Path;

use fd_core::Language;
use fd_flow::{ExportBinding, ImportBinding, NodeId, RevisionAnalysisInput, RevisionSide, analyze};

fn py_input(path: &str, src: &str) -> RevisionAnalysisInput {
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
fn extracts_plain_and_from_imports_with_relative_levels() {
    let result = analyze(&py_input(
        "pkg/main.py",
        concat!(
            "import os\n",
            "import pkg.sub\n",
            "import pkg.sub as sub\n",
            "from pkg.sub import f, g as h\n",
            "from . import sibling\n",
            "from .mod import f\n",
            "from ..pkg import f\n",
            "from . import *\n",
            "from pkg import *\n",
        ),
    ))
    .expect("fixture must analyze");

    assert_eq!(
        result.imports,
        vec![
            ImportBinding::Namespace {
                module: "os".to_owned(),
                local: "os".to_owned(),
            },
            ImportBinding::Namespace {
                module: "pkg.sub".to_owned(),
                local: "pkg".to_owned(),
            },
            ImportBinding::Namespace {
                module: "pkg.sub".to_owned(),
                local: "sub".to_owned(),
            },
            ImportBinding::Named {
                module: "pkg.sub".to_owned(),
                local: "f".to_owned(),
                exported: "f".to_owned(),
            },
            ImportBinding::Named {
                module: "pkg.sub".to_owned(),
                local: "h".to_owned(),
                exported: "g".to_owned(),
            },
            ImportBinding::Named {
                module: ".".to_owned(),
                local: "sibling".to_owned(),
                exported: "sibling".to_owned(),
            },
            ImportBinding::Named {
                module: ".mod".to_owned(),
                local: "f".to_owned(),
                exported: "f".to_owned(),
            },
            ImportBinding::Named {
                module: "..pkg".to_owned(),
                local: "f".to_owned(),
                exported: "f".to_owned(),
            },
            ImportBinding::Star {
                module: ".".to_owned(),
            },
            ImportBinding::Star {
                module: "pkg".to_owned(),
            },
        ]
    );
    // Plain imports occupy their local names; from-imports re-export.
    assert!(result.explicit_export_names.contains(&"os".to_owned()));
    assert!(result.explicit_export_names.contains(&"pkg".to_owned()));
    assert!(result.explicit_export_names.contains(&"sub".to_owned()));
    assert!(
        result.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::ReExport { module, exported_name, source_name }
                if module == "pkg.sub" && exported_name == "h" && source_name == "g"
        )),
        "{:?}",
        result.exports
    );
    assert!(
        result.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::StarReExport { module } if module == "pkg"
        )),
        "{:?}",
        result.exports
    );
}

#[test]
fn extracts_top_level_functions_lambdas_aliases_and_class_occupancy() {
    let src = concat!(
        "@identity\n",
        "def decorated():\n    return 1\n",
        "async def aplain():\n    return 2\n",
        "lam = lambda: 3\n",
        "alias = decorated\n",
        "value = 42\n",
        "class Thing:\n    def method(self):\n        return 4\n",
        "rebound = lam\n",
    );
    let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");

    let local = |name: &str, id: NodeId| ExportBinding::Local {
        exported_name: name.to_owned(),
        callable: id,
    };
    let lambda_id = result
        .callables
        .iter()
        .find(|callable| callable.kind == fd_flow::CallableKind::Closure)
        .expect("lambda callable")
        .id
        .clone();
    assert!(
        result
            .exports
            .contains(&local("decorated", callable_id(&result, "decorated")))
    );
    assert!(
        result
            .exports
            .contains(&local("aplain", callable_id(&result, "aplain")))
    );
    assert!(result.exports.contains(&local("lam", lambda_id.clone())));
    assert!(
        result
            .exports
            .contains(&local("alias", callable_id(&result, "decorated")))
    );
    assert!(result.exports.contains(&local("rebound", lambda_id)));
    // Class and plain value occupy without callable edges; the method is
    // never a module export.
    assert!(result.exports.iter().any(|edge| matches!(
        edge,
        ExportBinding::Opaque { exported_name } if exported_name == "Thing"
    )));
    assert!(result.exports.iter().any(|edge| matches!(
        edge,
        ExportBinding::Opaque { exported_name } if exported_name == "value"
    )));
    assert!(
        !result.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::Local { exported_name, .. } if exported_name == "method"
        )),
        "{:?}",
        result.exports
    );
    for name in ["Thing", "value", "lam", "alias"] {
        assert!(
            result.explicit_export_names.contains(&name.to_owned()),
            "{name} explicit: {:?}",
            result.explicit_export_names
        );
    }
}

#[test]
fn a_later_non_callable_rebinding_shadows_an_earlier_function() {
    let src = "def f():\n    return 1\n\nf = 42\n";
    let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");

    // Ordered providers: Local(f) then Opaque(f) -- last binding wins.
    let positions: Vec<&str> = result
        .exports
        .iter()
        .filter_map(|edge| match edge {
            ExportBinding::Local { exported_name, .. } if exported_name == "f" => Some("local"),
            ExportBinding::Opaque { exported_name } if exported_name == "f" => Some("opaque"),
            _ => None,
        })
        .collect();
    assert_eq!(positions, vec!["local", "opaque"], "{:?}", result.exports);
}

#[test]
fn assert_chain_lambda_defaults_and_mutation_arguments_all_rebind() {
    // Ordered binding events for one name: "local" for a def, "opaque" for a
    // non-callable rebinding.
    let positions = |src: &str, name: &str| -> Vec<String> {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        result
            .exports
            .iter()
            .filter_map(|edge| match edge {
                ExportBinding::Local { exported_name, .. } if exported_name == name => {
                    Some("local".to_owned())
                }
                ExportBinding::Opaque { exported_name } if exported_name == name => {
                    Some("opaque".to_owned())
                }
                _ => None,
            })
            .collect()
    };

    // 3a: a walrus inside `assert` rebinds the name after the def.
    assert_eq!(
        positions("def f():\n    return 1\nassert (f := 42)\n", "f"),
        vec!["local", "opaque"]
    );
    // 3a: `assert` can also mutate `__all__`.
    let assert_all = analyze(&py_input(
        "src/main.py",
        "__all__ = ['f']\nassert __all__.pop()\n",
    ))
    .expect("fixture must analyze");
    assert!(assert_all.all_export_unresolved, "{assert_all:?}");

    // 3b: a nested identifier target of a chained assignment rebinds even
    // when the OUTER target is a pattern.
    assert_eq!(positions("(a, b) = f = (1, 2)\n", "f"), vec!["opaque"]);

    // 3c: a lambda default is evaluated in the enclosing scope.
    assert_eq!(
        positions("g = lambda x=(f := 42): x\n", "f"),
        vec!["opaque"]
    );

    // 3d: a walrus argument to an `__all__` mutation binds a module name.
    assert_eq!(
        positions("__all__ = ['g']\n__all__.append((f := 42))\n", "f"),
        vec!["opaque"]
    );

    // A lambda in a chained pattern-tail position stays a callable binding.
    assert_eq!(positions("(a, b) = f = lambda: 1\n", "f"), vec!["local"]);
    // Chained targets are recorded from special outer-target positions too.
    assert_eq!(positions("__all__ = f = ['g']\n", "f"), vec!["opaque"]);
    assert_eq!(positions("__all__[0] = f = 'g'\n", "f"), vec!["opaque"]);
    // A walrus argument to an `__all__` mutation inside `assert` binds too.
    assert_eq!(
        positions("assert __all__.append((f := 42))\n", "f"),
        vec!["opaque"]
    );
}

#[test]
fn literal_all_is_recorded_and_nonliteral_all_is_unresolved() {
    let literal = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\n__all__ = ['f', \"g\", 'f']\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        literal.all_export_names,
        Some(vec!["f".to_owned(), "g".to_owned()])
    );
    assert!(!literal.all_export_unresolved);

    let tuple =
        analyze(&py_input("src/main.py", "__all__ = ('a',)\n")).expect("fixture must analyze");
    assert_eq!(tuple.all_export_names, Some(vec!["a".to_owned()]));

    let empty = analyze(&py_input("src/main.py", "__all__ = []\n")).expect("fixture must analyze");
    assert_eq!(empty.all_export_names, Some(Vec::new()));
    assert!(!empty.all_export_unresolved);

    let absent = analyze(&py_input("src/main.py", "def f():\n    return 1\n"))
        .expect("fixture must analyze");
    assert!(absent.all_export_names.is_none());
    assert!(!absent.all_export_unresolved);

    for src in [
        "__all__ = NAMES\n",
        "__all__ = ['a'] + ['b']\n",
        "__all__ = [x for x in y]\n",
        "__all__ = f'{x}'\n",
        "__all__ = b'a'\n",
        "__all__ = ['a\\n']\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert!(result.all_export_names.is_none(), "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}");
    }
}

#[test]
fn augmented_and_mutated_all_extend_only_literal_forms() {
    let extended = analyze(&py_input(
        "src/main.py",
        "__all__ = ['a']\n__all__ += ['b', 'a']\n__all__.append('c')\n__all__.extend(('d',))\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        extended.all_export_names,
        Some(vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned()
        ])
    );
    assert!(!extended.all_export_unresolved);

    let dynamic = analyze(&py_input(
        "src/main.py",
        "__all__ = ['a']\n__all__.append(name)\n",
    ))
    .expect("fixture must analyze");
    assert!(dynamic.all_export_names.is_none());
    assert!(dynamic.all_export_unresolved);
}

#[test]
fn nested_and_conditional_imports_are_not_module_exports() {
    let src = concat!(
        "def outer():\n    from x import f\n    return f\n",
        "if TYPE_CHECKING:\n    from y import T\n",
        "from z import real\n",
    );
    let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");

    assert_eq!(
        result.imports,
        vec![ImportBinding::Named {
            module: "z".to_owned(),
            local: "real".to_owned(),
            exported: "real".to_owned(),
        }]
    );
    assert!(
        !result.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::Local { exported_name, .. } if exported_name == "f"
        )),
        "{:?}",
        result.exports
    );
    // The conditional (TYPE_CHECKING) import binds `T` at module scope:
    // recorded opaque, never a callable export.
    assert!(result.exports.iter().any(|edge| matches!(
        edge,
        ExportBinding::Opaque { exported_name } if exported_name == "T"
    )));
}

#[test]
fn future_imports_record_nothing() {
    let result = analyze(&py_input(
        "src/main.py",
        "from __future__ import annotations\ndef f():\n    return 1\n",
    ))
    .expect("fixture must analyze");
    assert!(result.imports.is_empty(), "{:?}", result.imports);
    assert!(
        !result
            .explicit_export_names
            .contains(&"annotations".to_owned()),
        "{:?}",
        result.explicit_export_names
    );
}

fn provider_positions(result: &fd_flow::RevisionAnalysisResult, name: &str) -> Vec<&'static str> {
    result
        .exports
        .iter()
        .filter_map(|edge| match edge {
            ExportBinding::Local { exported_name, .. } if exported_name == name => Some("local"),
            ExportBinding::Opaque { exported_name } if exported_name == name => Some("opaque"),
            ExportBinding::ReExport { exported_name, .. } if exported_name == name => {
                Some("reexport")
            }
            _ => None,
        })
        .collect()
}

#[test]
fn an_alias_resolves_to_the_binding_live_at_its_statement() {
    // def f (v1); g = f; def f (v2): g must bind v1, point-in-time.
    let src = "def f():\n    return 1\n\ng = f\n\ndef f():\n    return 2\n";
    let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
    let mut f_ids: Vec<NodeId> = result
        .callables
        .iter()
        .filter(|callable| callable.name.as_deref() == Some("f"))
        .map(|callable| callable.id.clone())
        .collect();
    f_ids.sort_by_key(|id| id.byte_range.start);
    let g_edges: Vec<&NodeId> = result
        .exports
        .iter()
        .filter_map(|edge| match edge {
            ExportBinding::Local {
                exported_name,
                callable,
            } if exported_name == "g" => Some(callable),
            _ => None,
        })
        .collect();
    assert_eq!(g_edges, vec![&f_ids[0]], "{:?}", result.exports);

    // def f; g = f; from b import f: the later import must not rewrite g.
    let src2 = "def f():\n    return 1\n\ng = f\n\nfrom b import f\n";
    let result2 = analyze(&py_input("src/main.py", src2)).expect("fixture must analyze");
    assert!(
        result2.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::Local { exported_name, callable }
                if exported_name == "g" && *callable == callable_id(&result2, "f")
        )),
        "{:?}",
        result2.exports
    );
    assert!(
        !result2.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::ReExport { exported_name, .. } if exported_name == "g"
        )),
        "{:?}",
        result2.exports
    );

    // class f; g = f; def f: g binds the class (opaque), never the def.
    let src3 = "class f:\n    pass\n\ng = f\n\ndef f():\n    return 1\n";
    let result3 = analyze(&py_input("src/main.py", src3)).expect("fixture must analyze");
    assert_eq!(provider_positions(&result3, "g"), vec!["opaque"]);

    // g = f before any def f: NameError at runtime; opaque only.
    let src4 = "g = f\n\ndef f():\n    return 1\n";
    let result4 = analyze(&py_input("src/main.py", src4)).expect("fixture must analyze");
    assert_eq!(provider_positions(&result4, "g"), vec!["opaque"]);
}

#[test]
fn all_subscript_and_del_mutations_are_unresolved() {
    for src in [
        "__all__ = ['f']\n__all__[0] = 'g'\n",
        "__all__ = ['f', 'g']\ndel __all__[0]\n",
        "__all__ = ['f']\n__all__[0] += 'x'\n",
        "__all__ = ['f']\n__all__[:] = ['g']\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert!(result.all_export_names.is_none(), "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}");
    }
}

#[test]
fn nested_and_parenthesized_all_mutations_are_seen() {
    let conditional = analyze(&py_input(
        "src/main.py",
        "__all__ = ['f']\nif x:\n    __all__.remove('f')\n",
    ))
    .expect("fixture must analyze");
    assert!(conditional.all_export_names.is_none());
    assert!(conditional.all_export_unresolved);

    let paren_append = analyze(&py_input(
        "src/main.py",
        "__all__ = ['f']\n(__all__.append('g'))\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        paren_append.all_export_names,
        Some(vec!["f".to_owned(), "g".to_owned()])
    );
    assert!(!paren_append.all_export_unresolved);

    let rhs_call = analyze(&py_input(
        "src/main.py",
        "__all__ = ['f']\nx = __all__.append('g')\n",
    ))
    .expect("fixture must analyze");
    assert!(rhs_call.all_export_unresolved, "{rhs_call:?}");
}

#[test]
fn parenthesized_walrus_splat_and_type_alias_rebindings_shadow() {
    let cases: &[(&str, &str)] = &[
        ("def f():\n    return 1\n\n(f) = 42\n", "f"),
        ("def f():\n    return 1\n\nx = (f := 42)\n", "f"),
        ("def f():\n    return 1\n\n(f := 42)\n", "f"),
        ("def f():\n    return 1\n\ndel (f)\n", "f"),
        ("def f():\n    return 1\n\ntype f = int\n", "f"),
        ("def a():\n    return 1\n\n*a, b = vals\n", "a"),
        ("def m():\n    return 1\n\nx, *m, y = vals\n", "m"),
    ];
    for (src, name) in cases {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            provider_positions(&result, name),
            vec!["local", "opaque"],
            "{src:?}: {:?}",
            result.exports
        );
    }
    // A bare annotation binds nothing: the def stays claimable.
    let bare = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nf: int\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&bare, "f"), vec!["local"]);
}

#[test]
fn match_captures_shadow_defs_without_claiming_classes() {
    let cases: &[(&str, &str)] = &[
        (
            "def f():\n    return 1\n\nmatch x:\n    case f:\n        pass\n",
            "f",
        ),
        (
            "def f():\n    return 1\n\nmatch x:\n    case Point(f):\n        pass\n",
            "f",
        ),
        (
            "def f():\n    return 1\n\nmatch x:\n    case {'k': f}:\n        pass\n",
            "f",
        ),
        (
            "def f():\n    return 1\n\nmatch x:\n    case [*f, 1]:\n        pass\n",
            "f",
        ),
        (
            "def f():\n    return 1\n\nmatch x:\n    case [1, 2] as f:\n        pass\n",
            "f",
        ),
    ];
    for (src, name) in cases {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            provider_positions(&result, name),
            vec!["local", "opaque"],
            "{src:?}: {:?}",
            result.exports
        );
    }
    // The class name in a class pattern is not itself a binding.
    let class_case = analyze(&py_input(
        "src/main.py",
        "def Point():\n    return 1\n\nmatch x:\n    case Point(f):\n        pass\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&class_case, "Point"), vec!["local"]);
    assert_eq!(provider_positions(&class_case, "f"), vec!["opaque"]);
}

#[test]
fn a_conditional_star_import_is_recorded_and_marks_the_module() {
    let result = analyze(&py_input(
        "src/barrel.py",
        "from b import *\nif x:\n    from c import *\n",
    ))
    .expect("fixture must analyze");
    assert!(result.unresolved_star_export);
    assert!(result.exports.iter().any(|edge| matches!(
        edge,
        ExportBinding::StarReExport { module } if module == "b"
    )));
    assert!(result.exports.iter().any(|edge| matches!(
        edge,
        ExportBinding::ConditionalStar { module } if module == "c"
    )));
}

#[test]
fn an_alias_after_intervening_rebinding_never_claims_the_stale_def() {
    let src = "def f():\n    return 1\n\nf = 42\n\ng = f\n";
    let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
    assert_eq!(
        provider_positions(&result, "g"),
        vec!["opaque"],
        "{:?}",
        result.exports
    );

    let src2 = "from b import f\n\nf = 42\n\ng = f\n";
    let result2 = analyze(&py_input("src/main.py", src2)).expect("fixture must analyze");
    assert_eq!(provider_positions(&result2, "g"), vec!["opaque"]);

    let src3 = "def f():\n    return 1\n\nif x:\n    f = 42\n\ng = f\n";
    let result3 = analyze(&py_input("src/main.py", src3)).expect("fixture must analyze");
    assert_eq!(provider_positions(&result3, "g"), vec!["opaque"]);
}

#[test]
fn all_subscript_targets_through_tuples_and_chains_are_unresolved() {
    for src in [
        "__all__ = ['f', 'g']\n__all__[1], x = 'h', 1\n",
        "__all__ = ['f']\nx = __all__[0] = 'h'\n",
        "__all__ = ['f']\n(__all__[0]) = 'h'\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert!(result.all_export_names.is_none(), "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}");
    }
}

#[test]
fn embedded_all_mutations_and_augmented_walrus_are_seen() {
    let embedded = analyze(&py_input(
        "src/main.py",
        "__all__ = ['f', 'g']\nprint(__all__.pop())\n",
    ))
    .expect("fixture must analyze");
    assert!(embedded.all_export_unresolved, "{embedded:?}");

    let walrus_value = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\ny = (f := __all__.pop())\n",
    ))
    .expect("fixture must analyze");
    assert!(walrus_value.all_export_unresolved);
    assert_eq!(
        provider_positions(&walrus_value, "f"),
        vec!["local", "opaque"]
    );

    let augmented = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nx = 0\nx += (f := 42)\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&augmented, "f"), vec!["local", "opaque"]);

    let all_walrus = analyze(&py_input(
        "src/main.py",
        "__all__ = ['f']\n__all__ = (g := ['x'])\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&all_walrus, "g"), vec!["opaque"]);
}

#[test]
fn list_pattern_splat_keyword_capture_and_generic_alias_shadow() {
    let list_pat = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\n[*f, b] = vals\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&list_pat, "f"), vec!["local", "opaque"]);
    assert_eq!(provider_positions(&list_pat, "b"), vec!["opaque"]);

    let keyword = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nmatch v:\n    case Point(x=f):\n        pass\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&keyword, "f"), vec!["local", "opaque"]);

    let generic = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\ntype f[T] = list[T]\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&generic, "f"), vec!["local", "opaque"]);
    assert_eq!(provider_positions(&generic, "T"), Vec::<&str>::new());

    let conditional = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nif x:\n    type f = int\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        provider_positions(&conditional, "f"),
        vec!["local", "opaque"]
    );
}

#[test]
fn a_star_import_invalidates_live_alias_providers() {
    let src = "def f():\n    return 1\n\nfrom b import *\n\ng = f\n";
    let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
    assert_eq!(
        provider_positions(&result, "g"),
        vec!["opaque"],
        "{:?}",
        result.exports
    );

    let conditional = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nif x:\n    from b import *\n\ng = f\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&conditional, "g"), vec!["opaque"]);
}

#[test]
fn definition_time_bindings_rebind_enclosing_names() {
    // Parameter defaults evaluate at def time and bind at module scope.
    let default = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\ndef f(y=(h := 42)):\n    return y\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&default, "h"), vec!["local", "opaque"]);

    // Return annotations evaluate at def time too.
    let annotation = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\ndef f() -> (h := int):\n    return 1\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        provider_positions(&annotation, "h"),
        vec!["local", "opaque"]
    );

    // Decorators are evaluated before the definition binds.
    let decorated = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\n@deco((h := 42))\ndef f():\n    return 1\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&decorated, "h"), vec!["local", "opaque"]);

    // Class bases and keyword arguments are evaluated at class-creation time.
    let base = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\nclass K((h := int)):\n    pass\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&base, "h"), vec!["local", "opaque"]);

    let metaclass = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\nclass K(metaclass=(h := int)):\n    pass\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&metaclass, "h"), vec!["local", "opaque"]);

    // A decorated class scans both the decorator and the definition-time
    // positions, decorator first.
    let both = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\ndef g():\n    return 1\n\n@deco((h := 42))\nclass K((g := int)):\n    pass\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&both, "h"), vec!["local", "opaque"]);
    assert_eq!(provider_positions(&both, "g"), vec!["local", "opaque"]);
}

#[test]
fn lambda_defaults_inside_compound_statements_rebind() {
    for src in [
        "def h():\n    return 1\n\nif x:\n    g = lambda y=(h := 42): y\n",
        "def h():\n    return 1\n\nfor i in xs:\n    g = lambda y=(h := 42): y\n",
        "def h():\n    return 1\n\nwhile x:\n    g = lambda y=(h := 42): y\n",
        "def h():\n    return 1\n\ntry:\n    g = lambda y=(h := 42): y\nexcept Exception:\n    pass\n",
        "def h():\n    return 1\n\nwith open(f) as fh:\n    g = lambda y=(h := 42): y\n",
        "def h():\n    return 1\n\nmatch x:\n    case 1:\n        g = lambda y=(h := 42): y\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            provider_positions(&result, "h"),
            vec!["local", "opaque"],
            "{src:?}: {:?}",
            result.exports
        );
    }
}

#[test]
fn all_mutation_call_inside_compound_statement_records_walrus_arguments() {
    let result = analyze(&py_input(
        "src/main.py",
        "__all__ = ['g']\ndef h():\n    return 1\nif x:\n    __all__.append((h := 42))\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&result, "h"), vec!["local", "opaque"]);
    assert!(result.all_export_unresolved, "{result:?}");

    // Without a literal __all__, the mutation still poisons the list state.
    let bare = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\nif x:\n    __all__.append((h := 42))\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&bare, "h"), vec!["local", "opaque"]);
    assert!(bare.all_export_unresolved, "{bare:?}");
}

#[test]
fn walrus_in_subscript_targets_rebinds() {
    for src in [
        "def h():\n    return 1\n\nd = {}\nd[h := 1] = 'a'\n",
        "def h():\n    return 1\n\nd = {}\nd[h := 1] += 2\n",
        "def h():\n    return 1\n\nd = {}\ndel d[h := 1]\n",
        "def h():\n    return 1\n\nd = {}\nfor d[h := 1] in xs:\n    pass\n",
        "def h():\n    return 1\n\nd = {}\nif x:\n    d[h := 1] = 'a'\n",
        "def h():\n    return 1\n\nd = {}\nfor e in xs:\n    d[h := 1] = 'a'\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            provider_positions(&result, "h"),
            vec!["local", "opaque"],
            "{src:?}: {:?}",
            result.exports
        );
    }

    // A walrus in an __all__ subscript target also poisons the export list.
    let all = analyze(&py_input(
        "src/main.py",
        "__all__ = ['g']\n__all__[h := 0] = 'g'\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&all, "h"), vec!["opaque"]);
    assert!(all.all_export_unresolved, "{all:?}");

    // Nested subscripts: the innermost slice's walrus is found too.
    let nested = analyze(&py_input(
        "src/main.py",
        "def h():\n    return 1\n\nd = {}\nd[0][h := 1] = 'a'\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&nested, "h"), vec!["local", "opaque"]);
}

#[test]
fn definition_time_bindings_inside_compound_statements_rebind() {
    for src in [
        // Defaults and decorators of a conditionally-defined function.
        "def h():\n    return 1\n\nif x:\n    def f(y=(h := 42)):\n        return y\n",
        "def h():\n    return 1\n\nif x:\n    @deco((h := 42))\n    def f():\n        return 1\n",
        "def h():\n    return 1\n\ntry:\n    def f(y=(h := 42)):\n        return y\nexcept Exception:\n    pass\n",
        "def h():\n    return 1\n\nmatch x:\n    case 1:\n        def f(y=(h := 42)):\n            return y\n",
        "def h():\n    return 1\n\nfor i in xs:\n    def f(y=(h := 42)):\n        return y\n",
        // Decorated definitions: the decorator binds before the definition.
        "def h():\n    return 1\n\ntry:\n    @deco((h := 42))\n    def f():\n        return 1\nexcept Exception:\n    pass\n",
        // Bases and keyword arguments of a conditionally-defined class.
        "def h():\n    return 1\n\nif x:\n    class K((q := int)):\n        pass\n",
        "def h():\n    return 1\n\nwith open(f) as fh:\n    def f(y=(h := 42)):\n        return y\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            provider_positions(&result, if src.contains("q := int") { "q" } else { "h" }),
            if src.contains("q := int") {
                vec!["opaque"]
            } else {
                vec!["local", "opaque"]
            },
            "{src:?}: {:?}",
            result.exports
        );
    }

    // A decorator that mutates __all__ inside a compound statement poisons it.
    let all = analyze(&py_input(
        "src/main.py",
        "__all__ = ['g']\nif x:\n    @__all__.append((h := 1))\n    def f():\n        pass\n",
    ))
    .expect("fixture must analyze");
    assert!(all.all_export_unresolved, "{all:?}");
    assert_eq!(provider_positions(&all, "h"), vec!["opaque"]);
}

#[test]
fn walrus_scope_boundaries_are_respected() {
    // A walrus inside a lambda body or a def body binds in that scope,
    // never at module scope.
    let def_body = analyze(&py_input("src/main.py", "def f():\n    return (h := 42)\n"))
        .expect("fixture must analyze");
    assert_eq!(provider_positions(&def_body, "h"), Vec::<&str>::new());
    let lambda_body =
        analyze(&py_input("src/main.py", "g = lambda: (h := 42)\n")).expect("fixture must analyze");
    assert_eq!(provider_positions(&lambda_body, "h"), Vec::<&str>::new());
}

#[test]
fn def_time_walrus_precedes_the_def_name_binding() {
    // The def-name binding is recorded AFTER the def-time walrus, so the
    // definition wins as the live provider afterwards.
    let result = analyze(&py_input(
        "src/main.py",
        "def h(h=(h := 42)):\n    return 1\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&result, "h"), vec!["opaque", "local"]);
}

#[test]
fn parenthesized_all_receivers_are_seen() {
    for src in [
        "__all__ = ['a', 'b']\n(__all__)[0] = 'c'\n",
        "__all__ = ['a', 'b']\n((__all__))[0] = 'c'\n",
        "__all__ = ['a', 'b']\ndel (__all__)[0]\n",
        "__all__ = ['a', 'b']\n(__all__)[1:] = ['c']\n",
        "__all__ = ['a', 'b']\n(__all__) += ['c']\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert!(result.all_export_unresolved, "{src:?}: {result:?}");
    }
    // A literal append through a parenthesized receiver still extends the list.
    let appended = analyze(&py_input(
        "src/main.py",
        "__all__ = ['a']\n(__all__).append('b')\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        appended.all_export_names,
        Some(vec!["a".to_owned(), "b".to_owned()])
    );
    assert!(!appended.all_export_unresolved);
    // A non-literal argument through a parenthesized receiver poisons it.
    let dynamic = analyze(&py_input(
        "src/main.py",
        "__all__ = ['a']\n(__all__).append(x)\n",
    ))
    .expect("fixture must analyze");
    assert!(dynamic.all_export_unresolved, "{dynamic:?}");
}

fn local_binding_ids(result: &fd_flow::RevisionAnalysisResult, name: &str) -> Vec<NodeId> {
    result
        .exports
        .iter()
        .filter_map(|edge| match edge {
            ExportBinding::Local {
                exported_name,
                callable,
            } if exported_name == name => Some(callable.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn all_aliases_permanently_poison_the_module_export_list() {
    for src in [
        "def g():\n    return 1\n\n__all__ = ['g']\nalias = __all__\nalias.clear()\n",
        "def g():\n    return 1\n\n__all__ = ['g']\nouter = alias = __all__\nalias.clear()\n",
        "def g():\n    return 1\n\n__all__ = ['g']\n(alias := __all__)\nalias.clear()\n",
        "def g():\n    return 1\n\nif x:\n    alias = __all__\n\n__all__ = ['g']\nalias.clear()\n",
        "def g():\n    return 1\n\nif x:\n    alias = __all__\n\nalias.clear()\n__all__ = ['g']\n",
        "def g():\n    return 1\n\n__all__ = ['g']\nalias = __all__\n__all__ = ['g']\nalias.clear()\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(result.all_export_names, None, "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}: {result:?}");
    }

    let nested = analyze(&py_input(
        "src/main.py",
        "def g():\n    return 1\n\ndef make_alias():\n    alias = __all__\n\n__all__ = ['g']\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(nested.all_export_names, Some(vec!["g".to_owned()]));
    assert!(!nested.all_export_unresolved, "{nested:?}");
}

#[test]
fn chained_all_assignments_use_the_terminal_literal() {
    for src in [
        "__all__ = f = ['g']\n",
        "f = __all__ = ('g',)\n",
        "__all__ = first = second = ['g', 'h']\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        let expected: Vec<String> = if src.contains("'h'") {
            vec!["g".to_owned(), "h".to_owned()]
        } else {
            vec!["g".to_owned()]
        };
        assert_eq!(
            result.all_export_names,
            Some(expected),
            "{src:?}: {result:?}"
        );
        assert!(!result.all_export_unresolved, "{src:?}: {result:?}");
    }

    let dynamic =
        analyze(&py_input("src/main.py", "__all__ = f = NAMES\n")).expect("fixture must analyze");
    assert!(dynamic.all_export_names.is_none());
    assert!(dynamic.all_export_unresolved);
}

#[test]
fn all_in_a_destructuring_pattern_is_unresolved() {
    for src in [
        "__all__, y = ('a', 'b')\n",
        "y, __all__ = ('a', 'b')\n",
        "x, __all__, y = ('a', 'b', 'c')\n",
        "__all__, *rest = ('a', 'b', 'c')\n",
        "(__all__,) = ('ab',)\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(result.all_export_names, None, "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}: {result:?}");
    }
}

#[test]
fn walrus_values_keep_the_binding_live_at_module_scope() {
    let lambda =
        analyze(&py_input("src/main.py", "(f := lambda: 1)\n")).expect("fixture must analyze");
    let lambda_ids: Vec<NodeId> = lambda
        .callables
        .iter()
        .filter(|callable| callable.kind == fd_flow::CallableKind::Closure)
        .map(|callable| callable.id.clone())
        .collect();
    assert_eq!(lambda_ids.len(), 1, "{lambda:?}");
    assert_eq!(local_binding_ids(&lambda, "f"), lambda_ids, "{lambda:?}");

    let source = analyze(&py_input(
        "src/main.py",
        "from b import imported\n(f := imported)\n",
    ))
    .expect("fixture must analyze");
    assert!(
        source.exports.iter().any(|edge| matches!(
            edge,
            ExportBinding::ReExport {
                exported_name,
                source_name,
                ..
            } if exported_name == "f" && source_name == "imported"
        )),
        "{source:?}"
    );

    let local_alias = analyze(&py_input(
        "src/main.py",
        "def source():\n    return 1\n\n(f := source)\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        local_binding_ids(&local_alias, "f"),
        vec![callable_id(&local_alias, "source")],
        "{local_alias:?}"
    );

    let non_callable =
        analyze(&py_input("src/main.py", "(f := 42)\n")).expect("fixture must analyze");
    assert_eq!(provider_positions(&non_callable, "f"), vec!["opaque"]);
}

#[test]
fn walrus_values_in_nested_evaluation_positions_keep_their_values() {
    let assert_case = analyze(&py_input(
        "src/main.py",
        "def source():\n    return 1\n\nassert (f := source)\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        local_binding_ids(&assert_case, "f"),
        vec![callable_id(&assert_case, "source")]
    );

    let rhs = analyze(&py_input(
        "src/main.py",
        "def source():\n    return 1\n\nx = (f := source)\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        local_binding_ids(&rhs, "f"),
        vec![callable_id(&rhs, "source")]
    );

    let decorator = analyze(&py_input(
        "src/main.py",
        "def source():\n    return 1\n\n@deco((f := source))\ndef decorated():\n    return 2\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        local_binding_ids(&decorator, "f"),
        vec![callable_id(&decorator, "source")]
    );

    let all_arg = analyze(&py_input(
        "src/main.py",
        "def source():\n    return 1\n\n__all__ = ['f']\n__all__.append((f := source))\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        local_binding_ids(&all_arg, "f"),
        vec![callable_id(&all_arg, "source")]
    );
    assert!(all_arg.all_export_unresolved);
}

#[test]
fn walrus_order_and_scopes_are_preserved() {
    let final_opaque = analyze(&py_input("src/main.py", "((f := lambda: 1), (f := 42))\n"))
        .expect("fixture must analyze");
    assert_eq!(
        provider_positions(&final_opaque, "f"),
        vec!["local", "opaque"]
    );

    let final_lambda = analyze(&py_input("src/main.py", "((f := 42), (f := lambda: 1))\n"))
        .expect("fixture must analyze");
    assert_eq!(
        provider_positions(&final_lambda, "f"),
        vec!["opaque", "local"]
    );

    let conditional = analyze(&py_input("src/main.py", "if x:\n    (f := lambda: 1)\n"))
        .expect("fixture must analyze");
    assert_eq!(provider_positions(&conditional, "f"), vec!["opaque"]);

    let nested = analyze(&py_input(
        "src/main.py",
        "def outer():\n    (f := lambda: 1)\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&nested, "f"), Vec::<&str>::new());
}

#[test]
fn comments_do_not_defeat_parenthesized_all_receivers() {
    let literal = analyze(&py_input(
        "src/main.py",
        "__all__ = ['a']\n(\n    # leading comment\n    __all__\n).append('b')\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(
        literal.all_export_names,
        Some(vec!["a".to_owned(), "b".to_owned()])
    );
    assert!(!literal.all_export_unresolved);

    let mutated = analyze(&py_input(
        "src/main.py",
        "__all__ = ['g']\n(\n    # leading comment\n    __all__\n)[0] = 'h'\n",
    ))
    .expect("fixture must analyze");
    assert!(mutated.all_export_names.is_none());
    assert!(mutated.all_export_unresolved);

    let trailing = analyze(&py_input(
        "src/main.py",
        "__all__ = ['g']\n(__all__ # trailing comment\n)[0] = 'h'\n",
    ))
    .expect("fixture must analyze");
    assert!(trailing.all_export_names.is_none());
    assert!(trailing.all_export_unresolved);
}

#[test]
fn walrus_in_subscript_assignment_rhs_shadows_defs() {
    let tuple_form = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\n__all__ = ['a']\n__all__[0], x = (f := 'h'), 1\n",
    ))
    .expect("fixture must analyze");
    assert!(tuple_form.all_export_unresolved);
    assert_eq!(
        provider_positions(&tuple_form, "f"),
        vec!["local", "opaque"]
    );

    let direct = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\n__all__ = ['a']\n__all__[0] = (f := 'h')\n",
    ))
    .expect("fixture must analyze");
    assert!(direct.all_export_unresolved);
    assert_eq!(provider_positions(&direct, "f"), vec!["local", "opaque"]);
}

#[test]
fn chained_pattern_targets_never_claim_the_all_literal() {
    // A chained assignment whose INNER target is a pattern binds each
    // pattern element from one element of the unpacked value, never the
    // whole terminal literal. __all__ in that position must poison the
    // export list, not claim it.
    for src in [
        "f = x, __all__ = ('a', 'b')\n",
        "f = (x, __all__) = ('a', 'b')\n",
        "f = a, b, __all__ = ('a', 'b', 'c')\n",
        "f = *r, __all__ = ('a', 'b')\n",
        "f = [x, __all__] = ['a', 'b']\n",
        "f = (x, *r, __all__) = ('a', 'b', 'c')\n",
        "__all__ = (x, __all__) = ['a', 'b']\n",
        "__all__[0] = f = x, __all__ = ['a', 'b']\n",
        "__all__ = ['g']\nf = x, __all__ = ['a', 'b']\n",
        "(p, q) = f = x, __all__ = ['a', 'b']\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(result.all_export_names, None, "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}: {result:?}");
    }
}

#[test]
fn chained_pattern_targets_do_not_claim_the_whole_value() {
    // A pattern-sourced name in a chain receives one element of the value,
    // never the value itself, so it must not claim the terminal value's
    // provider (a lambda, an import, or a local def). Bare chain targets
    // still do.
    let lambda =
        analyze(&py_input("src/main.py", "f = x, y = lambda: 1\n")).expect("fixture must analyze");
    assert_eq!(provider_positions(&lambda, "x"), vec!["opaque"]);
    assert_eq!(provider_positions(&lambda, "y"), vec!["opaque"]);
    assert_eq!(provider_positions(&lambda, "f"), vec!["local"]);

    let aliased = analyze(&py_input("src/main.py", "g = lambda: 1\nf = x, y = g\n"))
        .expect("fixture must analyze");
    assert_eq!(provider_positions(&aliased, "x"), vec!["opaque"]);
    assert_eq!(provider_positions(&aliased, "y"), vec!["opaque"]);
    assert_eq!(
        local_binding_ids(&aliased, "f"),
        local_binding_ids(&aliased, "g"),
        "{aliased:?}"
    );

    let defined = analyze(&py_input(
        "src/main.py",
        "def g():\n    return 1\n\nf = x, y = g\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&defined, "x"), vec!["opaque"]);
    assert_eq!(provider_positions(&defined, "y"), vec!["opaque"]);
    assert_eq!(
        local_binding_ids(&defined, "f"),
        local_binding_ids(&defined, "g"),
        "{defined:?}"
    );

    let imported = analyze(&py_input("src/main.py", "from b import g\nf = x, y = g\n"))
        .expect("fixture must analyze");
    assert!(
        imported.exports.iter().all(|edge| !matches!(
            edge,
            ExportBinding::ReExport { exported_name, .. }
                if exported_name == "x" || exported_name == "y"
        )),
        "pattern-sourced names must not re-export the import: {imported:?}"
    );
}

#[test]
fn bare_chained_all_targets_still_claim_the_terminal_literal() {
    // `__all__ = y, z = ('a', 'b')` binds `__all__` to the whole tuple, so
    // the literal claim stands. Regression lock for the chained terminal
    // literal behavior; only pattern-sourced targets lose the claim.
    let result = analyze(&py_input("src/main.py", "__all__ = y, z = ('a', 'b')\n"))
        .expect("fixture must analyze");
    assert_eq!(
        result.all_export_names,
        Some(vec!["a".to_owned(), "b".to_owned()])
    );
    assert!(!result.all_export_unresolved, "{result:?}");
}

#[test]
fn grouping_parens_in_targets_bind_the_whole_value() {
    // The pinned grammar parses a parenthesized assignment target `(x)` as a
    // one-element `tuple_pattern`, never a `parenthesized_expression`. Grouping
    // parentheses are NOT unpacking: CPython binds `(x) = v` as `x = v`, so a
    // grouped `__all__` still receives the whole terminal literal, while a
    // comma-carrying one-element tuple `(x,)` is a real unpack and poisons.
    for src in [
        "(__all__) = ['g']\n",
        "f = (__all__) = ['g']\n",
        "f = ((__all__)) = ['g']\n",
        "(__all__) = ('g',)\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            result.all_export_names,
            Some(vec!["g".to_owned()]),
            "{src:?}: {result:?}"
        );
        assert!(!result.all_export_unresolved, "{src:?}: {result:?}");
    }

    // A comma-carrying one-element tuple unpacks one element, so `__all__`
    // receives an element rather than the list and must poison.
    for src in [
        "(__all__,) = ['g']\n",
        "(__all__,) = ['g', 'h']\n",
        "f = (__all__,) = ['g', 'h']\n",
        "f = (__all__,) = ('g',)\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(result.all_export_names, None, "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}: {result:?}");
    }
}

#[test]
fn grouping_paren_target_claims_the_value_provider() {
    // Value direction: a grouped identifier target `(g)` is a bare rebinding,
    // so it claims the terminal value's provider (a lambda) instead of going
    // opaque. The outer `f` and the grouped `g` both bind the lambda.
    let result =
        analyze(&py_input("src/main.py", "f = (g) = lambda: 1\n")).expect("fixture must analyze");
    assert_eq!(provider_positions(&result, "f"), vec!["local"]);
    assert_eq!(provider_positions(&result, "g"), vec!["local"]);
    assert_eq!(
        local_binding_ids(&result, "f"),
        local_binding_ids(&result, "g"),
        "{result:?}"
    );

    // A grouped target whose value is not callable stays opaque, matching a
    // bare identifier rebinding to a non-callable value.
    let literal = analyze(&py_input("src/main.py", "(g) = 1\n")).expect("fixture must analyze");
    assert_eq!(provider_positions(&literal, "g"), vec!["opaque"]);
}

fn on_big_stack<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .expect("spawn depth-test thread")
        .join()
        .expect("depth-test thread must not panic");
}

#[test]
fn assignment_rhs_walrus_binds_before_the_target_is_rebound() {
    // The RHS is evaluated before the target: `f = [f := lambda: 1]` leaves
    // `f` holding the list (opaque), never the lambda the walrus bound.
    let list_rebind =
        analyze(&py_input("src/main.py", "f = [f := lambda: 1]\n")).expect("fixture must analyze");
    assert_eq!(
        provider_positions(&list_rebind, "f"),
        vec!["local", "opaque"],
        "{list_rebind:?}"
    );

    // `f = (g := f)` reads the provider `f` had before the assignment, so
    // the alias `g` binds the earlier `def f`, not the opaque target value.
    let alias_rhs = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nf = (g := f)\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&alias_rhs, "f"), vec!["local", "opaque"]);
    assert_eq!(
        local_binding_ids(&alias_rhs, "g"),
        vec![callable_id(&alias_rhs, "f")],
        "{alias_rhs:?}"
    );

    // In a chain, the terminal RHS evaluates before the targets: the first
    // target rebinds `h` to the list (opaque), hiding the walrus lambda.
    let chained_rhs = analyze(&py_input("src/main.py", "h = other = [h := lambda: 1]\n"))
        .expect("fixture must analyze");
    assert_eq!(
        provider_positions(&chained_rhs, "h"),
        vec!["local", "opaque"],
        "{chained_rhs:?}"
    );
    let chained_lambda = chained_rhs
        .callables
        .iter()
        .find(|callable| callable.kind == fd_flow::CallableKind::Closure)
        .expect("the walrus lambda must be extracted")
        .id
        .clone();
    assert_eq!(local_binding_ids(&chained_rhs, "h"), vec![chained_lambda]);

    // A chained target's own walrus evaluates when that target is assigned,
    // after the earlier target was bound: the walrus is the last binding.
    let chained_target = analyze(&py_input("src/main.py", "h = d[h := lambda: 1] = value\n"))
        .expect("fixture must analyze");
    assert_eq!(
        provider_positions(&chained_target, "h"),
        vec!["opaque", "local"],
        "{chained_target:?}"
    );
    let lambda = chained_target
        .callables
        .iter()
        .find(|callable| callable.kind == fd_flow::CallableKind::Closure)
        .expect("the walrus lambda must be extracted")
        .id
        .clone();
    assert_eq!(local_binding_ids(&chained_target, "h"), vec![lambda]);
}

#[test]
fn bare_all_annotation_binds_nothing() {
    let literal = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\n__all__ = ['f']\n__all__: list[str]\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(literal.all_export_names, Some(vec!["f".to_owned()]));
    assert!(!literal.all_export_unresolved, "{literal:?}");
    assert_eq!(provider_positions(&literal, "__all__"), vec!["opaque"]);

    let bare =
        analyze(&py_input("src/main.py", "__all__: list[str]\n")).expect("fixture must analyze");
    assert!(bare.all_export_names.is_none());
    assert!(!bare.all_export_unresolved, "{bare:?}");
    assert!(provider_positions(&bare, "__all__").is_empty(), "{bare:?}");
}

#[test]
fn all_subscript_reads_do_not_poison_the_literal_list() {
    for src in [
        "__all__ = ['g']\nif __all__[0]:\n    pass\n",
        "__all__ = ['g']\nif __all__[0]:\n    x = __all__[1]\n",
        "__all__ = ['g']\nwhile __all__[0]:\n    pass\n",
        "__all__ = ['g']\nfor x in __all__:\n    pass\n",
        "__all__ = ['g']\nfor x in __all__[0:1]:\n    pass\n",
        "__all__ = ['g']\nwith open(__all__[0]) as fh:\n    pass\n",
        "__all__ = ['g']\ntry:\n    x = __all__[0]\nexcept Exception:\n    pass\n",
        "__all__ = ['g']\nmatch __all__[0]:\n    case 1:\n        pass\n",
        "__all__ = ['g']\nx = __all__[0]\n",
        "__all__ = ['g']\nd[__all__[0]] = 1\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert_eq!(
            result.all_export_names,
            Some(vec!["g".to_owned()]),
            "{src:?}: {result:?}"
        );
        assert!(!result.all_export_unresolved, "{src:?}: {result:?}");
    }
    for src in [
        "__all__ = ['g']\nif x:\n    __all__[0] = 'h'\n",
        "__all__ = ['g']\nif x:\n    (__all__)[0] = 'h'\n",
        "__all__ = ['g']\nif x:\n    __all__[0], y = 'h', 1\n",
        "__all__ = ['g']\nif x:\n    del __all__[0]\n",
        "__all__ = ['g']\nif x:\n    __all__[0] += 'h'\n",
        "__all__ = ['g']\nwith ctx as __all__[0]:\n    pass\n",
        "__all__ = ['g']\nwith ctx as (__all__[0]):\n    pass\n",
        "__all__ = ['g']\nif x:\n    for y in xs:\n        __all__[0] = y\n",
        "__all__ = ['g']\nif x:\n    __all__[0][1] = 'h'\n",
        "__all__ = ['g']\ntry:\n    __all__[0] = 'h'\nexcept Exception:\n    pass\n",
    ] {
        let result = analyze(&py_input("src/main.py", src)).expect("fixture must analyze");
        assert!(result.all_export_names.is_none(), "{src:?}: {result:?}");
        assert!(result.all_export_unresolved, "{src:?}: {result:?}");
    }
}

#[test]
fn self_alias_keeps_the_live_provider() {
    let local = analyze(&py_input(
        "src/main.py",
        "def f():\n    return 1\n\nf = f\n\ng = f\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&local, "f"), vec!["local"]);
    assert_eq!(
        local_binding_ids(&local, "f"),
        vec![callable_id(&local, "f")]
    );
    assert_eq!(
        local_binding_ids(&local, "g"),
        vec![callable_id(&local, "f")],
        "{local:?}"
    );

    let imported = analyze(&py_input(
        "src/main.py",
        "from b import f\n\nf = f\n\ng = f\n",
    ))
    .expect("fixture must analyze");
    // `from b import f` and the `f = f` self-alias rebind are consecutive
    // identical ReExport events, so the ordered log collapses the repeat (the
    // same binding state persisting); last-binding-wins still reaches b.f and
    // f stays a re-export, never opaque. A NON-adjacent repeat is preserved --
    // see the repeated-import / rebind regressions in flow_cross_file. `g` has
    // a single binding.
    assert_eq!(provider_positions(&imported, "f"), vec!["reexport"]);
    assert_eq!(provider_positions(&imported, "g"), vec!["reexport"]);
}

#[test]
fn comments_inside_grouped_targets_do_not_change_the_binding() {
    let all = analyze(&py_input(
        "src/main.py",
        "__all__ = ['g']\n(__all__ # trailing comment\n) = ['h']\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(all.all_export_names, Some(vec!["h".to_owned()]), "{all:?}");
    assert!(!all.all_export_unresolved, "{all:?}");

    let value = analyze(&py_input(
        "src/main.py",
        "(g # trailing comment\n) = lambda: 1\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(provider_positions(&value, "g"), vec!["local"], "{value:?}");
}

#[test]
fn nested_compound_collectors_share_the_depth_budget() {
    on_big_stack(|| {
        let ifs = 250;
        let mut prefix = String::new();
        for level in 0..ifs {
            prefix.push_str(&" ".repeat(level));
            prefix.push_str("if x:\n");
        }
        let base = " ".repeat(ifs);

        // `if` nesting puts collect_python_bound_names ~500 frames deep; a
        // ~1800-deep destructuring target would exceed the shared 2048
        // budget unless collect_pattern_names inherits that depth.
        let pattern_depth = 1800;
        let mut src = prefix.clone();
        src.push_str(&base);
        src.push_str(&"[".repeat(pattern_depth));
        src.push_str("deep_target");
        src.push_str(&"]".repeat(pattern_depth));
        src.push_str(" = value\n");
        let result = analyze(&py_input("src/main.py", &src)).expect("fixture must analyze");
        assert!(result.parse_status == fd_flow::ParseStatus::PartialParse);
        assert_eq!(
            provider_positions(&result, "deep_target"),
            Vec::<&str>::new(),
            "{result:?}"
        );

        // The same reset bug existed for walrus names collected from a
        // compound assignment's target.
        let walrus_depth = 1800;
        let mut src = prefix.clone();
        src.push_str(&base);
        src.push_str("d[");
        for _ in 0..walrus_depth - 1 {
            src.push_str("(h := ");
        }
        src.push_str("(deep_walrus := 1)");
        src.push_str(&")".repeat(walrus_depth));
        src.push_str("] = value\n");
        let result = analyze(&py_input("src/main.py", &src)).expect("fixture must analyze");
        assert!(result.parse_status == fd_flow::ParseStatus::PartialParse);
        assert_eq!(
            provider_positions(&result, "deep_walrus"),
            Vec::<&str>::new(),
            "{result:?}"
        );

        // Definition-time evaluation (a function default) also inherits the
        // compound-statement depth instead of resetting it.
        let default_depth = 1800;
        let mut src = prefix;
        src.push_str(&base);
        src.push_str("def f(x=");
        src.push_str(&"[".repeat(default_depth));
        src.push_str("(deep_default := 1)");
        src.push_str(&"]".repeat(default_depth));
        src.push_str("):\n");
        src.push_str(&base);
        src.push_str("    pass\n");
        let result = analyze(&py_input("src/main.py", &src)).expect("fixture must analyze");
        assert!(result.parse_status == fd_flow::ParseStatus::PartialParse);
        assert_eq!(
            provider_positions(&result, "deep_default"),
            Vec::<&str>::new(),
            "{result:?}"
        );
    });
}

#[test]
fn method_classification_follows_scope_ancestry() {
    let kind = |result: &fd_flow::RevisionAnalysisResult, name: &str| {
        result
            .callables
            .iter()
            .find(|callable| callable.name.as_deref() == Some(name))
            .map(|callable| callable.kind)
    };
    let py = analyze(&py_input(
        "src/main.py",
        "def top():\n    def inner():\n        return 1\n\nclass C:\n    @deco\n    def method(self):\n        def nested():\n            return 1\n        return nested\n    class Inner:\n        def deep_method(self):\n            return 1\n    if x:\n        def conditional_method(self):\n            return 1\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(kind(&py, "top"), Some(fd_flow::CallableKind::Function));
    assert_eq!(kind(&py, "inner"), Some(fd_flow::CallableKind::Function));
    assert_eq!(kind(&py, "method"), Some(fd_flow::CallableKind::Method));
    assert_eq!(kind(&py, "nested"), Some(fd_flow::CallableKind::Function));
    assert_eq!(
        kind(&py, "deep_method"),
        Some(fd_flow::CallableKind::Method)
    );
    assert_eq!(
        kind(&py, "conditional_method"),
        Some(fd_flow::CallableKind::Method)
    );

    let rs = analyze(&py_input(
        "src/main.rs",
        "fn top() {\n    fn nested() {}\n}\nstruct S;\nimpl S {\n    fn method(&self) {\n        fn nested_impl() {}\n    }\n}\ntrait T {\n    fn default_method(&self) {}\n}\n",
    ))
    .expect("fixture must analyze");
    assert_eq!(kind(&rs, "top"), Some(fd_flow::CallableKind::Function));
    assert_eq!(kind(&rs, "nested"), Some(fd_flow::CallableKind::Function));
    assert_eq!(kind(&rs, "method"), Some(fd_flow::CallableKind::Method));
    assert_eq!(
        kind(&rs, "nested_impl"),
        Some(fd_flow::CallableKind::Function)
    );
    assert_eq!(
        kind(&rs, "default_method"),
        Some(fd_flow::CallableKind::Method)
    );
}

#[test]
fn a_binding_dense_module_dedups_export_names_in_source_order() {
    // M1 regression: the O(1) dedup mirrors and the `finalize_exports`
    // indexes must preserve source-ordered, deduplicated explicit export
    // names and the correct callable set in a binding-dense module (many
    // bindings, including a rebinding). The pre-M1 linear-scan dedup
    // produced the same output; this pins it at scale.
    let mut src = String::new();
    for i in 0..200 {
        src.push_str(&format!("def f{i}():\n    return {i}\n"));
    }
    // Rebinding `f0` to a non-callable: a second Opaque event for `f0` that
    // must not duplicate the export name.
    src.push_str("f0 = 1\n");
    let result = analyze(&py_input("src/main.py", &src)).expect("fixture must analyze");
    let expected: Vec<String> = (0..200).map(|i| format!("f{i}")).collect();
    assert_eq!(
        result.explicit_export_names, expected,
        "export names must be deduplicated and in source order"
    );
    assert_eq!(
        result.callables.len(),
        200,
        "the 200 defs are the callables; the rebinding is an Opaque event"
    );
}
