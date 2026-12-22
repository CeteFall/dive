use chrono::Utc;
use dive_auth::WhaleKeypair;
use dive_island::{IslandConfig, IslandServer};
use dive_proto::{
    InferenceMessage, InferenceRequest, IslandEndpoint, LocalIpcRequest, LocalIpcResponse,
    ModelRole, OceanId, PresenceEvent, RolePreset, RpcRequest, RpcResponse, TurnStreamChunk,
    WhaleActivity,
};
use dive_server::ipc::{call_local_ipc, call_local_ipc_stream, spawn_ipc_server};
use dive_server::{DeepSeekConfig, WhaleDaemon, WhaleServerConfig, open_default_store};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

/// Minimal local HTTP server simulating a DeepSeek / vLLM `/v1/chat/completions` endpoint.
async fn spawn_mock_deepseek_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = serde_json::json!({
                    "id": "chatcmpl-dive-test",
                    "model": "deepseek-reasoner",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "reasoning_content": "Evaluated request via Ocean Inference Pool.",
                            "content": "Hello from lab-gpu-whale!"
                        }
                    }],
                    "usage": {
                        "prompt_cache_hit_tokens": 768
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn island_relayed_zero_trust_inference_acl_and_local_ipc() {
    // 1. Start a real zero-knowledge Island relay node on localhost.
    let island_server = IslandServer::spawn(IslandConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
    })
    .await
    .unwrap();
    let island_url = Url::parse(&format!("http://{}/", island_server.bound_addr())).unwrap();
    let island = IslandEndpoint {
        name: "local-test-island".into(),
        url: island_url,
        region: Some("local".into()),
    };

    // 2. Start a mock DeepSeek server behind Whale A (lab-gpu-whale).
    let llm_addr = spawn_mock_deepseek_server().await;

    // 3. Boot Whale A (host offering Inference Pool) & Whale B (teammate client),
    //    forcing relay-only traversal through our custom Island!
    let host_key = WhaleKeypair::generate();
    let peer_key = WhaleKeypair::generate();
    let peer_id = peer_key.whale_id();

    let host_daemon = Arc::new(WhaleDaemon::new(
        host_key,
        WhaleServerConfig {
            display_name: "lab-gpu-whale".into(),
            accent_color: "#38bdf8".into(),
            worktree_root: std::env::temp_dir(),
            islands: vec![island.clone()],
            allow_default_relays: false,
            force_relay_only: true,
            offers_inference: true,
            deepseek: DeepSeekConfig::custom(
                format!("http://{llm_addr}/v1"),
                "sk-lab-secret",
                "deepseek-reasoner",
            ),
            runtime_config_path: None,
        },
        open_default_store(None).unwrap(),
    ));

    // Grant Whale B ONLY `InferenceOnly` (Presence + Inference; NO Collaborate / NO Delegate).
    host_daemon.policy_gate().write().unwrap().grant_role(
        peer_id.clone(),
        RolePreset::InferenceOnly,
        vec![],
        true,
    );

    let host_net = host_daemon
        .start_network(vec![island.clone()], false, true)
        .await
        .unwrap();
    host_net.wait_online().await;

    let peer_daemon = Arc::new(WhaleDaemon::new(
        peer_key,
        WhaleServerConfig {
            display_name: "teammate-mac".into(),
            accent_color: "#34d399".into(),
            worktree_root: std::env::temp_dir(),
            islands: vec![island.clone()],
            allow_default_relays: false,
            force_relay_only: true,
            offers_inference: false,
            deepseek: DeepSeekConfig::deepseek_api("unused"),
            runtime_config_path: None,
        },
        open_default_store(None).unwrap(),
    ));

    let peer_net = Arc::new(
        peer_daemon
            .start_network(vec![island.clone()], false, true)
            .await
            .unwrap(),
    );
    peer_net.wait_online().await;

    // 4. Start local Unix-socket IPC on Whale B and exercise local control plane.
    let sock_path = std::env::temp_dir().join(format!("dive-ipc-{}.sock", uuid::Uuid::new_v4()));
    let ipc_task = spawn_ipc_server(
        sock_path.clone(),
        peer_daemon.clone(),
        Some(peer_net.clone()),
    )
    .unwrap();

    let status = call_local_ipc(&sock_path, &LocalIpcRequest::Status)
        .await
        .unwrap();
    match status {
        LocalIpcResponse::Status {
            profile, islands, ..
        } => {
            assert_eq!(profile.display_name, "teammate-mac");
            assert_eq!(islands.len(), 1);
        }
        other => panic!("unexpected IPC status: {other:?}"),
    }

    let created = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::CreateThread {
            title: "Test Thread".into(),
            worktree: None,
            project_root: None,
            worktree_branch: None,
            managed_worktree: false,
            create_worktree: false,
            base_ref: None,
            shared_in_ocean: true,
        },
    )
    .await
    .unwrap();
    assert!(matches!(created, LocalIpcResponse::ThreadCreated(_)));

    // Exercise live presence activity update & peer list IPC used by dive-ui.
    let updated = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::UpdateActivity {
            activity: WhaleActivity::DeepThinking,
            status_line: Some("Reasoning in UI".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(updated, LocalIpcResponse::Ok);

    let presence = call_local_ipc(&sock_path, &LocalIpcRequest::ListPresence)
        .await
        .unwrap();
    match presence {
        LocalIpcResponse::Presence(list) => {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].activity, WhaleActivity::DeepThinking);
        }
        other => panic!("expected Presence list, got {other:?}"),
    }

    // 5. Whale B dials Whale A via the zero-knowledge Island relay over QUIC+TLS 1.3!
    let host_id = host_daemon.whale_id();
    let ping = peer_net
        .call_rpc(
            &host_id,
            std::slice::from_ref(&island),
            &[],
            &RpcRequest::Ping,
        )
        .await
        .unwrap();
    assert_eq!(ping, RpcResponse::Pong);

    // Inference Pool request succeeds and returns DeepSeek reasoning + cache metrics.
    let infer = peer_net
        .call_rpc(
            &host_id,
            std::slice::from_ref(&island),
            &[],
            &RpcRequest::RunInference {
                request: InferenceRequest {
                    model: "deepseek-reasoner".into(),
                    messages: vec![InferenceMessage::text(ModelRole::User, "Ping lab GPU")],
                    enable_reasoning: true,
                    max_tokens: Some(128),
                },
            },
        )
        .await
        .unwrap();
    match infer {
        RpcResponse::Inference(resp) => {
            assert_eq!(resp.content, "Hello from lab-gpu-whale!");
            assert_eq!(
                resp.reasoning_content.as_deref(),
                Some("Evaluated request via Ocean Inference Pool.")
            );
            assert_eq!(resp.prompt_cache_hit_tokens, Some(768));
        }
        other => panic!("expected Inference response, got {other:?}"),
    }

    // Collaborate request MUST be denied over the wire by Whale A's PolicyGate.
    let denied = peer_net
        .call_rpc(
            &host_id,
            std::slice::from_ref(&island),
            &[],
            &RpcRequest::ListThreads,
        )
        .await
        .unwrap();
    match denied {
        RpcResponse::Error(err) => assert_eq!(err.code, "PERMISSION_DENIED"),
        other => panic!("expected PERMISSION_DENIED, got {other:?}"),
    }

    // Clean shutdown.
    ipc_task.abort();
    let _ = std::fs::remove_file(&sock_path);
    drop(peer_net);
    host_net.shutdown().await.unwrap();
    island_server.shutdown().await.unwrap();
}

