//! What the arguments of `ironbgpd` ask for.
//!
//! An argument that starts with `-` is an option, never a file: a mistyped
//! option must say so, not fail as a configuration file that does not exist
//! (#517).

/// Printed on standard error with exit status 1 when the arguments make no
/// sense.
pub(crate) const USAGE: &str = "usage: ironbgpd <config.toml>\n       \
                                ironbgpd check <config.toml>\n       \
                                ironbgpd sidecar check|export|restore ...\n       \
                                ironbgpd --help | --version";

/// The answer to `--help`. The operator's guide shows it, and a test compares
/// the two.
pub(crate) const HELP: &str = "\
ironbgpd: BGP daemon

usage: ironbgpd <config.toml>
       ironbgpd check <config.toml>
       ironbgpd sidecar check   <config.toml>
       ironbgpd sidecar export  <config.toml> <backup-file>
       ironbgpd sidecar restore <config.toml> <backup-file>

commands:
  <config.toml>    run the daemon in the foreground with this configuration
  check            say whether the daemon would start with it; change nothing
  sidecar check    check the saved peers and policy kept beside it
  sidecar export   back them up to a file
  sidecar restore  restore them from such a backup

options:
  -h, --help       print this help
  -V, --version    print the version

environment:
  RUST_LOG         what to log: error, warn, info, debug, trace, or a filter
                   such as info,ironbgpd=debug (default: warnings, errors,
                   sessions, and a summary of originated routes)
  NO_COLOR         set to anything but the empty string: no colour in the log

A file whose name starts with '-' is given as ./-name.";

/// The answer to `--version`.
pub(crate) const VERSION: &str = concat!("ironbgpd ", env!("CARGO_PKG_VERSION"));

/// What to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Run the daemon with the configuration at this path.
    Run(String),
    /// Check the configuration at this path.
    Check(String),
    /// `sidecar`, with the arguments after it (`persistence::cli`).
    Sidecar(Vec<String>),
    Help,
    Version,
}

/// Reads the arguments after the program's name. The error is what to print
/// on standard error.
pub(crate) fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let args: Vec<String> = args.into_iter().collect();
    // Options are looked for in every position, and the first one decides.
    if let Some(option) = args.iter().find(|arg| arg.starts_with('-')) {
        return match option.as_str() {
            "-h" | "--help" => Ok(Command::Help),
            "-V" | "--version" => Ok(Command::Version),
            _ => Err(format!("unknown option '{option}'\n{USAGE}")),
        };
    }
    let mut args = args.into_iter();
    match args.next().as_deref() {
        None => Err(USAGE.to_owned()),
        Some("sidecar") => Ok(Command::Sidecar(args.collect())),
        Some("check") => match (args.next(), args.next()) {
            (Some(config), None) => Ok(Command::Check(config)),
            _ => Err(USAGE.to_owned()),
        },
        Some(config) => Ok(Command::Run(config.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|&a| a.to_owned()))
    }

    #[test]
    fn the_forms_that_take_files_are_read_as_before() {
        let config = || "/etc/ironbgpd.toml".to_owned();
        assert_eq!(parsed(&[&config()]), Ok(Command::Run(config())));
        assert_eq!(parsed(&["check", &config()]), Ok(Command::Check(config())));
        assert_eq!(
            parsed(&["sidecar", "export", &config(), "backup"]),
            Ok(Command::Sidecar(vec![
                "export".to_owned(),
                config(),
                "backup".to_owned()
            ]))
        );
        // Only a leading dash makes an option.
        for file in ["./-h", "my-config.toml", "help"] {
            assert_eq!(parsed(&[file]), Ok(Command::Run(file.to_owned())));
        }
        for wrong in [&[][..], &["check"], &["check", "a", "b"]] {
            assert_eq!(parsed(wrong), Err(USAGE.to_owned()), "{wrong:?}");
        }
    }

    #[test]
    fn an_option_is_never_a_file_wherever_it_stands() {
        for before in [
            &[][..],
            &["check"],
            &["sidecar"],
            &["sidecar", "check"],
            &["a.toml"],
        ] {
            let with = |option| parsed(&[before, &[option]].concat());
            for help in ["-h", "--help"] {
                assert_eq!(with(help), Ok(Command::Help), "{before:?} {help}");
            }
            for version in ["-V", "--version"] {
                assert_eq!(with(version), Ok(Command::Version), "{before:?} {version}");
            }
            for unknown in ["--bogus", "-x", "--helpp", "--config=a.toml", "-"] {
                let said = with(unknown).unwrap_err();
                assert!(
                    said.contains(&format!("unknown option '{unknown}'")) && said.contains(USAGE),
                    "{before:?} {unknown}: {said}"
                );
            }
        }
    }

    /// The operator's guide shows the help as it is printed.
    #[test]
    fn the_operators_guide_shows_the_help() {
        let guide = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/src/operator-guide.md");
        let guide = std::fs::read_to_string(guide).unwrap();
        assert!(
            guide.contains(&format!("```text\n{HELP}\n```")),
            "docs/src/operator-guide.md does not show the output of `ironbgpd --help`"
        );
    }
}
