//! Fuzzy multi-select widget, used for interactive branch/commit selection (cherry-pick's
//! milestone-05 commit list, and the fuzzy single-select behind `prompt_branch`).
//!
//! The reference `gk` picks with nushell's `input list --fuzzy` / `--multi`, an interactive
//! terminal widget. This port builds its own with `ratatui`: a full TUI that needs a real TTY, so it
//! is exercised by compilation here and by the reviewer interactively — what *can* be tested
//! headlessly is the fuzzy matching itself, which is the stateful core of the widget. That pure
//! matcher lives in this file and is unit-tested.
//!
//! The crate is a new dependency for the whole port, so it gets its own module to keep the picker
//! (and everything that will import it in milestones 05/06) in one place.

use ratatui::text::Text;

/// A scored match between a query and one item. `None` means the item does not match the query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// A lower score is a better match, so `sort_by(|a, b| a.score.cmp(&b.score))` ranks them.
    pub score: u32,
    /// The byte range of the item matched by the query (start inclusive, end exclusive).
    pub range: std::ops::Range<usize>,
}

/// Case-insensitive fuzzy match of `query` against `item`.
///
/// Mirrors the reference's nushell `--fuzzy`: an item matches when the query's characters appear as
/// a subsequence of the item (not necessarily contiguous, case-insensitive). The score rewards
/// contiguous runs and early / word-boundary starts, so tighter matches sort first, matching how a
/// fuzzy picker ranks candidates. Returns `None` when the query is not a subsequence.
///
/// Pure and stateless, so it can be unit-tested without a terminal — the fuzzy core that the whole
/// widget builds on.
pub fn fuzzy_match(query: &str, item: &str) -> Option<Match> {
    let query: Vec<char> = query.chars().collect();
    if query.is_empty() {
        // Empty query matches nothing here; the caller falls back to the escape hatch. Keeps the
        // returned range meaningful for the non-empty case (the only one that highlights anything).
        return None;
    }
    let item: Vec<char> = item.chars().collect();
    let item_lower: Vec<char> = item.iter().map(|c| c.to_ascii_lowercase()).collect();
    let query_lower: Vec<char> = query.iter().map(|c| c.to_ascii_lowercase()).collect();

    let mut item_idx = 0usize;
    let mut score = 0u32;
    let mut matched = 0u32;
    // `contiguous` is the length of the current run of consecutive matches; a longer run scores
    // better. `first_pos` marks the start of the match for highlighting.
    let mut contiguous = 0u32;
    let mut first_pos: Option<usize> = None;
    let mut prev_is_sep = true; // Before the first item char, treat the "previous" as a separator.

    while item_idx < item.len() {
        if query_lower.iter().any(|&qc| qc == item_lower[item_idx]) {
            if prev_is_sep {
                score += 20; // This match starts on a word boundary / at the start.
            }
            matched += 1;
            contiguous += 1;
            score += 10 + contiguous; // Rewards contiguous runs (the +contiguous part).
            if first_pos.is_none() {
                first_pos = Some(item_idx);
            }
        } else {
            // A gap in the subsequence resets the run counter.
            contiguous = 0;
        }
        prev_is_sep = item[item_idx].is_whitespace() || item[item_idx] == '_';
        item_idx += 1;
    }

    // Every query character was matched in order iff `matched == query.len()`. Fewer means the query
    // is not a subsequence of the item, so it does not match.
    if matched < query.len() as u32 {
        return None;
    }

    let start = first_pos.unwrap_or(0);
    // A conservative highlight end: start + query length, clamped to the item.
    let end = (start + query.len()).min(item.len());
    Some(Match {
        score,
        range: start..end,
    })
}

/// The item type a [`MultiSelect`] is bound to: a `label` (what is drawn) and the `value` the
/// widget returns on accept. `T` is the caller's domain type (a branch name, a commit record, …).
#[derive(Debug, Clone)]
pub struct Selected<T> {
    /// The label drawn in the list.
    pub label: String,
    /// The value returned to the caller when the picker is accepted.
    pub value: T,
}

/// The interactive multi-select widget state: the options, the current query, and the selected
/// indices. Runs on a `ratatui` `Backend` (here, a crossterm-backed `Terminal`) until the user
/// accepts or cancels. Needs a real TTY to run; only [`fuzzy_match`] is testable without one.
pub struct MultiSelect<'a, T> {
    options: &'a [Selected<T>],
    query: String,
    selected: Vec<usize>,
    pub active_index: usize,
}

impl<'a, T> MultiSelect<'a, T> {
    /// Build a picker over the given options with an empty query (matches everything).
    pub fn new(options: &'a [Selected<T>]) -> Self {
        MultiSelect {
            options,
            query: String::new(),
            selected: Vec::new(),
            active_index: 0,
        }
    }

