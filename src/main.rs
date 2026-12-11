use std::process::ExitCode;

use dendrophylax::{cli, config::Config, daemon, probe, staticserver};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    if matches!(command, Some("version" | "--version")) {
        println!("dendrophylax {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("dendrophylax: {error}");
            return ExitCode::FAILURE;
        }
    };
    match command {
        None | Some("serve") => {
            tracing_subscriber::fmt().with_ansi(false).with_target(false).init();
            let result = Config::from_env()
                .map_err(Into::into)
                .and_then(|config| runtime.block_on(daemon::run(config)));
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    tracing::error!(%error, "dendrophylax stopped");
                    ExitCode::FAILURE
                }
            }
        }
        Some("serve-static") => {
            tracing_subscriber::fmt().with_ansi(false).with_target(false).init();
            match runtime.block_on(staticserver::run()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("dendrophylax serve-static: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("probe") => ExitCode::from(runtime.block_on(probe::run(&args[1..])) as u8),
        Some(_) => match runtime.block_on(cli::run(&args)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("dendrophylax: {error}");
                ExitCode::FAILURE
            }
        },
    }
}
