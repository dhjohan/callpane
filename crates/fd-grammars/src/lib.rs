//! Structural-tier Tree-sitter grammar registry.
//!
//! This crate maps the language contracts in `fd-core` to the grammars compiled
//! into the current build. Highlighting is a rendering concern per ADR 0007 and
//! deliberately lives outside this analysis-path registry.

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
/// The result is sorted (deterministic) and never includes
/// `Language::Unknown`. Each family feature contributes its variants
/// unconditionally to the result vector, so every feature configuration
/// compiles without `unused_mut` or `unused_variables` warnings.
pub fn supported_languages() -> Vec<Language> {
    #[cfg(feature = "lang-typescript")]
    let typescript_family = [
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Jsx,
    ];
    #[cfg(not(feature = "lang-typescript"))]
    let typescript_family: [Language; 0] = [];

    #[cfg(feature = "lang-python")]
    let python_family = [Language::Python];
    #[cfg(not(feature = "lang-python"))]
    let python_family: [Language; 0] = [];

    #[cfg(feature = "lang-rust")]
    let rust_family = [Language::Rust];
    #[cfg(not(feature = "lang-rust"))]
    let rust_family: [Language; 0] = [];

    #[cfg(feature = "lang-go")]
    let go_family = [Language::Go];
    #[cfg(not(feature = "lang-go"))]
    let go_family: [Language; 0] = [];

    let mut languages = Vec::new();
    languages.extend(typescript_family);
    languages.extend(python_family);
    languages.extend(rust_family);
    languages.extend(go_family);
    languages.sort();
    languages
}
