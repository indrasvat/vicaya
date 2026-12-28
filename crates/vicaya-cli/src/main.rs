//! vicaya-cli: Command-line interface for vicaya.

mod ipc_client;
mod metrics;
mod upgrade;

use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use std::path::{Path, PathBuf};
use tracing::info;
use vicaya_core::ipc::{Request, Response};
use vicaya_core::{Config, Result};
use vicaya_scanner::{IndexSnapshot, Scanner};

use crate::ipc_client::IpcClient;

#[derive(Debug, Parser)]
#[command(name = "vicaya")]
#[command(about = "विचय — blazing-fast filesystem search for macOS", long_about = None)]
#[command(disable_version_flag = true)]
struct Cli {
    /// Show version information and exit
    #[arg(short = 'V', long = "version", action = ArgAction::SetTrue)]
    version: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Internal helper used for non-blocking update checks
    #[command(name = "__refresh-update-cache", hide = true)]
    RefreshUpdateCache,

    /// Initialize configuration (creates config file if it doesn't exist)
    Init {
        /// Force overwrite existing config
        #[arg(short, long)]
        force: bool,
    },

    /// Search for files
    Search {
        /// Search query
        query: String,

        /// Maximum number of results
        #[arg(short, long, default_value = "20")]
        limit: usize,

        /// Output format (table, json, plain)
        #[arg(short, long, default_value = "table")]
        format: String,

        /// Restrict results to this directory subtree
        #[arg(long, value_name = "DIR")]
        scope: Option<PathBuf>,
    },

    /// Search file contents in a scope
    Grep {
        /// Literal content query
        query: String,

        /// Maximum number of matches
        #[arg(short, long, default_value = "20")]
        limit: usize,

        /// Output format (table, json, plain)
        #[arg(short, long, default_value = "table")]
        format: String,

        /// Restrict content search to this directory or file
        #[arg(long, value_name = "PATH")]
        scope: Option<PathBuf>,

        /// Content search engine
        #[arg(long, value_enum)]
        engine: Option<ContentEngineCli>,

        /// Permit recursive grep when ripgrep/git-grep are unavailable
        #[arg(long)]
        allow_slow_fallback: bool,
    },

    /// Rebuild the index
    Rebuild {
        /// Dry run (don't actually write)
        #[arg(long)]
        dry_run: bool,
    },

