pub mod artifact;
pub mod cli;
pub mod error;
pub mod model;
pub mod optimize;
pub mod process;
pub mod report;
pub mod rust;
pub mod store;
pub mod workflow;

pub use error::AppError;

use cli::{Cli, Command};
use process::SystemRunner;
use rust::{DoctorOptions, doctor};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use store::Store;
use workflow::{
    AnalyzeRequest, AnalyzeWorkflow, NewTestInclusion, RunPortfolioRequest, default_collector,
    run_portfolio,
};

pub fn run(cli: Cli) -> Result<(), AppError> {
    run_with_signal_handler(cli, install_ctrl_c_handler)
}

fn run_with_signal_handler(
    cli: Cli,
    install_signal_handler: impl FnOnce(Arc<AtomicBool>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    match cli.command {
        Command::Doctor { branch, mutants } => {
            let report = doctor(&SystemRunner, DoctorOptions { branch, mutants })?;
            println!("{}", report.render());
            Ok(())
        }
        Command::Analyze {
            manifest_path,
            branch,
            refresh,
            include,
            exclude,
            cargo_args,
        } => {
            let cancelled = Arc::new(AtomicBool::new(false));
            install_signal_handler(cancelled.clone())?;
            run_analyze(
                manifest_path,
                branch,
                refresh,
                include,
                exclude,
                cargo_args,
                cancelled,
            )
        }
        Command::Mutate {
            campaign,
            mutants_budget,
            include_mandatory,
            refresh,
        } => {
            let request = workflow::MutateRequest::from_cli(
                campaign.map(testsweeper_campaign_id),
                mutants_budget,
                include_mandatory,
                refresh,
            )?;
            let mut store = Store::open(request.work_dir.join("cache.sqlite"))
                .map_err(workflow::WorkflowError::from)?;
            let summary = workflow::run_mutate(&SystemRunner, &mut store, request)?;
            println!(
                "mutate: {} mutants generated, {} tested, {} dropped by budget, {} unviable",
                summary.mutants_generated,
                summary.mutants_tested,
                summary.mutants_dropped_by_budget,
                summary.mutants_unviable
            );
            if summary.pairs_not_discovered > 0 {
                eprintln!(
                    "warning: {} (mutant, test) pairs were skipped because their tests were not \
                     in this run's discovery catalog; their quality scores are incomplete",
                    summary.pairs_not_discovered
                );
            }
            // A single non-compiling mutant is an ordinary, expected outcome
            // of mutating arbitrary code. Every attempted mutant failing to
            // build is a different signal: a systemic problem (a cargo
            // argument `cargo build` doesn't accept, even though `cargo
            // nextest run` does -- these run through different commands)
            // that would otherwise look identical to ordinary unviable
            // mutants, silently persisting an empty mutation summary with
            // nothing to diagnose it by.
            if summary.mutants_tested == 0
                && summary.mutants_unviable > 0
                && let Some(stderr) = &summary.first_build_failure_stderr
            {
                eprintln!(
                    "warning: every attempted mutant ({}) failed to build; this usually \
                     means a systemic problem rather than {} individually bad mutations \
                     (e.g. a cargo argument that `cargo build` rejects). First build \
                     failure:\n{stderr}",
                    summary.mutants_unviable, summary.mutants_unviable
                );
            }
            Ok(())
        }
        Command::Report { campaign } => {
            let cwd = std::env::current_dir()?;
            let work_dir = workflow::workspace_work_dir(&cwd)?;
            let store = Store::open(work_dir.join("cache.sqlite"))
                .map_err(workflow::WorkflowError::from)?;
            let campaign = campaign.map(testsweeper_campaign_id);
            let rendered = workflow::report(&store, campaign)?;
            print!("{}", rendered.terminal_text);
            Ok(())
        }
        Command::Run {
            portfolio,
            allow_stale,
            known_only,
        } => {
            let request = RunPortfolioRequest::from_cli(portfolio, allow_stale, known_only)?;
            let result = run_portfolio(&SystemRunner, request);
            match &result {
                Ok(r) => eprintln!("{}", new_test_inclusion_message(r.new_test_inclusion)),
                Err(workflow::WorkflowError::PortfolioRunFailed {
                    new_test_inclusion, ..
                }) => {
                    eprintln!("{}", new_test_inclusion_message(*new_test_inclusion));
                }
                Err(_) => {}
            }
            result.map(|_| ()).map_err(Into::into)
        }
    }
}

fn new_test_inclusion_message(inclusion: NewTestInclusion) -> &'static str {
    match inclusion {
        NewTestInclusion::Active => "run: including tests new since last analyze",
        NewTestInclusion::ManifestPredatesFeature => {
            "run: manifest predates new-test inclusion; re-run analyze to enable"
        }
        NewTestInclusion::Disabled => "run: new-test inclusion disabled (--known-only)",
        NewTestInclusion::FiltersetOverride => {
            "run: new-test inclusion disabled (manifest pins an explicit filterset)"
        }
    }
}

