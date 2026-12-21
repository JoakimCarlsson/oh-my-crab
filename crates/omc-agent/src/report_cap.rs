//! Keeping what a subagent hands back to a bounded size: a long report is cut to its start and end, and the whole of it is saved where the caller can read it.

use omc_tools::Spill;

/// Most bytes of a single subagent's report the caller is shown.
pub(crate) const MAX_REPORT_BYTES: usize = 16_000;

/// Most bytes of the reports of one batch of subagents the caller is shown, and of one report a subagent that depends on it is given whole.
pub(crate) const BATCH_BYTES: usize = 48_000;

/// The fewest bytes each report of a batch is shown, however many there are.
const MIN_ITEM_BYTES: usize = 3_000;

/// Most bytes of a report shown whole when it could not be saved, which is as much as a batch is shown.
const UNSAVED_BYTES: usize = BATCH_BYTES;

/// How many bytes of `budget` a cut report shows of its start, as a quarter-share: the rest shows its end.
const HEAD_SHARE: usize = 3;

/// How many bytes each report of a batch of `count` is shown: its share of [`BATCH_BYTES`], at least [`MIN_ITEM_BYTES`].
pub(crate) fn item_budget(count: usize) -> usize {
    MIN_ITEM_BYTES.max(BATCH_BYTES / count.max(1))
}

/// `text`, a subagent's report, as [`cap_within`] gives it for a single report: at most [`MAX_REPORT_BYTES`] bytes shown.
pub(crate) fn cap_report(spill: &Spill, text: String) -> String {
    cap_within(spill, text, MAX_REPORT_BYTES)
}

/// `text` when it is at most `budget` bytes; otherwise its start (three quarters of `budget`) and end (the rest), around a note saying which lines were left out and where `spill` saved the whole of it. When it cannot be saved, nothing is cut below [`UNSAVED_BYTES`] bytes, and the note of a report cut beyond that says the rest could not be saved.
pub(crate) fn cap_within(spill: &Spill, text: String, budget: usize) -> String {
    if text.len() <= budget {
        return text;
    }
    let saved = spill.save("subagent-report", text.as_bytes());
    let budget = match &saved {
        Ok(_) => budget,
        Err(_) if text.len() <= UNSAVED_BYTES.max(budget) => return text,
        Err(_) => UNSAVED_BYTES.max(budget),
    };
    let place = match saved {
        Ok(path) => omc_tools::read_hint(&path),
        Err(error) => format!("the rest could not be saved: {error}"),
    };
    cut(&text, budget, &place)
}