    /// Show index status
    Status {
        /// Output format (pretty, json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },

    /// Show runtime metrics (process, vmmap, index)
    Metrics(metrics::MetricsArgs),

    /// Inspect or clear Smriti usage memory
    Smriti {
        #[command(subcommand)]
        action: SmritiActionCli,
    },

    /// Upgrade vicaya to the latest GitHub release
    Upgrade(upgrade::UpgradeArgs),

    /// Alias for `upgrade`
    Update(upgrade::UpgradeArgs),

    /// Manage the daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Start the daemon
    Start,
    /// Stop the daemon
    Stop,
    /// Check daemon status
    Status,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ContentEngineCli {
    Auto,
    Ripgrep,
    GitGrep,
    Grep,
}

impl From<ContentEngineCli> for vicaya_core::content_search::ContentSearchEngineChoice {
    fn from(value: ContentEngineCli) -> Self {
        match value {
            ContentEngineCli::Auto => Self::Auto,
            ContentEngineCli::Ripgrep => Self::Ripgrep,
            ContentEngineCli::GitGrep => Self::GitGrep,
            ContentEngineCli::Grep => Self::Grep,
        }
    }
}

#[derive(Debug, Subcommand)]
enum SmritiActionCli {
    /// List learned recent/frequent paths
    List {
        /// Optional query filter
        query: Option<String>,

        /// Maximum number of entries
        #[arg(short, long, default_value = "20")]
        limit: usize,

        /// Output format (table, json, plain)
        #[arg(short, long, default_value = "table")]
        format: String,

        /// Restrict entries to this directory subtree
        #[arg(long, value_name = "DIR")]
        scope: Option<PathBuf>,
    },
    /// Forget one path from Smriti
    Forget {
        /// Path to forget
        path: PathBuf,
    },
    /// Clear all Smriti usage memory
    Clear {
        /// Confirm clearing without prompting
        #[arg(long)]
        yes: bool,
    },
}

fn main() -> Result<()> {
    vicaya_core::logging::init();

    let cli = Cli::parse();

    if cli.version {
        println!(
            "{}",
            vicaya_core::build_info::BUILD_INFO.version_line("vicaya")
        );
        upgrade::print_cached_notice();
        upgrade::spawn_background_refresh();
        return Ok(());
    }

    match cli.command {
        Some(Commands::RefreshUpdateCache) => {
            upgrade::refresh_cache_silently();
        }
        Some(Commands::Init { force }) => {
            init_config(force)?;
        }
        Some(Commands::Search {
            query,
            limit,
            format,
            scope,
        }) => {
            search(&query, limit, &format, scope.as_deref())?;
        }
        Some(Commands::Grep {
            query,
            limit,
            format,
            scope,
            engine,
            allow_slow_fallback,
        }) => {
            grep(
                &query,
                limit,
                &format,
                scope.as_deref(),
                engine,
                allow_slow_fallback,
            )?;
        }
        Some(Commands::Rebuild { dry_run }) => {
            rebuild(dry_run)?;
        }
        Some(Commands::Status { format }) => {
            status(&format)?;
        }
        Some(Commands::Metrics(args)) => {
            metrics::run(args)?;
        }
        Some(Commands::Smriti { action }) => {
            smriti_command(action)?;
        }
        Some(Commands::Upgrade(args)) | Some(Commands::Update(args)) => {
            if let Err(err) = upgrade::run(args) {
                upgrade::print_error(&err);
                std::process::exit(1);
            }
        }
        Some(Commands::Daemon { action }) => {
            daemon_command(action)?;
        }
        None => {
            println!(
                "{}",
                vicaya_core::build_info::BUILD_INFO.version_line("vicaya")
            );
            println!("Use --help for usage information");
        }
    }

    Ok(())
}

fn grep(
    query: &str,
    limit: usize,
    format: &str,
    scope: Option<&Path>,
    engine: Option<ContentEngineCli>,
    allow_slow_fallback: bool,
) -> Result<()> {
    let config = load_config()?;
    if !config.content_search_enabled() {
        return Err(vicaya_core::Error::Other(
            "content search is disabled by config or VICAYA_NO_CONTENT_SEARCH".into(),
        ));
    }

    let scope = scope
        .map(resolve_content_scope)
        .transpose()?
        .unwrap_or(std::env::current_dir()?);
    let engine = engine
        .map(Into::into)
        .map(Ok)
        .unwrap_or_else(|| config.content_search_engine())?;

    let mut options = vicaya_core::content_search::ContentSearchOptions::new(query, scope, limit);
    options.engine = engine;
    options.allow_slow_fallback =
        allow_slow_fallback || config.content_search_allow_slow_fallback();
    options.rg_path = config.content_search.rg_path.clone();

    let report = vicaya_core::content_search::search(&options)?;

    match format {
        "json" => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        "plain" => {
            for hit in &report.hits {
                let column = hit
                    .column
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{}:{}:{}:{}",
                    hit.path.display(),
                    hit.line_number,
                    column,
                    hit.line
                );
            }
        }
        _ => {
            println!("Engine: {}", report.engine.label());
            println!("{:<6} {:<10} {:<8} MATCH", "RANK", "LINE", "COL");
            for (i, hit) in report.hits.iter().enumerate() {
                let column = hit
                    .column
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{:<6} {:<10} {:<8} {}:{} {}",
                    i + 1,
                    hit.line_number,
                    column,
                    hit.path.display(),
                    hit.line_number,
                    hit.line.trim()
                );
            }
        }
    }

    Ok(())
}

fn resolve_content_scope(path: &Path) -> Result<PathBuf> {
    let normalized = vicaya_core::paths::resolve_user_path(path)?;
    let metadata = std::fs::metadata(&normalized).map_err(|err| {
        vicaya_core::Error::Other(format!(
            "Failed to resolve content search scope '{}': {}",
            path.display(),
            err
        ))
    })?;

    if !metadata.is_dir() && !metadata.is_file() {
        return Err(vicaya_core::Error::Other(format!(
            "Content search scope '{}' is not a file or directory",
            path.display()
        )));
    }

    Ok(normalized)
}

fn build_search_request(query: &str, limit: usize, scope: Option<&Path>) -> Result<Request> {
    let boost_scope = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    let filter_scope = scope
        .map(vicaya_core::paths::resolve_scope_dir)
        .transpose()?
        .map(|p| p.to_string_lossy().to_string());
    let boost_scope = if filter_scope.is_some() {
        filter_scope.clone()
    } else {
        boost_scope
    };

    Ok(Request::Search {
        query: query.to_string(),
        limit,
        scope: boost_scope,
        filter_scope,
        recent_if_empty: false,
    })
}

