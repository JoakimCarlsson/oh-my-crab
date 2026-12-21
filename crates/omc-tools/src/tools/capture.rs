//! One output stream of a command: kept whole while it is short, and once it grows too long, saved whole to a file while only its start and end are kept to show.
//!
//! A stream can also be condensed for the model as it arrives. Whenever condensing leaves anything out, the raw stream is saved whole to a file, however short it is, and the model is shown the condensed text with a note naming the file.

use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;

use super::bash::Condenser;
use crate::Spill;
use crate::spill::read_hint;

/// Most bytes of the output of one command shown to the model, both streams together.
pub(crate) const OUTPUT_BUDGET: usize = 16_000;

/// Most bytes of a stream kept to show, which is all a stream can be given of [`OUTPUT_BUDGET`].
pub(crate) const MAX_STREAM_BYTES: usize = OUTPUT_BUDGET;

/// Bytes from the start of a stream shown when it is cut; the rest of what is shown is its end, where errors and summaries usually are.
pub(crate) const HEAD_BYTES: usize = 4_000;

/// Bytes from the end of a stream kept to show when it is cut.
const TAIL_BYTES: usize = MAX_STREAM_BYTES - HEAD_BYTES;

/// The divisor of [`OUTPUT_BUDGET`] giving what stderr is shown at least, when both streams are cut and stderr printed something: a third.
const STDERR_SHARE: usize = 3;

/// The part of a stream kept to show: all of it while it fits, its start and end once it does not.
#[derive(Default)]
struct Window {
    /// The whole stream while it fits, and its first [`HEAD_BYTES`] once it does not.
    head: Vec<u8>,
    /// The last [`TAIL_BYTES`] of the stream once it does not fit.
    tail: Vec<u8>,
    /// How many bytes the stream produced.
    total: usize,
    /// How many line breaks the stream held.
    newlines: usize,
    /// Whether the stream's last byte is a line break.
    ends_with_newline: bool,
}

/// What of a [`Window`] is shown when it is cut down to a budget.
struct View<'a> {
    /// The start shown.
    head: &'a [u8],
    /// The end shown.
    tail: &'a [u8],
    /// The lines between them, counted from 1 and both included, when both ends stop at line breaks.
    lines: Option<(usize, usize)>,
}

/// What a note is told about a cut stream: how many bytes of its start and of its end are shown, and the lines left out when they are known.
type Shown = Option<(usize, usize, Option<(usize, usize)>)>;

impl Window {
    /// Takes in `bytes`, the next part of the stream, and returns everything the stream held so far when they are what made it too long to keep whole.
    fn push(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        if let Some(last) = bytes.last() {
            self.newlines += bytes.iter().filter(|byte| **byte == b'\n').count();
            self.ends_with_newline = *last == b'\n';
        }
        let fitted = self.fits();
        self.total += bytes.len();
        if !fitted {
            self.keep_tail(bytes);
            return None;
        }
        if self.fits() {
            self.head.extend_from_slice(bytes);
            return None;
        }
        let mut whole = std::mem::take(&mut self.head);
        whole.extend_from_slice(bytes);
        self.head = whole[..HEAD_BYTES].to_vec();
        self.keep_tail(&whole[HEAD_BYTES..]);
        Some(whole)
    }

    /// Whether the whole stream is kept.
    fn fits(&self) -> bool {
        self.total <= MAX_STREAM_BYTES
    }

    /// Adds `bytes` to the end kept to show, dropping what falls out of it.
    fn keep_tail(&mut self, bytes: &[u8]) {
        self.tail.extend_from_slice(bytes);
        let excess = self.tail.len().saturating_sub(TAIL_BYTES);
        self.tail.drain(..excess);
    }

    /// How many lines the stream held.
    fn lines(&self) -> usize {
        self.newlines + usize::from(self.total > 0 && !self.ends_with_newline)
    }

