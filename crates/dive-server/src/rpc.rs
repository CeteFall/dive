use crate::{WhaleDaemon, read_lock, write_lock};
use async_trait::async_trait;
use dive_auth::AuthError;
use dive_harness::ToolAuthorizer;
use dive_net::RemoteRpcHandler;
use dive_proto::{ApprovalDecision, Capability, RpcError, RpcRequest, RpcResponse, WhaleId};
use dive_sandbox::SandboxPolicy;
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, Instant};

/// Enforces host approval for remote peer tool executions when the peer's
/// `CapabilityGrant::require_host_approval_for_tools` flag is enabled.
struct HostApprovalAuthorizer<'a> {
    daemon: &'a WhaleDaemon,
    peer: WhaleId,
    worktree: Option<String>,
}

#[async_trait]
impl ToolAuthorizer for HostApprovalAuthorizer<'_> {
    async fn authorize(&self, tool_name: &str, args: &Value) -> Result<(), String> {
        let args_preview: String = args.to_string().chars().take(200).collect();
        let req = write_lock(&self.daemon.policy_gate).request_approval(
            self.peer.clone(),
            format!("tool:{tool_name}"),
            args_preview,
            self.worktree.clone(),
        );
        let _ = self.daemon.store.record_audit(
            &self.peer,
            "approval.requested",
            &format!("{} tool={tool_name}", req.id),
        );

        let deadline = Instant::now() + self.daemon.approval_timeout;
        loop {
            let notified = self.daemon.approval_notify.notified();
            match read_lock(&self.daemon.policy_gate).approval_status(req.id) {
                Some(ApprovalDecision::Approved) => {
                    let _ = self.daemon.store.record_audit(
                        &self.peer,
                        "approval.approved",
                        &format!("{} tool={tool_name}", req.id),
                    );
                    return Ok(());
                }
                Some(ApprovalDecision::Denied) => {
                    let _ = self.daemon.store.record_audit(
                        &self.peer,
                        "approval.denied",
                        &format!("{} tool={tool_name}", req.id),
                    );
                    return Err(format!("Host denied execution of tool `{tool_name}`"));
                }
                Some(ApprovalDecision::Pending) | None => {}
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = write_lock(&self.daemon.policy_gate)
                    .decide_approval(req.id, ApprovalDecision::Denied);
                let _ = self.daemon.store.record_audit(
                    &self.peer,
                    "approval.timed_out",
                    &format!("{} tool={tool_name}", req.id),
                );
                return Err(format!("Host approval timed out for tool `{tool_name}`"));
            }

            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(250)), notified).await;
        }
    }
}

fn check_worktree_repo_scope(
    daemon: &WhaleDaemon,
    peer: &WhaleId,
    cap: Capability,
    worktree: &Path,
) -> Result<bool, AuthError> {
    let gate = read_lock(&daemon.policy_gate);
    let full = worktree.to_string_lossy();
    if let Ok(grant) = gate.check_repo_access(peer, cap, &full) {
        return Ok(grant.require_host_approval_for_tools);
    }
    if let Some(name) = worktree.file_name().and_then(|n| n.to_str())
        && let Ok(grant) = gate.check_repo_access(peer, cap, name)
    {
        return Ok(grant.require_host_approval_for_tools);
    }
    gate.check_repo_access(peer, cap, &full)
        .map(|g| g.require_host_approval_for_tools)
}

impl WhaleDaemon {
    fn require_capability(&self, peer: &WhaleId, cap: Capability) -> Result<(), AuthError> {
        read_lock(&self.policy_gate).check(peer, cap).map(|_| ())
    }

