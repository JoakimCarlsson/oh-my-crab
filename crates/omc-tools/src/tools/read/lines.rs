//! Numbering the lines a selector picks out of a text.

use std::io::{self, BufRead};

use super::selector::{self, Selector};
use crate::ToolError;

/// Most lines one call returns.
pub(crate) const MAX_LINES: usize = 2000;

/// Most bytes of text one call returns.
pub(crate) const MAX_BYTES: usize = 50_000;

/// Most lines one call returns of a web page or a remote file, which are read for one section at a time.
pub(crate) const WEB_MAX_LINES: usize = 600;

/// Most bytes of text one call returns of a web page or a remote file.
pub(crate) const WEB_MAX_BYTES: usize = 20_000;

/// Longest line kept, in characters; longer lines are cut.
pub(crate) const MAX_LINE_CHARS: usize = 2000;

/// What the note that ends a read cut at the line or byte limit begins with, before the selector that goes on where it stopped; a result that holds it does not hold every line asked for.
pub const CONTINUES: &str = "[more lines remain; continue with ";

/// What a line cut at [`MAX_LINE_CHARS`] ends with; a result that holds it does not hold the whole of that line.
pub const LINE_CUT: &str = "… [line truncated]";

/// The line printed where the output skips lines between two ranges.
const GAP: &str = "…\n";

/// Numbers the lines `selector` picks from the text that `open` reads, which is
/// called `label` in notes.
///
/// `open` is called a second time when the selector counts from the end, since
/// the length has to be known first. Output stops at [`MAX_LINES`] lines or
/// [`MAX_BYTES`] bytes; a trailing note then says which selector continues.
///
/// # Errors
///
/// Returns [`ToolError::Io`] when the text cannot be read and
/// [`ToolError::Failed`] when it is not UTF-8.
pub(super) fn number<R: BufRead>(
    open: impl Fn() -> io::Result<R>,
    selector: &Selector,
    label: &str,
) -> Result<String, ToolError> {
    number_within(open, selector, label, MAX_LINES, MAX_BYTES)
}

/// Numbers the lines as [`number`] does, stopping at `max_lines` lines or once `max_bytes` bytes are written, which web pages and remote files do at [`WEB_MAX_LINES`] and [`WEB_MAX_BYTES`].
///
/// # Errors
///
/// Same as [`number`].
pub(super) fn number_within<R: BufRead>(
    open: impl Fn() -> io::Result<R>,
    selector: &Selector,
    label: &str,
    max_lines: usize,
    max_bytes: usize,
) -> Result<String, ToolError> {
    let total = if selector.needs_total() {
        Some(count(open()?)?)
    } else {
        None
    };
    let ranges = selector.ranges(total);
    let mut reader = open()?;
    let mut out = String::new();
    let mut shown = 0usize;
    let mut previous = 0usize;
    let mut line_number = 0usize;
    let mut current = 0usize;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        line_number += 1;
        while ranges
            .get(current)
            .is_some_and(|(_, last)| last.is_some_and(|last| line_number > last))
        {
            current += 1;
        }
        let Some(&(first, last)) = ranges.get(current) else {
            break;
        };
        if line_number < first {
            continue;
        }
        let line = std::str::from_utf8(&buf).map_err(|_| not_text(label))?;
        if shown >= max_lines || out.len() >= max_bytes {
            let mut rest = vec![(line_number, last)];
            rest.extend_from_slice(&ranges[current + 1..]);
            out.push_str(&format!(
                "{CONTINUES}{label}:{}]\n",
                selector::render(&rest)
            ));
            return Ok(out);
        }
        if previous != 0 && line_number != previous + 1 {
            out.push_str(GAP);
        }
        out.push_str(&format!(
            "{line_number:>6}\t{}\n",
            clip(line.trim_end_matches(['\n', '\r']))
        ));
        shown += 1;
        previous = line_number;
    }
    if !out.is_empty() {
        return Ok(out);
    }
    Ok(match ranges.first() {
        _ if line_number == 0 => format!("[{label} is empty]"),
        Some((first, _)) => {
            format!("[line {first} is past the end of {label}, which has {line_number} lines]")
        }
        None => format!("[{label} has {line_number} lines; the selector picks none of them]"),
    })
}

/// Counts the lines of `reader`, a last line without a newline included.
///
/// # Errors
///
/// Returns the I/O error when reading fails.
fn count(mut reader: impl BufRead) -> io::Result<usize> {
    let mut lines = 0usize;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(lines);
        }
        lines += 1;
    }
}

/// Builds the error for a text that is not UTF-8, which is what most binary
/// files look like.
pub(super) fn not_text(label: &str) -> ToolError {
    ToolError::Failed(format!("{label} looks like a binary file"))
}

/// Cuts `line` to [`MAX_LINE_CHARS`] characters, marking the cut; a line that fits is borrowed.
pub(crate) fn clip(line: &str) -> std::borrow::Cow<'_, str> {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => format!("{}{LINE_CUT}", &line[..end]).into(),
        None => line.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers the lines of `text` that `selector` picks.
    fn pick(text: &str, selector: &str) -> String {
        let selector = Selector::parse(selector).unwrap();
        number(|| Ok(io::Cursor::new(text.as_bytes())), &selector, "t").unwrap()
    }

    /// Ranges, counts and tails pick the right lines, with gaps marked.
    #[test]
    fn picks_selected_lines() {
        let text = "a\nb\nc\nd\ne\nf\n";
        assert_eq!(pick(text, "2-3"), "     2\tb\n     3\tc\n");
        assert_eq!(pick(text, "5"), "     5\te\n     6\tf\n");
        assert_eq!(pick(text, "2+2"), "     2\tb\n     3\tc\n");
        assert_eq!(pick(text, "-2"), "     5\te\n     6\tf\n");
        assert_eq!(
            pick(text, "1-1,5-5"),
            format!("     1\ta\n{GAP}     5\te\n")
        );
        assert_eq!(pick("a\nb", "-1"), "     2\tb\n");
    }

    /// Selecting past the end or reading nothing says so.
    #[test]
    fn reports_missing_lines() {
        assert!(pick("a\n", "9").contains("past the end of t, which has 1 lines"));
        assert_eq!(pick("", "1"), "[t is empty]");
    }

    /// A long read stops with a note that continues where it stopped.
    #[test]
    fn notes_where_to_continue() {
        let text = "x\n".repeat(MAX_LINES + 200);
        let out = pick(&text, "1-2050,2100-2105");
        assert!(out.ends_with("[more lines remain; continue with t:2001-2050,2100-2105]\n"));
        assert_eq!(out.matches('\t').count(), MAX_LINES);
        let open = pick(&text, "1");
        assert!(open.ends_with("[more lines remain; continue with t:2001]\n"));
    }

    /// The phrases other crates tell a cut read by are the ones the read writes.
    #[test]
    fn the_cut_markers_are_the_ones_written() {
        let text = "x\n".repeat(MAX_LINES + 1);
        assert!(pick(&text, "1").contains(CONTINUES));
        assert!(clip(&"y".repeat(MAX_LINE_CHARS + 1)).ends_with(LINE_CUT));
    }

    /// Text that is not UTF-8 is refused.
    #[test]
    fn refuses_non_utf8() {
        let bytes: &[u8] = b"ok\n\xff\xfe\n";
        let result = number(|| Ok(io::Cursor::new(bytes)), &Selector::default(), "t");
        assert!(matches!(result, Err(ToolError::Failed(m)) if m.contains("binary")));
    }
}