fn search(query: &str, limit: usize, format: &str, scope: Option<&Path>) -> Result<()> {
    ensure_daemon_ready(format == "json", true)?;

    let request = build_search_request(query, limit, scope)?;

    let response = IpcClient::connect()?.request(&request)?;

    match response {
        Response::SearchResults { results } => {
            match format {
                "json" => {
                    println!("{}", serde_json::to_string_pretty(&results).unwrap());
                }
                "plain" => {
                    for result in results {
                        println!("{}", result.path);
                    }
                }
                _ => {
                    // Table format
                    println!("{:<6} {:<6} {:<20} PATH", "RANK", "SCORE", "MODIFIED");
                    for (i, result) in results.iter().enumerate() {
                        let mtime = chrono::DateTime::from_timestamp(result.mtime, 0)
                            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_default();
                        println!(
                            "{:<6} {:<6.2} {:<20} {}",
                            i + 1,
                            result.score,
                            mtime,
                            result.path
                        );
                    }
                }
            }
            Ok(())
        }
        Response::Error { message } => {
            eprintln!("Error: {}", message);
            Ok(())
        }
        _ => {
            eprintln!("Unexpected response from daemon");
            Ok(())
        }
    }
}

fn rebuild(dry_run: bool) -> Result<()> {
    // If daemon is running, rebuild via IPC so the in-memory snapshot is updated too.
    if vicaya_core::daemon::status()?.is_some() {
        if let Ok(mut client) = IpcClient::connect() {
            let request = Request::Rebuild { dry_run };
            let response = client.request(&request)?;

            match response {
                Response::RebuildComplete { files_indexed } => {
                    if dry_run {
                        println!("Dry run: would index {} files", files_indexed);
                    } else {
                        println!("Index rebuilt: {} files", files_indexed);
                    }
                    return Ok(());
                }
                Response::Error { message } => {
                    eprintln!("Error: {}", message);
                    return Ok(());
                }
                _ => {
                    eprintln!("Unexpected response from daemon");
                    return Ok(());
                }
            }
        }
        return Err(vicaya_core::Error::Ipc(
            "Daemon stopped before the rebuild request. Retry the rebuild.".into(),
        ));
    }

    let _owner = if dry_run {
        None
    } else {
        Some(vicaya_core::daemon::try_claim_index()?.ok_or_else(|| {
            vicaya_core::Error::Config(
                "Index already owned by another process. Retry the rebuild.".into(),
            )
        })?)
    };
    let config = load_config()?;
    config.ensure_index_dir()?;
    let _snapshot_owner = if dry_run {
        None
    } else {
        let owner = vicaya_core::daemon::claim_snapshot_directory(&config.index_path)?;
        IndexSnapshot::remove_abandoned_temps(&config.index_path)?;
        Some(owner)
    };

    info!("Starting index rebuild...");

    let scanner = Scanner::new(config.clone());
    let snapshot = scanner.scan()?;

    if !dry_run {
        let index_file = config.index_path.join("index.bin");
        snapshot.save(&index_file)?;
        println!("Index rebuilt: {} files", snapshot.file_table.len());
    } else {
        println!("Dry run: would index {} files", snapshot.file_table.len());
    }

    Ok(())
}

