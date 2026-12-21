//! callpane CLI: a thin dispatcher over fd-git's engine workflows.
//!
//! Argument parsing is hand-rolled (std only). The binary validates the
//! requested target, then runs the engine's own manifest workflow — there is
//! no second analysis path. Exit codes: 0 success, 2 usage errors (usage on
//! stderr), 1 repository/revision-loading errors and explicit
//! not-implemented modes.

// Repository restriction lints: this binary may never crash or swallow a
// failure; `clippy.toml` relaxes them for `#[cfg(test)]` code, and the lints
// are crate-level attributes so the integration tests stay free to panic.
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

mod flow_output;
mod output;

use std::io::Write as _;
use std::path::PathBuf;

use fd_core::DiffTarget;
use fd_git::manifest::SessionManifest;
use fd_git::{GitError, RepoContext};

use crate::output::{DoctorReport, GhView, ManifestReport, RepositoryView};

const VERSION_LINE: &str = "callpane 0.1.0 (msrv 1.100.0)";

fn usage() -> String {
    "Usage: callpane [OPTIONS] [TARGET]
       callpane <COMMAND>

Headless local reader: prints the change manifest of the selected target.

Arguments:
  [TARGET]              A..B selects the committed range A..B; a single
                        revision X means HEAD..X. With no TARGET the local
                        changes (against HEAD, including untracked) are shown.

Commands:
  list                  Print the manifest as a list (same target as bare callpane)
  print                 Alias for list
  doctor                Report repository detection, pinned HEAD, and gh CLI presence
  flow                  Analyze how changed execution flow may be impacted
  pr <n>                Inspect pull request <n> (not implemented yet)

Options:
      --format <text|json>    Output format for list/print/doctor/flow (default: text)
      --range <A..B>          Select a committed range target (not valid for doctor)
      --base <revision>       Diff local changes against <revision> instead of HEAD
                              (local targets only; not valid for doctor)
      --no-untracked          Exclude untracked files from local changes
                              (local targets only; not valid for doctor)
      --metrics-file <path>   Desktop-only metrics output (bare launch only)
  -h, --help                  Print help
  -V, --version               Print version"
        .to_string()
}

/// Output format of the text commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Json,
}

/// The selected diff target.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// Local changes against a base commit (None means HEAD), with untracked
    /// files included unless `--no-untracked` was given.
    ///
    /// Both fields are carried verbatim: a local target whose base or
    /// untracked policy cannot be expressed would silently analyze a different
    /// question than the one the user asked.
    Local {
        /// None means the repository default base (HEAD).
        base_commit: Option<String>,
        /// Whether untracked files participate in the diff.
        include_untracked: bool,
    },
    /// A committed range; a single revision X is normalized to HEAD..X.
    Range { from: String, to: String },
}

impl Target {
    fn diff_target(&self) -> DiffTarget {
        match self {
            Self::Local {
                base_commit,
                include_untracked,
            } => DiffTarget::Local {
                base_commit: base_commit.clone(),
                include_untracked: *include_untracked,
            },
            Self::Range { from, to } => DiffTarget::Range {
                from: from.clone(),
                to: to.clone(),
            },
        }
    }
}

/// A fully validated command line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    /// Bare launch (no subcommand): the desktop launch, headless here.
    Launch {
        target: Target,
        metrics_file: Option<PathBuf>,
    },
    List {
        target: Target,
        format: Format,
    },
    Print {
        target: Target,
        format: Format,
    },
    Doctor {
        format: Format,
    },
    Flow {
        target: Target,
        format: Format,
    },
    Pr {
        number: u64,
    },
}

/// The parse result: a flag-only request or a validated command.
enum Parsed {
    Version,
    Help,
    Command(Command),
}

/// A runtime failure: repository/revision-loading errors and explicit
/// not-implemented modes exit 1 with the message on stderr.
type AppError = String;