#[tokio::test]
async fn ocean_gossip_broadcasts_whale_splash_presence_over_island() {
    let island_server = IslandServer::spawn(IslandConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
    })
    .await
    .unwrap();
    let island_url = Url::parse(&format!("http://{}/", island_server.bound_addr())).unwrap();
    let island = IslandEndpoint {
        name: "gossip-island".into(),
        url: island_url,
        region: None,
    };

    let ocean_id = OceanId::new();
    let whale_a = Arc::new(WhaleDaemon::new(
        WhaleKeypair::generate(),
        WhaleServerConfig {
            display_name: "whale-alpha".into(),
            accent_color: "#0ea5e9".into(),
            worktree_root: std::env::temp_dir(),
            islands: vec![island.clone()],
            allow_default_relays: false,
            force_relay_only: true,
            offers_inference: false,
            deepseek: DeepSeekConfig::deepseek_api("unused"),
            runtime_config_path: None,
        },
        open_default_store(None).unwrap(),
    ));
    let whale_b = Arc::new(WhaleDaemon::new(
        WhaleKeypair::generate(),
        WhaleServerConfig {
            display_name: "whale-beta".into(),
            accent_color: "#818cf8".into(),
            worktree_root: std::env::temp_dir(),
            islands: vec![island.clone()],
            allow_default_relays: false,
            force_relay_only: true,
            offers_inference: false,
            deepseek: DeepSeekConfig::deepseek_api("unused"),
            runtime_config_path: None,
        },
        open_default_store(None).unwrap(),
    ));

    let net_a = whale_a
        .start_network(vec![island.clone()], false, true)
        .await
        .unwrap();
    let net_b = whale_b
        .start_network(vec![island.clone()], false, true)
        .await
        .unwrap();
    net_a.wait_online().await;
    net_b.wait_online().await;

    // Register peer A's Island address on B so gossip bootstraps cleanly over the Island.
    net_b
        .register_peer(&net_a.whale_id(), std::slice::from_ref(&island), &[])
        .unwrap();

    let mut chan_a = net_a.join_ocean(&ocean_id, &[]).await.unwrap();
    let mut chan_b = net_b
        .join_ocean(&ocean_id, &[net_a.whale_id()])
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(10), chan_b.wait_joined())
        .await
        .expect("gossip join timed out")
        .unwrap();

    // Whale B jumps into the Ocean Pool!
    let splash = PresenceEvent {
        ocean_id: ocean_id.clone(),
        profile: whale_b.profile().clone(),
        activity: WhaleActivity::DivingIn,
        status_line: Some("SPLASH! Joining cetefall-lab".into()),
        timestamp: Utc::now(),
    };
    chan_b.broadcast_presence(&splash).await.unwrap();

    let received = tokio::time::timeout(Duration::from_secs(10), chan_a.next_presence())
        .await
        .expect("timed out waiting for whale splash gossip")
        .expect("gossip channel closed unexpectedly");

    assert_eq!(received.ocean_id, ocean_id);
    assert_eq!(received.profile.display_name, "whale-beta");
    assert_eq!(received.activity, WhaleActivity::DivingIn);

    net_b.shutdown().await.unwrap();
    net_a.shutdown().await.unwrap();
    island_server.shutdown().await.unwrap();
}

