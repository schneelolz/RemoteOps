<div align="center">

<img src="assets/brand/remoteops-logo.svg" alt="RemoteOps logo" width="520" />

<br />

<img src="assets/remoteops-hero-banner.jpg" alt="RemoteOps: AI Client, Local MCP, Human Desktop Controller, Self-Hosted Relay, and Field Windows/Linux Agents" width="100%" />

**A self-hosted AI-assisted & human-supervised remote operations platform — automate tedious diagnostics while keeping strict connection, approval, and audit boundaries.**

[中文](README.md) · [English](README.en.md) · [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools)

[![CI](https://github.com/schneelolz/RemoteOps/actions/workflows/ci.yml/badge.svg)](https://github.com/schneelolz/RemoteOps/actions/workflows/ci.yml)
[![Security](https://github.com/schneelolz/RemoteOps/actions/workflows/security.yml/badge.svg)](https://github.com/schneelolz/RemoteOps/actions/workflows/security.yml)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only-f97316)](LICENSE)

</div>

---

## Why RemoteOps?

Traditional remote desktop tools only solve human-to-human screen sharing, while giving AI raw SSH access lacks guardrails and auditability. **RemoteOps** unifies both into a **self-hosted, policy-enforced, auditable** operations fabric:

- **Zero Public Inbound Ports**: Field Windows and Linux Agents initiate outbound TLS connections to your self-hosted Relay, working seamlessly behind NAT or firewalls.
- **Credentials Stay Local**: AI clients, API keys, and operator credentials never leave the engineer's machine.
- **Dual-Channel AI + Human Collaboration**: AI runs read-only diagnostics, transfers files, and queries databases via local STDIO MCP, while engineers can open the live desktop anytime (view-only by default, take over keyboard/mouse on demand).
- **Centralized Tool Center**: The Relay hosts and distributes signed, zero-dependency native utilities (such as `db-query` in [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools) and headless browsers), with automatic fallback to PowerShell/CLI if a tool is unavailable.

```mermaid
flowchart LR
    AI[AI Client: Codex / Claude / Antigravity] --> MCP[Local STDIO MCP / Controller]
    Human[Engineer] -->|Approve, Take Over, Stop| MCP
    Human -->|Desktop Controller| Relay
    MCP -->|Encrypted Request| Relay[Self-Hosted Relay + Vue Admin + Tool Center]
    Relay --> Agent[Field RemoteOps Agent]
    Agent -->|Outbound TLS| Relay
    Agent --> Target[Windows / Linux / SSH / Serial / Tool Center]
```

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
| **AI Integration (MCP)** | Local STDIO MCP for Codex, Claude, Antigravity, etc.; one-time enrollment codes and dynamic `global_guide` delivery |
| **Cross-Platform Shells** | Streaming UTF-8 one-shot & persistent shells: CMD / Windows PowerShell / PowerShell 7 on Windows; `/bin/sh` on Ubuntu Headless |
| **Tool Center Ecosystem** | Relay-managed, SHA-256 verified native packages (`db-query` from [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools), `agent-browser`, `playwright-mcp`) with built-in PowerShell/CLI fallback |
| **Files, SSH & Serial** | Integrity-checked file transfer inside restricted roots; jump-host access to internal SSH targets and hardware serial ports |
| **Human Remote Desktop** | Unified desktop controller (Windows x64 / macOS) with Relay-issued authorization strings, device revocation, LAN direct or relayed desktop streaming, bidirectional clipboard, and macOS VideoToolbox decoding |
| **Security & Guardrails** | Three control modes (`readonly` / `step_by_step` / `full_access`), human approval for mutations, session/owner isolation, and redacted audit logs |

---

## Real-World Workflows

1. **Zero-Script Server Migration**: Pair both old and new hosts, let the AI export Docker images/configs/volumes, transfer them over, start services, and verify health — while you only approve critical checkpoints.
2. **Shell-Free Database Diagnostics**: Deploy `db-query` via the Tool Center to query PostgreSQL and SQL Server over structured JSON-RPC without PowerShell quote/`$` escaping bugs or ODBC dependencies, falling back cleanly to `sqlcmd`/`psql` whenever needed.
3. **Jump-Host SSH & Serial Troubleshooting**: Use a field PC as a controlled relay point to inspect switches, industrial controllers, or private-network hosts.

---

## Current Support

| Component | Scope | Status |
|---|---|---|
| **Windows Agent** | Windows x64 CLI / GUI / Windows Service | Core tests pass; native Windows build & runtime regression ongoing |
| **Linux Agent** | Ubuntu 24.04 x86_64 CLI / `systemd` | Native build, 50 isolated E2E checks & service lifecycle pass |
| **Relay & Admin UI** | Linux x64 + Docker + standalone Vue frontend (`relay-admin`) | Core & three-machine validation pass |
| **Human Desktop Client** | Windows x64, macOS (Apple Silicon / Intel) | Windows native and macOS (VideoToolbox decode, Keychain, bidirectional clipboard, key mapping) CI verified |
| **Controller / MCP** | Windows x64, Apple Silicon macOS | macOS MCP & Linux connection verified; Windows verified via native CI |
| **Devices & Tool Center** | Windows, Linux, SSH, Serial, Tool Center | Local regression & Linux PTY serial tests pass |

Component versions follow each crate's `Cargo.toml` (`cargo metadata --no-deps --format-version 1`). See [Project Status](docs/PROJECT_STATUS.md) for historical validation records.

---

## Quick Start

See the [Documentation Hub](docs/README.md) for full configuration, TLS setup, backups, and troubleshooting.

### 1. Deploy the Self-Hosted Relay (with Vue Admin Console)

```bash
cp deploy/relay/.env.example deploy/relay/.env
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
├── apps/           # Binaries: Agent GUI/CLI/Service, Controller GUI/CLI, MCP Server, Relay
├── relay-admin/    # Standalone Vue management console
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
- [Standalone Frontend Deployment](deploy/relay-admin/README.md) · [preview.17 Delivery](docs/relay-admin-split-preview17.md)
- [Project Status](docs/PROJECT_STATUS.md) · [Roadmap](docs/ROADMAP.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

---

## License

RemoteOps is licensed under [AGPL-3.0-only](LICENSE). It remains self-hosted and vendor-neutral; verify the license terms of any third-party AI or visual provider separately.