    /// Central zero-trust dispatcher for all remote Whale RPCs.
    pub async fn dispatch_remote(&self, peer: WhaleId, req: RpcRequest) -> RpcResponse {
        let required_cap = match &req {
            RpcRequest::Ping | RpcRequest::GetProfile | RpcRequest::PublishPresence { .. } => {
                Capability::Presence
            }
            RpcRequest::RunInference { .. } => Capability::Inference,
            RpcRequest::ListThreads
            | RpcRequest::GetThreadEvents { .. }
            | RpcRequest::SubmitThreadPrompt { .. } => Capability::Collaborate,
            RpcRequest::AddIsland { .. } | RpcRequest::Control { .. } => Capability::Delegate,
        };

        if let Err(err) = self.require_capability(&peer, required_cap) {
            let _ = self
                .store
                .record_audit(&peer, "rpc.denied", &err.to_string());
            return RpcResponse::Error(RpcError {
                code: "PERMISSION_DENIED".into(),
                message: err.to_string(),
            });
        }

        let _ = self
            .store
            .record_audit(&peer, "rpc.allowed", &format!("{required_cap:?}"));

        match req {
            RpcRequest::Ping => RpcResponse::Pong,
            RpcRequest::GetProfile => RpcResponse::Profile(self.profile()),
            RpcRequest::ListThreads => match self.run_store(|s| s.list_threads()).await {
                Ok(threads) => RpcResponse::Threads(threads),
                Err(e) => RpcResponse::Error(RpcError {
                    code: "STORE_ERROR".into(),
                    message: e.to_string(),
                }),
            },
            RpcRequest::GetThreadEvents { thread_id } => {
                let thread = self
                    .run_store(move |s| s.get_thread(thread_id))
                    .await
                    .ok()
                    .flatten();
                let worktree = thread
                    .and_then(|t| t.worktree)
                    .filter(|w| !w.trim().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.worktree_root.clone());
                if let Err(err) =
                    check_worktree_repo_scope(self, &peer, Capability::Collaborate, &worktree)
                {
                    let _ = self
                        .store
                        .record_audit(&peer, "rpc.repo_denied", &err.to_string());
                    return RpcResponse::Error(RpcError {
                        code: "PERMISSION_DENIED".into(),
                        message: err.to_string(),
                    });
                }
                match self.run_store(move |s| s.load_events(thread_id)).await {
                    Ok(events) => RpcResponse::ThreadEvents(events),
                    Err(e) => RpcResponse::Error(RpcError {
                        code: "STORE_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            RpcRequest::SubmitThreadPrompt {
                thread_id,
                prompt,
                images,
                files,
            } => {
                let thread = self
                    .run_store(move |s| s.get_thread(thread_id))
                    .await
                    .ok()
                    .flatten();
                let worktree_str = thread
                    .and_then(|t| t.worktree)
                    .filter(|w| !w.trim().is_empty());
                let worktree_path = worktree_str
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.worktree_root.clone());

                let require_approval = match check_worktree_repo_scope(
                    self,
                    &peer,
                    Capability::Collaborate,
                    &worktree_path,
                ) {
                    Ok(req_approval) => req_approval,
                    Err(err) => {
                        let _ = self
                            .store
                            .record_audit(&peer, "rpc.repo_denied", &err.to_string());
                        return RpcResponse::Error(RpcError {
                            code: "PERMISSION_DENIED".into(),
                            message: err.to_string(),
                        });
                    }
                };

                let policy = SandboxPolicy::strict(worktree_path);
                let harness = read_lock(&self.harness).clone();
                let authorizer = HostApprovalAuthorizer {
                    daemon: self,
                    peer: peer.clone(),
                    worktree: worktree_str,
                };
                let auth_ref: Option<&dyn ToolAuthorizer> =
                    require_approval.then_some(&authorizer as &dyn ToolAuthorizer);

                let thread_lock = self.thread_turn_lock(thread_id);
                let _turn_guard = thread_lock.lock().await;
                match harness
                    .run_turn_authorized(
                        thread_id,
                        peer,
                        prompt,
                        images,
                        files,
                        &policy,
                        auth_ref,
                        &|_| {},
                    )
                    .await
                {
                    Ok(_) => RpcResponse::Ack,
                    Err(e) => RpcResponse::Error(RpcError {
                        code: "HARNESS_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            RpcRequest::RunInference { request } => {
                if !self.profile().offers_inference {
                    return RpcResponse::Error(RpcError {
                        code: "INFERENCE_DISABLED".into(),
                        message: "this whale does not expose inference pool access".into(),
                    });
                }
                let llm = read_lock(&self.llm).clone();
                match llm.run_inference_request(&request).await {
                    Ok(resp) => RpcResponse::Inference(resp),
                    Err(e) => RpcResponse::Error(RpcError {
                        code: "LLM_ERROR".into(),
                        message: e.to_string(),
                    }),
                }
            }
            RpcRequest::PublishPresence { event } => {
                self.record_remote_presence(event);
                RpcResponse::Ack
            }
            RpcRequest::AddIsland { island, .. } => {
                self.add_island(island);
                RpcResponse::Ack
            }
            RpcRequest::Control { request } => {
                let resp = self.handle_local_ipc(None, *request).await;
                RpcResponse::Control(Box::new(resp))
            }
        }
    }
}

impl RemoteRpcHandler for WhaleDaemon {
    fn handle(
        &self,
        peer: WhaleId,
        request: RpcRequest,
    ) -> Pin<Box<dyn Future<Output = RpcResponse> + Send + '_>> {
        Box::pin(async move { self.dispatch_remote(peer, request).await })
    }
}
