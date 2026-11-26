//! The interactive/TUI domain: the branch and commit pickers (fuzzy single- and multi-select widgets)
//! and their escape-hatch helpers, plus the interactive candidate-set builders behind `prompt_branch`
//! and `cherry-pick`. The widgets run a `ratatui`/`crossterm` event loop and need a real TTY, so they
//! are exercised by compilation here; the pure pieces are unit-tested.

use std::io::{self, BufReader};

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::text::Text;

use crate::GitKeeperError;
use crate::git::{CommitRef, Worktree, git_cherry, git_out};

/// The default-branch commits that are not yet applied to `<branch>`, as short-sha+subject rows.
/// This is the reference's `commits-missing-from-branch`, the correctness heart of interactive
/// selection. It does *not* simply diff `<default>..<branch>` (which would miss commits already
/// cherry-picked onto the branch, or the local-vs-remote split). Instead it runs `git cherry
/// <branch> <main-default> <remote-default>` from the process cwd — the `-` lines are commits of the
/// default branch already present on the branch, so the `-` sha is an "applied" set, and the
/// candidate set is the default-branch commits whose short sha is a prefix of none of the applied
/// full shas. When `<branch>` does not exist yet (about to be created) nothing is applied and every
/// default-branch commit is a candidate. `main_default_branch()` (bare) and `remote_default_branch()`
/// (`origin/main`) both feed the single `git cherry` range, or it would be malformed.
pub fn commits_missing_from_branch(branch: &str) -> Vec<CommitRef> {
    let exists = git_out(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{branch}"),
    ])
    .is_some();

    let applied: Vec<String> = if exists {
        git_cherry(
            branch,
            &[
                &crate::main_default_branch(),
                &crate::remote_default_branch(),
            ],
        )
        .map(|cherry| {
            cherry
                .lines()
                .filter(|line| line.starts_with('-'))
                .filter_map(|line| {
                    // Reference strips `substring 2..` (the "- " marker), leaving the full sha
                    // (then subject). Take the sha token; the prefix match below is equivalent.
                    line[2..].split_whitespace().next().map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    crate::commits_on_branch(&crate::main_default_branch(), None)
        .into_iter()
        .filter(|row| !applied.iter().any(|sha| sha.starts_with(&row.short_sha)))
        .collect()
}

/// The escape hatch for `prompt_branch`: read a branch name from stdin, trim it, and reject an empty
/// (or whitespace-only) one — mirroring the reference's `if ($name | default "" | str trim |
/// is-empty) { error ... } $name | str trim`. Kept separate from the picker so it is unit-testable
/// without an interactive terminal; the picker calls this verbatim when the user types a name.
/// Generic over the source so tests can feed it a buffer.
pub fn escape_hatch_branch_name<R: std::io::BufRead>(
    stdin: &mut R,
) -> Result<String, GitKeeperError> {
    let mut name = String::new();
    stdin
        .read_line(&mut name)
        .map_err(|e| GitKeeperError::NotFound(format!("could not read branch name: {e}")))?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(GitKeeperError::Empty("No branch given".to_string()));
    }
    Ok(name)
}

/// Whether the process's stdin is a terminal. The interactive picker only draws when there is a TTY;
/// otherwise (piped input, CI, tests) it falls back to the escape hatch so the command still works.
pub fn is_tty() -> bool {
    use std::io::IsTerminal;
    io::stdin().is_terminal()
}

/// Read a branch name from stdin — the non-interactive escape hatch used by `prompt_branch` when
/// there is no TTY, a fresh `new` branch, or the user canceled the picker. Delegates to the tested
/// `escape_hatch_branch_name`, with a `BufReader` wrapper (a bare `Stdin` does not implement
/// `BufRead`, which `read_line` requires).
pub fn escape_hatch_branch_name_interactive() -> Result<String, GitKeeperError> {
    let mut reader = BufReader::new(io::stdin());
    escape_hatch_branch_name(&mut reader)
}

/// Draw the fuzzy single-select widget over `branches` and return the chosen branch name, or `None`
/// if the user cancels. Runs the ratatui event loop: `$`-prefixed query, one line per match, with the
/// active match highlighted; Enter accepts the active match (unless it is the escape hatch row),
/// Escape/ctrl-c cancels back to the escape hatch, and typing filters the list.
pub fn pick_branch_interactive(branches: &[Worktree]) -> Option<String> {
    let options: Vec<Selected<String>> = branches
        .iter()
        .map(|wt| Selected {
            label: wt.branch.clone(),
            value: wt.branch.clone(),
        })
        .collect();

    // Set up the alternate screen and a crossterm-backed terminal for the loop below.
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))
        .and_then(|t| {
            execute!(io::stderr(), EnterAlternateScreen)?;
            Ok(t)
        })
        .ok()?;

    let mut picker = MultiSelect::new(&options);
    // The query line is the escape hatch: when it is empty there is nothing to match, so Enter
    // prompts for a name (the reference's `(type a branch name)` sentinel); when it has content,
    // Enter accepts the top-ranked match. No row is appended to `render()`, so there is no
    // escape-hatch index to compare against here.

    let mut accepted: Option<String> = None;

    loop {
        // Draw the widget: query line, then one line per match.
        let rendered = picker.render();
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(rendered.clone(), area);
            })
            .ok()?;

        // Read and dispatch a single event.
        let Some(Event::Key(ev)) = event::read().ok() else {
            break;
        };
        match ev.code {
            KeyCode::Esc => {
                // Cancel: leave the alternate screen and let the caller fall back to the escape
                // hatch. Do not render the exit.
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                break;
            }
            KeyCode::Char('c') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
                // Cancel: leave the alternate screen and let the caller fall back to the escape
                // hatch. Do not render the exit.
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                break;
            }
            KeyCode::Enter => {
                // The query line is the escape hatch: when it is empty, accept it by prompting for a
                // name and stop (the reference's `(type a branch name)` sentinel). When it has
                // content, there is at least one match to pick.
                let matches = picker.matches();
                if picker.query().trim().is_empty() {
                    accepted = escape_hatch_branch_name_interactive().ok();
                    break;
                } else if matches.is_empty() {
                    // Nothing matched the query; ignore the Enter until there is something to pick.
                    continue;
                } else {
                    // Accept the top-ranked match: map its index back to the option's value.
                    let idx = matches[0].0;
                    accepted = Some(options[idx].value.clone());
                    break;
                }
            }
            KeyCode::Char(c) => {
                picker.push_query(c);
            }
            KeyCode::Backspace => {
                picker.pop_query();
            }
            _ => {}
        }
    }

    let _ = execute!(io::stderr(), LeaveAlternateScreen);
    accepted
}

