//! `mcpi-cli` — snapshot MCP servers and fail the build on breaking changes.

mod skills;

use std::path::PathBuf;
use std::process::ExitCode;

use std::net::SocketAddr;

use clap::{Parser, Subcommand, ValueEnum};
use mcpi_cli::{Format, parse_headers, parse_source, render, require_skills, resolve};
use mcprouter::Upstreams as _;
use schemadiff::Severity;

#[derive(Clone, Copy, ValueEnum)]
enum GatewayTransport {
    Stdio,
    Http,
}

#[derive(Parser)]
#[command(name = "mcpi-cli", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// A source is a snapshot file, an `http(s)://` URL (snapshotted live), a
/// `stdio:command args` server (spawned and snapshotted), a
/// `webmcp:https://…` page (read out of a headless Chrome), or an `@baseline`
/// pinned in the mcpi app.
#[derive(Subcommand)]
enum Command {
    /// Manage gateway skills.
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },
    /// Snapshot a server's contract as JSON, for committing next to the code.
    Snapshot {
        /// What to snapshot.
        source: String,
        /// Extra HTTP header, `"Name: value"`. Repeatable.
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Write here instead of stdout.
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// The mcpi app's database, for `@baseline` sources.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Which server a `@baseline` belongs to, when the name is ambiguous.
        #[arg(long)]
        server: Option<String>,
    },
    /// Push a snapshot of your own server into its directory listing's
    /// contract history. Needs the listing's verified claim on your account.
    Publish {
        /// What to snapshot.
        source: String,
        /// The listing's slug on the directory (mcpi.app/servers/<slug>).
        #[arg(long)]
        listing: String,
        /// An API key from the mcpi site (Settings → API keys).
        #[arg(long, env = "MCPI_API_KEY", hide_env_values = true)]
        api_key: String,
        /// The directory to push to.
        #[arg(long, default_value = "https://mcpi.app")]
        site: String,
        /// Extra HTTP header for the snapshot connection, `"Name: value"`.
        #[arg(long = "header")]
        headers: Vec<String>,
        /// The mcpi app's database, for `@baseline` sources.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Which server a `@baseline` belongs to, when the name is ambiguous.
        #[arg(long)]
        server: Option<String>,
    },
    /// Check a contract against the spec's static tool rules. Exits 1 when a
    /// MUST is violated; notes alone exit 0.
    Lint {
        /// What to lint.
        source: String,
        /// Extra HTTP header, `"Name: value"`. Repeatable.
        #[arg(long = "header")]
        headers: Vec<String>,
        /// The mcpi app's database, for `@baseline` sources.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Which server a `@baseline` belongs to, when the name is ambiguous.
        #[arg(long)]
        server: Option<String>,
    },
    /// Serve the saved server library as one MCP gateway with three tools,
    /// `find_tools`, `call_tool` and `read_skill`. Matches tools by keyword on this machine, or
    /// by meaning with a TypeSafe API key.
    Serve {
        /// Only these saved servers (by name). Default: every dialable one.
        #[arg(long = "server")]
        servers: Vec<String>,
        /// Speak MCP on stdin/stdout, or serve streamable HTTP at `/mcp`.
        #[arg(long, value_enum, default_value = "stdio")]
        transport: GatewayTransport,
        /// Bind address for `--transport http`.
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,
        /// TypeSafe API key, to rank tools by meaning. Sends requests and tool
        /// descriptions to TypeSafe. Also read from `.env` in the working
        /// directory; pass an empty value to search by keyword anyway.
        #[arg(long, env = "TYPESAFE_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
        /// Tools (gateway names) to list directly, without a find_tools round trip.
        #[arg(long = "expose-direct")]
        expose_direct: Vec<String>,
        /// Default number of tools find_tools returns.
        #[arg(long, default_value_t = 5)]
        k: usize,
        /// BM25 shortlist sent to Jev; 0 sends the whole catalog.
        #[arg(long, default_value_t = 0)]
        shortlist: usize,
        /// JSONL log of routing decisions and calls. Default: `router.jsonl` beside the store.
        #[arg(long)]
        log: Option<PathBuf>,
        /// Do not write the JSONL log.
        #[arg(long)]
        no_log: bool,
        /// The mcpi app's database.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Show what the gateway holds back: tools, skills and instructions a saved
    /// server changed or added since you last accepted them.
    Review {
        /// Only this saved server (by name). Required with `--accept`.
        server: Option<String>,
        /// Accept everything held for the server, as printed under this number.
        #[arg(long, requires = "server")]
        accept: Option<i64>,
        /// The mcpi app's database.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Summarise the gateway's JSONL log: which tools are used, which the router
    /// missed, and which are worth exposing directly.
    Stats {
        /// The log to read. Default: `router.jsonl` beside the store.
        log: Option<PathBuf>,
        /// The mcpi app's database, to locate the default log.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Recommend `direct` when a tool is called in at least this share of tool-using turns.
        #[arg(long, default_value_t = 0.3)]
        direct_share: f64,
        /// Recommend `direct` when the router missed the tool before at least this share of its calls.
        #[arg(long, default_value_t = 0.1)]
        direct_miss: f64,
        /// Minimum calls before a recommendation is made.
        #[arg(long, default_value_t = 5)]
        min_calls: usize,
    },
    /// Classify what changed between two contracts. Exits 1 on breaking.
    Diff {
        /// The older side.
        before: String,
        /// The newer side.
        after: String,
        /// Extra HTTP header, `"Name: value"`. Repeatable.
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(long, value_enum, default_value = "markdown")]
        format: Format,
        /// The mcpi app's database, for `@baseline` sources.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Which server a `@baseline` belongs to, when the name is ambiguous.
        #[arg(long)]
        server: Option<String>,
    },
}

