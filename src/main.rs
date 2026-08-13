use clap::Parser;

fn main() -> std::process::ExitCode {
    match testsweeper::run(testsweeper::cli::Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::ExitCode::from(error.exit_code())
        }
    }
}