fn status(format: &str) -> Result<()> {
    use owo_colors::OwoColorize;

    let mut client = IpcClient::connect()?;
    let request = Request::Status;
    let response = client.request(&request)?;

    match response {
        Response::Status {
            pid,
            build,
            indexed_files,
            trigram_count,
            arena_size,
            index_allocated_bytes,
            state_allocated_bytes,
            last_updated,
            reconciling,
            initializing,
            startup_notice,
        } => {
            if format == "json" {
                // JSON output
                let json = serde_json::json!({
                    "daemon": {
                        "running": true,
                        "pid": pid,
                        "build": {
                            "version": build.version,
                            "git_sha": build.git_sha,
                            "timestamp": build.timestamp,
                            "target": build.target,
                        }
                    },
                    "index": {
                        "files": indexed_files,
                        "trigrams": trigram_count,
                        "arena_bytes": arena_size,
                        "index_allocated_bytes": index_allocated_bytes,
                        "state_allocated_bytes": state_allocated_bytes,
                        "last_updated": last_updated,
                        "reconciling": reconciling,
                        "initializing": initializing,
                        "startup_notice": startup_notice,
                    },
                    "metrics": {
                        "bytes_per_file": if indexed_files > 0 { arena_size / indexed_files } else { 0 },
                        "trigrams_per_file": if indexed_files > 0 { trigram_count as f64 / indexed_files as f64 } else { 0.0 },
                        "arena_size_mb": arena_size as f64 / 1_048_576.0,
                        "index_allocated_mb": index_allocated_bytes as f64 / 1_048_576.0,
                        "state_allocated_mb": state_allocated_bytes as f64 / 1_048_576.0,
                    }
                });
                println!("{}", serde_json::to_string_pretty(&json).unwrap());
            } else {
                // Pretty output
                let config = load_config()?;
                let index_file = config.index_path.join("index.bin");
                let index_size = std::fs::metadata(&index_file).map(|m| m.len()).unwrap_or(0);

                println!();
                println!(
                    "{}",
                    "╭───────────────────────────────────────────────────────╮".bright_blue()
                );
                println!(
                    "{} {:<53} {}",
                    "│".bright_blue(),
                    "Vicaya — Index Status".bold().bright_white(),
                    "│".bright_blue()
                );
                println!(
                    "{}",
                    "├───────────────────────────────────────────────────────┤".bright_blue()
                );

                // Daemon info
                // Note: "●" is 3 bytes but 1 char, so use .chars().count() for assertion
                let plain_line = format!("  {} Daemon{:<43}", "●", "");
                assert_eq!(plain_line.chars().count(), 53);
                let daemon_line = format!(" Daemon{:<43}", "");
                println!(
                    "{}   {}{} {}",
                    "│".bright_blue(),
                    "●".bright_green(),
                    daemon_line,
                    "│".bright_blue()
                );

                if reconciling {
                    let status_str = if initializing {
                        "initial index build"
                    } else {
                        "running"
                    };
                    let plain_line = format!("    Reconciliation: {:<33}", status_str);
                    assert_eq!(plain_line.len(), 53);
                    let status_line = format!("{:<33}", status_str)
                        .bright_yellow()
                        .bold()
                        .to_string();
                    println!(
                        "{}     Reconciliation: {} {}",
                        "│".bright_blue(),
                        status_line,
                        "│".bright_blue()
                    );
                }

                let pid_str = pid.to_string();
                let plain_line = format!("    PID: {:<44}", pid_str);
                assert_eq!(plain_line.len(), 53);
                let pid_line = format!("{:<44}", pid_str).bright_cyan().to_string();
                println!(
                    "{}     PID: {} {}",
                    "│".bright_blue(),
                    pid_line,
                    "│".bright_blue()
                );

                println!(
                    "{}",
                    "├───────────────────────────────────────────────────────┤".bright_blue()
                );

                // Index stats
                // Build plain line first, then apply colors
                let title_line = format!("{:53}", "  Index Statistics");
                println!(
                    "{} {} {}",
                    "│".bright_blue(),
                    title_line.bold(),
                    "│".bright_blue()
                );

                let files_str = format_number(indexed_files);
                let plain_line = format!("    Files indexed:{:>35}", files_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Files indexed:".dimmed(),
                    format!("{:>35}", files_str).bright_green().bold(),
                    "│".bright_blue()
                );

                let trigrams_str = format_number(trigram_count);
                let plain_line = format!("    Trigrams:{:>40}", trigrams_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Trigrams:".dimmed(),
                    format!("{:>40}", trigrams_str).bright_yellow(),
                    "│".bright_blue()
                );

                let state_mb = state_allocated_bytes as f64 / 1_048_576.0;
                let state_str = format!("{:.1} MB", state_mb);
                let plain_line = format!("    Memory (est):{:>36}", state_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Memory (est):".dimmed(),
                    format!("{:>36}", state_str).bright_magenta(),
                    "│".bright_blue()
                );

                let index_mem_mb = index_allocated_bytes as f64 / 1_048_576.0;
                let index_mem_str = format!("{:.1} MB", index_mem_mb);
                let plain_line = format!("    Index memory:{:>36}", index_mem_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Index memory:".dimmed(),
                    format!("{:>36}", index_mem_str).bright_magenta(),
                    "│".bright_blue()
                );

                let arena_mb = arena_size as f64 / 1_048_576.0;
                let arena_str = format!("{:.1} MB", arena_mb);
                let plain_line = format!("    String arena:{:>36}", arena_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    String arena:".dimmed(),
                    format!("{:>36}", arena_str).bright_magenta(),
                    "│".bright_blue()
                );

                let index_mb = index_size as f64 / 1_048_576.0;
                let index_str = format!("{:.1} MB", index_mb);
                let plain_line = format!("    Index file size:{:>33}", index_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Index file size:".dimmed(),
                    format!("{:>33}", index_str).bright_magenta(),
                    "│".bright_blue()
                );

                if last_updated > 0 {
                    let dt = chrono::DateTime::from_timestamp(last_updated, 0)
                        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                        .unwrap_or_default();
                    let plain_line = format!("    Last updated:{:>36}", dt);
                    assert_eq!(plain_line.len(), 53);
                    println!(
                        "{} {}{} {}",
                        "│".bright_blue(),
                        "    Last updated:".dimmed(),
                        format!("{:>36}", dt).bright_cyan(),
                        "│".bright_blue()
                    );
                }

                println!(
                    "{}",
                    "├───────────────────────────────────────────────────────┤".bright_blue()
                );

                // Efficiency metrics
                let title_line = format!("{:53}", "  Efficiency Metrics");
                println!(
                    "{} {} {}",
                    "│".bright_blue(),
                    title_line.bold().bright_white(),
                    "│".bright_blue()
                );

                let bytes_per_file = if indexed_files > 0 {
                    arena_size / indexed_files
                } else {
                    0
                };
                let bpf_str = format!("{} B", bytes_per_file);
                let plain_line = format!("    Bytes per file:{:>34}", bpf_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Bytes per file:".dimmed(),
                    format!("{:>34}", bpf_str).bright_green(),
                    "│".bright_blue()
                );

                let trigrams_per_file = if indexed_files > 0 {
                    trigram_count as f64 / indexed_files as f64
                } else {
                    0.0
                };
                let tpf_str = format!("{:.1}", trigrams_per_file);
                let plain_line = format!("    Trigrams/file:{:>35}", tpf_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Trigrams/file:".dimmed(),
                    format!("{:>35}", tpf_str).bright_yellow(),
                    "│".bright_blue()
                );

                let total_mb = (arena_size + index_size as usize) as f64 / 1_048_576.0;
                let mb_per_kfile = if indexed_files > 0 {
                    total_mb / (indexed_files as f64 / 1000.0)
                } else {
                    0.0
                };
                let mbpk_str = format!("{:.2} MB", mb_per_kfile);
                let plain_line = format!("    Total/1K files:{:>34}", mbpk_str);
                assert_eq!(plain_line.len(), 53);
                println!(
                    "{} {}{} {}",
                    "│".bright_blue(),
                    "    Total/1K files:".dimmed(),
                    format!("{:>34}", mbpk_str).bright_magenta(),
                    "│".bright_blue()
                );

                println!(
                    "{}",
                    "╰───────────────────────────────────────────────────────╯".bright_blue()
                );
                println!();
            }
            Ok(())
        }
        Response::Error { message } => {
            eprintln!("Error: {}", message);
            Ok(())
        }
        _ => {
            eprintln!("Unexpected response from daemon");
            Ok(())
        }
    }
}

