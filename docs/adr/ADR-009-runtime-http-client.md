# ADR-009: Rust-side HTTP client for web tools

Status: Accepted (F-03, 2026-11-23)

## Decision

`harness-runtime` fetches web pages itself with `reqwest` 0.13 (`rustls-no-provider`,
`charset`, `http2`, `gzip`; no default features) and `rustls` 0.23 with the `ring`
provider installed at first use. Certificates are checked with
`rustls-platform-verifier`, which uses the OS trust store.

## Context

Web tools (WebFetch, then WebSearch's brokered backend) must be brokered by Rust, like
every other tool, so that Rust applies domain permissions, refuses private addresses,
re-checks every redirect, caps sizes and caches pages for citation checks. Provider
HTTP stays in Python. Before this, the runtime had no HTTP client.

reqwest's default `rustls` feature selects `aws-lc-rs`, which needs cmake and NASM to
build on Windows. `ring` needs only a C compiler, which CI already has. Shelling out to
`curl` was considered and rejected: its behaviour differs between platforms, and it
would be another external program to find and trust.

## Consequences

- About 60 new crates in `Cargo.lock`; no aws-lc.
- System proxy settings are not used (`system-proxy` is off), so a fetch goes directly
  to the address Rust checked and pinned.
- Requests are pinned to the resolved, checked addresses (`resolve_to_addrs`), which
  defeats DNS rebinding between the check and the connection.
