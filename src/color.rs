//! Terminal colors for gitkeeper's console output.
//!
//! Styles are applied with [`console::Style`], so a style is written only when
//! the terminal it targets supports colors and the user has not disabled them
//! — `NO_COLOR` set, `CLICOLOR=0`, `TERM=dumb`, or the stream is not a TTY —
//! while `CLICOLOR_FORCE` forces them on. The helpers here centralize the
//! scheme, one per role:
//!
//! - branch names in section headers, and the branch a per-branch error line
//!   is about: bold,
//! - stack IDs in section headers: dim, as a structural rail that should not
//!   compete with the bold branch name,
//! - dirty branches: red,
//! - commit hashes and branches out of sync with their remote (ahead, behind,
//!   not pushed): yellow, as in `git log`,
//! - branches in sync with their remote: green,
//! - informational notes: cyan.
//!
//! Messages written to stderr use the `_stderr` helper, which checks the
//! stderr terminal instead of stdout's.

use console::Style;

/// Bold — the branch name in a section header like `==== main ====`.
pub fn bold(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().bold().apply_to(text.as_ref().to_string())
}

/// Dim — the stack ID prefix in a section header like `==== S1.1 · name ====`.
pub fn dim(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().dim().apply_to(text.as_ref().to_string())
}

/// Bold — the branch name at the start of a per-branch error line written to
/// stderr, so the branch that failed stands out in the message.
pub fn bold_stderr(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new()
        .bold()
        .for_stderr()
        .apply_to(text.as_ref().to_string())
}

/// Red — dirty branches.
pub fn red(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().red().apply_to(text.as_ref().to_string())
}

/// Yellow — commit hashes, as in `git log`, and branches out of sync with
/// their remote: ahead, behind, not pushed.
pub fn yellow(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().yellow().apply_to(text.as_ref().to_string())
}

/// Green — branches in sync with their remote, and confirmations of completed actions.
pub fn green(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().green().apply_to(text.as_ref().to_string())
}

/// Cyan — informational notes, like "already up to date".
pub fn cyan(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().cyan().apply_to(text.as_ref().to_string())
}
