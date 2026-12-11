//! Diff input: stdin or `git diff`.

use std::io::{self, Read};
use std::path::Path;
use std::process::Command;

/// Read the whole diff from stdin.
pub fn from_stdin() -> io::Result<String> {
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    Ok(buf)
}

/// Run `git diff <range>` in `repo` (or the current directory).
///
/// The range must not look like an option, and Git option parsing ends
/// before it, so user input cannot add Git options. External diff and
/// textconv drivers are disabled.
pub fn from_git(range: &str, repo: Option<&Path>) -> io::Result<String> {
    validate_range(range)?;
    let mut cmd = Command::new("git");
    if let Some(repo) = repo {
        cmd.arg("-C").arg(repo);
    }
    let output = cmd
        .args([
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--end-of-options",
            range,
            "--",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git diff {range} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn validate_range(range: &str) -> io::Result<()> {
    let bad = range.is_empty()
        || range.starts_with('-')
        || range.chars().any(|c| c.is_whitespace() || c.is_control());
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid range `{range}`: expected a revision range such as main..HEAD"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_option_like_and_empty_ranges() {
        for bad in ["", "--stat", "-p", "--output=/tmp/x", "a b", "a\nb"] {
            let e = validate_range(bad).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
    }

    #[test]
    fn accepts_revision_ranges() {
        for ok in ["main..HEAD", "HEAD~1", "a...b", "origin/main..feature/x"] {
            assert!(validate_range(ok).is_ok(), "{ok}");
        }
    }
}