    /// The start and end to show within `budget` bytes, a quarter of it (at most [`HEAD_BYTES`]) for the start, both cut at line breaks where there are some; nothing when the whole stream fits the budget.
    fn view(&self, budget: usize) -> Option<View<'_>> {
        if self.total <= budget {
            return None;
        }
        let head_budget = HEAD_BYTES.min(budget / 4);
        let tail_budget = budget - head_budget;
        let whole = self.fits();
        let tail_source = if whole { &self.head } else { &self.tail };
        let mut head = &self.head[..head_budget.min(self.head.len())];
        let mut aligned = true;
        match head.iter().rposition(|byte| *byte == b'\n') {
            Some(end) => head = &head[..=end],
            None => aligned = false,
        }
        let mut tail = &tail_source[tail_source.len().saturating_sub(tail_budget)..];
        if !whole || tail.len() < tail_source.len() {
            match tail.iter().position(|byte| *byte == b'\n') {
                Some(start) if start + 1 < tail.len() => tail = &tail[start + 1..],
                _ => aligned = false,
            }
        }
        let lines = aligned.then(|| {
            let newlines = tail.iter().filter(|byte| **byte == b'\n').count();
            let tail_lines = newlines + usize::from(!tail.is_empty() && !self.ends_with_newline);
            let head_lines = head.iter().filter(|byte| **byte == b'\n').count();
            (head_lines + 1, self.lines() - tail_lines)
        });
        Some(View { head, tail, lines })
    }

    /// The text kept within `budget` bytes, under a heading naming the stream `label`, followed by `note` in brackets: the whole stream, or its start and end around a mark of what was cut, with `note` told how much of each was shown and which lines were left out.
    fn render(&self, label: &str, budget: usize, note: impl FnOnce(Shown) -> String) -> String {
        let Some(view) = self.view(budget) else {
            let head = String::from_utf8_lossy(&self.head);
            let head = head.trim_end();
            let gap = if head.is_empty() { "" } else { "\n" };
            return format!("--- {label} ---\n{head}{gap}[{}]", note(None));
        };
        format!(
            "--- {label} ---\n{head}\n[... {cut} bytes cut ...]\n{tail}\n[{note}]",
            head = String::from_utf8_lossy(view.head).trim_end(),
            cut = self.total - view.head.len() - view.tail.len(),
            tail = String::from_utf8_lossy(view.tail).trim_end(),
            note = note(Some((view.head.len(), view.tail.len(), view.lines))),
        )
    }
}

/// How much of [`OUTPUT_BUDGET`] each of `demands`, the bytes each stream would show with no limit, is shown: all of it when they fit together. When they do not, a lone stream gets the whole budget and, of two, stderr (the second) gets what stdout leaves but at least a third, and no more than it has.
pub(crate) fn share_budget(demands: &[usize]) -> Vec<usize> {
    if demands.iter().sum::<usize>() <= OUTPUT_BUDGET {
        return demands.to_vec();
    }
    match demands {
        [stdout, stderr] if *stdout > 0 && *stderr > 0 => {
            let stderr_budget = (*stderr).min(
                (OUTPUT_BUDGET - stdout.min(&OUTPUT_BUDGET)).max(OUTPUT_BUDGET / STDERR_SHARE),
            );
            vec![OUTPUT_BUDGET - stderr_budget, stderr_budget]
        }
        _ => demands
            .iter()
            .map(|demand| (*demand).min(OUTPUT_BUDGET))
            .collect(),
    }
}

/// The condensed form of a stream, built as the stream arrives.
struct Condensed {
    /// What condenses the stream.
    condenser: Condenser,
    /// The condensed text kept to show.
    shown: Window,
}

/// One output stream of a command as it is read.
pub(crate) struct Capture {
    /// The name the stream goes by, such as `stdout`.
    label: &'static str,
    /// Where the stream is saved whole once it is too long to show, or once condensing leaves something out.
    spill: Spill,
    /// The raw stream kept to show.
    raw: Window,
    /// The file the raw stream is being written to once it is too long to keep whole.
    file: Option<File>,
    /// The file the raw stream is saved in, or why it could not be saved.
    saved: Option<Result<PathBuf, String>>,
    /// The condensed form of the stream, when it is condensed.
    condensed: Option<Condensed>,
    /// Whether the condenser has been told the stream ended.
    finished: bool,
}