fn smriti_command(action: SmritiActionCli) -> Result<()> {
    ensure_daemon_ready(smriti_daemon_messages_to_stderr(&action), false)?;

    match action {
        SmritiActionCli::List {
            query,
            limit,
            format,
            scope,
        } => {
            let filter_scope = scope
                .as_deref()
                .map(vicaya_core::paths::resolve_scope_dir)
                .transpose()?
                .map(|p| p.to_string_lossy().to_string());
            let request = Request::SmritiList {
                query,
                limit,
                filter_scope,
            };
            let response = IpcClient::connect()?.request(&request)?;
            match response {
                Response::SmritiEntries { entries } => match format.as_str() {
                    "json" => println!("{}", serde_json::to_string_pretty(&entries).unwrap()),
                    "plain" => {
                        for entry in entries {
                            println!("{}", entry.path);
                        }
                    }
                    _ => {
                        println!("{:<6} {:<8} {:<20} PATH", "RANK", "COUNT", "LAST USED");
                        for (idx, entry) in entries.iter().enumerate() {
                            let last_used = chrono::DateTime::from_timestamp(entry.last_used, 0)
                                .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                                .unwrap_or_default();
                            println!(
                                "{:<6} {:<8} {:<20} {}",
                                idx + 1,
                                entry.total_count,
                                last_used,
                                entry.path
                            );
                        }
                    }
                },
                Response::Error { message } => eprintln!("Error: {}", message),
                _ => eprintln!("Unexpected response from daemon"),
            }
        }
        SmritiActionCli::Forget { path } => {
            let path = vicaya_core::paths::resolve_user_path(&path)?;
            let request = Request::SmritiForget {
                path: path.to_string_lossy().to_string(),
            };
            match IpcClient::connect()?.request(&request)? {
                Response::Ok => println!("Forgot Smriti entry: {}", path.display()),
                Response::SmritiForgot { removed: true } => {
                    println!("Forgot Smriti entry: {}", path.display())
                }
                Response::SmritiForgot { removed: false } => {
                    println!("No matching Smriti entry: {}", path.display())
                }
                Response::Error { message } => eprintln!("Error: {}", message),
                _ => eprintln!("Unexpected response from daemon"),
            }
        }
        SmritiActionCli::Clear { yes } => {
            if !yes {
                return Err(vicaya_core::Error::Other(
                    "Refusing to clear Smriti without --yes".to_string(),
                ));
            }
            match IpcClient::connect()?.request(&Request::SmritiClear)? {
                Response::Ok => println!("Smriti cleared"),
                Response::Error { message } => eprintln!("Error: {}", message),
                _ => eprintln!("Unexpected response from daemon"),
            }
        }
    }

    Ok(())
}

