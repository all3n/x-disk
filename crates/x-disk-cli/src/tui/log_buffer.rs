//! Where the log of the console goes. Not to the terminal: the console is drawing on it.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tracing_subscriber::fmt::MakeWriter;

/// How many lines the console keeps of its log.
const KEPT: usize = 1000;

/// The log of the console, in memory: what the process logs through `tracing`, and what the
/// console notes down itself.
#[derive(Debug, Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<VecDeque<String>>>);

impl LogBuffer {
    /// Writes down a line of the console's own.
    pub(crate) fn note(&self, line: impl AsRef<str>) {
        let line = line.as_ref().trim();
        if line.is_empty() {
            return;
        }
        let mut lines = self.lines_of();
        if lines.len() >= KEPT {
            lines.pop_front();
        }
        lines.push_back(line.to_string());
    }

    /// The lines, the oldest first.
    pub(crate) fn read(&self) -> Vec<String> {
        self.lines_of().iter().cloned().collect()
    }

    fn lines_of(&self) -> MutexGuard<'_, VecDeque<String>> {
        // A panic in a task that was writing here must not keep the console from reading.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The log of the process as it is written, which the formatter ends with a newline an event
/// at a time.
#[derive(Debug, Clone)]
pub(crate) struct LogWriter {
    into: LogBuffer,
    line: Vec<u8>,
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Bytes, not characters: one of them can straddle two writes.
        for &byte in buf {
            if byte == b'\n' {
                self.note();
            } else {
                self.line.push(byte);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl LogWriter {
    pub(crate) fn note(&mut self) {
        let line = String::from_utf8_lossy(&self.line).into_owned();
        self.line.clear();
        self.into.note(line);
    }
}

impl Drop for LogWriter {
    fn drop(&mut self) {
        // What was written without a newline at the end is a line all the same.
        self.note();
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> LogWriter {
        LogWriter {
            into: self.clone(),
            line: Vec::new(),
        }
    }
}

/// The log of the process as the console keeps it: what `filter` lets through, said plainly.
pub(super) fn sink(
    into: LogBuffer,
    filter: tracing_subscriber::EnvFilter,
) -> impl tracing::Subscriber + Send + Sync + 'static {
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(into)
        .finish()
}

/// Sends the log of the process into `into`: what the other subcommands print on the terminal
/// would be drawn over the console. `RUST_LOG` says what is logged; without it, everything from
/// `info` up.
pub(crate) fn log_into(into: LogBuffer) -> bool {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing::subscriber::set_global_default(sink(into, filter)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is written to the log comes out as lines, a line at a time however the bytes are
    /// cut, and only the last thousand of them stay.
    #[test]
    fn the_log_keeps_its_lines_and_only_the_last_thousand_of_them() {
        let buffer = LogBuffer::default();
        let mut writer = buffer.make_writer();
        writer.write_all(b"first line\nse").unwrap();
        writer.write_all(b"cond ").unwrap();
        // A character of two bytes, cut in the middle.
        let han: [u8; 3] = "汉".as_bytes().try_into().unwrap();
        writer.write_all(&han[..1]).unwrap();
        writer.write_all(&han[1..]).unwrap();
        writer.write_all("字\n\n".as_bytes()).unwrap();
        drop(writer);
        assert_eq!(buffer.read(), vec!["first line", "second 汉字"]);

        // A line that ends without a newline is kept when its writer goes away.
        let mut writer = buffer.make_writer();
        writer.write_all(b"cut short").unwrap();
        drop(writer);
        assert_eq!(buffer.read().pop().as_deref(), Some("cut short"));

        for at in 0..(KEPT + 5) {
            buffer.note(format!("note {at}"));
        }
        let lines = buffer.read();
        assert_eq!(lines.len(), KEPT);
        assert_eq!(lines[0], "note 5");
        assert_eq!(lines[KEPT - 1], "note 1004");

        // Nothing is a line.
        buffer.note("   ");
        assert_eq!(buffer.read().len(), KEPT);
    }
}