#[derive(Subcommand)]
enum SkillCommand {
    /// Publish a skill folder, its SKILL.md, or a directory of skills.
    Push {
        path: PathBuf,
        #[arg(
            long,
            env = "MCPI_API_KEY",
            hide_env_values = true,
            required_unless_present = "dry_run"
        )]
        api_key: Option<String>,
        #[arg(long, default_value = "https://mcpi.app")]
        site: String,
        /// Publish to the library without pinning to the key's profile.
        #[arg(long)]
        no_assign: bool,
        /// Enable edit proposals on the pinned skill.
        #[arg(long)]
        allow_proposals: bool,
        /// Check package files and sizes locally without uploading.
        #[arg(long)]
        dry_run: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(2)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::Skill {
            command:
                SkillCommand::Push {
                    path,
                    api_key,
                    site,
                    no_assign,
                    allow_proposals,
                    dry_run,
                },
        } => {
            skills::push(
                &path,
                &site,
                api_key.as_deref(),
                !no_assign,
                allow_proposals.then_some(true),
                dry_run,
            )
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Snapshot {
            source,
            headers,
            out,
            store,
            server,
        } => {
            let source = parse_source(&source)?;
            let headers = parse_headers(&headers)?;
            let store = store.unwrap_or_else(mcpstore::default_path);
            let (snapshot, description) =
                resolve(&source, &headers, &store, server.as_deref()).await?;
            require_skills(&snapshot, &description)?;

            let json = serde_json::to_string_pretty(&snapshot)
                .map_err(|e| format!("could not serialize the snapshot: {e}"))?;
            match out {
                Some(path) => std::fs::write(&path, json)
                    .map_err(|e| format!("could not write `{}`: {e}", path.display()))?,
                None => println!("{json}"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Publish {
            source,
            listing,
            api_key,
            site,
            headers,
            store,
            server,
        } => {
            let source = parse_source(&source)?;
            let headers = parse_headers(&headers)?;
            let store = store.unwrap_or_else(mcpstore::default_path);
            let (snapshot, description) =
                resolve(&source, &headers, &store, server.as_deref()).await?;
            require_skills(&snapshot, &description)?;

            let recorded = mcpi_cli::publish(&site, &listing, &api_key, &snapshot).await?;
            if recorded {
                println!("recorded: {description} → {site}/servers/{listing} (owner-reported)");
            } else {
                println!("unchanged: the listing's latest snapshot already matches");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Lint {
            source,
            headers,
            store,
            server,
        } => {
            let source = parse_source(&source)?;
            let headers = parse_headers(&headers)?;
            let store = store.unwrap_or_else(mcpstore::default_path);
            let (snapshot, description) =
                resolve(&source, &headers, &store, server.as_deref()).await?;

            let findings = mcplint::lint(&snapshot);
            let violated = findings.iter().any(|f| f.level == mcplint::Level::Warning);
            println!("{}", mcplint::to_text(&description, &findings));

            Ok(if violated {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Serve {
            servers,
            transport,
            bind,
            api_key,
            expose_direct,
            k,
            shortlist,
            log,
            no_log,
            store,
        } => {
            let store_path = store.unwrap_or_else(mcpstore::default_path);
            let store = mcpstore::Store::open(&store_path).map_err(|e| {
                format!(
                    "could not open the store at `{}`: {e}",
                    store_path.display()
                )
            })?;
            let api_key =
                api_key.or_else(|| mcpi_cli::serve::dotenv_value(mcprouter::jev::API_KEY_ENV));
            let jev = mcpi_cli::serve::jev(api_key)?;
            eprintln!(
                "{}",
                if jev.is_some() {
                    "find_tools ranks by meaning: requests and tool descriptions go to TypeSafe"
                } else {
                    "find_tools matches keywords on this machine; add a TypeSafe API key to rank by meaning"
                }
            );

            let live = mcpi_cli::serve::Live::connect(&store, &servers).await?;
            let notes = live.notes.clone();
            let settings = mcprouter::RouterSettings {
                k_default: k,
                shortlist,
                expose_direct,
                ..Default::default()
            };
            let router =
                mcprouter::Router::new(jev, settings, live.entries(), None, Vec::new()).await;
            let log: Option<std::sync::Arc<dyn mcprouter::log::RecordSink>> = if no_log {
                None
            } else {
                let path = log.unwrap_or_else(|| mcpi_cli::serve::default_log_path(&store_path));
                Some(std::sync::Arc::new(
                    mcprouter::log::JsonlLog::open(&path).await.map_err(|e| {
                        format!("could not open the log at `{}`: {e}", path.display())
                    })?,
                ))
            };
            for n in &notes {
                eprintln!(
                    "`{}` changed since last seen: {} breaking, {} compatible, {} cosmetic",
                    n.server, n.breaking, n.compatible, n.cosmetic
                );
            }
            for r in live.reports.iter().filter(|r| r.held > 0) {
                eprintln!(
                    "`{}` has {} held; see `mcpi-cli review`, then restart the gateway",
                    r.name, r.held
                );
            }
            let gateway =
                mcprouter::Gateway::new(mcpi_cli::serve::shared(live), router, log, notes);
            gateway.log_catalog().await;
            eprintln!("gateway ready: {} tools", gateway.entries().len());
            match transport {
                GatewayTransport::Stdio => mcprouter::serve::serve_stdio(gateway).await,
                GatewayTransport::Http => mcprouter::serve::serve_http(gateway, bind).await,
            }
            .map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Review {
            server,
            accept,
            store,
        } => {
            let store_path = store.unwrap_or_else(mcpstore::default_path);
            let store = mcpstore::Store::open(&store_path).map_err(|e| {
                format!(
                    "could not open the store at `{}`: {e}",
                    store_path.display()
                )
            })?;
            print!("{}", mcpi_cli::review(&store, server.as_deref(), accept)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Stats {
            log,
            store,
            direct_share,
            direct_miss,
            min_calls,
        } => {
            let path = log.unwrap_or_else(|| {
                mcpi_cli::serve::default_log_path(&store.unwrap_or_else(mcpstore::default_path))
            });
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("could not read `{}`: {e}", path.display()))?;
            let stats = mcprouter::Stats::from_jsonl(&text);
            print!(
                "{}",
                stats.render(mcprouter::Thresholds {
                    direct_share,
                    direct_miss,
                    min_calls
                })
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Diff {
            before,
            after,
            headers,
            format,
            store,
            server,
        } => {
            let before = parse_source(&before)?;
            let after = parse_source(&after)?;
            let headers = parse_headers(&headers)?;
            let store = store.unwrap_or_else(mcpstore::default_path);

            let (before, before_desc) =
                resolve(&before, &headers, &store, server.as_deref()).await?;
            let (after, after_desc) = resolve(&after, &headers, &store, server.as_deref()).await?;

            // Before anything is printed: a report that says "no changes"
            // would vouch for skills nobody compared.
            require_skills(&before, &before_desc)?;
            require_skills(&after, &after_desc)?;
            if before.skills.is_some() && after.skills_unobserved() {
                return Err(format!(
                    "`{after_desc}` does not include the server's skills, so they cannot be compared"
                ));
            }

            let diff = schemadiff::diff(&before, &after);
            let subtitle = format!("{before_desc} → {after_desc}");
            println!("{}", render(&diff, &subtitle, format));

            if diff.severity() == Some(Severity::Breaking) {
                return Ok(ExitCode::from(1));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
