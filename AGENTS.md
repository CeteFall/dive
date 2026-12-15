# Dive — Agent Guidelines & Project Memory

## Development Logs & PR Cross-Referencing (Mandatory)

- **Important development records** (architecture decisions, RFCs, milestones, protocol changes, debugging writeups, and feature implementation logs) MUST be recorded in the companion repository:
  - Local path: `~/github/CeteFall/divelogs`
  - GitHub repo: `CeteFall/divelogs`
- **Cross-repo PR pairing**: Whenever opening a PR on `CeteFall/dive`, you MUST also open a corresponding reference PR on `CeteFall/divelogs` containing the matching devlog entry (or updates), and cross-reference them together:
  - In the `CeteFall/dive` PR description, link the companion `CeteFall/divelogs#<PR>` and devlog file path.
  - In the `CeteFall/divelogs` PR description and inside the devlog header, link the `CeteFall/dive#<PR>` PR.

## Git Commits

- Always double-sign commits with both DCO sign-off and cryptographic signature: `git commit -s -S`.

## Architecture & Module Boundaries

`dive` uses a strict acyclic (DAG) Cargo Workspace layout. Never introduce upward or circular dependencies between layers:

- **Layer 0 (Contracts, zero heavy deps)**
  - `dive-proto`: Domain types (`WhaleId`, `OceanId`, `IslandEndpoint`, `Thread`, `Turn`, `Event`, `Capability`, `Presence`, RPC messages, ALPN constants).
- **Layer 1 (Infrastructure primitives — depend ONLY on `dive-proto`, never on each other)**
  - `dive-net`: P2P networking via `iroh` + `iroh-gossip` with custom `Island` relay support.
  - `dive-auth`: Ed25519 identity, signed Ocean invite tokens, zero-trust ACL policy gate, host approval state machine.
  - `dive-sandbox`: Execution isolation (`SandboxRunner` trait, path confinement to worktree, env secret scrubbing, OS sandbox backends).
  - `dive-workspace`: Git worktree lifecycle, diff generation, file watching.
  - `dive-llm`: DeepSeek-native model provider (`reasoning_content` management, prefix-cache stabilization, tool-call JSON repair, Inference Pool routing).
  - `dive-store`: SQLite append-only event log, peer state, audit trail.
- **Layer 2 (Core orchestration — pure logic, trait-injected, no direct OS/network I/O)**
  - `dive-harness`: Agent loop, tool registry, MCP client, multi-worktree Pod concurrency.
- **Layer 3 (Runtime assembly)**
  - `dive-server`: Whale daemon assembling Layers 0–2. **Security invariant**: all remote `dive-net` traffic MUST pass through `dive-auth` before reaching `dive-llm`, `dive-workspace`, `dive-sandbox`, or `dive-harness`.
  - `dive-island`: Lightweight standalone relay node (`iroh-relay`) that forwards E2E-encrypted traffic without visibility into payloads.
- **Layer 4 (Thin clients — communicate with `dive-server` exclusively via `dive-proto`)**
  - `dive-cli`: CLI entrypoint (`dive up`, `dive island`, `dive ocean create|join`, `dive status`).
  - `dive-ui`: GPUI desktop app (professional coding workspace + Ocean Pool pixel-art whale canvas). Core crates MUST NEVER depend on GPUI.