impl Capture {
    /// An empty capture of the stream called `label`, saving into `spill` when it grows too long.
    pub(crate) fn new(label: &'static str, spill: Spill) -> Self {
        Self {
            label,
            spill,
            raw: Window::default(),
            file: None,
            saved: None,
            condensed: None,
            finished: false,
        }
    }

    /// The capture condensing the stream with `condenser` for the model to read.
    pub(crate) fn condensed_by(mut self, condenser: Condenser) -> Self {
        self.condensed = Some(Condensed {
            condenser,
            shown: Window::default(),
        });
        self
    }

    /// Takes in `bytes`, the next part of the stream.
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        match self.raw.push(bytes) {
            Some(whole) => self.start_saving(&whole),
            None => self.write(bytes),
        }
        if let Some(condensed) = &mut self.condensed {
            let text = condensed.condenser.push(bytes);
            condensed.shown.push(text.as_bytes());
        }
    }

    /// Starts saving the stream, once it is too long to keep whole, by writing `whole`, everything so far, to a new file.
    fn start_saving(&mut self, whole: &[u8]) {
        match self.spill.create(&self.file_label()) {
            Ok((path, file)) => {
                self.file = Some(file);
                self.saved = Some(Ok(path));
                self.write(whole);
            }
            Err(error) => self.saved = Some(Err(error.to_string())),
        }
    }

    /// The name saved files of the stream are made from.
    fn file_label(&self) -> String {
        format!("bash-{}", self.label)
    }

    /// Appends `bytes` to the file the stream is being saved in, giving up on the file when writing fails.
    fn write(&mut self, bytes: &[u8]) {
        if let Some(file) = &mut self.file
            && let Err(error) = file.write_all(bytes)
        {
            self.file = None;
            self.saved = Some(Err(error.to_string()));
        }
    }

    /// How many bytes of the stream the model would be shown with no limit: the condensed text when condensing left something out and the raw stream can be saved whole, the raw stream otherwise. Finishes the condensing, so call it after the last [`Capture::push`].
    pub(crate) fn demand(&mut self) -> usize {
        if !self.finished
            && let Some(condensed) = &mut self.condensed
        {
            let rest = condensed.condenser.finish();
            condensed.shown.push(rest.as_bytes());
            self.finished = true;
        }
        let removed = self
            .condensed
            .as_ref()
            .is_some_and(|condensed| condensed.condenser.removed());
        if removed && self.save_whole() {
            return self
                .condensed
                .as_ref()
                .map_or(self.raw.total, |condensed| condensed.shown.total);
        }
        self.raw.total
    }

    /// The stream as the model reads it within `budget` bytes, under a heading naming it; nothing when the stream was empty.
    ///
    /// The condensed text is shown when condensing left something out and the raw stream is saved whole where the model can read it; otherwise the raw stream is shown, whole, or its start and end with a note of how long it was, which lines were left out and where the whole of it is. When the raw stream cannot be saved, nothing is cut that the capture keeps anyway: up to [`MAX_STREAM_BYTES`] bytes are shown whatever the budget. Call it once, after the last [`Capture::push`].
    pub(crate) fn render(&mut self, budget: usize) -> Option<String> {
        if self.raw.total == 0 {
            return None;
        }
        self.demand();
        if let Some(text) = self.render_condensed(budget) {
            return Some(text);
        }
        let mut budget = budget;
        if self.raw.total > budget {
            self.save_whole();
            if !matches!(self.saved, Some(Ok(_))) {
                budget = budget.max(MAX_STREAM_BYTES);
            }
        }
        if self.raw.total <= budget {
            let head = String::from_utf8_lossy(&self.raw.head);
            return Some(format!("--- {} ---\n{}", self.label, head.trim_end()));
        }
        let place = self.place();
        let total = self.raw.total;
        let label = self.label;
        Some(self.raw.render(label, budget, |shown| {
            let (head, tail, lines) = shown.unwrap_or_default();
            let left_out = lines
                .map(|(from, to)| format!(", lines {from}-{to} left out"))
                .unwrap_or_default();
            format!("{label} truncated: {total} bytes in all, showing the first {head} and the last {tail}{left_out}; {place}")
        }))
    }

    /// The condensed stream, within `budget` bytes, with a note of how much was left out and where the whole of it is, when condensing left anything out and nothing is lost by showing it.
    fn render_condensed(&mut self, budget: usize) -> Option<String> {
        let condensed = self.condensed.take()?;
        if !condensed.condenser.removed() || !self.save_whole() {
            return None;
        }
        let label = self.label;
        let lines_in = condensed.condenser.lines_in();
        let lines_out = condensed.condenser.lines_out();
        let total = condensed.shown.total;
        let place = self.place();
        Some(condensed.shown.render(label, budget, |shown| match shown {
            None => format!("{label} condensed: {lines_in} lines → {lines_out}; {place}"),
            Some((head, tail, _)) => format!(
                "{label} condensed: {lines_in} lines → {lines_out}, {total} bytes, showing the first {head} and the last {tail}; {place}"
            ),
        }))
    }

    /// Makes sure the raw stream is saved whole, saving it now when it was short enough to keep, and says whether showing less of it loses nothing: it is saved, or it was too long to keep anyway.
    fn save_whole(&mut self) -> bool {
        if self.saved.is_none() {
            let label = self.file_label();
            self.saved = Some(
                self.spill
                    .save(&label, &self.raw.head)
                    .map_err(|error| error.to_string()),
            );
        }
        matches!(self.saved, Some(Ok(_))) || !self.raw.fits()
    }

    /// Where the whole stream is, or why it could not be saved, for the model.
    fn place(&self) -> String {
        match &self.saved {
            Some(Ok(path)) => read_hint(path),
            Some(Err(error)) => format!("the whole stream could not be saved: {error}"),
            None => "the whole stream was not saved".to_owned(),
        }
    }
}

