use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "testsweeper",
    version,
    about = "Optimize test portfolios from measured evidence"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Doctor {
        #[arg(long)]
        branch: bool,
        #[arg(long)]
        mutants: bool,
    },
    Analyze {
        #[arg(long, default_value = "Cargo.toml")]
        manifest_path: PathBuf,
        #[arg(long)]
        branch: bool,
        #[arg(long)]
        refresh: bool,
        #[arg(long = "include")]
        include: Vec<String>,
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        #[arg(last = true)]
        cargo_args: Vec<String>,
    },
    Mutate {
        #[arg(long)]
        campaign: Option<String>,
        #[arg(long, default_value_t = 300)]
        mutants_budget: usize,
        #[arg(long)]
        include_mandatory: bool,
        #[arg(long)]
        refresh: bool,
    },
    Report {
        #[arg(long)]
        campaign: Option<String>,
    },
    Run {
        portfolio: String,
        #[arg(long)]
        allow_stale: bool,
        #[arg(long)]
        known_only: bool,
    },
}
