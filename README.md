# Dive

An open-source, multiplayer-native coding agent harness designed for **DeepSeek** and peer-to-peer **Ocean** collaboration.

## Concepts

- **Ocean**: An E2E-encrypted P2P mesh network connecting developers and lab/GPU servers.
- **Whale**: A running `dive-server` daemon identified by an Ed25519 key.
- **Island**: A lightweight, zero-knowledge relay node (`dive-island`) for NAT traversal & forwarding.
- **Pod**: Coordinated multi-worktree agents or collaborators working together on a task.

## Workspace Architecture (Strict DAG)

```text
Layer 4 (Thin Clients):   dive-cli, dive-ui (GPUI)
Layer 3 (Runtime):        dive-server, dive-island
Layer 2 (Orchestration):  dive-harness
Layer 1 (Primitives):     dive-net | dive-auth | dive-sandbox | dive-workspace | dive-llm | dive-store
Layer 0 (Contracts):      dive-proto
```

## Quick Start

```bash
# Run all unit and end-to-end Island + Ocean integration tests (22 tests)
cargo test

# Run a standalone zero-knowledge Island relay
cargo run -p dive-cli -- island --bind 127.0.0.1:3340

# Start a local Whale daemon with persistent identity, SQLite store, and IPC
cargo run -p dive-cli -- up --name lab-whale --island http://127.0.0.1:3340 --offer-inference

# Query local daemon status, create a Thread, or grant a peer InferenceOnly access
cargo run -p dive-cli -- status
cargo run -p dive-cli -- threads create "Explore DeepSeek worktree" --shared
cargo run -p dive-cli -- peers grant <REMOTE_WHALE_ID> --role inference-only

# Create & inspect signed Ocean invites
cargo run -p dive-cli -- ocean create my-ocean --island http://127.0.0.1:3340

# Build & launch the native GPUI desktop app (auto-starts local Whale daemon)
cargo build -p dive-cli -p dive-ui
./target/debug/dive-ui
```

See [AGENTS.md](AGENTS.md) for strict architectural boundaries and the `CeteFall/divelogs` development log workflow.