#[cfg(test)]
/// Tests for capturing a stream.
mod tests {
    use super::*;
    use crate::testutil::scratch;

    /// A short stream is shown whole and nothing is saved.
    #[test]
    fn short_streams_are_shown_whole() {
        let dir = scratch("capture-short");
        let mut capture = Capture::new("stdout", Spill::new(dir.join("out")));
        capture.push(b"hello\n");
        assert_eq!(
            capture.render(OUTPUT_BUDGET).unwrap(),
            "--- stdout ---\nhello"
        );
        assert!(!dir.join("out").exists());
        assert!(
            Capture::new("stderr", Spill::disabled())
                .render(OUTPUT_BUDGET)
                .is_none()
        );
    }

    /// A long stream keeps its start and end to show, within the budget, says which lines were left out and is saved whole, however it arrives.
    #[test]
    fn long_streams_are_saved_whole() {
        let dir = scratch("capture-long");
        let mut capture = Capture::new("stdout", Spill::new(dir.join("out")));
        let lines: String = (0..20_000).map(|n| format!("line {n}\n")).collect();
        for chunk in lines.as_bytes().chunks(8192) {
            capture.push(chunk);
        }
        let text = capture.render(OUTPUT_BUDGET).unwrap();
        assert!(text.len() < OUTPUT_BUDGET + 1_000);
        assert!(text.starts_with("--- stdout ---\nline 0\nline 1\n"));
        assert!(text.contains("line 19999\n[stdout truncated: "));
        assert!(text.contains(&format!("{} bytes in all, showing the first", lines.len())));
        let from = text
            .split_once(", lines ")
            .and_then(|(_, rest)| rest.split_once('-'))
            .unwrap();
        let to = from.1.split_once(' ').unwrap().0;
        let (from, to): (usize, usize) = (from.0.parse().unwrap(), to.parse().unwrap());
        assert!(text.contains(&format!("line {}\n", from - 2)));
        assert!(!text.contains(&format!("line {}\n", from - 1)));
        assert!(!text.contains(&format!("line {}\n", to - 1)));
        assert!(text.contains(&format!("line {to}\n")));
        let Some(Ok(path)) = &capture.saved else {
            panic!("the stream was not saved");
        };
        assert!(text.contains(&format!("the whole output is in {}", path.display())));
        assert_eq!(std::fs::read_to_string(path).unwrap(), lines);
    }