/// Parse one positional target or `--range` value: `A..B`, or a single
/// revision `X` meaning HEAD..X. Empty endpoints and three-dot ranges are
/// usage errors.
fn parse_target(spec: &str) -> Result<Target, String> {
    if spec.is_empty() {
        return Err("empty revision".to_owned());
    }
    if spec.contains("...") {
        return Err(format!(
            "three-dot range '{spec}' is not supported; use the two-dot form A..B"
        ));
    }
    let parts: Vec<&str> = spec.split("..").collect();
    match parts.as_slice() {
        [single] => Ok(Target::Range {
            from: "HEAD".to_owned(),
            to: (*single).to_owned(),
        }),
        [from, to] => {
            if from.is_empty() || to.is_empty() {
                return Err(format!(
                    "range '{spec}' has an empty endpoint; use A..B with both revisions"
                ));
            }
            Ok(Target::Range {
                from: (*from).to_owned(),
                to: (*to).to_owned(),
            })
        }
        _ => Err(format!(
            "invalid range '{spec}': expected A..B or a single revision"
        )),
    }
}

/// Hand-rolled argument parsing (std only). `Err` is a usage error message.
fn parse(args: &[String]) -> Result<Parsed, String> {
    if let [arg] = args {
        if arg == "--version" || arg == "-V" {
            return Ok(Parsed::Version);
        }
        if arg == "--help" || arg == "-h" {
            return Ok(Parsed::Help);
        }
    }

    let (mode, rest): (&str, &[String]) = match args.first() {
        Some(sub) if matches!(sub.as_str(), "list" | "print" | "doctor" | "flow" | "pr") => {
            (sub.as_str(), &args[1..])
        }
        _ => ("launch", args),
    };

    if mode == "pr" {
        if rest.len() != 1 {
            return Err("pr expects exactly one pull-request number: callpane pr <n>".to_owned());
        }
        let number = rest[0]
            .parse::<u64>()
            .map_err(|_| format!("invalid pull-request number '{}'", rest[0]))?;
        return Ok(Parsed::Command(Command::Pr { number }));
    }

    let mut format: Option<Format> = None;
    let mut target: Option<Target> = None;
    let mut base: Option<String> = None;
    let mut include_untracked = true;
    let mut metrics_file: Option<PathBuf> = None;

    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--base" => {
                if mode == "doctor" {
                    return Err("--base is not accepted by doctor".to_owned());
                }
                let value = iter
                    .next()
                    .ok_or_else(|| "--base requires a revision".to_owned())?;
                if base.is_some() {
                    return Err("duplicate --base flag".to_owned());
                }
                base = Some(value.clone());
            }
            "--no-untracked" => {
                if mode == "doctor" {
                    return Err("--no-untracked is not accepted by doctor".to_owned());
                }
                if !include_untracked {
                    return Err("duplicate --no-untracked flag".to_owned());
                }
                include_untracked = false;
            }
            "--format" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--format requires a value (text or json)".to_owned())?;
                let parsed = match value.as_str() {
                    "text" => Format::Text,
                    "json" => Format::Json,
                    other => {
                        return Err(format!(
                            "invalid --format value '{other}' (expected text or json)"
                        ));
                    }
                };
                if format.is_some() {
                    return Err("duplicate --format flag".to_owned());
                }
                format = Some(parsed);
            }
            "--range" => {
                if mode == "doctor" {
                    return Err("--range is not accepted by doctor".to_owned());
                }
                let value = iter
                    .next()
                    .ok_or_else(|| "--range requires a value like A..B".to_owned())?;
                if target.is_some() {
                    return Err(
                        "only one target may be given (--range or a positional revision)"
                            .to_owned(),
                    );
                }
                target = Some(parse_target(value)?);
            }
            "--metrics-file" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--metrics-file requires a path".to_owned())?;
                if mode != "launch" {
                    return Err(
                        "--metrics-file is a desktop-only flag and is not accepted by text commands"
                            .to_owned(),
                    );
                }
                if metrics_file.is_some() {
                    return Err("duplicate --metrics-file flag".to_owned());
                }
                metrics_file = Some(PathBuf::from(value));
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unrecognized argument '{arg}'"));
            }
            _ => {
                if mode == "doctor" {
                    return Err("doctor takes no target argument".to_owned());
                }
                if target.is_some() {
                    return Err(
                        "only one target may be given (--range or a positional revision)"
                            .to_owned(),
                    );
                }
                target = Some(parse_target(arg)?);
            }
        }
    }

    let format = format.unwrap_or(Format::Text);
    if mode == "launch" && format == Format::Json {
        return Err(
            "--format json is not available for the bare launch; use 'callpane list --format json'"
                .to_owned(),
        );
    }
    // The base and the untracked policy describe LOCAL changes only. Combining
    // them with a range would silently analyze a different target than the one
    // the flags describe, so it is a usage error instead.
    let local_options = base.is_some() || !include_untracked;
    if local_options && target.is_some() {
        return Err(
            "--base and --no-untracked describe local changes and cannot be combined with \
             a range target"
                .to_owned(),
        );
    }
    let target = target.unwrap_or(Target::Local {
        base_commit: base,
        include_untracked,
    });

    Ok(Parsed::Command(match mode {
        "list" => Command::List { target, format },
        "print" => Command::Print { target, format },
        "doctor" => Command::Doctor { format },
        "flow" => Command::Flow { target, format },
        _ => Command::Launch {
            target,
            metrics_file,
        },
    }))
}

