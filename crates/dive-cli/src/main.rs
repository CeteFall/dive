use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use dive_acp::{AcpAgentSpec, AcpClient, AcpTurnTranslator, schema as acp};
use dive_auth::{WhaleKeypair, load_or_generate_remote_token, verify_invite};
use dive_harness::SandboxAcpClientHandler;
use dive_island::{IslandConfig, IslandServer};
use dive_proto::{
    DEFAULT_REMOTE_PORT, IslandEndpoint, LocalIpcRequest, LocalIpcResponse, OceanId, OceanInvite,
    ProviderProtocol, ReasoningEffort, RolePreset, RpcRequest, SandboxMode, ThreadHandoffExport,
    ThreadId, ThreadReadView, TurnId, TurnStreamChunk, WhaleId, builtin_provider_presets,
    find_provider_preset,
};
use dive_sandbox::SandboxPolicy;
use dive_server::ipc::{
    call_local_ipc, spawn_ipc_server_with_shared_network, spawn_tcp_ipc_server,
};
use dive_server::{DeepSeekConfig, WhaleDaemon, WhaleServerConfig, open_default_store};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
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
    OpenaiResponses,
    Anthropic,
}

impl From<CliProtocol> for ProviderProtocol {
    fn from(p: CliProtocol) -> Self {
        match p {
            CliProtocol::Openai => ProviderProtocol::OpenAiCompatible,
            CliProtocol::OpenaiResponses => ProviderProtocol::OpenAiResponses,
            CliProtocol::Anthropic => ProviderProtocol::Anthropic,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSandboxMode {
    ReadOnly,
    Worktree,
    FullAccess,
}

impl From<CliSandboxMode> for SandboxMode {
    fn from(m: CliSandboxMode) -> Self {
        match m {
            CliSandboxMode::ReadOnly => SandboxMode::ReadOnly,
            CliSandboxMode::Worktree => SandboxMode::WorktreeOnly,
            CliSandboxMode::FullAccess => SandboxMode::FullAccess,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliEffort {
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl From<CliEffort> for ReasoningEffort {
    fn from(e: CliEffort) -> Self {
        match e {
            CliEffort::Off => ReasoningEffort::Off,
            CliEffort::Low => ReasoningEffort::Low,
            CliEffort::Medium => ReasoningEffort::Medium,
            CliEffort::High => ReasoningEffort::High,
            CliEffort::Max => ReasoningEffort::Max,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Agent Client Protocol (ACP v1) server & client commands.
    /// Running `dive acp` with no subcommand starts Dive's core harness as an ACP stdio Agent.
    Acp {
        #[command(subcommand)]
        action: Option<AcpCommands>,
        /// Optional model override when running `dive acp` directly as a stdio ACP server.
        #[arg(long)]
        model: Option<String>,
        /// Optional reasoning effort override (`off`, `low`, `medium`, `high`, `max`).
        #[arg(long, value_enum)]
        effort: Option<CliEffort>,
        /// Optional sandbox mode (`read-only`, `worktree`, `full-access`).
        #[arg(long, value_enum)]
        sandbox: Option<CliSandboxMode>,
        /// Use an ephemeral in-memory session store instead of `.dive/dive.sqlite`.
        #[arg(long, default_value_t = false)]
        ephemeral: bool,
    },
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
        /// Enable token-authenticated remote desktop access on `0.0.0.0:7420` (unless `--listen` is given).
        #[arg(long, default_value_t = false)]
        remote: bool,
        /// Bind address for token-authenticated remote control-plane TCP listener (e.g. `0.0.0.0:7420` or `127.0.0.1:7420`).
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Explicit auth token for remote TCP access (defaults to `DIVE_REMOTE_TOKEN` or persisted `<data-dir>/remote.token`).
        #[arg(long)]
        remote_token: Option<String>,
    },
    /// Inspect remote access pairing URI and token for connecting desktop clients.
    Remote {
        #[command(subcommand)]
        action: RemoteCommands,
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
    #[command(visible_alias = "thread")]
    Threads {
        #[command(subcommand)]
        action: ThreadCommands,
    },
    /// Manage Git worktrees for isolated coding sessions.
    Worktrees {
        #[command(subcommand)]
        action: WorktreeCommands,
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
}

#[derive(Debug, Subcommand)]
enum AcpCommands {
    /// Serve Dive's core model-facing harness over stdio as an ACP v1 Agent.
    Serve {
        /// Optional model override.
        #[arg(long)]
        model: Option<String>,
        /// Optional reasoning effort override.
        #[arg(long, value_enum)]
        effort: Option<CliEffort>,
        /// Optional sandbox mode override.
        #[arg(long, value_enum)]
        sandbox: Option<CliSandboxMode>,
        /// Use an ephemeral in-memory session store instead of `.dive/dive.sqlite`.
        #[arg(long, default_value_t = false)]
        ephemeral: bool,
    },
    /// Run a prompt against any external ACP harness (agy, pi, opencode, codex, claude, or custom).
    Run {
        /// Configured ACP provider ID or built-in preset (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini-acp`, `dive-acp`).
        #[arg(long)]
        agent: Option<String>,
        /// Arbitrary ACP agent executable path/name (bypasses presets so any ACP harness works).
        #[arg(long)]
        cmd: Option<String>,
        /// CLI arguments passed to the ACP agent subprocess (repeatable).
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment variable overrides in `KEY=VALUE` format (repeatable).
        #[arg(long = "env")]
        env: Vec<String>,
        /// Working directory for the ACP session (defaults to current directory).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Optional model config option to request from the ACP agent.
        #[arg(long)]
        model: Option<String>,
        /// Optional session mode ID to request from the ACP agent.
        #[arg(long)]
        mode: Option<String>,
        /// Sandbox policy for reverse fs/terminal/permission callbacks.
        #[arg(long, value_enum, default_value = "worktree")]
        sandbox: CliSandboxMode,
        /// Prompt text to send to the ACP agent.
        prompt: String,
    },
    /// Probe an external ACP harness (`initialize` + `session/new`) and print its capabilities and models.
    Probe {
        /// Configured ACP provider ID or built-in preset (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini-acp`, `dive-acp`).
        #[arg(long)]
        agent: Option<String>,
        /// Arbitrary ACP agent executable path/name.
        #[arg(long)]
        cmd: Option<String>,
        /// CLI arguments passed to the ACP agent subprocess (repeatable).
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment variable overrides in `KEY=VALUE` format (repeatable).
        #[arg(long = "env")]
        env: Vec<String>,
        /// Working directory for `session/new` (defaults to current directory).
        #[arg(long)]
        cwd: Option<PathBuf>,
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
enum RemoteCommands {
    /// Print the running daemon's multi-route remote pairing URI (`dive-env://...`) for `dive-ui`.
    Info,
    /// Print (or initialize) the persisted remote control-plane auth token.
    Token,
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliThreadReadView {
    Messages,
    Activity,
}

impl From<CliThreadReadView> for ThreadReadView {
    fn from(v: CliThreadReadView) -> Self {
        match v {
            CliThreadReadView::Messages => ThreadReadView::Messages,
            CliThreadReadView::Activity => ThreadReadView::Activity,
        }
    }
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
        /// Provision a fresh Dive-managed isolated Git worktree for this thread.
        #[arg(long, default_value_t = false)]
        worktree: bool,
        /// Optional branch name for the new Git worktree (implies --worktree).
        #[arg(long)]
        branch: Option<String>,
        /// Optional base Git ref (e.g. origin/main, main, HEAD) when creating a worktree.
        #[arg(long)]
        base: Option<String>,
        /// Repository / project directory (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Read a Thread's paginated timeline or recover an omitted Context Handoff item (`item_id` + `text_offset`).
    Read {
        /// Thread UUID.
        thread_id: String,
        #[arg(long, value_enum, default_value = "messages")]
        view: CliThreadReadView,
        #[arg(long)]
        item_id: Option<String>,
        #[arg(long)]
        after_position: Option<i64>,
        #[arg(long)]
        before_position: Option<usize>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long = "max-chars")]
        max_chars_per_item: Option<usize>,
        #[arg(long)]
        text_offset: Option<usize>,
    },
    /// Fork a Thread into a new child thread with fresh provider bindings.
    Fork {
        thread_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        up_to_event: Option<usize>,
    },
    /// Merge a forked Thread's delta back into its parent thread via a ForkDelta handoff.
    MergeBack {
        source_thread_id: String,
        #[arg(long)]
        target_thread_id: Option<String>,
    },
    /// Start a fresh context boundary (`/clear`) on a Thread and evict its live ACP sessions.
    Clear { thread_id: String },
    /// Export a portable Context Handoff JSON bundle for moving a Thread across machines.
    Export {
        thread_id: String,
        #[arg(long)]
        continuation_prompt: Option<String>,
    },
    /// Import a portable Context Handoff JSON bundle (file path or inline JSON) as a new Thread.
    Import {
        bundle: String,
        #[arg(long)]
        worktree: Option<String>,
        #[arg(long)]
        project_root: Option<String>,
        #[arg(long)]
        source_label: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum WorktreeCommands {
    /// List all Git worktrees and candidate base branches for a repository.
    List {
        /// Repository path (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Create a new Dive-managed isolated Git worktree.
    Create {
        /// Repository path (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Branch name to create (or checkout if an unattached local branch exists).
        #[arg(long)]
        branch: Option<String>,
        /// Base Git ref to branch from (defaults to HEAD).
        #[arg(long)]
        base: Option<String>,
    },
    /// Safely remove a linked Git worktree (never removes the primary checkout).
    Remove {
        /// Path to the linked Git worktree directory.
        worktree_path: PathBuf,
        /// Repository path (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Remove even if the worktree contains uncommitted changes.
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Also delete the worktree's branch after removing the directory.
        #[arg(long, default_value_t = false)]
        delete_branch: bool,
    },
    /// Prune stale Git worktree administrative metadata.
    Prune {
        /// Repository path (defaults to current working directory).
        #[arg(long)]
        repo: Option<PathBuf>,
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
        /// Optional provider-level context window override (e.g. `1048576`, `1M`, `200k`).
        #[arg(long)]
        context_window: Option<String>,
        /// Optional default max output tokens per completion step (e.g. `65536`, `16k`).
        #[arg(long)]
        max_output_tokens: Option<String>,
        /// Optional ACP executable command override (for ACP harness presets).
        #[arg(long)]
        cmd: Option<String>,
        /// Optional ACP arguments override (repeatable, for ACP harness presets).
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Do not switch the active provider to this newly added provider.
        #[arg(long, default_value_t = false)]
        no_activate: bool,
    },
    /// Add any custom external ACP harness (command + args + env) to the local Whale daemon.
    AddAcp {
        /// Display name (e.g. "My Custom Harness", "OpenCode", "Codex").
        #[arg(long)]
        name: String,
        /// Executable path or binary name on PATH (e.g. `opencode`, `agy`, `pi-acp`, `codex-acp`, `claude-code-acp`, `npx`).
        #[arg(long)]
        cmd: String,
        /// CLI arguments passed to the ACP subprocess (repeatable).
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment variables in `KEY=VALUE` format (repeatable).
        #[arg(long = "env")]
        env: Vec<String>,
        /// Optional model IDs exposed by the ACP harness (defaults to `default`).
        #[arg(long = "model", value_delimiter = ',')]
        models: Vec<String>,
        /// Do not switch the active provider to this newly added ACP harness.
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
        /// Optional provider-level context window override (e.g. `1048576`, `1M`, `200k`).
        #[arg(long)]
        context_window: Option<String>,
        /// Optional default max output tokens per completion step (e.g. `65536`, `16k`).
        #[arg(long)]
        max_output_tokens: Option<String>,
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

fn parse_env_pairs(raw: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in raw {
        let Some((k, v)) = item.split_once('=') else {
            bail!("invalid --env `{item}` (expected KEY=VALUE)");
        };
        let key = k.trim();
        if key.is_empty() {
            bail!("invalid --env `{item}`: key cannot be empty");
        }
        map.insert(key.to_string(), v.to_string());
    }
    Ok(map)
}

async fn resolve_cli_acp_spec(
    sock: &std::path::Path,
    agent: Option<&str>,
    cmd: Option<&str>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
) -> Result<(String, AcpAgentSpec)> {
    if let Some(c) = cmd.map(str::trim).filter(|s| !s.is_empty()) {
        let spec = AcpAgentSpec::new(c)
            .with_args(args)
            .with_env(env)
            .with_cwd(cwd);
        return Ok((c.to_string(), spec));
    }
    let Some(needle) = agent.map(str::trim).filter(|s| !s.is_empty()) else {
        bail!("provide either --agent <preset-or-id> or --cmd <executable>");
    };

    // 1. Check running daemon's configured ACP providers if available.
    if sock.exists()
        && let Ok(LocalIpcResponse::RuntimeSettings(snap)) =
            call_local_ipc(sock, &LocalIpcRequest::GetRuntimeSettings).await
        && let Some(found) = snap.providers.into_iter().find(|p| {
            p.protocol.is_acp()
                && (p.id.eq_ignore_ascii_case(needle) || p.name.eq_ignore_ascii_case(needle))
        })
        && let Some(found_cmd) = found.acp_command
    {
        let mut merged_env = found.acp_env;
        merged_env.extend(env);
        let final_args = if args.is_empty() {
            found.acp_args
        } else {
            args
        };
        let spec = AcpAgentSpec::new(found_cmd)
            .with_args(final_args)
            .with_env(merged_env)
            .with_cwd(cwd);
        return Ok((found.name, spec));
    }

    // 2. Check built-in ACP presets.
    if let Some(preset) = find_provider_preset(needle)
        && preset.protocol.is_acp()
        && let Some(preset_cmd) = preset.acp_command
    {
        let final_args = if args.is_empty() {
            preset.acp_args
        } else {
            args
        };
        let spec = AcpAgentSpec::new(preset_cmd)
            .with_args(final_args)
            .with_env(env)
            .with_cwd(cwd);
        return Ok((preset.name, spec));
    }

    bail!(
        "unknown ACP agent `{needle}`. Use a built-in preset (`agy`, `pi`, `opencode`, `codex`, `claude`, `gemini-acp`, `dive-acp`), a configured provider ID, or pass --cmd <binary>."
    )
}

async fn run_acp_stdio_server(
    data_dir: &std::path::Path,
    model: Option<String>,
    effort: Option<CliEffort>,
    sandbox: Option<CliSandboxMode>,
    ephemeral: bool,
) -> Result<()> {
    let keypair = if ephemeral {
        WhaleKeypair::generate()
    } else {
        std::fs::create_dir_all(data_dir)?;
        WhaleKeypair::load_or_generate(&data_dir.join("whale.key"))?
    };
    let store: Arc<dyn dive_store::EventStore> = if ephemeral {
        Arc::new(dive_store::SqliteStore::open_in_memory()?)
    } else {
        open_default_store(Some(&data_dir.join("dive.sqlite")))?
    };
    let runtime_path = data_dir.join("runtime.json");
    let api_key = std::env::var("DEEPSEEK_API_KEY").unwrap_or_default();
    let config = WhaleServerConfig {
        display_name: "dive-acp".into(),
        accent_color: "#38bdf8".into(),
        worktree_root: std::env::current_dir()?,
        islands: vec![],
        allow_default_relays: false,
        force_relay_only: false,
        offers_inference: false,
        deepseek: DeepSeekConfig::custom(
            "https://api.deepseek.com/v1",
            api_key,
            model
                .clone()
                .unwrap_or_else(|| "deepseek-reasoner".to_string()),
        ),
        runtime_config_path: (!ephemeral || runtime_path.exists()).then_some(runtime_path),
    };
    let daemon = WhaleDaemon::new(keypair, config, store);
    let backend = daemon.build_core_acp_backend(
        model,
        effort.map(Into::into),
        sandbox.map(Into::into),
    );
    backend.serve_stdio().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // CRITICAL for ACP stdio: `dive acp` / `dive acp serve` uses stdout strictly for
    // JSON-RPC 2.0 NDJSON frames, so route all tracing output to stderr.
    let is_acp_stdio = matches!(
        cli.command,
        Commands::Acp {
            action: None | Some(AcpCommands::Serve { .. }),
            ..
        }
    );
    if is_acp_stdio {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_env_filter(EnvFilter::from_default_env().add_directive("warn".parse()?))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
            .init();
    }

    let sock = socket_path(&cli.data_dir);

    match cli.command {
        Commands::Acp {
            action,
            model,
            effort,
            sandbox,
            ephemeral,
        } => match action {
            None => {
                run_acp_stdio_server(&cli.data_dir, model, effort, sandbox, ephemeral).await?;
            }
            Some(AcpCommands::Serve {
                model: sub_model,
                effort: sub_effort,
                sandbox: sub_sandbox,
                ephemeral: sub_ephemeral,
            }) => {
                run_acp_stdio_server(
                    &cli.data_dir,
                    sub_model.or(model),
                    sub_effort.or(effort),
                    sub_sandbox.or(sandbox),
                    sub_ephemeral || ephemeral,
                )
                .await?;
            }
            Some(AcpCommands::Probe {
                agent,
                cmd,
                args,
                env,
                cwd,
            }) => {
                let cwd = cwd.unwrap_or(std::env::current_dir()?);
                let env_map = parse_env_pairs(&env)?;
                let (label, spec) =
                    resolve_cli_acp_spec(&sock, agent.as_deref(), cmd.as_deref(), args, env_map, cwd.clone())
                        .await?;
                let probe = AcpClient::probe(&spec, cwd, Duration::from_secs(20)).await?;
                println!("ACP Agent Probe: {label}");
                println!("  Command:          {} {}", spec.command, spec.args.join(" "));
                println!("  Protocol Version: {}", probe.protocol_version);
                if let Some(info) = &probe.agent_info {
                    println!(
                        "  Agent Info:       {} ({}) v{}",
                        info.title.as_deref().unwrap_or(&info.name),
                        info.name,
                        info.version
                    );
                }
                println!(
                    "  Capabilities:     loadSession={}, image={}, embeddedContext={}",
                    probe.agent_capabilities.load_session,
                    probe.agent_capabilities.prompt_capabilities.image,
                    probe.agent_capabilities.prompt_capabilities.embedded_context
                );
                if let Some(modes) = &probe.modes {
                    let ids: Vec<&str> = modes
                        .available_modes
                        .iter()
                        .map(|m| m.id.0.as_ref())
                        .collect();
                    println!(
                        "  Modes:            current={} | available=[{}]",
                        modes.current_mode_id,
                        ids.join(", ")
                    );
                }
                if !probe.models.is_empty() {
                    println!("  Models:           {}", probe.models.join(", "));
                }
                if !probe.config_options.is_empty() {
                    let ids: Vec<&str> = probe
                        .config_options
                        .iter()
                        .map(|c| c.id.0.as_ref())
                        .collect();
                    println!("  Config Options:   {}", ids.join(", "));
                }
            }
            Some(AcpCommands::Run {
                agent,
                cmd,
                args,
                env,
                cwd,
                model,
                mode,
                sandbox,
                prompt,
            }) => {
                let cwd = cwd.unwrap_or(std::env::current_dir()?);
                let env_map = parse_env_pairs(&env)?;
                let (label, spec) =
                    resolve_cli_acp_spec(&sock, agent.as_deref(), cmd.as_deref(), args, env_map, cwd.clone())
                        .await?;
                let sb_mode: SandboxMode = sandbox.into();
                let policy = match sb_mode {
                    SandboxMode::ReadOnly => SandboxPolicy::read_only(cwd.clone()),
                    SandboxMode::WorktreeOnly => SandboxPolicy::strict(cwd.clone()),
                    SandboxMode::FullAccess => SandboxPolicy::full_access(cwd.clone()),
                };
                let client =
                    AcpClient::spawn(&spec, Arc::new(SandboxAcpClientHandler::new(policy))).await?;
                let init = client.initialize().await?;
                if let Some(info) = &init.agent_info {
                    eprintln!(
                        "[acp] connected to {} v{} ({label})",
                        info.title.as_deref().unwrap_or(&info.name),
                        info.version
                    );
                }
                let sess = client.new_session(cwd).await?;
                if let Some(m) = mode {
                    let _ = client.set_mode(sess.session_id.clone(), m).await;
                }
                if let Some(m) = model
                    && !m.eq_ignore_ascii_case("default")
                {
                    let _ = client
                        .set_config_option(sess.session_id.clone(), "model", m.as_str())
                        .await;
                }

                let mut translator = AcpTurnTranslator::new(ThreadId::new(), TurnId::new());
                let outcome = client
                    .prompt_streaming(
                        &sess.session_id,
                        vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
                        |upd| {
                            let (chunks, _) = translator.on_update(&upd);
                            for ch in chunks {
                                match ch {
                                    TurnStreamChunk::ContentDelta(t) => {
                                        print!("{t}");
                                        let _ = std::io::stdout().flush();
                                    }
                                    TurnStreamChunk::ToolInvoked(tc) => {
                                        eprintln!("\n[tool] {} ({})", tc.name, tc.id);
                                    }
                                    TurnStreamChunk::ToolCompleted(res) => {
                                        let status = if res.is_error { "ERR" } else { "OK" };
                                        eprintln!("[tool] {} -> {status}", res.name);
                                    }
                                    TurnStreamChunk::ContextHandoff(h) => {
                                        eprintln!(
                                            "\n[handoff] {} -> {} ({} items, {} omitted)",
                                            h.strategy.label(),
                                            h.to_provider,
                                            h.selected_items,
                                            h.omitted_items
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        },
                    )
                    .await?;
                println!();
                eprintln!("[acp] finished ({:?})", outcome.stop_reason);
                client.shutdown().await;
            }
        },
        Commands::Up {
            name,
            islands,
            offer_inference,
            deepseek_base_url,
            model,
            remote,
            listen,
            remote_token,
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

            let effective_listen = listen.or_else(|| {
                remote.then(|| SocketAddr::from(([0, 0, 0, 0], DEFAULT_REMOTE_PORT)))
            });
            let tcp_handle = if let Some(bind_addr) = effective_listen {
                let token = match remote_token
                    .or_else(|| std::env::var("DIVE_REMOTE_TOKEN").ok())
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                {
                    Some(t) => t,
                    None => load_or_generate_remote_token(&cli.data_dir.join("remote.token"))?,
                };
                let (bound_addr, handle) = spawn_tcp_ipc_server(
                    bind_addr,
                    token,
                    daemon.clone(),
                    shared_net.clone(),
                )?;
                let bundle = daemon.remote_pairing_bundle();
                println!("Remote TCP:   {bound_addr}");
                if let Ok(uri) = bundle.encode_uri() {
                    println!("Pairing URI:  {uri}");
                }
                for route in &bundle.routes {
                    println!(
                        "  Route:      [{}] {} -> {}",
                        route.kind.badge_label(),
                        route.label,
                        route.kind.endpoint_summary()
                    );
                }
                Some(handle)
            } else {
                None
            };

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
            if let Some(h) = tcp_handle {
                h.abort();
            }
            let _ = std::fs::remove_file(&sock);
            let net_opt = shared_net.write().ok().and_then(|mut g| g.take());
            if let Some(net) = net_opt
                && let Ok(owned_net) = Arc::try_unwrap(net)
            {
                owned_net.shutdown().await?;
            }
        }
        Commands::Remote { action } => match action {
            RemoteCommands::Info => {
                let resp = call_local_ipc(&sock, &LocalIpcRequest::GetRemotePairingInfo)
                    .await
                    .with_context(|| {
                        format!("failed to contact local daemon at {}", sock.display())
                    })?;
                match resp {
                    LocalIpcResponse::RemotePairingInfo(bundle) => {
                        println!("Environment:  {}", bundle.name);
                        if let Some(wid) = &bundle.whale_id {
                            println!("WhaleId:      {wid}");
                        }
                        if bundle.auth_token.is_some() {
                            println!("TCP Auth:     token configured");
                        } else {
                            println!(
                                "TCP Auth:     not listening (restart with `dive up --remote` or `--listen 0.0.0.0:7420`)"
                            );
                        }
                        for route in &bundle.routes {
                            println!(
                                "  Route:      [{}] {} -> {}",
                                route.kind.badge_label(),
                                route.label,
                                route.kind.endpoint_summary()
                            );
                        }
                        if let Ok(uri) = bundle.encode_uri() {
                            println!("\nPairing URI (paste into Dive Desktop -> Settings -> Environments):\n{uri}");
                        }
                    }
                    other => println!("{}", serde_json::to_string_pretty(&other)?),
                }
            }
            RemoteCommands::Token => {
                let token = load_or_generate_remote_token(&cli.data_dir.join("remote.token"))?;
                println!("{token}");
            }
        },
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
            ThreadCommands::Create {
                title,
                shared,
                worktree,
                branch,
                base,
                repo,
            } => {
                let create_wt = worktree || branch.is_some() || base.is_some();
                let repo_path = match repo {
                    Some(p) => Some(p.display().to_string()),
                    None if create_wt => Some(std::env::current_dir()?.display().to_string()),
                    None => None,
                };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::CreateThread {
                        title,
                        worktree: repo_path.clone(),
                        project_root: if create_wt { repo_path } else { None },
                        worktree_branch: branch,
                        managed_worktree: false,
                        create_worktree: create_wt,
                        base_ref: base,
                        shared_in_ocean: shared,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ThreadCommands::Read {
                thread_id,
                view,
                item_id,
                after_position,
                before_position,
                limit,
                max_chars_per_item,
                text_offset,
            } => {
                let tid = ThreadId(uuid::Uuid::parse_str(&thread_id).context("invalid thread UUID")?);
                let proto_view: ThreadReadView = view.into();
                match call_local_ipc(
                    &sock,
                    &LocalIpcRequest::ReadThread {
                        thread_id: tid,
                        view: proto_view,
                        item_id: item_id.clone(),
                        after_position,
                        before_position,
                        limit,
                        max_chars_per_item,
                        text_offset,
                    },
                )
                .await
                {
                    Ok(LocalIpcResponse::ThreadRead(resp)) => {
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    }
                    Ok(LocalIpcResponse::Error(e)) => bail!("{}: {}", e.code, e.message),
                    _ => {
                        // Offline fallback: read directly from local SQLite store so external
                        // ACP harnesses can always recover omitted handoff items.
                        let store = open_default_store(Some(&cli.data_dir.join("dive.sqlite")))?;
                        let thread = store
                            .get_thread(tid)?
                            .ok_or_else(|| anyhow::anyhow!("thread `{thread_id}` not found"))?;
                        let events = store.load_events_with_seq(tid)?;
                        let resp = dive_harness::read_thread_timeline(
                            thread,
                            &events,
                            &dive_harness::ThreadReadQuery {
                                view: proto_view,
                                item_id,
                                after_position,
                                before_position,
                                limit,
                                max_chars_per_item,
                                text_offset,
                            },
                        );
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    }
                }
            }
            ThreadCommands::Fork {
                thread_id,
                title,
                up_to_event,
            } => {
                let tid = ThreadId(uuid::Uuid::parse_str(&thread_id).context("invalid thread UUID")?);
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::ForkThread {
                        thread_id: tid,
                        title,
                        up_to_event_index: up_to_event,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ThreadCommands::MergeBack {
                source_thread_id,
                target_thread_id,
            } => {
                let src = ThreadId(
                    uuid::Uuid::parse_str(&source_thread_id).context("invalid source thread UUID")?,
                );
                let dst = match target_thread_id {
                    Some(s) => Some(ThreadId(
                        uuid::Uuid::parse_str(&s).context("invalid target thread UUID")?,
                    )),
                    None => None,
                };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::MergeBackThread {
                        source_thread_id: src,
                        target_thread_id: dst,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ThreadCommands::Clear { thread_id } => {
                let tid = ThreadId(uuid::Uuid::parse_str(&thread_id).context("invalid thread UUID")?);
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::ClearThreadContext { thread_id: tid },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ThreadCommands::Export {
                thread_id,
                continuation_prompt,
            } => {
                let tid = ThreadId(uuid::Uuid::parse_str(&thread_id).context("invalid thread UUID")?);
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::ExportThreadHandoff {
                        thread_id: tid,
                        continuation_prompt,
                    },
                )
                .await?;
                match resp {
                    LocalIpcResponse::ThreadHandoffExported(export) => {
                        println!("{}", serde_json::to_string_pretty(&export)?);
                    }
                    other => println!("{}", serde_json::to_string_pretty(&other)?),
                }
            }
            ThreadCommands::Import {
                bundle,
                worktree,
                project_root,
                source_label,
            } => {
                let raw = if std::path::Path::new(&bundle).exists() {
                    std::fs::read_to_string(&bundle)?
                } else {
                    bundle
                };
                let export: ThreadHandoffExport =
                    serde_json::from_str(&raw).context("failed to parse handoff export JSON")?;
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::ImportThread {
                        export,
                        worktree,
                        project_root,
                        source_label,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
        },
        Commands::Worktrees { action } => {
            let resolve_repo = |repo: Option<PathBuf>| -> Result<PathBuf> {
                match repo {
                    Some(p) => Ok(p),
                    None => std::env::current_dir().context("failed to read current directory"),
                }
            };
            let managed_root = cli.data_dir.join("worktrees");
            match action {
                WorktreeCommands::List { repo, json } => {
                    let repo_path = resolve_repo(repo)?;
                    let snap = match call_local_ipc(
                        &sock,
                        &LocalIpcRequest::ListWorktrees {
                            project_path: repo_path.display().to_string(),
                        },
                    )
                    .await
                    {
                        Ok(LocalIpcResponse::Worktrees(s)) => s,
                        Ok(LocalIpcResponse::Error(e)) => bail!("{}: {}", e.code, e.message),
                        _ => dive_server::worktree::list_worktrees(&repo_path, &managed_root)
                            .map_err(|e| anyhow::anyhow!(e))?,
                    };
                    if json {
                        println!("{}", serde_json::to_string_pretty(&snap)?);
                    } else {
                        println!("Repository: {}", snap.repo_root);
                        if let Some(ref def) = snap.default_branch {
                            println!("Default:    {def}");
                        }
                        for wt in &snap.worktrees {
                            let role = if wt.is_main {
                                "main"
                            } else if wt.is_managed {
                                "managed"
                            } else {
                                "linked"
                            };
                            let dirty = if wt.is_dirty { " [dirty]" } else { "" };
                            let br = wt.branch.as_deref().unwrap_or("(detached)");
                            println!(
                                "  {:<8} {:<24} {}  {}{}",
                                role, br, wt.head_sha, wt.path, dirty
                            );
                        }
                    }
                }
                WorktreeCommands::Create { repo, branch, base } => {
                    let repo_path = resolve_repo(repo)?;
                    let info = match call_local_ipc(
                        &sock,
                        &LocalIpcRequest::CreateWorktree {
                            project_path: repo_path.display().to_string(),
                            branch: branch.clone(),
                            base_ref: base.clone(),
                        },
                    )
                    .await
                    {
                        Ok(LocalIpcResponse::WorktreeCreated(info)) => info,
                        Ok(LocalIpcResponse::Error(e)) => bail!("{}: {}", e.code, e.message),
                        _ => dive_server::worktree::create_worktree(
                            &repo_path,
                            &managed_root,
                            branch.as_deref(),
                            base.as_deref(),
                            None,
                        )
                        .map_err(|e| anyhow::anyhow!(e))?,
                    };
                    println!("{}", serde_json::to_string_pretty(&info)?);
                }
                WorktreeCommands::Remove {
                    worktree_path,
                    repo,
                    force,
                    delete_branch,
                } => {
                    let repo_path = resolve_repo(repo)?;
                    let res = match call_local_ipc(
                        &sock,
                        &LocalIpcRequest::RemoveWorktree {
                            project_path: repo_path.display().to_string(),
                            worktree_path: worktree_path.display().to_string(),
                            force,
                            delete_branch,
                        },
                    )
                    .await
                    {
                        Ok(LocalIpcResponse::Ok) => Ok(()),
                        Ok(LocalIpcResponse::Error(e)) => {
                            Err(anyhow::anyhow!("{}: {}", e.code, e.message))
                        }
                        _ => dive_server::worktree::remove_worktree(
                            &repo_path,
                            &managed_root,
                            &worktree_path,
                            force,
                            delete_branch,
                        )
                        .map_err(|e| anyhow::anyhow!(e)),
                    };
                    res?;
                    println!("Removed worktree: {}", worktree_path.display());
                }
                WorktreeCommands::Prune { repo } => {
                    let repo_path = resolve_repo(repo)?;
                    let res = match call_local_ipc(
                        &sock,
                        &LocalIpcRequest::PruneWorktrees {
                            project_path: repo_path.display().to_string(),
                        },
                    )
                    .await
                    {
                        Ok(LocalIpcResponse::Ok) => Ok(()),
                        Ok(LocalIpcResponse::Error(e)) => {
                            Err(anyhow::anyhow!("{}: {}", e.code, e.message))
                        }
                        _ => dive_server::worktree::prune_worktrees(&repo_path)
                            .map_err(|e| anyhow::anyhow!(e)),
                    };
                    res?;
                    println!("Pruned stale worktree metadata in {}", repo_path.display());
                }
            }
        }
        Commands::Providers { action } => match action {
            ProviderCommands::Presets => {
                for preset in builtin_provider_presets() {
                    let target = if preset.protocol.is_acp() {
                        let cmd = preset.acp_command.as_deref().unwrap_or("");
                        if preset.acp_args.is_empty() {
                            cmd.to_string()
                        } else {
                            format!("{cmd} {}", preset.acp_args.join(" "))
                        }
                    } else {
                        preset.base_url.clone()
                    };
                    let env_hint = preset.env_var.as_deref().unwrap_or("none (local/optional)");
                    println!(
                        "{:<12}  {:<20}  [{:<13}]  {}",
                        preset.id,
                        preset.name,
                        preset.protocol.short_label(),
                        target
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
                            let key_state = if p.protocol.is_acp() {
                                "acp stdio"
                            } else if p.has_api_key {
                                "key saved"
                            } else {
                                "no key"
                            };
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
                            if p.protocol.is_acp() {
                                let cmd = p.acp_command.as_deref().unwrap_or("(unset)");
                                if p.acp_args.is_empty() {
                                    println!("    cmd:    {cmd}");
                                } else {
                                    println!("    cmd:    {cmd} {}", p.acp_args.join(" "));
                                }
                            } else {
                                println!("    url:    {}", p.base_url);
                            }
                            println!("    models: {}", p.models.join(", "));
                            if p.context_window.is_some()
                                || p.max_output_tokens.is_some()
                                || !p.model_context_windows.is_empty()
                            {
                                let cw = p
                                    .context_window
                                    .map(|w| w.to_string())
                                    .unwrap_or_else(|| "auto".into());
                                let mo = p
                                    .max_output_tokens
                                    .map(|m| m.to_string())
                                    .unwrap_or_else(|| "auto".into());
                                println!(
                                    "    limits: context_window={cw}, max_output_tokens={mo}{}",
                                    if p.model_context_windows.is_empty() {
                                        String::new()
                                    } else {
                                        format!(
                                            " (+{} per-model override(s))",
                                            p.model_context_windows.len()
                                        )
                                    }
                                );
                            }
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
                context_window,
                max_output_tokens,
                cmd,
                args,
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
                let parsed_cw = match context_window.as_deref() {
                    Some(raw) => Some(
                        dive_proto::parse_token_count_shorthand(raw)
                            .ok_or_else(|| anyhow::anyhow!("invalid --context-window `{raw}`"))?,
                    ),
                    None => None,
                };
                let parsed_max_out = match max_output_tokens.as_deref() {
                    Some(raw) => {
                        let v = dive_proto::parse_token_count_shorthand(raw)
                            .and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| {
                                anyhow::anyhow!("invalid --max-output-tokens `{raw}`")
                            })?;
                        Some(v)
                    }
                    None => None,
                };
                let resolved_models = if models.is_empty() {
                    meta.default_models
                } else {
                    models
                };
                let resolved_cmd = cmd.or(meta.acp_command);
                let resolved_args = if args.is_empty() { meta.acp_args } else { args };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::UpsertProvider {
                        id: String::new(),
                        name: name.unwrap_or(meta.name),
                        protocol: meta.protocol,
                        base_url: base_url.unwrap_or(meta.base_url),
                        api_key,
                        models: resolved_models,
                        model_protocols: BTreeMap::new(),
                        preset_id: Some(meta.id),
                        context_window: parsed_cw,
                        max_output_tokens: parsed_max_out,
                        acp_command: resolved_cmd,
                        acp_args: resolved_args,
                        acp_env: BTreeMap::new(),
                        make_active: !no_activate,
                    },
                )
                .await
                .with_context(|| format!("failed to contact local daemon at {}", sock.display()))?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            ProviderCommands::AddAcp {
                name,
                cmd,
                args,
                env,
                models,
                no_activate,
            } => {
                let env_map = parse_env_pairs(&env)?;
                let resolved_models = if models.is_empty() {
                    vec!["default".to_string()]
                } else {
                    models
                };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::UpsertProvider {
                        id: String::new(),
                        name,
                        protocol: ProviderProtocol::Acp,
                        base_url: format!("acp://{cmd}"),
                        api_key: None,
                        models: resolved_models,
                        model_protocols: BTreeMap::new(),
                        preset_id: None,
                        context_window: None,
                        max_output_tokens: None,
                        acp_command: Some(cmd),
                        acp_args: args,
                        acp_env: env_map,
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
                context_window,
                max_output_tokens,
                no_activate,
            } => {
                if models.is_empty() {
                    bail!("at least one --model is required for a custom provider");
                }
                let parsed_cw = match context_window.as_deref() {
                    Some(raw) => Some(
                        dive_proto::parse_token_count_shorthand(raw)
                            .ok_or_else(|| anyhow::anyhow!("invalid --context-window `{raw}`"))?,
                    ),
                    None => None,
                };
                let parsed_max_out = match max_output_tokens.as_deref() {
                    Some(raw) => {
                        let v = dive_proto::parse_token_count_shorthand(raw)
                            .and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| {
                                anyhow::anyhow!("invalid --max-output-tokens `{raw}`")
                            })?;
                        Some(v)
                    }
                    None => None,
                };
                let resp = call_local_ipc(
                    &sock,
                    &LocalIpcRequest::UpsertProvider {
                        id: String::new(),
                        name,
                        protocol: protocol.into(),
                        base_url,
                        api_key,
                        models,
                        model_protocols: BTreeMap::new(),
                        preset_id: None,
                        context_window: parsed_cw,
                        max_output_tokens: parsed_max_out,
                        acp_command: None,
                        acp_args: Vec::new(),
                        acp_env: BTreeMap::new(),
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
                        acp_command: provider.acp_command,
                        acp_args: provider.acp_args,
                        acp_env: provider.acp_env,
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
                    remote_listen_addr,
                }) = call_local_ipc(&sock, &LocalIpcRequest::Status).await
            {
                println!("Dive Whale Daemon (ONLINE)");
                println!("  Name:      {}", profile.display_name);
                println!("  WhaleId:   {}", profile.whale_id);
                println!("  Inference: {}", profile.offers_inference);
                println!("  Islands:   {}", islands.len());
                println!("  Addrs:     {:?}", direct_addrs);
                if let Some(addr) = remote_listen_addr {
                    println!("  Remote:    {addr}");
                }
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
    }

    Ok(())
}
