//! Standard output that a reader may close early (issue #432).
//!
//! Rust ignores `SIGPIPE`, so a write to a pipe whose reader has gone fails
//! with `EPIPE`, and `println!` panics on it: `pathvector route list | head`
//! printed a panic and exited 101. [`outln!`] writes a line and treats a
//! closed pipe as the end of the output: the process exits with status 0 and
//! prints nothing more.
//!
//! Status 0 rather than the 141 of a process killed by `SIGPIPE`: the reader
//! closed the pipe because it had what it wanted, so nothing failed, and a
//! script with `set -o pipefail` must not see `route list | head` as an
//! error. Restoring the default `SIGPIPE` disposition would give 141, and
//! needs `unsafe`, which the workspace forbids. Any other write error is a
//! real failure: it is reported on standard error, with status 1.

use std::io;

/// `println!` for the CLI's output. See the module documentation.
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::stdout::write_line(format_args!($($arg)*))
    };
}
pub(crate) use outln;

/// Writes `args` and a newline to standard output, or ends the process as
/// [`exit_status`] says when that fails.
#[cfg(not(test))]
pub(crate) fn write_line(args: std::fmt::Arguments<'_>) {
    if let Err(e) = write_to(&mut io::stdout().lock(), args) {
        let status = exit_status(&e);
        if status != 0 {
            eprintln!("error: writing to standard output: {e}");
        }
        std::process::exit(status);
    }
}

/// Unit tests print through `println!` so the test harness captures the
/// output; `tests/closed_pipe.rs` runs the real path in the built binary.
#[cfg(test)]
pub(crate) fn write_line(args: std::fmt::Arguments<'_>) {
    println!("{args}");
}

#[cfg_attr(test, allow(dead_code))]
fn write_to(out: &mut impl io::Write, args: std::fmt::Arguments<'_>) -> io::Result<()> {
    out.write_fmt(args)?;
    out.write_all(b"\n")
}

/// The process's exit status after a failed write to standard output: 0
/// when the reader has closed the pipe, 1 otherwise.
#[cfg_attr(test, allow(dead_code))]
fn exit_status(e: &io::Error) -> i32 {
    match e.kind() {
        io::ErrorKind::BrokenPipe => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_pipe_ends_the_output_without_failure() {
        assert_eq!(exit_status(&io::Error::from(io::ErrorKind::BrokenPipe)), 0);
    }

    #[test]
    fn any_other_write_error_is_a_failure() {
        for kind in [
            io::ErrorKind::StorageFull,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Other,
        ] {
            assert_eq!(exit_status(&io::Error::from(kind)), 1, "{kind:?}");
        }
    }

    #[test]
    fn a_line_is_the_text_and_a_newline() {
        let mut out = Vec::new();
        write_to(&mut out, format_args!("Prefix: {}", "192.0.2.0/24")).unwrap();
        assert_eq!(out, b"Prefix: 192.0.2.0/24\n");
    }
}