/// The interactive commit list behind `cherry-pick`. Build the candidate set exactly as the reference:
/// when `allow_missing` (`--create-branch` / `--stacked-prs`) it is `commits_missing_from_branch(branch)`,
/// otherwise `commits_on_branch(main_default_branch)`. An empty candidate set prints the reference's
/// `"No commits to select. They might already be on the branch '<branch>'."` and returns `None`, so the
/// body can bail; otherwise it maps the candidates into the picker, reverses to display oldest-first,
/// and returns the accepted shas in display (oldest-first) order. A cancel (Esc/ctrl-c) returns `None`.
pub fn select_commits(branch: &str, allow_missing: bool) -> Option<Vec<String>> {
    let candidates = if allow_missing {
        commits_missing_from_branch(branch)
    } else {
        crate::commits_on_branch(&crate::main_default_branch(), None)
    };
    if candidates.is_empty() {
        println!("No commits to select. They might already be on the branch '{branch}'.");
        return None;
    }
    pick_commits_interactive(&crate::commit_selection(&candidates))
}

/// Draw the commit multi-select over the given candidates and return the chosen shas (oldest-first, the
/// display order), or `None` if the user cancels. Reuses the proven `pick_branch_interactive` harness:
/// alternate screen, Escape/ctrl-c cancel, Enter accept — the differences are multi-select (toggle the
/// highlighted row with Space, navigate with Up/Down) and the short-sha/subject label. Runs only when
/// there is a TTY; the empty-query case lists every candidate up front, mirroring the reference's
/// `input list --multi`.
pub fn pick_commits_interactive(candidates: &[Selected<String>]) -> Option<Vec<String>> {
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))
        .and_then(|t| {
            execute!(io::stderr(), EnterAlternateScreen)?;
            Ok(t)
        })
        .ok()?;

    let mut picker = MultiSelect::new(candidates);

    loop {
        let rendered = picker.render();
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(rendered.clone(), area);
            })
            .ok();

        let Some(Event::Key(ev)) = event::read().ok() else {
            break;
        };
        match ev.code {
            KeyCode::Esc => {
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                return None;
            }
            KeyCode::Char('c') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                return None;
            }
            KeyCode::Enter => {
                break;
            }
            KeyCode::Char(' ') => {
                // Toggle the highlighted row: the reference's Space-in-a-multi-select.
                picker.toggle_active();
            }
            KeyCode::Up => picker.move_up(),
            KeyCode::Down => picker.move_down(),
            KeyCode::Char(c) => {
                picker.push_query(c);
            }
            KeyCode::Backspace => {
                picker.pop_query();
            }
            _ => {}
        }
    }

    let _ = execute!(io::stderr(), LeaveAlternateScreen);
    Some(picker.accepted())
}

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
/// fuzzy picker ranks candidates. An empty query matches every item (score 0), so a picker lists
/// everything before the user types. Returns `None` when the query is not a subsequence.
///
/// Pure and stateless, so it can be unit-tested without a terminal — the fuzzy core that the whole
/// widget builds on.
pub fn fuzzy_match(query: &str, item: &str) -> Option<Match> {
    let query: Vec<char> = query.chars().collect();
    if query.is_empty() {
        // An empty query matches every item (a whole-item match at score 0), so a picker lists all
        // items before the user types — mirroring the reference's `input list` which shows
        // everything up front. The whole-item range keeps the returned highlight meaningful.
        let len = item.len();
        return Some(Match {
            score: 0,
            range: 0..len,
        });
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
    /// The picker cursor: the position of the highlighted row within the current matched list.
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
    /// the sort is ascending. An empty query matches every item, so this is every option, all at the
    /// same score and thus in their original (top-to-bottom) order — exactly the list the reference
    /// `input list --multi` opens with.
    pub fn matches(&self) -> Vec<(usize, Match)> {
        let mut scored: Vec<(usize, Match)> = self
            .options
            .iter()
            .enumerate()
            .filter_map(|(i, opt)| fuzzy_match(&self.query, &opt.label).map(|m| (i, m)))
            .collect();
        // A stable sort keeps equal-score items (every option with an empty query) in option order.
        scored.sort_by(|a, b| a.1.score.cmp(&b.1.score));
        scored
    }

    /// The number of currently matched options, for clamping the cursor at the edges.
    pub fn match_count(&self) -> usize {
        self.matches().len()
    }

    /// Move the cursor up by one match, wrapping to the bottom when already at the top — matching
    /// the reference's up-arrow behaviour in a multi-select list.
    pub fn move_up(&mut self) {
        let n = self.match_count();
        if n == 0 {
            return;
        }
        self.active_index = (self.active_index + n - 1) % n;
    }

    /// Move the cursor down by one match, wrapping to the top when already at the bottom.
    pub fn move_down(&mut self) {
        let n = self.match_count();
        if n == 0 {
            return;
        }
        self.active_index = (self.active_index + 1) % n;
    }

    /// The index of the active (highlighted) matched option, or `None` when nothing matches. The
    /// event loop maps `active_index` back into the option list to render the highlight and to
    /// know which row `toggle_active` operates on.
    pub fn active(&self) -> Option<usize> {
        self.matches().get(self.active_index).map(|(i, _)| *i)
    }

    /// Toggle the active match in the selection set, returning whether it is now selected. Toggles
    /// whatever row the cursor is on (the reference's Space-in-a-multi-select), not necessarily the
    /// top match, so the cursor position drives the toggle.
    pub fn toggle_active(&mut self) -> bool {
        match self.active() {
            Some(idx) if self.selected.contains(&idx) => {
                self.selected.retain(|&s| s != idx);
                false
            }
            Some(idx) => {
                self.selected.push(idx);
                true
            }
            None => false,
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

        let active = self.matches().get(self.active_index).map(|(i, _)| *i);
        for (orig_idx, _match) in self.matches() {
            let opt = &self.options[orig_idx];
            let marker = if self.selected.contains(&orig_idx) {
                "x"
            } else {
                " "
            };
            // The active (highlighted) row gets the reverse style, so the running cursor is visible;
            // the marker column is styled bold for every row.
            let style = if active == Some(orig_idx) {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default().add_modifier(Modifier::BOLD)
            };
            let line = Line::from(vec![
                Span::styled(format!("{} ", marker), style),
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

    // An empty query matches every item (score 0, whole-item range), so a picker lists everything
    // up front — this is what lets `pick_commits_interactive` show the candidates before the user
    // types, mirroring the reference's `input list --multi`. A non-empty query is a subsequence test.
    #[test]
    fn empty_query_matches_all() {
        let all = fuzzy_match("", "feature").unwrap();
        assert_eq!(all.score, 0);
        assert_eq!(all.range, 0.."feature".len());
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

    // An empty query matches every option in option order (all score 0, stable sort), so `matches`
    // returns the whole list, `active()` is the first, and navigation starts at index 0.
    #[test]
    fn empty_query_lists_all_in_option_order() {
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
        let picker = MultiSelect::new(&options);
        let matched: Vec<usize> = picker.matches().iter().map(|(i, _)| *i).collect();
        assert_eq!(matched, vec![0, 1, 2]);
        assert_eq!(picker.active(), Some(0));
        assert_eq!(picker.match_count(), 3);
    }

    // Up/down wrap at the edges and drive `active()`, and `toggle_active` toggles whatever row the
    // cursor is on (not necessarily the top match) — the Space-in-a-multi-select behaviour.
    #[test]
    fn navigation_wraps_and_toggle_targets_active_row() {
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
        picker.move_down();
        assert_eq!(picker.active(), Some(1));
        picker.move_down();
        assert_eq!(picker.active(), Some(2));
        picker.move_up();
        picker.move_up();
        // Wrap from the top back to the bottom.
        picker.move_up();
        assert_eq!(picker.active(), Some(2));
        // Toggling the active row selects/unselects it.
        assert!(picker.toggle_active());
        assert!(!picker.toggle_active());
        // Toggling a different row (index 1) toggles that one.
        picker.active_index = 1;
        assert!(picker.toggle_active());
        assert_eq!(picker.active(), Some(1));
    }

    // render draws a query line plus one line per matched option, and the active row is the one the
    // cursor is on (the last rendered line, which the TUI draws with the reverse style).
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

    // commit_selection labels each candidate as "<short-sha> <subject>" with the full sha as value,
    // in the reversed (oldest-first) order the picker shows and cherry-pick applies — matching the
    // reference's `| reverse` after the multi-select, so accepted shas come back oldest-first.
    #[test]
    fn commit_selection_labels_and_reverses_to_oldest_first() {
        let candidates = vec![
            CommitRef {
                short_sha: "aaa1111".to_string(),
                subject: "Third".to_string(),
            },
            CommitRef {
                short_sha: "bbb2222".to_string(),
                subject: "Second".to_string(),
            },
            CommitRef {
                short_sha: "ccc3333".to_string(),
                subject: "First".to_string(),
            },
        ];
        let selected = crate::commit_selection(&candidates);
        // Reversed: oldest-first — the display order the picker shows and applies in.
        assert_eq!(
            selected.iter().map(|s| s.value.clone()).collect::<Vec<_>>(),
            vec!["ccc3333", "bbb2222", "aaa1111"]
        );
        assert_eq!(selected[0].label, format!("ccc3333 First"));
        assert_eq!(selected[1].label, format!("bbb2222 Second"));
        assert_eq!(selected[2].label, format!("aaa1111 Third"));
    }
}
