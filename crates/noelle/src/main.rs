//! `noelle` — an in-memory SQL Server that speaks TDS 7.4.

#![forbid(unsafe_code)]

mod cli;

use anyhow::Context;
use clap::Parser;
use noelle::server;

use crate::cli::{Cli, Command};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Serve(args) => {
            init_tracing(args.log.as_deref());
            let certificate = server::self_signed_certificate()?;
            server::run(args.into_config(), certificate)
                .await
                .context("server exited with an error")?;
        }
        Command::Acceptance(args) => match noelle::acceptance::run(&args.profile) {
            Ok(report) => {
                println!(
                    "OK checks={} sequence={:?}",
                    report.checks_run, report.sequence_values
                );
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(error.exit_code());
            }
        },
        Command::Doctor => {
            init_tracing(Some("info"));
            doctor()?;
        }
    }

    Ok(())
}

fn init_tracing(filter: Option<&str>) {
    // An explicit filter wins; otherwise honor RUST_LOG so a test harness can
    // quiet the per-statement debug log.
    let from_env = std::env::var("RUST_LOG").ok();
    let filter = filter
        .map(str::to_owned)
        .or(from_env)
        .filter(|filter| !filter.trim().is_empty())
        .unwrap_or_else(|| "info,noelle=debug".to_owned());
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true);
    let _ = subscriber.try_init();
}

fn doctor() -> anyhow::Result<()> {
    println!("noelle {}", env!("CARGO_PKG_VERSION"));
    println!("TDS version: 7.4 (SQL Server 2022)");
    println!("SQL Server version string: 16.0.1000.6");

    let certificate = server::self_signed_certificate()?;
    println!(
        "TLS: self-signed certificate generated ({} bytes)",
        certificate.0.len()
    );

    let engine = noelle_engine::Engine::new();
    let catalog = engine.catalog();
    println!(
        "Catalog: {} databases ({})",
        catalog.databases().count(),
        catalog
            .databases()
            .map(|database| database.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    if catalog.database("demo").is_none() {
        println!(
            "Hint: the demo schema is not loaded yet; run with a generated schema once \
             `noelle schema import` exists (docs/ROADMAP.md)."
        );
    }

    Ok(())
}
