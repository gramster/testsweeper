use std::fmt::Write;

use crate::artifact::{
    AnalysisArtifactV1, ArtifactEnvelope, CampaignStatusV1, DiagnosticV1, ParetoPointV1,
    PortfolioNameV1, PortfolioV1, SignalFamilyV1, TestObservationV1,
};
use crate::report::{RenderError, Renderer};

#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalRenderer {
    pub color: bool,
}

impl Renderer for TerminalRenderer {
    fn render(&self, artifact: &ArtifactEnvelope) -> Result<String, RenderError> {
        render_terminal(artifact, self.color)
    }
}

pub fn render_terminal(artifact: &ArtifactEnvelope, color: bool) -> Result<String, RenderError> {
    let mut output = String::new();
    write_status(&mut output, artifact, color)?;
    write_exact_summary(&mut output, &artifact.analysis, color)?;
    write_portfolio_table(&mut output, &artifact.analysis)?;
    write_mutation_summary(&mut output, &artifact.analysis)?;
    write_pareto(&mut output, &artifact.analysis.pareto)?;
    write_warnings(&mut output, &artifact.analysis.diagnostics)?;
    write_recommendation_note(&mut output)?;
    write_paths(&mut output)?;
    Ok(output)
}

fn write_status(
    output: &mut String,
    artifact: &ArtifactEnvelope,
    color: bool,
) -> Result<(), RenderError> {
    let status = match artifact.analysis.campaign.status {
        CampaignStatusV1::Complete => "COMPLETE",
        CampaignStatusV1::Incomplete => "INCOMPLETE",
        CampaignStatusV1::InProgress => "IN PROGRESS",
    };
    let status = if color {
        match artifact.analysis.campaign.status {
            CampaignStatusV1::Complete => format!("\u{1b}[32m{status}\u{1b}[0m"),
            CampaignStatusV1::Incomplete => format!("\u{1b}[33m{status}\u{1b}[0m"),
            CampaignStatusV1::InProgress => format!("\u{1b}[36m{status}\u{1b}[0m"),
        }
    } else {
        status.to_owned()
    };

    writeln!(output, "testsweeper report — {status}")?;
    writeln!(output, "Campaign: {}", artifact.analysis.campaign.id)?;
    writeln!(
        output,
        "Fingerprint: {}",
        artifact.analysis.campaign.fingerprint
    )?;
    writeln!(output)?;
    Ok(())
}

fn write_exact_summary(
    output: &mut String,
    analysis: &AnalysisArtifactV1,
    color: bool,
) -> Result<(), RenderError> {
    let full_wall_time_ms = full_wall_time_ms(analysis);
    let exact = analysis
        .portfolios
        .iter()
        .find(|portfolio| portfolio.name == PortfolioNameV1::Exact);
    let exact_verified = analysis.campaign.status == CampaignStatusV1::Complete
        && exact.map(|portfolio| portfolio.verified).unwrap_or(false)
        && analysis
            .validation
            .as_ref()
            .map(|validation| validation.verified)
            .unwrap_or(false);

    if let Some(exact) = exact {
        let label = if exact_verified {
            "Exact (verified)"
        } else {
            "Exact (unverified)"
        };
        let label = if color && exact_verified {
            format!("\u{1b}[1m{label}\u{1b}[0m")
        } else {
            label.to_owned()
        };
        writeln!(
            output,
            "{label}: {} / {} tests, {} vs {} full observed wall time",
            exact.selected.len(),
            analysis.tests.len(),
            format_ms(exact_wall_time_ms(analysis, exact)),
            format_ms(full_wall_time_ms),
        )?;
        writeln!(
            output,
            "Summed work: {} selected vs {} full baseline",
            format_ms(exact.estimated_work_ms),
            format_ms(full_work_ms(analysis)),
        )?;
        write_family_percentages(output, exact)?;
    } else {
        writeln!(
            output,
            "Exact portfolio unavailable: {} tests observed, {} full observed wall time",
            analysis.tests.len(),
            format_ms(full_wall_time_ms)
        )?;
    }
    writeln!(output)?;
    Ok(())
}

fn write_portfolio_table(
    output: &mut String,
    analysis: &AnalysisArtifactV1,
) -> Result<(), RenderError> {
    writeln!(output, "Portfolios:")?;
    writeln!(output, "  Portfolio  Tests  Work    Coverage")?;
    for name in [
        PortfolioNameV1::Exact,
        PortfolioNameV1::P99,
        PortfolioNameV1::P95,
        PortfolioNameV1::P90,
    ] {
        if let Some(portfolio) = analysis
            .portfolios
            .iter()
            .find(|portfolio| portfolio.name == name)
        {
            writeln!(
                output,
                "  {:<9} {:>5}  {:>7}  {}",
                portfolio_name_label(name),
                portfolio.selected.len(),
                format_ms(portfolio.estimated_work_ms),
                family_percentages(portfolio).join(", ")
            )?;
        }
    }
    writeln!(output)?;
    Ok(())
}

