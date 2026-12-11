use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use better_code_review::{default_scorer, diff, render, source};
use clap::{Parser, ValueEnum};

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Markdown,
    Json,
}

/// Score the risk of a diff, file by file and hunk by hunk.
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Read the unified diff from stdin (default when stdin is piped and no --range is given).
    #[arg(long, conflicts_with = "range")]
    stdin: bool,

    /// Run `git diff <RANGE>`, for example `main..HEAD`.
    #[arg(long)]
    range: Option<String>,

    /// Repository root. Enables fan-in and CODEOWNERS detectors.
    /// Defaults to the current directory when --range is given.
    #[arg(long)]
    repo: Option<PathBuf>,

    /// Output format.
    #[arg(long, value_enum, default_value = "markdown")]
    format: Format,

    /// Base URL for file links in Markdown, for example `https://github.com/o/r/blob/<sha>`.
    #[arg(long)]
    link_base: Option<String>,

    /// Coverage report (LCOV, Go coverprofile or Cobertura XML). Repeat for more reports.
    #[arg(long, value_name = "PATH")]
    coverage: Vec<PathBuf>,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(out) => match std::io::stdout().write_all(out.as_bytes()) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
            _ => ExitCode::SUCCESS,
        },
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<String, Box<dyn std::error::Error>> {
    let repo = args
        .repo
        .or_else(|| args.range.as_ref().map(|_| PathBuf::from(".")));
    let input = match &args.range {
        Some(range) if !args.stdin => source::from_git(range, repo.as_deref())?,
        _ if args.stdin || !std::io::stdin().is_terminal() => source::from_stdin()?,
        _ => return Err("no input: pipe a diff to stdin or pass --range".into()),
    };
    let files = diff::parse(&input)?;
    let report = default_scorer(repo.as_deref(), &args.coverage)?.score(&files);
    Ok(match args.format {
        Format::Markdown => render::markdown::render(&report, args.link_base.as_deref()),
        Format::Json => render::json::render(&report) + "\n",
    })
}
