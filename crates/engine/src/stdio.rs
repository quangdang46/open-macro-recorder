//! Non-panicking stdout/stderr line writes for the CLI and playback
//! surfaces.
//!
//! `println!`/`eprintln!` panic when the write fails — broken pipe
//! (`--help | head -c0`, a closed log pipe under cron/systemd) or a
//! full disk (`> /dev/full`). That turned `--help`/`--version` into
//! exit 101 (or, in the GUI binaries, a panic caught by the
//! ExceptionForm net), a successful compile into a reported failure,
//! usage errors into 101 instead of 1, and a headless `MESSAGE BOX`
//! into playback-thread panics. A diagnostic or info line that
//! cannot be delivered must never change the process outcome: the
//! exit code already carries the result.
//!
//! Use [`crate::out_line!`] / [`crate::err_line!`] in place of
//! `println!` / `eprintln!` anywhere the output is informational.
//! Protocol writes that must not be lost (the clipboard helper's
//! `ready`) keep using checked `writeln!` directly.

use std::fmt;
use std::io::Write;

/// Write `args` plus a newline to `writer`, ignoring any error
/// (broken pipe, full disk, closed descriptor).
pub fn write_line_lossy<W: Write>(writer: &mut W, args: fmt::Arguments<'_>) {
    let _ = writeln!(writer, "{args}");
}

/// `println!` that cannot panic on a broken/full stdout.
#[macro_export]
macro_rules! out_line {
    ($($t:tt)*) => {
        $crate::stdio::write_line_lossy(
            &mut ::std::io::stdout().lock(),
            ::std::format_args!($($t)*),
        )
    };
}

/// `eprintln!` that cannot panic on a broken/full stderr.
#[macro_export]
macro_rules! err_line {
    ($($t:tt)*) => {
        $crate::stdio::write_line_lossy(
            &mut ::std::io::stderr().lock(),
            ::std::format_args!($($t)*),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
    }

    #[test]
    fn write_line_lossy_ignores_broken_pipe() {
        // The whole point: no panic, whatever the writer does.
        write_line_lossy(&mut FailingWriter, format_args!("usage: x {}", 1));
    }

    #[test]
    fn write_line_lossy_writes_line() {
        let mut buf: Vec<u8> = Vec::new();
        write_line_lossy(&mut buf, format_args!("hello {}", "world"));
        assert_eq!(buf, b"hello world\n");
    }
}