/// `text` cut to about `budget` bytes, its start and end around a note ending in `place`; the cuts fall at line breaks unless that would give up more than a quarter of what each side is allowed, and lines are named only when both do.
fn cut(text: &str, budget: usize, place: &str) -> String {
    let head_budget = budget * HEAD_SHARE / 4;
    let tail_budget = budget - head_budget;
    let probe = text.floor_char_boundary(head_budget);
    let (head_end, head_aligned) = match text[..probe].rfind('\n') {
        Some(newline) if newline + 1 >= head_budget * 3 / 4 => (newline + 1, true),
        _ => (probe, false),
    };
    let start = text.ceil_char_boundary(text.len() - tail_budget);
    let (tail_start, tail_aligned) = if start == 0 || text.as_bytes()[start - 1] == b'\n' {
        (start, true)
    } else {
        match text[start..].find('\n') {
            Some(newline) if newline < tail_budget / 4 => (start + newline + 1, true),
            _ => (start, false),
        }
    };
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let left_out = if head_aligned && tail_aligned {
        let from = head.matches('\n').count() + 1;
        let to = text.lines().count().saturating_sub(tail.lines().count());
        if from <= to {
            format!(", lines {from}-{to} left out")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    format!(
        "{}\n[... {} bytes cut from the middle of the report ...]\n{}\n[report cut: {} bytes in all, showing the first {} and the last {}{left_out}; {place}]",
        head.trim_end(),
        tail_start - head_end,
        tail.trim_end(),
        text.len(),
        head.len(),
        tail.len(),
    )
}

#[cfg(test)]
/// Tests for capping a subagent's report.
mod tests {
    use super::*;
    use crate::testkit::scratch;

    /// A report within the cap is returned as it is and nothing is saved.
    #[test]
    fn short_reports_are_untouched() {
        let dir = scratch("report-short");
        let spill = Spill::new(dir.join("out"));
        let text = "x\n".repeat(MAX_REPORT_BYTES / 2);
        assert_eq!(cap_report(&spill, text.clone()), text);
        assert!(!dir.join("out").exists());
    }

    /// A long report keeps its start and end within the cap, says which lines were left out, and is saved whole.
    #[test]
    fn long_reports_are_cut_and_saved_whole() {
        let dir = scratch("report-long");
        let spill = Spill::new(dir.join("out"));
        let text: String = (1..=5_000).map(|n| format!("finding {n}\n")).collect();
        let capped = cap_report(&spill, text.clone());
        assert!(capped.len() < MAX_REPORT_BYTES + 1_000, "{}", capped.len());
        assert!(capped.starts_with("finding 1\nfinding 2\n"));
        assert!(capped.contains("finding 5000\n[report cut: "));
        assert!(capped.contains(&format!(
            "[report cut: {} bytes in all, showing the first",
            text.len()
        )));
        let range = capped.split_once(", lines ").unwrap().1;
        let (from, rest) = range.split_once('-').unwrap();
        let (to, _) = rest.split_once(' ').unwrap();
        let (from, to): (usize, usize) = (from.parse().unwrap(), to.parse().unwrap());
        assert!(capped.contains(&format!("finding {}\n", from - 1)));
        assert!(!capped.contains(&format!("finding {from}\n")));
        assert!(!capped.contains(&format!("finding {to}\n")));
        assert!(capped.contains(&format!("finding {}\n", to + 1)));
        assert!(capped.contains(" left out; the whole output is in "));
        let saved = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(std::fs::read_to_string(saved).unwrap(), text);
    }

    /// A report that cannot be saved is shown whole up to 48,000 bytes, and beyond that is cut with a note saying the rest could not be saved.
    #[test]
    fn unsaved_reports_are_shown_up_to_the_hard_limit() {
        let spill = Spill::disabled();
        let medium = "y".repeat(40_000);
        assert_eq!(cap_report(&spill, medium.clone()), medium);
        let capped = cap_report(&spill, "y".repeat(UNSAVED_BYTES + 5));
        assert!(capped.contains("[... 5 bytes cut from the middle of the report ...]"));
        assert!(capped.contains("the rest could not be saved"));
    }

    /// Lines are named only when both cuts fall at line breaks, the tail keeps its indentation, and a line break that is too far off gives way to a byte cut.
    #[test]
    fn cuts_fall_at_line_breaks_only_when_they_cost_little() {
        let spill = Spill::new(scratch("report-cuts").join("out"));
        let long_line = format!("{}\n{}", "a".repeat(30_000), "  indented tail\n".repeat(10));
        let capped = cap_within(&spill, long_line, 16_000);
        assert!(capped.contains("  indented tail"));
        assert!(!capped.contains(", lines "));
        assert!(capped.contains("showing the first 12000 and the last"));
        let early = format!("x\n{}", "b".repeat(40_000));
        let capped = cap_within(&spill, early, 16_000);
        assert!(capped.contains("showing the first 12000 and the last 4000"));
        let aligned: String = (0..4_000).map(|n| format!("  row {n:05}\n")).collect();
        let capped = cap_within(&spill, aligned, 16_000);
        assert!(capped.contains("\n  row 03999\n[report cut"));
        assert!(capped.contains(", lines "));
    }

    /// Each report of a batch is given its share of 48,000 bytes, at least 3,000.
    #[test]
    fn batches_share_one_budget() {
        assert_eq!(item_budget(1), 48_000);
        assert_eq!(item_budget(4), 12_000);
        assert_eq!(item_budget(32), 3_000);
    }
}
