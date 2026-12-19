//! Messages are plain; colour marks the elements worth picking out: branch
//! names cyan, commit hashes yellow, remote names magenta. Status notes keep
//! their state colours (dirty red, out-of-sync yellow, in-sync green).
//! Styles are written only when the target terminal supports colors and the
//! user has not disabled them — `NO_COLOR`, `CLICOLOR=0`, `TERM=dumb`, or a
//! non-TTY stream — while `CLICOLOR_FORCE` forces them on. Messages written
//! to stderr use the `_stderr` helpers, which check the stderr terminal
//! instead of stdout's.

use console::Style;

/// A branch name.
pub fn branch(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().cyan().apply_to(text.as_ref().to_string())
}

/// A branch name in a line written to stderr, e.g. an error about it.
pub fn branch_stderr(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new()
        .cyan()
        .for_stderr()
        .apply_to(text.as_ref().to_string())
}

/// A commit hash, as in `git log`.
pub fn commit(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().yellow().apply_to(text.as_ref().to_string())
}

/// A commit hash in a line written to stderr.
pub fn commit_stderr(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new()
        .yellow()
        .for_stderr()
        .apply_to(text.as_ref().to_string())
}

/// A remote name.
pub fn remote(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().magenta().apply_to(text.as_ref().to_string())
}

/// The stack ID prefix in a section header like `==== a1 · name ====`.
pub fn dim(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().dim().apply_to(text.as_ref().to_string())
}

/// The `dirty` status note.
pub fn red(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().red().apply_to(text.as_ref().to_string())
}

/// The ahead/behind status notes.
pub fn yellow(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().yellow().apply_to(text.as_ref().to_string())
}

/// The `pushed` status note.
pub fn green(text: impl AsRef<str>) -> console::StyledObject<String> {
    Style::new().green().apply_to(text.as_ref().to_string())
}