fn git_failed(error: GitError) -> AppError {
    error.to_string()
}

fn current_dir() -> Result<PathBuf, AppError> {
    std::env::current_dir()
        .map_err(|error| format!("cannot determine the current directory: {error}"))
}

/// Discover the repository from the current directory and build the manifest
/// view for `target` through the engine's own snapshot workflow.
///
/// The CLI never builds a manifest itself: it validates the target and hands it
/// to [`fd_analysis::open_snapshot`], the same path the interactive session
/// uses, so a headless read and a session can never disagree about what a
/// target means (there is no second analysis path).
fn load_manifest(target: &Target) -> Result<ManifestReport, AppError> {
    let cwd = current_dir()?;
    let context = RepoContext::discover(&cwd).map_err(git_failed)?;
    let diff_target = target.diff_target();
    let snapshot = fd_analysis::open_snapshot(&context, &diff_target).map_err(git_failed)?;
    Ok(match &*snapshot.manifest {
        SessionManifest::Range(manifest) => ManifestReport::range(&snapshot.target, manifest),
        SessionManifest::Local(manifest) => ManifestReport::local(&snapshot.target, manifest),
    })
}

/// Analyze `target`'s flow impact through the engine's headless driver and
/// build the wire document. The CLI never analyzes or builds a manifest
/// itself: `analyze_flow_headless` is the same single analysis path the
/// engine session uses, so a headless `flow` read and a session agree by
/// construction. Any failure (open, flow, engine) is the driver's typed error,
/// surfaced verbatim as the top-level message; no document exists on failure.
fn load_flow_document(target: &Target) -> Result<flow_output::FlowDocument, AppError> {
    let cwd = current_dir()?;
    let context = RepoContext::discover(&cwd).map_err(git_failed)?;
    let diff_target = target.diff_target();
    let flow = fd_analysis::headless::analyze_flow_headless(&context, &diff_target)
        .map_err(|error| error.to_string())?;
    Ok(flow_output::FlowDocument::from_headless(&flow))
}

/// Write the complete document to stdout with a checked `write_all` and an
/// explicit `flush`. The document is fully built before anything is written,
/// so the primary error path (open/flow/engine/serialization) emits no stdout.
/// A closed pipe is a normal `AppError` here, never a panic from `print!`.
fn write_stdout_checked(text: &str) -> Result<(), AppError> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .map_err(|error| format!("writing output failed: {error}"))?;
    stdout
        .flush()
        .map_err(|error| format!("flushing output failed: {error}"))?;
    Ok(())
}

/// Best-effort diagnostic write: a closed stderr must not turn an already
/// reported failure into a panic; the exit code still carries the outcome.
fn write_stderr_checked(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _written: std::io::Result<()> = stderr.write_all(text.as_bytes());
    let _flushed: std::io::Result<()> = stderr.flush();
}

/// Build the doctor report: repository detection, pinned HEAD, gh presence.
fn load_doctor_report() -> Result<DoctorReport, AppError> {
    let cwd = current_dir()?;
    let context = RepoContext::discover(&cwd).map_err(git_failed)?;
    let head = context.pinned_commit("HEAD").ok().map(|id| id.to_string());
    Ok(DoctorReport {
        repository: RepositoryView {
            path: context.path().display().to_string(),
            git_dir: context.git_dir().display().to_string(),
        },
        head,
        gh: gh_view(),
    })
}

/// Probe the gh CLI: `gh --version` output when found, "not found" otherwise.
fn gh_view() -> GhView {
    match std::process::Command::new("gh").arg("--version").output() {
        Err(_) => GhView {
            found: false,
            version: None,
        },
        Ok(result) if result.status.success() => {
            let stdout = String::from_utf8_lossy(&result.stdout);
            let version = stdout
                .lines()
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned);
            GhView {
                found: version.is_some(),
                version,
            }
        }
        Ok(_) => GhView {
            found: false,
            version: None,
        },
    }
}