fn install_ctrl_c_handler(cancelled: Arc<AtomicBool>) -> Result<(), AppError> {
    ctrlc::set_handler(move || {
        cancelled.store(true, Ordering::SeqCst);
    })?;
    Ok(())
}

fn run_analyze(
    manifest_path: std::path::PathBuf,
    branch: bool,
    refresh: bool,
    include: Vec<String>,
    exclude: Vec<String>,
    cargo_args: Vec<String>,
    cancelled: Arc<AtomicBool>,
) -> Result<(), AppError> {
    let request = AnalyzeRequest::from_cli(
        manifest_path,
        branch,
        refresh,
        include,
        exclude,
        cargo_args,
        cancelled,
    )?;
    let store_path = request.work_dir.join("cache.sqlite");
    let mut store = Store::open(store_path).map_err(workflow::WorkflowError::from)?;
    let runner = SystemRunner;
    let collector = default_collector(&runner);
    let mut workflow = AnalyzeWorkflow::new(&runner, &mut store, &collector);
    let artifact = workflow.run(request)?;
    print!(
        "{}",
        report::render_terminal(&artifact, false).map_err(workflow::WorkflowError::from)?
    );
    Ok(())
}

fn testsweeper_campaign_id(id: String) -> model::CampaignId {
    model::CampaignId(id)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn analyze_installs_ctrl_c_handler_for_shared_cancel_token() {
        let installed_token = Arc::new(Mutex::new(None));
        let seen = installed_token.clone();

        let result = run_with_signal_handler(
            Cli {
                command: Command::Analyze {
                    manifest_path: "/".into(),
                    branch: false,
                    refresh: false,
                    include: Vec::new(),
                    exclude: Vec::new(),
                    cargo_args: Vec::new(),
                },
            },
            |cancelled| {
                cancelled.store(true, Ordering::SeqCst);
                *seen.lock().unwrap() = Some(cancelled);
                Ok(())
            },
        );

        assert!(result.is_err());
        assert!(
            installed_token
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .load(Ordering::SeqCst)
        );
    }

    #[test]
    fn new_test_inclusion_message_active() {
        assert_eq!(
            new_test_inclusion_message(NewTestInclusion::Active),
            "run: including tests new since last analyze"
        );
    }

    #[test]
    fn new_test_inclusion_message_manifest_predates_feature() {
        assert_eq!(
            new_test_inclusion_message(NewTestInclusion::ManifestPredatesFeature),
            "run: manifest predates new-test inclusion; re-run analyze to enable"
        );
    }

    #[test]
    fn new_test_inclusion_message_disabled() {
        assert_eq!(
            new_test_inclusion_message(NewTestInclusion::Disabled),
            "run: new-test inclusion disabled (--known-only)"
        );
    }

    #[test]
    fn new_test_inclusion_message_filterset_override() {
        assert_eq!(
            new_test_inclusion_message(NewTestInclusion::FiltersetOverride),
            "run: new-test inclusion disabled (manifest pins an explicit filterset)"
        );
    }
}
