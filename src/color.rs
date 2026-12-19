//! Styles are written only when the target terminal supports colors and the
//! user has not disabled them — `NO_COLOR`, `CLICOLOR=0`, `TERM=dumb`, or a
//! non-TTY stream — while `CLICOLOR_FORCE` forces them on. Messages written
//! to stderr use the `_stderr` helper, which checks the stderr terminal
//! instead of stdout's.

use console::Style;

/// The branch name in a section header like `==== main ====`.
pub fn bold(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().bold().apply_to(text.as_ref().to_string())
}

/// The stack ID prefix in a section header like `==== S1.1 · name ====`.
pub fn dim(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().dim().apply_to(text.as_ref().to_string())
}

/// The branch name at the start of a per-branch error line written to stderr.
pub fn bold_stderr(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new()
        .bold()
        .for_stderr()
        .apply_to(text.as_ref().to_string())
}

/// Dirty branches.
pub fn red(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().red().apply_to(text.as_ref().to_string())
}

/// Commit hashes, as in `git log`, and branches out of sync with their remote.
pub fn yellow(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().yellow().apply_to(text.as_ref().to_string())
}

/// Branches in sync with their remote, and confirmations of completed actions.
pub fn green(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().green().apply_to(text.as_ref().to_string())
}

/// Informational notes, like "already up to date".
pub fn cyan(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().cyan().apply_to(text.as_ref().to_string())
}