fn render_manifest(report: &ManifestReport, format: Format) -> Result<(), AppError> {
    let rendered = match format {
        Format::Text => output::render_manifest_text(report),
        Format::Json => output::render_manifest_json(report)
            .map_err(|error| format!("JSON rendering failed: {error}"))?,
    };
    write_stdout_checked(&rendered)
}

fn render_doctor(report: &DoctorReport, format: Format) -> Result<(), AppError> {
    let rendered = match format {
        Format::Text => output::render_doctor_text(report),
        Format::Json => output::render_doctor_json(report)
            .map_err(|error| format!("JSON rendering failed: {error}"))?,
    };
    write_stdout_checked(&rendered)
}

fn execute(command: &Command) -> Result<i32, AppError> {
    match command {
        Command::Pr { .. } => Err("pr mode is not implemented yet (planned slice S6b)".to_owned()),
        Command::Launch {
            target,
            metrics_file,
        } => {
            if metrics_file.is_some() {
                return Err("--metrics-file is a desktop-only flag; the headless reader does not write metrics files".to_owned());
            }
            let report = load_manifest(target)?;
            render_manifest(&report, Format::Text)?;
            Ok(0)
        }
        Command::List { target, format } | Command::Print { target, format } => {
            let report = load_manifest(target)?;
            render_manifest(&report, *format)?;
            Ok(0)
        }
        Command::Doctor { format } => {
            let report = load_doctor_report()?;
            render_doctor(&report, *format)?;
            Ok(0)
        }
        Command::Flow { target, format } => {
            // Build the whole document before writing anything: on any
            // open/flow/engine/serialization failure, stdout stays empty and
            // the failure is the top-level message on stderr with exit 1.
            let document = load_flow_document(target)?;
            let output = match format {
                Format::Text => document.to_text(),
                Format::Json => document
                    .to_json()
                    .map_err(|error| format!("JSON rendering failed: {error}"))?,
            };
            write_stdout_checked(&output)?;
            Ok(0)
        }
    }
}

fn run(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Parsed::Version) => match write_stdout_checked(&format!("{VERSION_LINE}\n")) {
            Ok(()) => 0,
            Err(message) => {
                write_stderr_checked(&format!("error: {message}\n"));
                1
            }
        },
        Ok(Parsed::Help) => match write_stdout_checked(&format!("{}\n", usage())) {
            Ok(()) => 0,
            Err(message) => {
                write_stderr_checked(&format!("error: {message}\n"));
                1
            }
        },
        Ok(Parsed::Command(command)) => match execute(&command) {
            Ok(code) => code,
            Err(message) => {
                write_stderr_checked(&format!("error: {message}\n"));
                1
            }
        },
        Err(message) => {
            write_stderr_checked(&format!("error: {message}\n\n{}\n", usage()));
            2
        }
    }
}

fn main() {
    std::process::exit(run(&std::env::args().skip(1).collect::<Vec<_>>()));
}

#[cfg(test)]
mod tests {
    use super::{Command, DiffTarget, Parsed, VERSION_LINE, parse, run};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// Parse a command line and return the diff target it selected.
    fn target_of(list: &[&str]) -> DiffTarget {
        match parse(&args(list)) {
            Ok(Parsed::Command(
                Command::Launch { target, .. }
                | Command::List { target, .. }
                | Command::Print { target, .. },
            )) => target.diff_target(),
            Ok(Parsed::Command(_)) => panic!("{list:?} selects no diff target"),
            Ok(_) => panic!("{list:?} is not a command"),
            Err(message) => panic!("{list:?} must parse: {message}"),
        }
    }

    #[test]
    fn version_line_is_exact() {
        assert_eq!(VERSION_LINE, "callpane 0.1.0 (msrv 1.100.0)");
    }

    #[test]
    fn version_flag_exits_zero() {
        assert_eq!(run(&args(&["--version"])), 0);
        assert_eq!(run(&args(&["-V"])), 0);
    }

    #[test]
    fn help_flag_exits_zero() {
        assert_eq!(run(&args(&["--help"])), 0);
        assert_eq!(run(&args(&["-h"])), 0);
    }

