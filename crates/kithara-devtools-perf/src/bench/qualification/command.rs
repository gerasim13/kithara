use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use kithara_devtools_context::Ctx;

use super::{decision, execute, model::Plan};

#[derive(Debug, Args)]
pub(crate) struct QualificationArgs {
    #[command(subcommand)]
    command: QualificationCommand,
}

#[derive(Debug, Subcommand)]
enum QualificationCommand {
    /// Measure independent System processes before freezing candidate decisions.
    Pilot {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        observer: PathBuf,
    },
    /// Build both declared artifacts and execute the frozen pair order once.
    Run {
        #[arg(long)]
        plan: PathBuf,
        /// A new evidence directory; an existing path is rejected.
        #[arg(long)]
        data_dir: PathBuf,
        /// The existing xtask executable providing measure-child.
        #[arg(long)]
        observer: PathBuf,
    },
    /// Verify retained evidence and print decisions without re-running failures.
    Report {
        #[arg(long)]
        data_dir: PathBuf,
    },
}

pub(crate) fn run(args: &QualificationArgs, ctx: &Ctx) -> Result<()> {
    match &args.command {
        QualificationCommand::Run {
            plan,
            data_dir,
            observer,
        } => {
            let raw = fs::read(ctx.root.join(plan)).context("read frozen allocator plan")?;
            let plan: Plan = serde_json::from_slice(&raw).context("parse allocator plan")?;
            plan.validate()?;
            execute::run(
                ctx,
                &plan,
                &raw,
                &ctx.root.join(data_dir),
                &ctx.root.join(observer),
                execute::Mode::Paired,
            )
        }
        QualificationCommand::Pilot {
            plan,
            data_dir,
            observer,
        } => {
            let raw = fs::read(ctx.root.join(plan)).context("read frozen System pilot plan")?;
            let plan: Plan = serde_json::from_slice(&raw).context("parse System pilot plan")?;
            plan.validate_pilot()?;
            execute::run(
                ctx,
                &plan,
                &raw,
                &ctx.root.join(data_dir),
                &ctx.root.join(observer),
                execute::Mode::SystemPilot,
            )
        }
        QualificationCommand::Report { data_dir } => {
            let decision = decision::read(&ctx.root.join(data_dir))?;
            println!("{}", serde_json::to_string_pretty(&decision)?);
            Ok(())
        }
    }
}