/// Optional live integration test driven by environment variables:
/// `DIVE_LIVE_BASE_URL`, `DIVE_LIVE_API_KEY`, `DIVE_LIVE_MODEL`.
#[tokio::test]
#[ignore = "requires DIVE_LIVE_* environment variables pointing at a live DeepSeek endpoint"]
async fn live_deepseek_tool_loop_over_local_ipc() {
    let base_url = std::env::var("DIVE_LIVE_BASE_URL").expect("DIVE_LIVE_BASE_URL");
    let api_key = std::env::var("DIVE_LIVE_API_KEY").expect("DIVE_LIVE_API_KEY");
    let model = std::env::var("DIVE_LIVE_MODEL").expect("DIVE_LIVE_MODEL");

    let daemon = Arc::new(WhaleDaemon::new(
        WhaleKeypair::generate(),
        WhaleServerConfig {
            display_name: "live-test-whale".into(),
            accent_color: "#38bdf8".into(),
            worktree_root: std::env::current_dir().unwrap(),
            islands: vec![],
            allow_default_relays: false,
            force_relay_only: false,
            offers_inference: false,
            deepseek: DeepSeekConfig::deepseek_api("unconfigured"),
            runtime_config_path: None,
        },
        open_default_store(None).unwrap(),
    ));

    let sock_path = std::env::temp_dir().join(format!("dive-live-{}.sock", uuid::Uuid::new_v4()));
    let ipc_task = spawn_ipc_server(sock_path.clone(), daemon, None).unwrap();

    // 1. Dynamically configure LLM via IPC (same path as dive-ui Settings -> Models).
    let cfg_resp = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::ConfigureLlm {
            base_url,
            api_key,
            model,
        },
    )
    .await
    .unwrap();
    assert_eq!(cfg_resp, LocalIpcResponse::Ok);

    // 2. Create a thread bound to the current project directory and run a real multi-step tool-calling prompt.
    let cwd_project = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let tid = match call_local_ipc(
        &sock_path,
        &LocalIpcRequest::CreateThread {
            title: "Live DeepSeek Tool Test".into(),
            worktree: Some(cwd_project),
            project_root: None,
            worktree_branch: None,
            managed_worktree: false,
            create_worktree: false,
            base_ref: None,
            shared_in_ocean: false,
        },
    )
    .await
    .unwrap()
    {
        LocalIpcResponse::ThreadCreated(s) => s.id,
        other => panic!("unexpected create response: {other:?}"),
    };

    let mut content_deltas = 0usize;
    let mut tool_invoked_count = 0usize;
    let mut tool_completed_count = 0usize;
    let mut saw_title_updated = false;
    let turn = call_local_ipc_stream(
        &sock_path,
        &LocalIpcRequest::SendPromptStream {
            thread_id: tid,
            prompt: "Use the list_dir tool on '.' and tell me in one short sentence whether Cargo.toml exists."
                .into(),
            images: vec![],
            files: vec![],
        },
        |frame| {
            if let LocalIpcResponse::StreamChunk { chunk, .. } = frame {
                match chunk {
                    TurnStreamChunk::ContentDelta(_) => content_deltas += 1,
                    TurnStreamChunk::ToolInvoked(_) => tool_invoked_count += 1,
                    TurnStreamChunk::ToolCompleted(_) => tool_completed_count += 1,
                    TurnStreamChunk::TitleUpdated(s) => {
                        println!("Streamed auto-title: {}", s.title);
                        saw_title_updated = true;
                    }
                    _ => {}
                }
            }
        },
    )
    .await
    .unwrap();

    println!(
        "Streamed chunks: content_deltas={content_deltas}, tool_invoked={tool_invoked_count}, tool_completed={tool_completed_count}, title_updated={saw_title_updated}"
    );
    assert!(content_deltas > 0, "expected live ContentDelta chunks");
    assert!(tool_invoked_count > 0, "expected live ToolInvoked chunks");
    assert!(
        tool_completed_count > 0,
        "expected live ToolCompleted chunks"
    );
    assert!(saw_title_updated, "expected live TitleUpdated chunk");

    match turn {
        LocalIpcResponse::TurnCompleted { answer, .. } => {
            assert!(
                answer.to_lowercase().contains("cargo.toml"),
                "expected answer to mention Cargo.toml, got: {answer}"
            );
        }
        other => panic!("expected TurnCompleted, got: {other:?}"),
    }

    let events = match call_local_ipc(
        &sock_path,
        &LocalIpcRequest::GetThreadEvents { thread_id: tid },
    )
    .await
    .unwrap()
    {
        LocalIpcResponse::ThreadEvents(ev) => ev,
        other => panic!("unexpected events response: {other:?}"),
    };
    assert!(
        events.len() >= 4,
        "expected UserMessage + ToolInvoked + ToolCompleted + AssistantMessage, got {} events",
        events.len()
    );

    // 3. Exercise on-demand GenerateThreadTitle + Pin/Duplicate/Delete over local IPC.
    let generated = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::GenerateThreadTitle { thread_id: tid },
    )
    .await
    .unwrap();
    match generated {
        LocalIpcResponse::ThreadUpdated(summary) => {
            println!("Generated session title: {}", summary.title);
            assert!(!summary.title.trim().is_empty());
            assert_ne!(summary.title, "Live DeepSeek Tool Test");
        }
        other => panic!("expected ThreadUpdated from GenerateThreadTitle, got {other:?}"),
    }

    let pinned = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::SetThreadPinned {
            thread_id: tid,
            pinned: true,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        pinned,
        LocalIpcResponse::ThreadUpdated(s) if s.pinned
    ));

    let dup_id = match call_local_ipc(
        &sock_path,
        &LocalIpcRequest::DuplicateThread { thread_id: tid },
    )
    .await
    .unwrap()
    {
        LocalIpcResponse::ThreadCreated(s) => s.id,
        other => panic!("expected ThreadCreated from DuplicateThread, got {other:?}"),
    };
    let deleted = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::DeleteThread {
            thread_id: dup_id,
            remove_worktree: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(deleted, LocalIpcResponse::Ok);

    ipc_task.abort();
    let _ = std::fs::remove_file(&sock_path);
}

