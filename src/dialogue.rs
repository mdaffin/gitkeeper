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

use crate::GitKeeperError;
use crate::git::{CommitRef, Worktree, git_cherry, git_out};
use crate::multi_select::Selected;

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
    use crate::multi_select::{MultiSelect, Selected};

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
    use crate::multi_select::MultiSelect;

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
