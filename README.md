<div align="center">

<img src="assets/brand/remoteops-logo.svg" alt="RemoteOps logo" width="520" />

<br />

<img src="assets/remoteops-hero-banner.jpg" alt="RemoteOps: AI Client, Local MCP, Human Desktop Controller, Self-Hosted Relay, and Field Windows/Linux Agents" width="100%" />

**A self-hosted AI-assisted & human-supervised remote operations platform — automate tedious diagnostics while keeping strict connection, approval, and audit boundaries.**

[English](README.md) · [简体中文](README.zh-CN.md) · [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools)

[![CI](https://github.com/schneelolz/RemoteOps/actions/workflows/ci.yml/badge.svg)](https://github.com/schneelolz/RemoteOps/actions/workflows/ci.yml)
[![Security](https://github.com/schneelolz/RemoteOps/actions/workflows/security.yml/badge.svg)](https://github.com/schneelolz/RemoteOps/actions/workflows/security.yml)
[![Release](https://img.shields.io/github/v/release/schneelolz/RemoteOps?include_prereleases&label=release&color=7387ff)](https://github.com/schneelolz/RemoteOps/releases)
![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-64748b)
![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584)
[![Glama MCP Server](https://glama.ai/mcp/servers/schneelolz/RemoteOps/badges/score.svg)](https://glama.ai/mcp/servers/schneelolz/RemoteOps)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only-f97316)](LICENSE)

Users can browse all 57 tools, check quality/security scores, or inspect the server on [Glama](https://glama.ai/mcp/servers/schneelolz/RemoteOps).

<br />

<img src="assets/remoteops-demo.webp" alt="RemoteOps live demo: AI read-only MCP diagnostics, transparent field logs, and human desktop takeover with dual-end emergency stop" width="100%" />

<sub><i>19-second live capture: AI pairs via 9-digit code in read-only mode, streams transparent host logs, then hands off the same session to human desktop takeover with dual-end emergency stop.</i></sub>

</div>

---

## Why RemoteOps?

Whenever a remote Windows client or Linux server breaks — or when you're iterating on a build deployed to another machine — the workflow usually turns you into a **human copy-paste bridge** between the remote machine and your AI:

> Open remote desktop → take a screenshot → paste it to your AI → copy the command it suggests → run it on the remote box → copy logs back → manually upload the rebuilt binary → repeat 20 times.

**RemoteOps** eliminates that manual loop by letting **both humans and AI operate the remote machine side-by-side**, inside strict self-hosted boundaries:

- **Always-On Service for Autonomous Investigation**: Run the Agent as a low-privilege background service on Windows (Windows Service, `LocalService` by default) or Linux (non-root `systemd` service). When something breaks — even while you're away from your desk — ask your AI *"Why did this service crash?"* to inspect logs, ports, services, and databases directly, with opt-in least-privilege helpers (`Grant-RemoteOpsServiceScope.ps1` / `--allow-journal` / `--allow-restart-services`) when deeper service or journal access is needed.
- **Automated Dev → Push → Remote Debug Loop**: Push compiled artifacts from your dev machine straight to a remote test/field box (`upload_file`, with optional `executable` bit on Linux), run tests or builds (`run_command` up to 600s with bounded head/tail output truncation), inspect logs/DB state, and iterate under explicit `full_access` or per-step approval.
- **AI + Human Dual-Channel Collaboration**: AI handles structured read-only diagnostics, file transfers, DB checks, and controlled interactive Windows GUI operations (`observe_window` with native MCP images + UIA tree, `focus_window`, `invoke_control`, `type_text`, `send_input`) over local STDIO MCP, while an engineer can open the live Windows remote desktop anytime (`RemoteOps.Desktop`, view-only by default, take over keyboard/mouse on demand).
- **Zero Public Inbound Ports & Local Credentials**: Field Agents initiate outbound TLS to your self-hosted Relay (no NAT/firewall headaches), while your AI client, API keys, and operator credentials stay strictly on your local machine.
- **Zero-Shell-Escape Tool Center**: The Relay distributes SHA-256 verified, single-binary native tools (`db-query` and `host-diag` in [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools) for Windows x64 and Linux x86_64, plus controlled browser tools on interactive Windows desktops) so AI can query databases and inspect hosts cleanly without PowerShell escaping bugs — falling back to standard CLI whenever needed.

<p align="center"><img src="assets/remoteops-session-overview.jpg" alt="RemoteOps: AI + Engineer Shared Remote Session" width="100%" /></p>

---

## Interface Preview

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/design/agent-ui-refresh/en-dark.png" alt="RemoteOps Field Agent Dark UI" width="100%" />
      <br /><sub><b>Field Agent UI</b>: One-click 9-digit pairing code with live connection status and capability badges</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/design/agent-ui-refresh/logs-dark.png" alt="RemoteOps Live Audit Logs Drawer" width="100%" />
      <br /><sub><b>Transparent Live Logs</b>: Every remote command and output is visible on the field host with instant stop control</sub>
    </td>
  </tr>
</table>

---

## Core Capabilities

| Area | Highlights |
|---|---|
| **AI Integration (MCP)** | Local STDIO MCP for Codex, Claude Code, Antigravity, etc.; one-time enrollment codes, dynamic `global_guide` delivery, and optional native confirmation dialog fallback |
| **Cross-Platform Shells** | Streaming UTF-8 one-shot & persistent shells: CMD / Windows PowerShell / PowerShell 7 on Windows; `/bin/sh` on Ubuntu Headless (configurable 1–600s timeout & 4 MiB head/tail truncation) |
| **Tool Center Ecosystem** | Relay-managed, SHA-256 verified native packages (`db-query` & `host-diag` from [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools) for Windows & Linux; `agent-browser` & `playwright-mcp` on interactive Windows desktops) with built-in PowerShell/CLI fallback |
| **Files, SSH & Serial** | Integrity-checked chunked file transfer (up to 16 GiB, optional Linux `executable` bit) inside restricted `transfer_root`; jump-host access to internal SSH targets and hardware serial ports |
| **AI Desktop Vision & Human Remote Desktop** | Interactive Windows Agents support AI visual observation (MCP image blocks + UIA tree) and guarded GUI control (`focus_window`, `invoke_control`, `type_text`, `send_input`), alongside `RemoteOps.Desktop` human streaming (Windows x64 / macOS, LAN direct or relayed, bidirectional clipboard, and macOS VideoToolbox decoding); headless/service Agents stay strictly non-graphical |
| **Security & Guardrails** | Control modes (`readonly` / `step_by_step` / `full_access` / `external_approval`), human approval for mutations, least-privilege service scoping helpers, session/owner isolation, and redacted audit logs |

---

## Real-World Workflows

1. **Autonomous "Why Did This Crash?" Investigation**: Leave the Agent running as a Windows Service or non-root Linux `systemd` service. When an alert fires, ask your AI from your laptop or phone to check service status, tail logs, inspect listening ports, and query the database — no screenshot copy-paste tennis.
2. **Closed-Loop Remote Build & Debug**: Compile on your dev machine, push the artifact directly to a remote Windows client or Linux server, run tests, inspect logs/DB tables, fix, and re-deploy automatically in one continuous loop.
3. **Human + AI Co-Troubleshooting**: Let AI gather logs, check DB schemas, and run diagnostics via `db-query` / `host-diag` while an engineer watches or steps into the live remote desktop whenever GUI interaction is needed.

---

## Current Support

| Component | Scope | Status |
|---|---|---|
| **Windows Agent** | Windows x64 CLI / GUI / Windows Service | Core tests pass; native Windows build & runtime regression ongoing |
| **Linux Agent** | Ubuntu 24.04 x86_64 CLI / `systemd` | Native build, 50 isolated E2E checks & service lifecycle pass |
| **Relay & Admin UI** | Linux x64 + Docker + standalone bilingual Vue frontend (`relay-admin`) | Core & three-machine validation pass |
| **Human Desktop Client** | Windows x64, macOS (Apple Silicon / Intel) | Windows native and macOS (VideoToolbox decode, Keychain, bidirectional clipboard, key mapping) CI verified |
| **Controller / MCP** | Windows x64, Apple Silicon macOS | macOS MCP & Linux connection verified; Windows verified via native CI |
| **Devices & Tool Center** | Windows, Linux, SSH, Serial, Tool Center | Local regression & Linux PTY serial tests pass |

Component versions follow each crate's `Cargo.toml` (`cargo metadata --no-deps --format-version 1`). See [Project Status](docs/PROJECT_STATUS.md) for historical validation records.

---

## Quick Start

See the [Documentation Hub](docs/README.md) for full configuration, TLS setup, backups, and troubleshooting.

### 1. Deploy the Self-Hosted Relay (with Bilingual Vue Admin Console)

```bash
cp deploy/relay/.env.example deploy/relay/.env
# Edit deploy/relay/.env before starting:
# - REMOTEOPS_TLS_SANS: your relay DNS name / IP
# - REMOTEOPS_ADMIN_TOKEN: >= 32 random ASCII bytes (startup rejects shorter or placeholder values)
# - REMOTEOPS_ADMIN_PASSWORD: >= 12 chars, non-weak password
# - REMOTEOPS_CONTROLLER_OWNER_ID: non-zero UUID v4
npm --prefix relay-admin ci --ignore-scripts
npm --prefix relay-admin run build
docker compose --env-file deploy/relay/.env -f deploy/relay/docker-compose.yml config --quiet
docker compose --env-file deploy/relay/.env -f deploy/relay/docker-compose.yml up -d --build
curl --fail http://127.0.0.1:18080/health
```

> See [Relay Deployment](docs/Relay部署说明.md) and [Standalone Frontend Deployment](deploy/relay-admin/README.md). Never commit `.env`, tokens, private keys, or real pairing codes.

### 2. Start the Field Agent

- **Windows x64**: Launch Agent GUI or CLI and enter your Relay address to get a 9-digit temporary pairing code.
- **Ubuntu 24.04 x86_64**: Extract the Linux release archive and run:

```bash
sha256sum -c SHA256SUMS
cp agent-config.example.json agent-config.json
# Edit agent-config.json with your Relay address (keep ca_cert: null for public CA)
sudo ./install-remoteops-agent.sh "$PWD/agent-config.json"
sudo ./status-remoteops-agent.sh --pairing
```

Runs under a dedicated low-privilege user with `systemd` auto-restart and `journald` logging. See [Linux Deployment](deploy/agent-service/linux/README.md).

### 3. Enroll Local MCP

Use a one-time setup code issued from the Relay Admin console, restart your AI client, and verify `/mcp`. See [One-Time Setup](docs/mcp-one-time-setup.md) and [macOS MCP Guide](docs/macOSMCP接入说明.md).

### 4. Verify with Read-Only Operations

```text
Pair the field computer with RemoteOps using code 482-915-307.
```

```text
List remote connections, inspect IPv4/gateway/DNS, and check available Tool Center database tools (read-only).
```

---

## Repository Structure

```text
RemoteOps/
├── crates/         # Shared libraries: domain, protocol, session, policy, audit, resources, SSH/serial, AI bridge
├── apps/           # Binaries: Agent GUI/CLI/Service, RemoteOps.Desktop, RemoteOpsBridge, Controller GUI/CLI, MCP Server, Relay
├── autopilot/      # Autopilot core & SQLite store (MIT OR Apache-2.0), RemoteOps adapters, headless worker & HTTP/SSE server (AGPL-3.0-only)
├── relay-admin/    # Standalone bilingual Vue management console
├── deploy/         # Docker Compose, Relay templates, Linux systemd installers, and Skill source
├── scripts/        # Build, signing, packaging, and E2E acceptance scripts
├── tests/          # Standalone integration and MCP smoke tests
└── docs/           # Architecture, security, deployment, and acceptance docs
```

See [Architecture](docs/ARCHITECTURE.md) and [Code Review](docs/CODE_REVIEW.md) for design boundaries.

---

## Build & Verify

```powershell
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
.\scripts\Test-Documentation.ps1
```

Build release assets (Windows) and native Linux Agent:

```powershell
.\scripts\Build-Release.ps1
```

```bash
bash scripts/Build-LinuxAgent.sh
cargo build --locked -p remoteops-relay -p remoteops-controller-mcp
python3 scripts/Test-LinuxAgentE2E.py --output artifacts/acceptance/linux-e2e.json
```

Build the macOS Human Desktop app (Apple Silicon or Intel; requires .NET 10 SDK and Xcode Command Line Tools):

```bash
bash scripts/Build-MacosDesktop.sh
# For Intel macOS: REMOTEOPS_MACOS_ARCH=x86_64 bash scripts/Build-MacosDesktop.sh
```

---

## Documentation

- [Documentation Hub](docs/README.md) · [Security Model](docs/安全模型.md) · [RemoteOps MCP Guide](docs/RemoteOpsMCP使用手册.md)
- [Deployment & Three-Machine Acceptance](docs/部署与三机验收手册.md) · [Linux Acceptance](docs/LinuxHeadless验收报告.md) · [Release Guide](docs/发布与产物说明.md)
- [Standalone Frontend Deployment](deploy/relay-admin/README.md) · [Project Status](docs/PROJECT_STATUS.md) · [Roadmap](docs/ROADMAP.md)
- [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

---

## License

RemoteOps is licensed under [AGPL-3.0-only](LICENSE). It remains self-hosted and vendor-neutral; verify the license terms of any third-party AI or visual provider separately.

The standalone Autopilot crates under [`autopilot/core`](autopilot/core/README.md) and [`autopilot/adapters/sqlite`](autopilot/adapters/sqlite/README.md) are dual-licensed under `MIT OR Apache-2.0` and maintain a strict zero-AGPL dependency boundary. The RemoteOps-bound Autopilot crates ([`autopilot/adapters/remoteops`](autopilot/adapters/remoteops/README.md), [`autopilot/worker`](autopilot/worker/README.md), and [`autopilot/server`](autopilot/server/README.md)) inherit the root `AGPL-3.0-only` license.