fn smriti_daemon_messages_to_stderr(action: &SmritiActionCli) -> bool {
    matches!(
        action,
        SmritiActionCli::List { format, .. } if format == "json"
    )
}

fn ensure_daemon_ready(messages_to_stderr: bool, needs_index: bool) -> Result<()> {
    let absent = match vicaya_core::daemon::status() {
        Ok(Some(Response::Status { initializing, .. })) if !needs_index || !initializing => {
            return Ok(())
        }
        Ok(None) => true,
        _ => false,
    };
    if absent {
        print_daemon_message(
            messages_to_stderr,
            "Daemon is not running. Starting daemon...",
        );
    }
    let pid = vicaya_core::daemon::start_daemon()?;
    if absent {
        print_daemon_message(
            messages_to_stderr,
            &format!("✓ Daemon started (PID: {pid})"),
        );
    }
    Ok(())
}

fn print_daemon_message(to_stderr: bool, message: &str) {
    if to_stderr {
        eprintln!("{}", message);
    } else {
        println!("{}", message);
    }
}

fn format_number(n: usize) -> String {
    let s = n.to_string();
    let mut result = String::new();

    for (count, c) in s.chars().rev().enumerate() {
        if count > 0 && count % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }

    result.chars().rev().collect()
}

fn daemon_command(action: DaemonAction) -> Result<()> {
    match action {
        DaemonAction::Start => {
            println!("Starting vicaya daemon...");

            if matches!(
                vicaya_core::daemon::status(),
                Ok(Some(Response::Status {
                    initializing: false,
                    ..
                }))
            ) {
                println!("✓ Daemon is already running");
                return Ok(());
            }

            match vicaya_core::daemon::start_daemon() {
                Ok(pid) => {
                    println!("✓ Daemon started successfully (PID: {})", pid);
                    println!("  Socket: {}", vicaya_core::ipc::socket_path().display());
                    Ok(())
                }
                Err(e) => {
                    eprintln!("✗ Failed to start daemon: {}", e);
                    Err(e)
                }
            }
        }
        DaemonAction::Stop => {
            println!("Stopping vicaya daemon...");

            if vicaya_core::daemon::status()?.is_none() {
                println!("Daemon is not running. Run `vicaya daemon start` to start it.");
                return Ok(());
            }

            match vicaya_core::daemon::stop_daemon() {
                Ok(_) => {
                    println!("✓ Daemon stopped successfully");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("✗ Failed to stop daemon: {}", e);
                    Err(e)
                }
            }
        }
        DaemonAction::Status => {
            if let Some(Response::Status {
                pid,
                indexed_files,
                trigram_count,
                arena_size,
                last_updated,
                reconciling,
                initializing,
                startup_notice,
                ..
            }) = vicaya_core::daemon::status()?
            {
                if initializing {
                    println!("Daemon is building the initial index");
                    if let Some(notice) = startup_notice {
                        println!("  {notice}");
                    }
                } else {
                    println!("✓ Daemon is running");
                }
                println!("  Socket: {}", vicaya_core::ipc::socket_path().display());
                println!(
                    "  PID file: {}",
                    vicaya_core::daemon::pid_file_path().display()
                );

                println!("\nIndex Status:");
                if pid > 0 {
                    println!("  PID: {}", pid);
                }
                if reconciling {
                    println!("  Reconciliation: running");
                }
                println!("  Files indexed: {}", indexed_files);
                println!("  Trigrams: {}", trigram_count);
                println!("  Arena size: {} bytes", arena_size);
                if last_updated > 0 {
                    println!(
                        "  Last updated: {}",
                        chrono::DateTime::from_timestamp(last_updated, 0)
                            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_default()
                    );
                }
            } else {
                println!("✗ Daemon is not running");
                println!("\nTo start the daemon, run:");
                println!("  vicaya daemon start");
            }
            Ok(())
        }
    }
}

