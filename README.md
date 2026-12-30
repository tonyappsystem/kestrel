<div align="center">
  <img src="crates/ui/assets/anvil-logo.svg" alt="Anvil logo" width="68" height="68" />
  <h1>Anvil</h1>
  <p>
    <strong>Databases, queues, and clusters in one native Rust + GPUI desktop app.</strong>
  </p>
  <p>
    <a href="https://useanvil.dev"><img src="https://img.shields.io/badge/website-useanvil.dev-38BDF8?style=flat" alt="Website" /></a>
    <a href="https://github.com/sequester0/anvil/releases/latest"><img src="https://img.shields.io/github/v/release/sequester0/anvil?include_prereleases&label=download&color=0284C7" alt="Latest Release" /></a>
    <a href="https://github.com/sequester0/anvil/actions/workflows/ci.yml"><img src="https://github.com/sequester0/anvil/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rust-stable-orange?logo=rust" alt="Rust" /></a>
    <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License" /></a>
  </p>
  <p>
    <a href="https://useanvil.dev">Live Browser Demo</a> ·
    <a href="https://github.com/sequester0/anvil/releases/latest">Download (Windows · macOS · Linux)</a> ·
    <a href="#building-from-source">Build from Source</a>
  </p>
</div>

<br />

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/anvil-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/anvil-light.png" />
    <img src="docs/screenshots/anvil-dark.png" alt="Anvil desktop workbench showing Explorer, SQL console, results grid, and read-only Copilot" width="100%" />
  </picture>
</p>

## Supported Services

| Service | Capabilities |
| --- | --- |
| **PostgreSQL** | SQL console, multi-result tabs, WHERE filter, FK navigation, ER diagrams, row counts, roles/grants DDL, tablespaces |
| **SQL Server / MSSQL** | SQL console, Windows Auth & SQL Auth, ER diagrams, row counts, server/database principals, linked servers |
| **MongoDB** | Find & aggregation pipelines, table & Extended JSON views, document CRUD, Atlas SRV & replica sets |
| **Redis** | Key browser, scanner, inspector, command runner |
| **RabbitMQ** | Queues, exchanges, bindings, message peek/publish |
| **NATS** | Subjects/streams browse + publish (native) |
| **MQTT** | Topic publish/subscribe monitor (native) |
| **SQLite** | Local SQL database (native) |
| **CSV** | CSV folder/file as read-only SQL tables (native) |
| **Web Server** | HTTP endpoint browser/request-response/health monitor (native) |
| **Plugins** | Third-party service drivers via manifest + lazy-downloaded executable (JSON-lines protocol) |
| **MinIO / S3** | Bucket/prefix browser, instant filter, structured CSV/TSV table preview, PDF/image/text preview with zoom/pan, upload/download |
| **Jenkins** | Jobs, build history, live build console logs |

## Native Performance

Anvil compiles to a single native binary with GPU-accelerated rendering (`gpui`), with no Electron, Chromium, or JVM runtime.

| Scenario (Windows 11 Task Manager) | Anvil | DataGrip | Difference |
| --- | ---: | ---: | ---: |
| **Idle** (no open connections) | **63.3 MB** | 1,240.5 MB | **19.6x less RAM** |
| **Active** (connections & tabs open) | **103.0 MB** | 1,395.8 MB | **13.5x less RAM** |

## Highlights

- **GPU-accelerated Islands UI (`gpui`)** with 5 built-in themes (Anvil Dark, Anvil Midnight, Anvil Light, Tokyo Night, Catppuccin Mocha) and custom user themes (`themes/*.json`).
- **Safety by default:** OS keyring secret storage, hard Read-Only mode, and Production write confirmation guardrails.
- **Local migration:** import connections from DataGrip (`dataSources.xml` / clipboard) and DBeaver (`.dbp` / local workspace) without sending credentials over the network.
- **Optional Anvil Copilot:** read-only, metadata-only by default (`never_send_row_values: true`) cross-datasource AI assistant with automatic secret and PII redaction plus Production approval gates.
- **Pure `rustls` + `ring` TLS stack:** zero OpenSSL or `aws-lc-rs` dependencies, verified in CI by `scripts/check-tls-deps.sh`.

## Download & Demo Mode

Pre-built binaries for **Windows (x86_64)**, **macOS (Apple Silicon & Intel)**, and **Linux (x86_64 & ARM64)** are published on [GitHub Releases](https://github.com/sequester0/anvil/releases/latest).

You can also try Anvil with in-process demo providers and sample data, without any live services:

```sh
cargo run -p anvil -- --demo
```

Open a specific demo view with `ANVIL_DEMO_VIEW`:

```sh
ANVIL_DEMO_VIEW=mongodb cargo run -p anvil -- --demo
```

Supported views include SQL (`postgres/mssql/sqlite/csv`), `mongodb`, `redis`, `rabbitmq`, `nats`, `mqtt`, and S3-compatible object storage (`s3/r2/minio/spaces`).

## Building from Source

Requirements:

- Rust stable toolchain (see `rust-toolchain.toml`).
- Linux: `pkg-config`, `libdbus-1-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, and the X11/Wayland/fontconfig development packages required by GPUI.

```sh
cargo run -p anvil
cargo build --release -p anvil
cargo test --workspace
./scripts/check-tls-deps.sh
```

Tagged releases use the `dist` Cargo profile (`cargo build --profile dist -p anvil`).

## Acknowledgments

Special thanks to [@alp1x](https://github.com/alp1x) for designing [useanvil.dev](https://useanvil.dev).

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) for the GitHub Flow branching model, commit conventions, and verification checklist. Security reports should follow [SECURITY.md](SECURITY.md).

Anvil is dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project shall be dual-licensed as above, without any additional terms or conditions.
