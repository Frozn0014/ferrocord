---
type: workflow
title: Testing, CI and releases
description: Local Rust checks, the GPUI testbed, and the CI and release workflows.
tags: [testing, ci, release, development, testbed]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-164e2da859b5277df81c7d94
    resource: repo://.github/workflows/ci.yml
  - id: openwiki-source-4d1d392666be6dfdd7a91a2e
    resource: repo://.github/workflows/release.yml
  - id: openwiki-source-76478c25db28b99104e23105
    resource: repo://scripts/release.sh
  - id: openwiki-source-d85937fdb329c1291634db83
    resource: repo://tools/gpui-testbed/Cargo.toml
  - id: openwiki-source-48a8b96d98e2d32d7937389c
    resource: repo://tools/gpui-testbed/src/main.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Testing, CI and releases

## Local checks

Use stable Rust with rustfmt and Clippy. Before a pull request, run the checks described in CONTRIBUTING.md.

```powershell
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Tests are commonly colocated with their implementations in `#[cfg(test)]` modules. Overlay routing, docking, theme parsing, history and configuration include platform-independent logic that can be tested across operating systems.

## GPUI testbed

The testbed under `tools/gpui-testbed` is a separate Cargo workspace. It provides a small GPUI window for manual overlay development and loads the DLL specified by `FERROCORD_UI_DLL`.

```powershell
cargo build -p ferrocord-ui
$env:FERROCORD_UI_DLL = "$PWD\target\debug\ferrocord_ui.dll"
Set-Location tools/gpui-testbed
cargo run
```

The testbed is excluded from the main workspace and CI. Its window is useful for visual checks, but its rendering path differs from Phoenix. Validate changes in Phoenix as well. The overlay writes logs to `%LOCALAPPDATA%\ferrocord\ui.log`.

## Continuous integration

The CI workflow runs on Windows, Ubuntu and macOS for pull requests and pushes to main. All three platforms run Clippy, tests and a release build of ferrocord. Windows additionally checks formatting and builds the UI crate.

## Releases

`scripts/release.sh` reads the version from `crates/ferrocord/Cargo.toml`, runs checks, builds for the current platform and packages the result in `dist`. Windows archives include the UI DLL.

Without arguments the script builds a local archive. The `--publish` option requires a clean main branch synchronized with origin/main and an unused version tag. It pushes the tag and creates a draft GitHub release. The release workflow builds on all three platforms and uploads the archives to that draft. Publish it manually once the builds are attached.
