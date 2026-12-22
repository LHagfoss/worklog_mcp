use super::*;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::io::{self, IsTerminal, Write};

#[derive(Parser)]
#[command(
    name = "worklog",
    version,
    about = "Track Solidtime hours and check activity in Europe/Oslo",
    after_help = "Pipes use JSON automatically. Writes preview until --confirm.\nExamples:\n  worklog day --date 2026-12-21\n  worklog week\n  worklog create --date 2026-12-21 --start 08:00 --end 11:30 --description Review"
)]
struct Cli {
    /// Print JSON even in a terminal
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch Paral skillz development and list skill changes since the last agent review
    Sync {
        /// Local skillz checkout (defaults to ~/code/paral/skillz)
        #[arg(long)]
        repo: Option<std::path::PathBuf>,
    },
    /// Check identity and organization
    Whoami,
    /// List projects
    Projects,
    /// List clients
    Clients,
    /// List tasks, optionally by project
    Tasks(ListTasksParams),
    /// List organization tags
    Tags(ListTagsParams),
    /// Show one day, defaulting to today
    Day(DateParams),
    /// Show entries over an inclusive date range
    Range(RangeParams),
    /// Summarize a Monday–Sunday week
    Week(DateParams),
    /// Show the current timer
    Timer,
    /// Start a timer
    Start {
        #[command(flatten)]
        args: StartTimerParams,
        #[arg(long, help = "Apply this change")]
        confirm: bool,
    },
    /// Stop the current timer
    Stop {
        #[arg(long, help = "Apply this change")]
        confirm: bool,
    },
    /// Log a completed block
    Create {
        #[command(flatten)]
        args: CreateEntryParams,
        #[arg(long, help = "Apply this change")]
        confirm: bool,
    },
    /// Change selected fields of an existing entry
    Update {
        #[command(flatten)]
        args: UpdateEntryParams,
        #[arg(long, help = "Apply this change")]
        confirm: bool,
    },
    /// Validate a day against Solidtime and preview its changes
    Batch {
        /// JSON file with date, entries, update and delete
        file: std::path::PathBuf,
        /// Apply after reviewing the preview
        #[arg(long)]
        confirm: bool,
        /// Permit reviewed, non-duplicate overlaps when applying
        #[arg(long)]
        allow_overlap: bool,
    },
    /// List GitLab activity
    Gitlab(GitlabParams),
    /// List Multica issues
    Multica(MulticaParams),
    /// Compare GitLab activity with logged time
    Gaps(GitlabParams),
    /// Group activity by project
    Suggest(GitlabParams),
}

impl Command {
    fn preview(&self) -> Result<Option<Value>> {
        let (action, fields) = match self {
            Self::Start {
                args,
                confirm: false,
            } => ("start", json!(args)),
            Self::Stop { confirm: false } => ("stop", json!({})),
            Self::Create {
                args,
                confirm: false,
            } => {
                let start = t::local_to_utc(&args.date, &args.start)?;
                let end = t::local_to_utc(&args.date, &args.end)?;
                ensure!(end > start, "end must be after start (same-day block)");
                ("create", json!(args))
            }
            Self::Update {
                args,
                confirm: false,
            } => {
                update_body(args).map_err(|e| anyhow::anyhow!("{}", e.message))?;
                ("update", json!(args))
            }
            _ => return Ok(None),
        };
        Ok(Some(
            json!({"preview":action,"fields":fields,"hint":"Run again with --confirm to apply"}),
        ))
    }

    async fn execute(self, api: WorklogMcp) -> Result<Value> {
        let empty = Parameters(EmptyParams {});
        let result = match self {
            Self::Sync { .. } => unreachable!("sync runs without credentials"),
            Self::Whoami => api.solidtime_whoami(empty).await,
            Self::Projects => api.solidtime_list_projects(empty).await,
            Self::Clients => api.solidtime_list_clients(empty).await,
            Self::Tasks(p) => api.solidtime_list_tasks(Parameters(p)).await,
            Self::Tags(p) => api.solidtime_list_tags(Parameters(p)).await,
            Self::Day(p) => api.solidtime_list_entries(Parameters(p)).await,
            Self::Range(p) => api.solidtime_list_entries_range(Parameters(p)).await,
            Self::Week(p) => api.solidtime_week_summary(Parameters(p)).await,
            Self::Timer => api.solidtime_get_active_timer(empty).await,
            Self::Start { args, .. } => api.solidtime_start_timer(Parameters(args)).await,
            Self::Stop { .. } => api.solidtime_stop_timer(empty).await,
            Self::Create { args, .. } => api.solidtime_create_entry(Parameters(args)).await,
            Self::Update { args, .. } => api.solidtime_update_entry(Parameters(args)).await,
            Self::Batch {
                file,
                confirm,
                allow_overlap,
            } => {
                return batch::run(&api.client, &file, confirm, allow_overlap).await;
            }
            Self::Gitlab(p) => api.activity_gitlab(Parameters(p)).await,
            Self::Multica(p) => api.activity_multica(Parameters(p)).await,
            Self::Gaps(p) => api.worklog_check_gaps(Parameters(p)).await,
            Self::Suggest(p) => api.worklog_suggest_entries(Parameters(p)).await,
        }
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
        let content = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .context("missing worklog result")?;
        Ok(serde_json::from_str(&content.text)?)
    }
}

