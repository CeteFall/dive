mod trace;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use dive_auth::{WhaleKeypair, verify_invite};
use dive_island::{IslandConfig, IslandServer};
use dive_proto::{
    IslandEndpoint, LocalIpcRequest, LocalIpcResponse, OceanId, OceanInvite, ProviderProtocol,
    RolePreset, RpcRequest, WhaleId, builtin_provider_presets, find_provider_preset,
};
use dive_server::ipc::{call_local_ipc, spawn_ipc_server_with_shared_network};
use dive_server::{DeepSeekConfig, WhaleDaemon, WhaleServerConfig, open_default_store};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "dive",
    version,
    about = "DeepSeek-native multiplayer Ocean harness"
)]
struct Cli {
    /// Directory for persistent Whale identity key, SQLite store, and IPC socket.
    #[arg(long, global = true, default_value = ".dive")]
    data_dir: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliRole {
    Spectator,
    InferenceOnly,
    Collaborator,
    TrustedDelegate,
}

impl From<CliRole> for RolePreset {
    fn from(r: CliRole) -> Self {
        match r {
            CliRole::Spectator => RolePreset::Spectator,
            CliRole::InferenceOnly => RolePreset::InferenceOnly,
            CliRole::Collaborator => RolePreset::Collaborator,
            CliRole::TrustedDelegate => RolePreset::TrustedDelegate,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliProtocol {
    Openai,
    Anthropic,
}

impl From<CliProtocol> for ProviderProtocol {
    fn from(p: CliProtocol) -> Self {
        match p {
            CliProtocol::Openai => ProviderProtocol::OpenAiCompatible,
            CliProtocol::Anthropic => ProviderProtocol::Anthropic,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start a local Whale daemon with persistent identity, SQLite store, IPC, and Ocean mesh.
    Up {
        #[arg(long, default_value = "local-whale")]
        name: String,
        #[arg(long = "island")]
        islands: Vec<String>,
        #[arg(long, default_value_t = false)]
        offer_inference: bool,
        #[arg(long, default_value = "https://api.deepseek.com/v1")]
        deepseek_base_url: String,
        #[arg(long, default_value = "deepseek-reasoner")]
        model: String,
    },
    /// Run a lightweight, zero-knowledge Island relay server.
    Island {
        #[arg(long, default_value = "0.0.0.0:3340")]
        bind: SocketAddr,
    },
    /// Manage Ocean networks and signed invites.
    Ocean {
        #[command(subcommand)]
        action: OceanCommands,
    },
    /// Manage zero-trust peer capabilities on the running local Whale daemon.
    Peers {
        #[command(subcommand)]
        action: PeerCommands,
    },
    /// Manage local coding Threads on the running Whale daemon.
    Threads {
        #[command(subcommand)]
        action: ThreadCommands,
    },
    /// Manage model providers (built-in common presets and custom endpoints).
    Providers {
        #[command(subcommand)]
        action: ProviderCommands,
    },
    /// Ping a remote Whale over the Ocean mesh (via local daemon IPC).
    Ping {
        whale_id: String,
        #[arg(long = "island")]
        islands: Vec<String>,
    },
    /// Query running local daemon status (or display protocol info if offline).
    Status,
    /// Analyze an exported Dive trace (.tar.gz, directory, or events.jsonl) for latency & cache bottlenecks.
    Trace {
        /// Path to a trace `.tar.gz` archive, extracted trace directory, or `events.jsonl` file.
        path: PathBuf,
        /// Number of slowest tool calls and LLM steps to display.
        #[arg(long, default_value_t = 8)]
        top: usize,
        /// Emit machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum OceanCommands {
    /// Create a new Ocean and emit a signed invite JSON token.
    Create {
        name: String,
        #[arg(long = "island")]
        islands: Vec<String>,
    },
    /// Verify and inspect an Ocean invite JSON payload (or file path).
    Inspect { invite: String },
}

#[derive(Debug, Subcommand)]
enum PeerCommands {
    /// Grant a capability role preset to a remote WhaleId on the running daemon.
    Grant {
        whale_id: String,
        #[arg(long, value_enum, default_value = "inference-only")]
        role: CliRole,
        #[arg(long = "repo")]
        allowed_repos: Vec<String>,
    },
    /// Revoke all capabilities for a remote WhaleId.
    Revoke { whale_id: String },
}

#[derive(Debug, Subcommand)]
enum ThreadCommands {
    /// List Threads stored in the local Whale daemon.
    List,
    /// Create a new Thread on the local Whale daemon.
    Create {
        title: String,
        #[arg(long)]
        shared: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ProviderCommands {
    /// Show all built-in common provider presets (DeepSeek, OpenAI, Anthropic, Gemini, etc.).
    Presets,
    /// List configured providers on the running local Whale daemon.
    List,
    /// Add a built-in common provider preset (e.g. `openai`, `anthropic`, `gemini`, `openrouter`, `ollama`).
    AddPreset {
        /// Preset ID from `dive providers presets`.
        preset: String,
        /// Optional custom display name override.
        #[arg(long)]
        name: Option<String>,
        /// Optional Base URL override (e.g. proxy or self-hosted mirror).
        #[arg(long)]
        base_url: Option<String>,
        /// Optional API key (if omitted, falls back to the preset's environment variable).
        #[arg(long)]
        api_key: Option<String>,
        /// Optional model list override (repeatable or comma-separated).
        #[arg(long = "model", value_delimiter = ',')]
        models: Vec<String>,
        /// Do not switch the active provider to this newly added provider.
        #[arg(long, default_value_t = false)]
        no_activate: bool,
    },
    /// Add a custom OpenAI-compatible or Anthropic Messages provider.
    AddCustom {
        #[arg(long)]
        name: String,
        #[arg(long)]
        base_url: String,
        #[arg(long, value_enum, default_value = "openai")]
        protocol: CliProtocol,
        #[arg(long)]
        api_key: Option<String>,
        /// Model IDs (repeatable or comma-separated).
        #[arg(long = "model", value_delimiter = ',')]
        models: Vec<String>,
        /// Do not switch the active provider to this newly added provider.
        #[arg(long, default_value_t = false)]
        no_activate: bool,
    },
    /// Switch active provider (and optionally model).
    Use {
        provider_id: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Query a configured provider's `/models` endpoint to discover available models.
    Fetch { provider_id: String },
    /// Remove a configured provider.
    Remove { provider_id: String },
}

fn parse_islands(raw: &[String]) -> Result<Vec<IslandEndpoint>> {
    raw.iter()
        .enumerate()
        .map(|(idx, s)| {
            let url = s
                .parse()
                .with_context(|| format!("invalid island URL: {s}"))?;
            Ok(IslandEndpoint {
                name: format!("island-{}", idx + 1),
                url,
                region: None,
            })
        })
        .collect()
}

fn socket_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("dive.sock")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let cli = Cli::parse();
    let sock = socket_path(&cli.data_dir);

    match cli.command {
        Commands::Up {
            name,
            islands,
            offer_inference,
            deepseek_base_url,
            model,
        } => {
            std::fs::create_dir_all(&cli.data_dir)?;
            let parsed_islands = parse_islands(&islands)?;
            let keypair = WhaleKeypair::load_or_generate(&cli.data_dir.join("whale.key"))?;
            let store = open_default_store(Some(&cli.data_dir.join("dive.sqlite")))?;
            let api_key = std::env::var("DEEPSEEK_API_KEY").unwrap_or_default();

            let config = WhaleServerConfig {
                display_name: name,
                accent_color: "#38bdf8".into(),
                worktree_root: std::env::current_dir()?,
                islands: parsed_islands.clone(),
                allow_default_relays: parsed_islands.is_empty(),
                force_relay_only: false,
                offers_inference: offer_inference,
                deepseek: DeepSeekConfig::custom(deepseek_base_url, api_key, model),
                runtime_config_path: Some(cli.data_dir.join("runtime.json")),
            };
            let daemon = Arc::new(WhaleDaemon::new(keypair, config, store));
            let shared_net = Arc::new(RwLock::new(None));
            // Bind local IPC immediately so dive-ui loads sessions in milliseconds while
            // Iroh P2P/relay discovery finishes asynchronously in the background.
            let ipc_handle = spawn_ipc_server_with_shared_network(
                sock.clone(),
                daemon.clone(),
                shared_net.clone(),
            )?;

            let daemon_net = daemon.clone();
            let shared_net_bg = shared_net.clone();
            let allow_default_relays = islands.is_empty();
            tokio::spawn(async move {
                match daemon_net
                    .start_network(parsed_islands, allow_default_relays, false)
                    .await
                {
                    Ok(net) => {
                        println!("Whale online: {}", net.whale_id());
                        if let Ok(mut guard) = shared_net_bg.write() {
                            *guard = Some(Arc::new(net));
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "background Ocean mesh failed to bind");
                    }
                }
            });

            println!("Local IPC:    {}", sock.display());
            println!("Press Ctrl-C to surface and shut down.");
            tokio::signal::ctrl_c().await?;

            ipc_handle.abort();
            let _ = std::fs::remove_file(&sock);
            let net_opt = shared_net.write().ok().and_then(|mut g| g.take());
            if let Some(net) = net_opt
                && let Ok(owned_net) = Arc::try_unwrap(net)
            {
                owned_net.shutdown().await?;
            }
        }
        Commands::Island { bind } => {
            let island = IslandServer::spawn(IslandConfig { bind_addr: bind }).await?;
            println!(
                "Dive Island relay listening on http://{}",
                island.bound_addr()
            );
            println!("Press Ctrl-C to stop.");
            tokio::signal::ctrl_c().await?;
            island.shutdown().await?;
        }
        Commands::Ocean { action } => match action {
            OceanCommands::Create { name, islands } => {
                let parsed_islands = parse_islands(&islands)?;
                let keypair = WhaleKeypair::load_or_generate(&cli.data_dir.join("whale.key"))?;
                let invite = keypair.issue_invite(
                    OceanId::new(),
                    name,
                    vec![keypair.whale_id()],
                    parsed_islands,
                    Some(chrono::Duration::hours(24)),
                );
                println!("{}", serde_json::to_string_pretty(&invite)?);
            }
            OceanCommands::Inspect { invite } => {
                let raw = if std::path::Path::new(&invite).exists() {
                    std::fs::read_to_string(&invite)?
                } else {
                    invite
                };
                let parsed: OceanInvite = serde_json::from_str(&raw)?;
                verify_invite(&parsed, chrono::Utc::now())?;
                println!("Valid Ocean invite!");
                println!("  Ocean:   {} ({})", parsed.ocean_name, parsed.ocean_id);
                println!("  Issuer:  {}", parsed.issuer);
                println!("  Islands: {}", parsed.islands.len());
            }
        },
        Commands::Peers { action } => match action {
            PeerCommands::Grant {
                whale_id,
                role,
                allowed_repos,
            } => {
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::GrantPeer {
                        peer: WhaleId(whale_id.clone()),
                        role: role.into(),
                        allowed_repos,
                        require_host_approval: true,
                    },
                )
                .await
                .with_context(|| format!("failed to contact local daemon at {}", sock.display()))?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            PeerCommands::Revoke { whale_id } => {
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::RevokePeer {
                        peer: WhaleId(whale_id),
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
        },
        Commands::Threads { action } => match action {
            ThreadCommands::List => {
                let resp = call_local_ipc(&sock, &LocalIpcRequest::ListThreads).await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ThreadCommands::Create { title, shared } => {
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::CreateThread {
                        title,
                        worktree: None,
                        shared_in_ocean: shared,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
        },
        Commands::Providers { action } => match action {
            ProviderCommands::Presets => {
                for preset in builtin_provider_presets() {
                    let env_hint = preset.env_var.as_deref().unwrap_or("none (local/optional)");
                    println!(
                        "{:<12}  {:<20}  [{:<13}]  {}",
                        preset.id,
                        preset.name,
                        preset.protocol.short_label(),
                        preset.base_url
                    );
                    println!(
                        "              {} | env: {} | models: {}",
                        preset.description,
                        env_hint,
                        preset.default_models.join(", ")
                    );
                }
            }
            ProviderCommands::List => {
                let resp = call_local_ipc(&sock, &LocalIpcRequest::GetRuntimeSettings)
                    .await
                    .with_context(|| {
                        format!("failed to contact local daemon at {}", sock.display())
                    })?;
                match resp {
                    LocalIpcResponse::RuntimeSettings(snap) => {
                        for p in &snap.providers {
                            let active = if p.id == snap.active_provider_id {
                                "*"
                            } else {
                                " "
                            };
                            let key_state = if p.has_api_key { "key saved" } else { "no key" };
                            let kind = if p.preset_id.is_some() {
                                "preset"
                            } else {
                                "custom"
                            };
                            println!(
                                "{active} {:<16} {} [{} · {} · {}]",
                                p.id,
                                p.name,
                                p.protocol.short_label(),
                                kind,
                                key_state
                            );
                            println!("    url:    {}", p.base_url);
                            println!("    models: {}", p.models.join(", "));
                        }
                        println!(
                            "\nActive: {} / {} (effort: {}, sandbox: {})",
                            snap.active_provider_id,
                            snap.active_model,
                            snap.reasoning_effort.label(),
                            snap.sandbox_mode.label()
                        );
                    }
                    other => println!("{}", serde_json::to_string_pretty(&other)?),
                }
            }
            ProviderCommands::AddPreset {
                preset,
                name,
                base_url,
                api_key,
                models,
                no_activate,
            } => {
                let Some(meta) = find_provider_preset(&preset) else {
                    let valid: Vec<String> = builtin_provider_presets()
                        .into_iter()
                        .map(|p| p.id)
                        .collect();
                    bail!(
                        "unknown provider preset `{preset}`. Available presets: {}",
                        valid.join(", ")
                    );
                };
                let resolved_models = if models.is_empty() {
                    meta.default_models
                } else {
                    models
                };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::UpsertProvider {
                        id: String::new(),
                        name: name.unwrap_or(meta.name),
                        protocol: meta.protocol,
                        base_url: base_url.unwrap_or(meta.base_url),
                        api_key,
                        models: resolved_models,
                        preset_id: Some(meta.id),
                        make_active: !no_activate,
                    },
                )
                .await
                .with_context(|| format!("failed to contact local daemon at {}", sock.display()))?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ProviderCommands::AddCustom {
                name,
                base_url,
                protocol,
                api_key,
                models,
                no_activate,
            } => {
                if models.is_empty() {
                    bail!("at least one --model is required for a custom provider");
                }
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::UpsertProvider {
                        id: String::new(),
                        name,
                        protocol: protocol.into(),
                        base_url,
                        api_key,
                        models,
                        preset_id: None,
                        make_active: !no_activate,
                    },
                )
                .await
                .with_context(|| format!("failed to contact local daemon at {}", sock.display()))?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ProviderCommands::Use { provider_id, model } => {
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::SelectProvider { provider_id, model },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ProviderCommands::Fetch { provider_id } => {
                let settings = call_local_ipc(&sock, &LocalIpcRequest::GetRuntimeSettings).await?;
                let LocalIpcResponse::RuntimeSettings(snap) = settings else {
                    bail!("unexpected response fetching runtime settings: {settings:?}");
                };
                let Some(provider) = snap.providers.into_iter().find(|p| p.id == provider_id)
                else {
                    bail!("provider `{provider_id}` not found");
                };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::FetchProviderModels {
                        provider_id: Some(provider.id),
                        protocol: provider.protocol,
                        base_url: provider.base_url,
                        api_key: None,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ProviderCommands::Remove { provider_id } => {
                let resp =
                    call_local_ipc(&sock, &LocalIpcRequest::DeleteProvider { id: provider_id })
                        .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
        },
        Commands::Ping { whale_id, islands } => {
            let parsed_islands = parse_islands(&islands)?;
            let resp = call_local_ipc(
                &sock,
                &LocalIpcRequest::DialRemote {
                    peer: WhaleId(whale_id),
                    islands: parsed_islands,
                    request: RpcRequest::Ping,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Status => {
            if sock.exists()
                && let Ok(LocalIpcResponse::Status {
                    profile,
                    islands,
                    direct_addrs,
                }) = call_local_ipc(&sock, &LocalIpcRequest::Status).await
            {
                println!("Dive Whale Daemon (ONLINE)");
                println!("  Name:      {}", profile.display_name);
                println!("  WhaleId:   {}", profile.whale_id);
                println!("  Inference: {}", profile.offers_inference);
                println!("  Islands:   {}", islands.len());
                println!("  Addrs:     {:?}", direct_addrs);
                return Ok(());
            }
            println!(
                "Dive v{} — DeepSeek-native multiplayer Ocean harness (daemon offline)",
                env!("CARGO_PKG_VERSION")
            );
            println!(
                "  RPC ALPN:       {}",
                String::from_utf8_lossy(dive_proto::ALPN_RPC)
            );
            println!(
                "  Inference ALPN: {}",
                String::from_utf8_lossy(dive_proto::ALPN_INFERENCE)
            );
        }
        Commands::Trace { path, top, json } => {
            trace::run_trace_command(&path, top, json)?;
        }
    }

    Ok(())
}
