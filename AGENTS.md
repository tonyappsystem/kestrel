# Anvil Engineering Guide

This document describes the workspace layout, architectural invariants, build and verification commands, and contribution conventions for Anvil. It applies to human contributors and AI coding agents alike.

## Project Overview

Anvil is a native Rust + GPUI desktop client for databases, queues, caches, object storage, web endpoints, and CI/CD.

| Crate | Path | Responsibility |
| --- | --- | --- |
| `anvil-core` | `crates/core` | Domain models, profiles, secret store abstraction, provider and capability traits, SQL guard/editing, DataGrip/DBeaver importers, ER diagram and execution plan types |
| `anvil-ui` | `crates/ui` | GPUI views, explorer, panels, dialogs, themes, and Copilot UI |
| `anvil` | `crates/app` | Desktop binary entry point, provider registration, and demo mode |
| `anvil-ai` | `crates/ai` | Anvil Copilot: OpenAI-compatible client, agent loop, policy, redaction, and conversation history |
| `anvil-provider-http` | `crates/providers/http` | Shared HTTP client pinned to `rustls` + `ring`; re-exported by provider crates |
| `anvil-provider-postgres` | `crates/providers/postgres` | PostgreSQL SQL and server administration provider |
| `anvil-provider-mongodb` | `crates/providers/mongodb` | MongoDB document provider |
| `anvil-provider-sqlite` | `crates/providers/sqlite` | SQLite embedded SQL provider |
| `anvil-provider-csv` | `crates/providers/csv` | CSV file SQL provider (read-only, in-memory) |
| `anvil-provider-redis` | `crates/providers/redis` | Redis key/value provider |
| `anvil-provider-rabbitmq` | `crates/providers/rabbitmq` | RabbitMQ queue provider |
| `anvil-provider-nats` | `crates/providers/nats` | NATS messaging provider |
| `anvil-provider-mqtt` | `crates/providers/mqtt` | MQTT messaging provider |
| `anvil-provider-s3` | `crates/providers/s3` | S3-compatible object storage provider (S3/R2/MinIO/Spaces) |
| `website` | `website/` | Astro + Tailwind landing page and interactive workbench for `useanvil.dev` |

## Agent Boundaries

- **Always:** Branch from `main` (`feat/*`, `fix/*`, `docs/*`, `refactor/*`, `test/*`, `chore/*`), run the verification commands below for affected areas, and open a Pull Request targeting `main` so CI and GitHub Release notes track every change.
- **Ask first:** Before adding workspace dependencies, introducing `unsafe` blocks, changing public traits in `anvil-core`, or cutting a release (`v*` tag).
- **Never:** Commit or push directly to `main`, weaken or delete tests to make CI pass, commit secrets or private/company identifiers, or add banned TLS crates (`openssl`, `native-tls`, `aws-lc`).

## Core Architectural Invariants

### TLS Policy

- Every provider uses `rustls` with the `ring` backend.
- Never add `openssl`, `openssl-sys`, `native-tls`, `aws-lc-rs`, or `aws-lc-sys` to any dependency graph.
- `./scripts/check-tls-deps.sh` enforces this policy; run it before submitting changes and in CI.
- `mongodb = "=3.10.2"` is pinned because MongoDB 3.11+ switched its `rustls-tls` feature to `aws-lc-rs`.
- Do not upgrade `reqwest` to 0.13 (it pulls `aws-lc-rs`). Provider crates must not declare `reqwest` directly; depend on `anvil-provider-http` and use its re-export.

### Security and Safety

- Secrets live only in `SecretStore` (OS keyring). Never write secrets to `profiles.json`, logs, crash output, or `Debug` output; custom `Debug` implementations and serializations must redact secret material.
- `read_only` is a hard guarantee enforced in both the UI and every provider. Use `ensure_writable` and the SQL guard helpers before any write operation.
- Writes and privileged probes against `Environment::Prod` connections must pass through the confirmation and approval guardrails in the UI and Copilot policy.
- Anvil Copilot is read-only and metadata-only (`never_send_row_values: true`) by default. Preserve secret and PII redaction, environment scoping, row-value policy, and Prod approval gates.
- External drivers/plugins run as explicit executables from manifests; downloads are SHA-256 verified and cached before first use.

### Capability Traits

- Keep `ConnectionProvider` minimal: identity, kind, `read_only`, `test_connection`, and `disconnect`.
- Expose optional capabilities through the trait accessors: `as_sql()`, `as_sql_admin()`, `as_document()`, `as_kv()`, `as_queue()`, `as_object()` (object storage), `as_resources()`, `as_logs()`, `as_cicd()`, and `as_web()`.
- `crates/ui` talks to providers exclusively through traits defined in `anvil-core`. `anvil-core` must not depend on providers, UI, or GPUI.

## Build and Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/check-tls-deps.sh
```

When modifying `website/`:

```sh
cd website && npm run check && npm run build
```

Run the demo workspace with `cargo run -p anvil -- --demo`.

## Release Profiles and CI

- `[profile.release]`: `lto = "off"`, `strip = true`. Used for fast local release builds.
- `[profile.dist]`: inherits `release`, with `lto = "thin"`, `codegen-units = 1`, `strip = true`. Used by `.github/workflows/release.yml` for tagged multi-OS releases (`v*` -> Windows x86_64, macOS Apple Silicon & Intel, Linux x86_64 & ARM64, plus `SHA256SUMS.txt`).
- `[profile.dev.package."*"]`: `opt-level = 3` for dependencies.
- Tags containing `-` (such as `v0.2.0-pre` or `v0.2.0-rc.1`) are published as GitHub Pre-releases; clean tags (`v0.2.0`) become Latest release.

Release builds must use `rustls` + `ring` only; the TLS dependency check runs in CI and before releases.

## GitHub Flow, PRs, and Commits

- `main` is the single long-lived branch and must always stay green and releasable.
- Never commit or push directly to `main`. Always create a topic branch from `main`: `feat/*`, `fix/*`, `docs/*`, `refactor/*`, `test/*`, `chore/*`.
- Open a Pull Request targeting `main` for every change (PR titles and commits feed GitHub Release notes automatically).
- Cut releases directly from `main` using `v*` tags (`v0.2.0-pre` for pre-releases, `v0.2.0` for stable releases).
- Use Conventional Commits: `<type>(<scope>): <summary>`, with imperative, lowercase summaries and no trailing period. Examples: `feat(explorer): add table filter`, `fix(postgres): handle empty result sets`, `chore(ci): install Linux GUI dependencies`.

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for the full contributor and vulnerability reporting process.
