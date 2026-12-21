use agenttrace_archiver::Archiver;
use agenttrace_core::Verdict;
use agenttrace_pg::{Queue, connect, migrate};
use agenttrace_verifier::{Scope, verify};
use agenttrace_worm::S3;
use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use std::{env, path::PathBuf, process::ExitCode};
use uuid::Uuid;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Migrate,
    Archiver {
        #[command(subcommand)]
        command: Worker,
    },
    Verify(Target),
    Export {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        output: PathBuf,
    },
}
#[derive(Subcommand)]
enum Worker {
    Run {
        #[arg(long)]
        retain_days: i64,
        #[arg(long)]
        alert_seconds: i64,
        #[arg(long, default_value = "COMPLIANCE")]
        mode: String,
    },
}
#[derive(Args)]
#[group(multiple = false)]
struct Target {
    #[arg(long)]
    root: Option<Uuid>,
    #[arg(long)]
    conversation: Option<Uuid>,
    #[arg(long)]
    run: Option<Uuid>,
}
impl Target {
    fn scope(&self) -> Scope {
        self.root
            .map(Scope::Root)
            .or_else(|| self.conversation.map(Scope::Conversation))
            .or_else(|| self.run.map(Scope::Run))
            .unwrap_or(Scope::Global)
    }
}
#[tokio::main]
async fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let pool = connect(&env::var("DATABASE_URL").context("DATABASE_URL required")?).await?;
    if matches!(cli.command, Command::Migrate) {
        migrate(&pool).await?;
        return Ok(ExitCode::SUCCESS);
    }
    let store = S3::new(env::var("AGENTTRACE_BUCKET").context("AGENTTRACE_BUCKET required")?).await;
    match &cli.command {
        Command::Archiver {
            command:
                Worker::Run {
                    retain_days,
                    mode,
                    alert_seconds,
                },
        } => {
            Archiver {
                queue: Queue {
                    pool,
                    worker: Uuid::new_v4().to_string(),
                },
                store: &store,
                retain_days: *retain_days,
                mode: mode.clone(),
            }
            .run(*alert_seconds)
            .await?;
        }
        Command::Export { target, .. } | Command::Verify(target) => {
            let audit = verify(&pool, &store, target.scope()).await?;
            println!("{}", serde_json::to_string_pretty(&audit.report)?);
            if let Command::Export { output, .. } = &cli.command {
                audit.export(output)?;
            }
            return Ok(ExitCode::from(match audit.report.verdict {
                Verdict::Verified => 0,
                Verdict::Unverifiable => 2,
                Verdict::Mismatch => 3,
            }));
        }
        Command::Migrate => unreachable!(),
    }
    Ok(ExitCode::SUCCESS)
}
