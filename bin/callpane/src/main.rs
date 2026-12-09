const VERSION_LINE: &str = "callpane 0.1.0 (msrv 1.100.0)";

fn usage() -> String {
    "Usage: callpane [OPTIONS]\n\nOptions:\n  -h, --help       Print help\n  -V, --version    Print version"
        .to_string()
}

fn run(args: &[String]) -> i32 {
    match args {
        [arg] if arg == "--version" || arg == "-V" => {
            println!("{VERSION_LINE}");
            0
        }
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{}", usage());
            0
        }
        [arg, ..] => {
            eprintln!("error: unrecognized argument '{arg}'\n\n{}", usage());
            2
        }
        [] => {
            eprintln!("{}", usage());
            2
        }
    }
}

fn main() {
    std::process::exit(run(&std::env::args().skip(1).collect::<Vec<_>>()));
}

#[cfg(test)]
mod tests {
    use super::{VERSION_LINE, run};

    #[test]
    fn version_line_is_exact() {
        assert_eq!(VERSION_LINE, "callpane 0.1.0 (msrv 1.100.0)");
    }

    #[test]
    fn no_arguments_exits_two() {
        assert_eq!(run(&[]), 2);
    }

    #[test]
    fn version_flag_exits_zero() {
        assert_eq!(run(&["--version".into()]), 0);
    }
}