    /// A stream that cannot be saved is still cut, and says so.
    #[test]
    fn unsaved_streams_say_why() {
        let mut capture = Capture::new("stderr", Spill::disabled());
        capture.push(&vec![b'x'; MAX_STREAM_BYTES + 10]);
        let text = capture.render(OUTPUT_BUDGET).unwrap();
        assert!(text.contains("[... 10 bytes cut ...]"));
        assert!(text.contains("the whole stream could not be saved"));
    }

    /// A stream that fits the window but not a smaller budget is cut to that budget and saved whole.
    #[test]
    fn a_small_budget_cuts_a_stream_that_fits() {
        let dir = scratch("capture-budget");
        let mut capture = Capture::new("stderr", Spill::new(dir.join("out")));
        let lines: String = (0..1_500).map(|n| format!("warn {n}\n")).collect();
        capture.push(lines.as_bytes());
        let text = capture.render(5_000).unwrap();
        assert!(text.len() < 5_700);
        assert!(text.contains("warn 1499\n[stderr truncated: "));
        let Some(Ok(path)) = &capture.saved else {
            panic!("the stream was not saved");
        };
        assert_eq!(std::fs::read_to_string(path).unwrap(), lines);
    }

    /// When nothing can be saved, streams that the capture keeps whole are shown whole even where the shared budget would cut them, and a longer one still shows its kept start and end.
    #[test]
    fn unsaved_streams_are_not_cut_below_the_window() {
        let mut out = Capture::new("stdout", Spill::disabled());
        let mut err = Capture::new("stderr", Spill::disabled());
        let out_text: String = (0..1_200).map(|n| format!("out {n:05}\n")).collect();
        let err_text: String = (0..600).map(|n| format!("err {n:05}\n")).collect();
        out.push(out_text.as_bytes());
        err.push(err_text.as_bytes());
        let budgets = share_budget(&[out.demand(), err.demand()]);
        assert!(budgets[0] < out_text.len() && budgets[1] < err_text.len());
        assert_eq!(
            out.render(budgets[0]).unwrap(),
            format!("--- stdout ---\n{}", out_text.trim_end())
        );
        assert_eq!(
            err.render(budgets[1]).unwrap(),
            format!("--- stderr ---\n{}", err_text.trim_end())
        );
        let mut long = Capture::new("stdout", Spill::disabled());
        long.push(&vec![b'z'; 30_000]);
        let text = long.render(5_000).unwrap();
        assert!(text.contains("showing the first 4000 and the last 12000"));
        assert!(text.contains("could not be saved"));
    }

    /// Streams that fit together are shown whole; otherwise stderr keeps at least a third and the budget is used up.
    #[test]
    fn budgets_are_shared_with_stderr_keeping_a_third() {
        assert_eq!(share_budget(&[100]), [100]);
        assert_eq!(share_budget(&[40_000]), [OUTPUT_BUDGET]);
        assert_eq!(share_budget(&[100, 200]), [100, 200]);
        assert_eq!(share_budget(&[0, 40_000]), [0, OUTPUT_BUDGET]);
        assert_eq!(share_budget(&[40_000, 100]), [OUTPUT_BUDGET - 100, 100]);
        let [out, err] = share_budget(&[40_000, 40_000])[..] else {
            panic!("two streams");
        };
        assert_eq!(out + err, OUTPUT_BUDGET);
        assert!(err >= OUTPUT_BUDGET / 3);
        let [out, err] = share_budget(&[15_000, 15_000])[..] else {
            panic!("two streams");
        };
        assert_eq!(out + err, OUTPUT_BUDGET);
        assert!(err >= OUTPUT_BUDGET / 3);
    }
}