/// Renders per-test mutation kill rates and the campaign-level `mutate`
/// counters. A no-op -- appends nothing at all -- for any campaign that has
/// never run `mutate`, which is every campaign that predates this feature:
/// `analysis.mutation_summary` is only ever `Some` once a `mutate` run has
/// persisted it.
fn write_mutation_summary(
    output: &mut String,
    analysis: &AnalysisArtifactV1,
) -> Result<(), RenderError> {
    let Some(summary) = &analysis.mutation_summary else {
        return Ok(());
    };

    let mut scored: Vec<&TestObservationV1> = analysis
        .tests
        .iter()
        .filter(|test| test.mutation_quality.is_some())
        .collect();
    scored.sort_by(|left, right| left.key.cmp(&right.key));

    if !scored.is_empty() {
        writeln!(output, "Mutation quality:")?;
        for test in scored {
            writeln!(
                output,
                "  {}::{}: {:.2}% mutation kill rate",
                test.key.binary_id,
                test.key.name,
                test.mutation_quality.unwrap_or(0.0) * 100.0,
            )?;
        }
        writeln!(output)?;
    }

    writeln!(
        output,
        "Mutation testing: {} mutants generated, {} tested, {} dropped by budget",
        summary.generated, summary.tested, summary.dropped_by_budget,
    )?;
    writeln!(output)?;
    Ok(())
}

fn write_pareto(output: &mut String, pareto: &[ParetoPointV1]) -> Result<(), RenderError> {
    if pareto.is_empty() {
        return Ok(());
    }

    writeln!(output, "Pareto frontier:")?;
    for point in pareto {
        writeln!(
            output,
            "  {:>5} tests  {:>7}  {}",
            point.selected.len(),
            format_ms(point.estimated_work_ms),
            pareto_family_percentages(point).join(", ")
        )?;
    }
    writeln!(output)?;
    Ok(())
}

fn write_warnings(output: &mut String, diagnostics: &[DiagnosticV1]) -> Result<(), RenderError> {
    if diagnostics.is_empty() {
        return Ok(());
    }

    writeln!(output, "Warnings:")?;
    for diagnostic in diagnostics {
        writeln!(
            output,
            "  [{}] {}{}",
            diagnostic.code,
            diagnostic.summary,
            if diagnostic.truncated {
                " (truncated)"
            } else {
                ""
            }
        )?;
    }
    writeln!(output)?;
    Ok(())
}

fn write_recommendation_note(output: &mut String) -> Result<(), RenderError> {
    writeln!(
        output,
        "Recommendations are evidence-bound campaign candidates, not test deletion instructions."
    )?;
    writeln!(output)?;
    Ok(())
}

fn write_paths(output: &mut String) -> Result<(), RenderError> {
    writeln!(output, "Reports:")?;
    writeln!(output, "  artifact: target/testsweeper/artifact.json")?;
    writeln!(
        output,
        "  terminal: target/testsweeper/terminal-summary.txt"
    )?;
    writeln!(output, "  portfolios: target/testsweeper/portfolio-*.json")?;
    Ok(())
}

fn write_family_percentages(
    output: &mut String,
    portfolio: &PortfolioV1,
) -> Result<(), RenderError> {
    for percentage in family_percentages(portfolio) {
        writeln!(output, "{percentage}")?;
    }
    Ok(())
}

fn family_percentages(portfolio: &PortfolioV1) -> Vec<String> {
    portfolio
        .observable
        .iter()
        .map(|(family, observable)| {
            let covered = portfolio.covered.get(family).copied().unwrap_or(0);
            format!(
                "{:.2}% {}",
                percent(covered, *observable),
                signal_family_label(*family)
            )
        })
        .collect()
}

fn pareto_family_percentages(point: &ParetoPointV1) -> Vec<String> {
    point
        .observable
        .iter()
        .map(|(family, observable)| {
            let covered = point.covered.get(family).copied().unwrap_or(0);
            format!(
                "{:.2}% {}",
                percent(covered, *observable),
                signal_family_label(*family)
            )
        })
        .collect()
}

fn percent(covered: u64, observable: u64) -> f64 {
    if observable == 0 {
        0.0
    } else {
        (covered as f64 / observable as f64) * 100.0
    }
}

fn full_wall_time_ms(analysis: &AnalysisArtifactV1) -> u64 {
    analysis
        .baseline_wall_time_ms
        .unwrap_or_else(|| full_work_ms(analysis))
}

fn full_work_ms(analysis: &AnalysisArtifactV1) -> u64 {
    analysis.tests.iter().map(|test| test.duration_ms).sum()
}

fn exact_wall_time_ms(analysis: &AnalysisArtifactV1, exact: &PortfolioV1) -> u64 {
    analysis
        .validation
        .as_ref()
        .filter(|validation| validation.verified)
        .map(|validation| validation.observed_wall_time_ms)
        .unwrap_or(exact.estimated_work_ms)
}

fn format_ms(ms: u64) -> String {
    if ms >= 1_000 {
        format!("{:.2}s", ms as f64 / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

fn portfolio_name_label(name: PortfolioNameV1) -> &'static str {
    match name {
        PortfolioNameV1::Exact => "Exact",
        PortfolioNameV1::P99 => "P99",
        PortfolioNameV1::P95 => "P95",
        PortfolioNameV1::P90 => "P90",
    }
}

fn signal_family_label(family: SignalFamilyV1) -> &'static str {
    match family {
        SignalFamilyV1::Regions => "regions",
        SignalFamilyV1::Branches => "branches",
    }
}