#[tokio::test]
async fn local_ipc_worktree_thread_create_list_and_delete_roundtrip() {
    let base = std::env::temp_dir().join(format!("dive-ipc-wt-{}", uuid::Uuid::new_v4()));
    let repo = base.join("repo");
    let data_dir = base.join("data");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "dive@example.com"]);
    run_git(&["config", "user.name", "Dive E2E"]);
    std::fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-m", "init"]);

    let daemon = Arc::new(WhaleDaemon::new(
        WhaleKeypair::generate(),
        WhaleServerConfig {
            display_name: "wt-whale".into(),
            accent_color: "#38bdf8".into(),
            worktree_root: repo.clone(),
            islands: vec![],
            allow_default_relays: false,
            force_relay_only: false,
            offers_inference: false,
            deepseek: DeepSeekConfig::deepseek_api(""),
            runtime_config_path: Some(data_dir.join("runtime.json")),
        },
        Arc::new(dive_store::SqliteStore::open_in_memory().unwrap()),
    ));

    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let sock_path = std::path::PathBuf::from(format!("/tmp/dive-wt-{short_id}.sock"));
    let ipc_task = spawn_ipc_server(sock_path.clone(), daemon.clone(), None).unwrap();

    // 1. Create a thread with atomic Git worktree provisioning.
    let created = match call_local_ipc(
        &sock_path,
        &LocalIpcRequest::CreateThread {
            title: "Build isolated worktree feature".into(),
            worktree: Some(repo.display().to_string()),
            project_root: Some(repo.display().to_string()),
            worktree_branch: Some("dive/ipc-wt-e2e".into()),
            managed_worktree: true,
            create_worktree: true,
            base_ref: Some("main".into()),
            shared_in_ocean: false,
        },
    )
    .await
    .unwrap()
    {
        LocalIpcResponse::ThreadCreated(s) => s,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };
    assert!(created.managed_worktree);
    assert!(created.is_isolated_worktree());
    assert_eq!(created.worktree_branch.as_deref(), Some("dive/ipc-wt-e2e"));
    let wt_dir = std::path::PathBuf::from(created.worktree.as_ref().unwrap());
    assert!(wt_dir.join("hello.txt").is_file());

    // 2. List worktrees via IPC and verify the managed worktree appears.
    let snap = match call_local_ipc(
        &sock_path,
        &LocalIpcRequest::ListWorktrees {
            project_path: repo.display().to_string(),
        },
    )
    .await
    .unwrap()
    {
        LocalIpcResponse::Worktrees(s) => s,
        other => panic!("expected Worktrees, got {other:?}"),
    };
    assert_eq!(snap.worktrees.len(), 2);
    assert!(
        snap.worktrees
            .iter()
            .any(|w| w.is_managed && w.branch.as_deref() == Some("dive/ipc-wt-e2e"))
    );

    // 3. Delete the thread with remove_worktree=true and verify cleanup.
    let deleted = call_local_ipc(
        &sock_path,
        &LocalIpcRequest::DeleteThread {
            thread_id: created.id,
            remove_worktree: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(deleted, LocalIpcResponse::Ok);
    assert!(!wt_dir.exists());

    ipc_task.abort();
    let _ = std::fs::remove_file(&sock_path);
    let _ = std::fs::remove_dir_all(&base);
}
