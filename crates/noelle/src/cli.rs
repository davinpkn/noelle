//! Command-line surface.

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "noelle",
    version,
    about = "A fast, ARM-ready, in-memory SQL Server-compatible database for tests",
    long_about = None
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Listen for TDS clients.
    Serve(ServeArgs),
    /// Run an external acceptance profile, then exit.
    Acceptance(AcceptanceArgs),
    /// Print build and protocol information, then exit.
    Doctor,
}

#[derive(Debug, Args)]
pub(crate) struct AcceptanceArgs {
    /// Profile directory containing `manifest.json` and its schema.
    #[arg(long)]
    pub profile: PathBuf,
}

#[derive(Debug, Args)]
pub(crate) struct ServeArgs {
    /// Address to bind.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: IpAddr,

    /// TCP port to bind.
    #[arg(long, default_value_t = 1433)]
    pub port: u16,

    /// Database every new session starts in when the login requests none.
    #[arg(long, default_value = "demo")]
    pub database: String,

    /// T-SQL schema script executed once at startup.
    #[arg(long)]
    pub schema: Option<PathBuf>,

    /// Keep loading after an unsupported schema object (external reference schemas).
    #[arg(long)]
    pub schema_lenient: bool,

    /// tracing filter, e.g. `info,noelle_tds=trace`.
    #[arg(long)]
    pub log: Option<String>,
}

impl ServeArgs {
    #[must_use]
    pub(crate) fn into_config(self) -> noelle::server::ServerConfig {
        noelle::server::ServerConfig {
            host: self.host,
            port: self.port,
            default_database: self.database,
            schema: self.schema,
            schema_lenient: self.schema_lenient,
        }
    }
}
