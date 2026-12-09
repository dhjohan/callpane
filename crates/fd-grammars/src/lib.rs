//! Structural-tier Tree-sitter grammar registry.
//!
//! This crate maps the language contracts in `fd-core` to the grammars compiled
//! into the current build. Highlighting is a rendering concern per ADR 0007 and
//! deliberately lives outside this analysis-path registry.

#![deny(missing_docs)]

use std::collections::BTreeSet;

use fd_core::Language;

/// Return the compiled Tree-sitter grammar for `language`.
///
/// `Language::Unknown` and languages whose cargo feature is disabled return
/// `None`. JavaScript and JSX share the JavaScript grammar, which includes JSX.
pub fn language_for(language: Language) -> Option<tree_sitter::Language> {
    match language {
        Language::TypeScript => {
            #[cfg(feature = "lang-typescript")]
            {
                Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            }
            #[cfg(not(feature = "lang-typescript"))]
            {
                None
            }
        }
        Language::Tsx => {
            #[cfg(feature = "lang-typescript")]
            {
                Some(tree_sitter_typescript::LANGUAGE_TSX.into())
            }
            #[cfg(not(feature = "lang-typescript"))]
            {
                None
            }
        }
        Language::JavaScript | Language::Jsx => {
            #[cfg(feature = "lang-typescript")]
            {
                Some(tree_sitter_javascript::LANGUAGE.into())
            }
            #[cfg(not(feature = "lang-typescript"))]
            {
                None
            }
        }
        Language::Python => {
            #[cfg(feature = "lang-python")]
            {
                Some(tree_sitter_python::LANGUAGE.into())
            }
            #[cfg(not(feature = "lang-python"))]
            {
                None
            }
        }
        Language::Rust => {
            #[cfg(feature = "lang-rust")]
            {
                Some(tree_sitter_rust::LANGUAGE.into())
            }
            #[cfg(not(feature = "lang-rust"))]
            {
                None
            }
        }
        Language::Go => {
            #[cfg(feature = "lang-go")]
            {
                Some(tree_sitter_go::LANGUAGE.into())
            }
            #[cfg(not(feature = "lang-go"))]
            {
                None
            }
        }
        Language::Unknown => None,
    }
}

/// List exactly the language families compiled into this build.
///
/// The returned vector follows the deterministic `BTreeSet` ordering of
/// `Language`; `Language::Unknown` is never included.
pub fn supported_languages() -> Vec<Language> {
    let mut languages = BTreeSet::new();

    #[cfg(feature = "lang-typescript")]
    {
        languages.insert(Language::TypeScript);
        languages.insert(Language::Tsx);
        languages.insert(Language::JavaScript);
        languages.insert(Language::Jsx);
    }
    #[cfg(feature = "lang-python")]
    {
        languages.insert(Language::Python);
    }
    #[cfg(feature = "lang-rust")]
    {
        languages.insert(Language::Rust);
    }
    #[cfg(feature = "lang-go")]
    {
        languages.insert(Language::Go);
    }

    languages.into_iter().collect()
}
