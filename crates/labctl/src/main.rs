//! Entry point for the `labctl` binary; parses arguments and delegates to [`labctl::cli::run`].

use clap::Parser;
use labctl::cli::{Cli, run};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = run(cli, &mut std::io::stdout(), &mut std::io::stderr()).await;
    std::process::exit(code);
}
