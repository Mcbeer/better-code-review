use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use better_code_review::decision::{self, CiStatus, Policy};
use better_code_review::llm::{
    self,
    config::{LlmConfig, LlmOptions, Secret},
};
use better_code_review::{default_scorer, diff, render, source};
use clap::{Parser, ValueEnum};

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Markdown,
    Json,
    /// Dry-run review decision as JSON. No LLM calls, no API writes.
    Decision,
}

#[derive(Clone, Copy, ValueEnum)]
enum Ci {
    Passed,
    Failed,
    Pending,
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

    /// Known CI result for `--format decision`. Absent means unknown.
    #[arg(long, value_enum)]
    ci: Option<Ci>,

    /// Minimum changed-line coverage percent for `--format decision` [default: 80].
    #[arg(long, value_name = "PCT", value_parser = clap::value_parser!(u64).range(1..=100))]
    min_coverage: Option<u64>,

    /// Repository-relative file or directory that always holds `--format decision`. Repeat for more.
    #[arg(long, value_name = "PATH", value_parser = repo_relative)]
    protected_path: Vec<String>,

    /// Coverage report (LCOV, Go coverprofile or Cobertura XML). Repeat for more reports.
    #[arg(long, value_name = "PATH")]
    coverage: Vec<PathBuf>,

    /// Opt-in LLM summary: openai, openai-responses, anthropic or gemini [env: BCR_LLM_PROVIDER].
    #[arg(long, value_name = "PROVIDER")]
    llm_provider: Option<String>,

    /// LLM model name [env: BCR_LLM_MODEL].
    #[arg(long, value_name = "MODEL")]
    llm_model: Option<String>,

    /// Base URL of the LLM API or a custom gateway [env: BCR_LLM_ENDPOINT].
    #[arg(long, value_name = "URL")]
    llm_endpoint: Option<String>,

    /// LLM API key [env: BCR_LLM_API_KEY, then OPENAI_API_KEY, ANTHROPIC_API_KEY or GEMINI_API_KEY].
    #[arg(long, value_name = "KEY")]
    llm_api_key: Option<String>,

    /// How to send the key: auto, bearer, x-api-key or goog-api-key [env: BCR_LLM_AUTH].
    #[arg(long, value_name = "MODE")]
    llm_auth: Option<String>,

    /// Extra LLM request header `Name: Value`. Repeat for more headers.
    #[arg(long, value_name = "HEADER")]
    llm_header: Vec<String>,

    /// Allow an http:// LLM endpoint on a non-loopback host.
    #[arg(long)]
    llm_allow_insecure_http: bool,
}

impl Args {
    /// LLM settings. Moves the key and headers out of the arguments into secrets.
    fn llm_options(&mut self) -> LlmOptions {
        LlmOptions {
            provider: self.llm_provider.take(),
            model: self.llm_model.take(),
            endpoint: self.llm_endpoint.take(),
            api_key: self.llm_api_key.take().map(Secret::new),
            auth: self.llm_auth.take(),
            headers: self.llm_header.drain(..).map(Secret::new).collect(),
            allow_insecure_http: self.llm_allow_insecure_http,
        }
    }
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

/// A clean repository-relative path: no leading `/`, no `.` or `..` parts.
fn repo_relative(s: &str) -> Result<String, String> {
    let p = s.strip_prefix("./").unwrap_or(s).trim_end_matches('/');
    if p.is_empty() || s.starts_with('/') || p.split('/').any(|c| matches!(c, "" | "." | "..")) {
        return Err("need a repository-relative path such as `src/auth`".into());
    }
    Ok(p.to_string())
}

fn run(mut args: Args) -> Result<String, Box<dyn std::error::Error>> {
    let is_decision = matches!(args.format, Format::Decision);
    if args.ci.is_some() && !is_decision {
        return Err("--ci needs --format decision".into());
    }
    if (args.min_coverage.is_some() || !args.protected_path.is_empty()) && !is_decision {
        return Err("--min-coverage and --protected-path need --format decision".into());
    }
    // Check the LLM settings before any work, so a bad flag fails fast.
    // The decision makes no LLM calls, so it ignores them.
    let llm = if is_decision {
        None
    } else {
        LlmConfig::from_options(args.llm_options(), |k| std::env::var(k).ok())?
    };
    let repo = args
        .repo
        .or_else(|| args.range.as_ref().map(|_| PathBuf::from(".")));
    let input = match &args.range {
        Some(range) if !args.stdin => source::from_git(range, repo.as_deref())?,
        _ if args.stdin || !std::io::stdin().is_terminal() => source::from_stdin()?,
        _ => return Err("no input: pipe a diff to stdin or pass --range".into()),
    };
    let files = diff::parse(&input)?;
    let mut report = default_scorer(repo.as_deref(), &args.coverage)?.score(&files);
    if let Some(config) = &llm {
        // The summary is optional: an LLM failure is a warning, not an error.
        match llm::summarize(&report, config, repo.as_deref()) {
            Ok(summary) => report.llm_summary = Some(summary),
            Err(e) => eprintln!("warning: LLM summary skipped: {e}"),
        }
    }
    Ok(match args.format {
        Format::Markdown => render::markdown::render(&report, args.link_base.as_deref()),
        Format::Json => render::json::render(&report) + "\n",
        Format::Decision => {
            let ci = args.ci.map(|c| match c {
                Ci::Passed => CiStatus::Passed,
                Ci::Failed => CiStatus::Failed,
                Ci::Pending => CiStatus::Pending,
            });
            let policy = Policy {
                min_coverage: args.min_coverage.unwrap_or(Policy::default().min_coverage),
                protected: args.protected_path,
            };
            serde_json::to_string_pretty(&decision::decide_with(&report, ci, &policy))? + "\n"
        }
    })
}