fn show(out: &mut impl Write, v: &Value) -> io::Result<()> {
    let field = |row: &Value, k: &str| row[k].as_str().unwrap_or("-").to_owned();
    if let Some(entries) = v["entries"].as_array() {
        for row in entries {
            writeln!(
                out,
                "{}  {}–{}  {:>5} h  {}  {}",
                field(row, "date"),
                field(row, "start_local"),
                field(row, "end_local"),
                row["hours"],
                field(row, "project"),
                field(row, "description")
            )?;
        }
        return writeln!(out, "Total {} h", v["total_hours"]);
    }
    if let Some(days) = v["by_day"].as_array() {
        for row in days {
            writeln!(out, "{}  {} h", field(row, "date"), row["hours"])?;
        }
        for row in v["by_project"].as_array().into_iter().flatten() {
            writeln!(out, "{}  {} h", field(row, "project"), row["hours"])?;
        }
        return writeln!(out, "Total {} h", v["total_hours"]);
    }
    for key in ["projects", "tasks", "tags", "clients"] {
        if let Some(rows) = v[key].as_array() {
            for row in rows {
                writeln!(out, "{}  {}", field(row, "id"), field(row, "name"))?;
            }
            if v.pointer("/pagination/links/next")
                .is_some_and(Value::is_string)
            {
                writeln!(out, "More available with --page")?;
            }
            return Ok(());
        }
    }
    writeln!(out, "{v:#}")
}

// Fetch only. The agent advances refs/worklog/reviewed after comparing the actual changes.
fn sync(repo: Option<&std::path::Path>) -> Result<Value> {
    let repo = match repo {
        Some(path) => path.to_owned(),
        None => std::path::PathBuf::from(std::env::var_os("HOME").context("HOME not set")?)
            .join("code/paral/skillz"),
    };
    let git = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("git")
            .current_dir(&repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()
            .with_context(|| format!("cannot run git in {}", repo.display()))?;
        ensure!(
            out.status.success(),
            "git {} failed in {}",
            args.join(" "),
            repo.display()
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_string())
    };
    git(&["fetch", "--no-tags", "origin", "development"])?;
    let latest = git(&["rev-parse", "FETCH_HEAD"])?;
    let reviewed = git(&["rev-parse", "--verify", "refs/worklog/reviewed"]).ok();
    let changed = if let Some(base) = &reviewed {
        git(&["diff", "--name-status", base, &latest, "--", "skills/"])?
    } else {
        git(&["ls-tree", "-r", "--name-only", &latest, "--", "skills/"])?
    };
    Ok(
        json!({"repo":repo,"reviewed":reviewed,"latest":latest,"changes":changed.lines().collect::<Vec<_>>() }),
    )
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let value = if let Command::Sync { repo } = &cli.command {
        sync(repo.as_deref())?
    } else if let Some(preview) = cli.command.preview()? {
        preview
    } else {
        if let Some(path) = std::env::var_os("WORKLOG_ENV_FILE") {
            dotenvy::from_path(path).context("cannot load WORKLOG_ENV_FILE")?;
        } else if let Some(home) = std::env::var_os("HOME") {
            let path = std::path::PathBuf::from(home).join(".config/worklog/.env");
            if path.exists() {
                dotenvy::from_path(path).context("cannot load worklog configuration")?;
            }
        }
        cli.command
            .execute(WorklogMcp::new(Solidtime::from_env()?))
            .await?
    };
    let mut out = io::stdout().lock();
    if cli.json || !out.is_terminal() {
        writeln!(out, "{value}")?;
    } else {
        show(&mut out, &value)?;
    }
    Ok(())
}
