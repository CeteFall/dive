use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use dive_auth::{WhaleKeypair, verify_invite};
use dive_island::{IslandConfig, IslandServer};
use dive_proto::{
    IslandEndpoint, LocalIpcRequest, LocalIpcResponse, OceanId, OceanInvite, RolePreset,
    RpcRequest, WhaleId,
};
use dive_server::ipc::{call_local_ipc, spawn_ipc_server};
use dive_server::{DeepSeekConfig, WhaleDaemon, WhaleServerConfig, open_default_store};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "dive", version, about = "DeepSeek-native multiplayer Ocean harness")]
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
    /// Ping a remote Whale over the Ocean mesh (via local daemon IPC).
    Ping {
        whale_id: String,
        #[arg(long = "island")]
        islands: Vec<String>,
    },
    /// Query running local daemon status (or display protocol info if offline).
    Status,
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
            let net = Arc::new(
                daemon
                    .start_network(parsed_islands, islands.is_empty(), false)
                    .await?,
            );
            let ipc_handle = spawn_ipc_server(sock.clone(), daemon.clone(), Some(net.clone()))?;

            println!("Whale online: {}", net.whale_id());
            println!("Local IPC:    {}", sock.display());
            println!("Press Ctrl-C to surface and shut down.");
            tokio::signal::ctrl_c().await?;

            ipc_handle.abort();
            let _ = std::fs::remove_file(&sock);
            if let Ok(owned_net) = Arc::try_unwrap(net) {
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
            if sock.exists() {
                if let Ok(LocalIpcResponse::Status {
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
    }

    Ok(())
}