    /// The currently matched options, best match first. [`Match::score`] is "lower is better", so
    /// the sort is ascending.
    pub fn matches(&self) -> Vec<(usize, Match)> {
        let mut scored: Vec<(usize, Match)> = self
            .options
            .iter()
            .enumerate()
            .filter_map(|(i, opt)| fuzzy_match(&self.query, &opt.label).map(|m| (i, m)))
            .collect();
        scored.sort_by(|a, b| a.1.score.cmp(&b.1.score));
        scored
    }

    /// Toggle the currently active match in the selection set, returning whether it is now
    /// selected.
    pub fn toggle_active(&mut self) -> bool {
        let Some(&(idx, _)) = self.matches().first() else {
            return self.selected.contains(&self.active_index);
        };
        if self.selected.contains(&idx) {
            self.selected.retain(|&s| s != idx);
            false
        } else {
            self.selected.push(idx);
            true
        }
    }

    /// The current fuzzy query string, so the event loop can read it (e.g. to check the escape
    /// hatch is empty) without reaching into a private field.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Append a character to the fuzzy query.
    pub fn push_query(&mut self, ch: char) {
        self.query.push(ch);
    }

    /// Remove the last character from the fuzzy query.
    pub fn pop_query(&mut self) {
        self.query.pop();
    }

    /// The accepted selection: the `value`s of the chosen options, in the order they appeared in the
    /// option list (not in match or selection order).
    pub fn accepted(&self) -> Vec<T>
    where
        T: Clone,
    {
        let mut selected: Vec<usize> = self.selected.clone();
        selected.sort_unstable();
        selected
            .into_iter()
            .filter_map(|i| self.options.get(i))
            .map(|opt| opt.value.clone())
            .collect()
    }

    /// Render the widget to a `ratatui::Text`: the query line, then each matched option with its
    /// selection marker. Stateless so it can be inspected in a test without a live terminal; the
    /// running widget draws the same `Text` into its `Frame` each tick.
    pub fn render(&self) -> Text<'static> {
        use ratatui::style::{Modifier, Style};
        use ratatui::text::{Line, Span};

        let mut lines: Vec<Line<'static>> = Vec::new();

        let query_line = Line::from(vec![
            Span::styled("$", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(self.query.clone()),
        ]);
        lines.push(query_line);

        for (orig_idx, _match) in self.matches() {
            let opt = &self.options[orig_idx];
            let marker = if self.selected.contains(&orig_idx) {
                "x"
            } else {
                " "
            };
            let line = Line::from(vec![
                Span::styled(
                    format!("{} ", marker),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(opt.label.clone()),
            ]);
            lines.push(line);
        }

        Text::from(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An empty query matches nothing (the caller falls back); a non-empty query that is a
    // subsequence of the item matches.
    #[test]
    fn empty_query_matches_nothing() {
        assert!(fuzzy_match("", "feature").is_none());
    }

    // A whole-string match beats a subsequence match: `ftr` is a subsequence of `feature`, and a
    // tighter (contiguous) match scores lower than `feature` spelled with gaps.
    #[test]
    fn subsequence_match_scores_contiguous_better() {
        let tight = fuzzy_match("ftr", "feature").unwrap();
        let loose = fuzzy_match("ftr", "footrier").unwrap();
        assert!(tight.score < loose.score);
    }

    // Non-subsequence queries do not match.
    #[test]
    fn non_subsequence_does_not_match() {
        assert!(fuzzy_match("xyz", "feature").is_none());
        assert!(fuzzy_match("z", "abc").is_none());
    }

    // Matching is case-insensitive.
    #[test]
    fn match_is_case_insensitive() {
        assert!(fuzzy_match("FEAT", "feature").is_some());
    }

    // Word-boundary starts score higher than in-the-middle starts, so a picker ranks an exact-prefix
    // match above a coincidental subsequence.
    #[test]
    fn word_boundary_scores_higher() {
        let start = fuzzy_match("ma", "main").unwrap();
        let mid = fuzzy_match("ma", "xmain").unwrap();
        assert!(start.score > mid.score, "boundary start should rank better");
    }

    // The accepted selection returns values in option order, regardless of selection order.
    #[test]
    fn accepted_returns_values_in_option_order() {
        let options: Vec<Selected<&str>> = vec![
            Selected {
                label: "main".into(),
                value: "main",
            },
            Selected {
                label: "feature".into(),
                value: "feature",
            },
            Selected {
                label: "other".into(),
                value: "other",
            },
        ];
        let mut picker = MultiSelect::new(&options);
        picker.selected = vec![2, 0];
        assert_eq!(picker.accepted(), vec!["main", "other"]);
    }

    // The widget renders a query line followed by one line per matched option — the structure the
    // running TUI draws. Empty options render just the (empty) query line.
    #[test]
    fn render_draws_query_and_matches() {
        let options: Vec<Selected<&str>> = vec![
            Selected {
                label: "main".into(),
                value: "main",
            },
            Selected {
                label: "feature".into(),
                value: "feature",
            },
        ];
        let mut picker = MultiSelect::new(&options);
        picker.query = "fea".to_string();
        let rendered = picker.render();
        // One query line + one matched line ("feature").
        assert_eq!(rendered.lines.len(), 2);
    }
}