    #[test]
    fn unrecognized_argument_exits_two() {
        assert_eq!(run(&args(&["--definitely-not-a-flag"])), 2);
        assert_eq!(run(&args(&["--version", "extra"])), 2);
    }

    #[test]
    fn empty_range_endpoints_exit_two() {
        assert_eq!(run(&args(&["..main"])), 2);
        assert_eq!(run(&args(&["main.."])), 2);
        assert_eq!(run(&args(&[".."])), 2);
    }

    #[test]
    fn three_dot_range_exits_two() {
        assert_eq!(run(&args(&["main...HEAD"])), 2);
    }

    #[test]
    fn invalid_range_exits_two() {
        assert_eq!(run(&args(&["a..b..c"])), 2);
        assert_eq!(run(&args(&["--range"])), 2);
        assert_eq!(run(&args(&["--format", "yaml"])), 2);
    }

    #[test]
    fn doctor_rejects_range_flag_and_target() {
        assert_eq!(run(&args(&["doctor", "--range", "main..HEAD"])), 2);
        assert_eq!(run(&args(&["doctor", "main..HEAD"])), 2);
    }

    #[test]
    fn metrics_file_is_rejected_for_text_commands() {
        assert_eq!(run(&args(&["list", "--metrics-file", "m.json"])), 2);
        assert_eq!(run(&args(&["print", "--metrics-file", "m.json"])), 2);
        assert_eq!(run(&args(&["doctor", "--metrics-file", "m.json"])), 2);
    }

    #[test]
    fn bare_launch_rejects_json_format() {
        assert_eq!(run(&args(&["--format", "json"])), 2);
        assert_eq!(run(&args(&["--format", "json", "main..HEAD"])), 2);
    }

    #[test]
    fn pr_mode_is_an_explicit_unimplemented_error() {
        assert_eq!(run(&args(&["pr", "7"])), 1);
        assert_eq!(run(&args(&["pr"])), 2);
        assert_eq!(run(&args(&["pr", "not-a-number"])), 2);
    }

    #[test]
    fn base_flag_selects_the_local_base_revision() {
        let target = target_of(&["list", "--base", "main~1"]);
        assert_eq!(
            target.identity_key(),
            DiffTarget::Local {
                base_commit: Some("main~1".to_owned()),
                include_untracked: true,
            }
            .identity_key(),
            "--base must reach the target it names"
        );
    }

    #[test]
    fn an_explicit_head_base_shares_a_label_but_not_an_identity() {
        let default = target_of(&[]);
        let explicit = target_of(&["--base", "HEAD"]);
        assert_eq!(default.label(), explicit.label());
        assert_ne!(default.identity_key(), explicit.identity_key());
    }

    #[test]
    fn no_untracked_flag_changes_the_target_identity() {
        let target = target_of(&["print", "--no-untracked"]);
        assert_eq!(
            target,
            DiffTarget::Local {
                base_commit: None,
                include_untracked: false,
            }
        );
        assert_ne!(target.identity_key(), target_of(&[]).identity_key());
    }

    #[test]
    fn local_only_flags_cannot_be_combined_with_a_range() {
        for list in [
            &["--base", "main~1", "main..HEAD"][..],
            &["--range", "main..HEAD", "--base", "main~1"][..],
            &["--no-untracked", "main..HEAD"][..],
        ] {
            assert_eq!(run(&args(list)), 2, "{list:?} must be a usage error");
        }
    }

    #[test]
    fn combined_local_flags_carry_both_fields_without_touching_a_repository() {
        let target = target_of(&["list", "--base", "HEAD~1", "--no-untracked"]);
        assert_eq!(
            target,
            DiffTarget::Local {
                base_commit: Some("HEAD~1".to_owned()),
                include_untracked: false,
            }
        );
    }

    #[test]
    fn doctor_rejects_local_only_flags() {
        assert_eq!(run(&args(&["doctor", "--base", "HEAD"])), 2);
        assert_eq!(run(&args(&["doctor", "--no-untracked"])), 2);
    }

    #[test]
    fn malformed_local_only_flags_exit_two() {
        assert_eq!(run(&args(&["--base"])), 2);
        assert_eq!(run(&args(&["--base", "HEAD", "--base", "main"])), 2);
        assert_eq!(run(&args(&["--no-untracked", "--no-untracked"])), 2);
    }
}