fn load_config() -> Result<Config> {
    let config_path = vicaya_core::paths::config_path();

    if config_path.exists() {
        Config::load(&config_path)
    } else {
        Ok(Config::default())
    }
}

fn init_config(force: bool) -> Result<()> {
    use std::fs;

    let config_dir = vicaya_core::paths::vicaya_dir();

    let config_path = config_dir.join("config.toml");
    let index_dir = config_dir.join("index");

    // Check if config already exists
    if config_path.exists() && !force {
        println!("✓ Config already exists at: {}", config_path.display());
        println!("  Use --force to overwrite");
        return Ok(());
    }

    // Create directories
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(&index_dir)?;

    // Create default config with user's home directory
    let config_content = format!(
        r#"# vicaya configuration file
# This file was automatically generated by `vicaya init`

# Directories to index
# Add or remove paths as needed
index_roots = [
    "~/",
]

# Directories and patterns to exclude from indexing
# Organized by category for easy customization
exclusions = [
    # Version control
    ".git",
    ".svn",
    ".hg",

    # Build outputs
    "target",           # Rust
    "build",
    "dist",
    "out",
    "bin",
    "obj",

    # Dependencies
    "node_modules",     # JavaScript
    "vendor",           # Go, Ruby, PHP
    ".cargo",           # Rust dependencies cache
    ".rustup",          # Rust toolchain

    # Python
    "__pycache__",
    "*.pyc",
    "*.pyo",
    ".venv",
    "venv",
    "env",
    ".pytest_cache",
    ".tox",
    ".mypy_cache",

    # JavaScript/Node
    ".npm",
    ".yarn",
    ".pnp",
    ".next",
    ".nuxt",

    # Java/JVM
    ".gradle",
    ".m2",
    ".ivy2",

    # IDEs and editors
    ".idea",
    ".vscode",
    ".vs",
    "*.swp",
    "*.swo",
    "*~",
    ".project",
    ".classpath",

    # macOS
    ".DS_Store",
    ".AppleDouble",
    ".LSOverride",
    "._*",

    # Cache and temp
    ".cache",
    "*.tmp",
    "*.temp",
    ".thumbs",
    "Thumbs.db",

    # Logs
    "*.log",
    "logs",

    # Test coverage
    "coverage",
    ".coverage",
    "htmlcov",
    ".nyc_output",
]

# Respect repository ignore files during indexing.
# This reads .gitignore, .ignore, and .git/info/exclude where present.
# Changing this affects which paths are indexed; restart the daemon and rebuild
# after toggling it.
respect_ignore_files = true

# Where to store the index file
index_path = "{}"

# Maximum memory to use for indexing (in MB)
max_memory_mb = 512

[performance]
# Number of threads for parallel scanning
scanner_threads = {}
# Hour of day (0-23) to run automatic reconciliation
reconcile_hour = 3

[content_search]
# Content search powers `vicaya grep` and the Antarvicaya TUI drishti.
enabled = true
# auto prefers ripgrep, then git-grep inside a worktree.
engine = "auto"
# Keep this false unless you explicitly accept slower recursive grep fallback.
allow_slow_fallback = false
"#,
        index_dir.display(),
        num_cpus::get().max(2)
    );

    // Write config file
    fs::write(&config_path, config_content)?;

    println!("✓ Configuration initialized successfully!");
    println!();
    println!("Config file: {}", config_path.display());
    println!("Index location: {}", index_dir.display());
    println!();
    println!("📝 What's indexed:");
    println!("  • Your home directory: ~/");
    println!();
    println!("📝 What's excluded (60+ patterns):");
    println!("  • Version control: .git, .svn, .hg");
    println!("  • Build outputs: target, build, dist, out");
    println!("  • Dependencies: node_modules, vendor, .cargo");
    println!("  • Python: __pycache__, .venv, *.pyc");
    println!("  • IDEs: .idea, .vscode, .vs");
    println!("  • Cache/temp: .cache, *.tmp, *.log");
    println!("  • macOS: .DS_Store, ._*");
    println!("  • Repository ignore files: .gitignore, .ignore, .git/info/exclude");
    println!();
    println!("Next steps:");
    println!("  1. Edit {} to customize", config_path.display());
    println!("  2. Run: vicaya rebuild");
    println!("  3. Start daemon: vicaya-daemon");
    println!("  4. Search: vicaya search <query>");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cli_parses_search_scope_flag() {
        let cli = Cli::parse_from(["vicaya", "search", "query.rs", "--scope", "/tmp/repo"]);

        match cli.command {
            Some(Commands::Search { scope, .. }) => {
                assert_eq!(scope, Some(PathBuf::from("/tmp/repo")));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_grep_engine_and_slow_fallback() {
        let cli = Cli::parse_from([
            "vicaya",
            "grep",
            "needle",
            "--scope",
            "/tmp/repo",
            "--engine",
            "git-grep",
            "--allow-slow-fallback",
        ]);

        match cli.command {
            Some(Commands::Grep {
                scope,
                engine,
                allow_slow_fallback,
                ..
            }) => {
                assert_eq!(scope, Some(PathBuf::from("/tmp/repo")));
                assert!(matches!(engine, Some(ContentEngineCli::GitGrep)));
                assert!(allow_slow_fallback);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_upgrade_aliases() {
        let upgrade = Cli::parse_from(["vicaya", "upgrade", "--check"]);
        assert!(matches!(
            upgrade.command,
            Some(Commands::Upgrade(upgrade::UpgradeArgs { check: true, .. }))
        ));

        let update = Cli::parse_from(["vicaya", "update", "--force"]);
        assert!(matches!(
            update.command,
            Some(Commands::Update(upgrade::UpgradeArgs { force: true, .. }))
        ));
    }

    #[test]
    fn cli_parses_smriti_subcommands() {
        let list = Cli::parse_from([
            "vicaya", "smriti", "list", "config", "--limit", "7", "--format", "json", "--scope",
            ".",
        ]);
        match list.command {
            Some(Commands::Smriti {
                action:
                    SmritiActionCli::List {
                        query,
                        limit,
                        format,
                        scope,
                    },
            }) => {
                assert_eq!(query.as_deref(), Some("config"));
                assert_eq!(limit, 7);
                assert_eq!(format, "json");
                assert_eq!(scope, Some(PathBuf::from(".")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let forget = Cli::parse_from(["vicaya", "smriti", "forget", "Cargo.toml"]);
        match forget.command {
            Some(Commands::Smriti {
                action: SmritiActionCli::Forget { path },
            }) => assert_eq!(path, PathBuf::from("Cargo.toml")),
            other => panic!("unexpected command: {other:?}"),
        }

        let clear = Cli::parse_from(["vicaya", "smriti", "clear", "--yes"]);
        assert!(matches!(
            clear.command,
            Some(Commands::Smriti {
                action: SmritiActionCli::Clear { yes: true }
            })
        ));
    }

    #[test]
    fn smriti_json_list_routes_daemon_start_messages_to_stderr() {
        let json_list = SmritiActionCli::List {
            query: None,
            limit: 20,
            format: "json".to_string(),
            scope: None,
        };
        assert!(smriti_daemon_messages_to_stderr(&json_list));

        let table_list = SmritiActionCli::List {
            query: None,
            limit: 20,
            format: "table".to_string(),
            scope: None,
        };
        assert!(!smriti_daemon_messages_to_stderr(&table_list));

        let forget = SmritiActionCli::Forget {
            path: PathBuf::from("Cargo.toml"),
        };
        assert!(!smriti_daemon_messages_to_stderr(&forget));
    }

    #[test]
    fn build_search_request_preserves_default_boost_scope() {
        let old_cwd = std::env::current_dir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::env::set_current_dir(temp.path()).unwrap();
        let expected_cwd = std::env::current_dir().unwrap();

        let request = build_search_request("query.rs", 20, None).unwrap();

        std::env::set_current_dir(old_cwd).unwrap();

        match request {
            Request::Search {
                scope,
                filter_scope,
                ..
            } => {
                assert_eq!(scope, Some(expected_cwd.to_string_lossy().to_string()));
                assert!(filter_scope.is_none());
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn build_search_request_sets_filter_scope_when_requested() {
        let temp = tempfile::tempdir().unwrap();
        let scoped = temp.path().join("repo");
        std::fs::create_dir_all(&scoped).unwrap();

        let request = build_search_request("query.rs", 20, Some(&scoped)).unwrap();
        let expected = vicaya_core::paths::resolve_scope_dir(&scoped)
            .unwrap()
            .to_string_lossy()
            .to_string();

        match request {
            Request::Search {
                scope,
                filter_scope,
                ..
            } => {
                assert_eq!(scope, Some(expected.clone()));
                assert_eq!(filter_scope, Some(expected));
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }
}
