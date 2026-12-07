//! The `cachedaddy` command line.

mod meta;
mod process;
mod reload;
mod startup;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use cachedaddy::banner;
use cachedaddy::config::{self, Loaded, LogFormat};
use cachedaddy::registry::Registry;
use cachedaddy_core::log_level::LogLevel;
use clap::{Parser, Subcommand};

use process::serve;

#[derive(Debug, Parser)]
// `version`: `--version` (and `-V`) print the banner, as the `version` subcommand does; a release
// build's version is its tag's (RELEASING.md).
#[command(
    name = "cachedaddy",
    version,
    about = "An all-in-one, modular download cache"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Load the configuration and serve until SIGTERM or SIGINT.
    Serve {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
        /// The log format, overriding `log.format`.
        #[arg(long, value_enum)]
        log_format: Option<LogFormat>,
        /// The log level, overriding `log.level` (also on a reload): `debug`, `info`, `warning`
        /// (or `warn`), `error`, `trace`, or `tracing` filter directives.
        #[arg(long, value_parser = log_level_arg)]
        log_level: Option<String>,
        /// Take over from the process serving with this configuration's `[handover] socket`:
        /// it drains once this one is ready (Linux).
        #[arg(long)]
        handover: bool,
    },
    /// Validate the configuration and print it resolved: defaults filled in, environment
    /// overrides applied, secrets redacted.
    CheckConfig {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
    },
    /// Print the version.
    Version,
    /// Hash a client password for a `static` auth principal's `password_hash`: reads one line
    /// from standard input (the password, without its newline) and prints an Argon2id PHC string.
    #[cfg(feature = "auth-static")]
    HashPassword,
    /// Make a client token for a `static` auth principal: prints a random token on the first
    /// line, for the client, and its SHA-256 on the second, for `token_sha256`.
    #[cfg(feature = "auth-static")]
    NewToken,
    /// Move the metadata store through the portable dump (offline: stop the server first).
    Meta {
        #[command(subcommand)]
        command: MetaCommand,
    },
}

#[derive(Debug, Subcommand)]
enum MetaCommand {
    /// Write the metadata store named by `[metadata]` as a dump. Never overwrites a file.
    Export {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
        /// The dump to write; `-` or absent is standard output. A file is created mode 0600.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Read a dump into a new metadata store at the path `[metadata]` names. Never overwrites a
    /// store.
    Import {
        /// The configuration file.
        #[arg(long)]
        config: PathBuf,
        /// The dump to read; `-` is standard input.
        #[arg(long)]
        input: PathBuf,
    },
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Serve {
            config,
            log_format,
            log_level,
            handover,
        } => serve(&config, log_format, log_level, handover),
        Command::CheckConfig { config } => check_config(&config),
        Command::Meta { command } => meta_command(command),
        Command::Version => {
            println!("{}", banner());
            ExitCode::SUCCESS
        }
        #[cfg(feature = "auth-static")]
        Command::HashPassword => hash_password(),
        #[cfg(feature = "auth-static")]
        Command::NewToken => match cachedaddy_auth_static::new_token() {
            Ok((token, digest)) => {
                println!("{token}\n{digest}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("cannot make a token: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

/// `hash-password`: one line from standard input, hashed.
#[cfg(feature = "auth-static")]
fn hash_password() -> ExitCode {
    let mut line = String::new();
    if let Err(error) = std::io::stdin().read_line(&mut line) {
        eprintln!("cannot read the password: {error}");
        return ExitCode::FAILURE;
    }
    let password = line.strip_suffix('\n').map_or(line.as_str(), |rest| {
        rest.strip_suffix('\r').unwrap_or(rest)
    });
    if password.is_empty() {
        eprintln!(
            "no password: write it on standard input, e.g. `cachedaddy hash-password < file`"
        );
        return ExitCode::FAILURE;
    }
    match cachedaddy_auth_static::hash_password(password) {
        Ok(hash) => {
            println!("{hash}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot hash the password: {error}");
            ExitCode::FAILURE
        }
    }
}

fn meta_command(command: MetaCommand) -> ExitCode {
    let (config, import, target) = match command {
        MetaCommand::Export { config, output } => {
            (config, false, meta::Target::from_arg(output.as_deref()))
        }
        MetaCommand::Import { config, input } => {
            (config, true, meta::Target::from_arg(Some(&input)))
        }
    };
    let loaded = match load(&config, &Registry::compiled_in()) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    // As written, with its secrets: `config.metadata` has them redacted.
    let section = &loaded.plugins.metadata_section;
    let (done, result) = if import {
        ("imported", meta::import_from(section, &target))
    } else {
        ("exported", meta::export_to(section, &target))
    };
    match result {
        Ok(counts) => {
            // Standard error: an export's standard output is the dump.
            eprintln!(
                "{done} {} blobs, {} entries, {} state documents and {} stats rows",
                counts.blobs, counts.entries, counts.state, counts.stats
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "cannot {}: {error}",
                if import { "import" } else { "export" }
            );
            ExitCode::FAILURE
        }
    }
}

fn load(path: &Path, registry: &Registry) -> Result<Loaded, config::LoadError> {
    config::load(path, std::env::vars_os(), registry)
}

fn check_config(path: &Path) -> ExitCode {
    let loaded = match load(path, &Registry::compiled_in()) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    // Standard error, so standard output stays the configuration.
    for warning in &loaded.warnings {
        eprintln!("warning: {warning}");
    }
    match config::render(&loaded.config) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot print the configuration: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `serve --log-level`: a level, checked as `[log] level` is.
fn log_level_arg(level: &str) -> Result<String, String> {
    cachedaddy_core::log_level::filter(level).map(|_| level.to_owned())
}

/// The log level the process runs at, and `serve --log-level`, which wins over `[log] level`
/// whenever it is read; and the count of lines stdout's writer dropped, for JSON lines.
struct Logs {
    level: Arc<LogLevel>,
    cli: Option<String>,
    dropped: Option<cachedaddy::logging::Dropped>,
}

impl Logs {
    /// The level to log at when the configuration says `configured`.
    fn wanted<'a>(&'a self, configured: &'a str) -> &'a str {
        self.cli.as_deref().unwrap_or(configured)
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::{Cli, Command, Logs, banner};

    #[test]
    fn version_flag_prints_the_banner() {
        for flag in ["--version", "-V"] {
            let shown = Cli::try_parse_from(["cachedaddy", flag]).unwrap_err();
            assert_eq!(shown.kind(), clap::error::ErrorKind::DisplayVersion);
            assert_eq!(shown.to_string(), format!("{}\n", banner()));
        }
    }

    #[test]
    fn serve_log_level_overrides_the_configured_one_and_is_checked() {
        let parsed = Cli::try_parse_from([
            "cachedaddy",
            "serve",
            "--config",
            "c.toml",
            "--log-level",
            "warning",
        ])
        .unwrap();
        let Command::Serve { log_level, .. } = parsed.command else {
            panic!("not serve");
        };
        assert_eq!(log_level.as_deref(), Some("warning"));
        let logs = Logs {
            level: cachedaddy_core::log_level::LogLevel::new("warning", Box::new(|_| Ok(()))),
            cli: log_level,
            dropped: None,
        };
        // On every reload too.
        assert_eq!(logs.wanted("debug"), "warning");
        let unset = Logs { cli: None, ..logs };
        assert_eq!(unset.wanted("debug"), "debug");
        let error = Cli::try_parse_from([
            "cachedaddy",
            "serve",
            "--config",
            "c.toml",
            "--log-level",
            "loud",
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("not a level"), "{error}");
    }
}
