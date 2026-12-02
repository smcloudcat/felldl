<div align="center">

# Felldl

**A cross-platform download manager with a shared Rust engine and React interface.**

[简体中文](README.md) · [English](README.en.md)

[![Release](https://img.shields.io/github/v/release/smcloudcat/felldl)](https://github.com/smcloudcat/felldl/releases/latest)
[![CI](https://github.com/smcloudcat/felldl/actions/workflows/ci.yml/badge.svg)](https://github.com/smcloudcat/felldl/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](Cargo.toml)

[Download](https://github.com/smcloudcat/felldl/releases/latest) · [Release history](releases/README.md) · [Report an issue](https://github.com/smcloudcat/felldl/issues) · [Release guide](.github/RELEASING.md)

</div>

## Overview

Felldl provides download management on Windows, macOS, Linux, and Android. The graphical application, headless `fdl` client, and MCP interfaces share the same Rust engine. A browser extension can hand downloads to the running application.

## Features

| Category | Capabilities |
| --- | --- |
| Download engine | Segmented HTTP/HTTPS transfers, resume, retries, global and per-task speed limits, concurrency queues, scheduled tasks |
| Protocols & resources | FTP/FTPS, SFTP, BitTorrent/magnets; web resource analysis, site crawling, and HLS downloads |
| Task management | Categories, search, batch actions; remove tasks with or without deleting local files |
| Network configuration | Proxies, Cookie/Referer, custom request headers, authentication, mirrors; custom DNS (UDP/TCP) and DoH (e.g. `https://doh.lwcat.cn/dns-query`) |
| Browser integration | Chrome/Edge MV3 extension, download interception and batch link submission; native downloads remain available when the app is offline |
| CLI & AI | `fdl` for standalone downloads or app control; embedded MCP HTTP endpoint and optional stdio bridge |
| Interface & appearance | Chinese and English UI, light/dark themes, mint and custom accents, background images and glass effects, automatic settings saving |
| Updates & desktop integration | Update checks, signed update manifests, multi-route resume; desktop tray, notifications, and single-instance behavior |
| Diagnostics | Developer mode writes info/debug logs to local files, shows crash reports (Rust panics and frontend JS errors), and exports a redacted diagnostic bundle |

Segmented downloads depend on the server's Range support. Behavior varies by protocol, media source, and operating system. HLS support does not mean that every video can be downloaded or that DRM can be bypassed. Download only content you are authorized to access.

## Downloads & installation

Use the **Assets** attached to the [latest Release](https://github.com/smcloudcat/felldl/releases/latest). Replace `<version>` in the names below with the selected version.

| Platform / component | File name | Usage |
| --- | --- | --- |
| Windows x64 | `Felldl-<version>-win-x64.exe` | Portable executable, not an installer; requires WebView2 |
| macOS Apple Silicon | `Felldl-<version>-macos-arm64.dmg` | Open the image and drag the app to Applications |
| macOS Intel | `Felldl-<version>-macos-x64.dmg` | Same procedure; choose the architecture matching your processor |
| Linux x64 | `Felldl-<version>-linux-x64.AppImage` | Mark executable, then run |
| Debian / Ubuntu x64 | `Felldl-<version>-linux-x64.deb` | Install with the system installer or `apt` |
| Android arm64 | `Felldl-<version>-android-arm64.apk` | Install on arm64 devices and follow system permission prompts |
| Android x86_64 | `Felldl-<version>-android-x86_64.apk` | For devices or emulators using this architecture |
| Command line | `fdl-<version>-<platform>-<arch>[.exe]` | Standalone CLI for Windows, macOS, and Linux |
| MCP stdio bridge | `Felldl-<version>-mcp-win-x64.exe` | Prebuilt Windows binary; build from source for other platforms |
| Browser extension | `Felldl-<version>-extension.zip` | Extract and load the directory containing `manifest.json` |

- **macOS:** Current packages have no Apple developer signature or notarization. Follow system security prompts only for a verified download. Update manifest signatures are not operating-system code signatures.
- **Linux:** AppImage runtime dependencies vary by distribution. The tray requires AppIndicator; if unavailable, closing the window may exit the application.
- **Android:** The project declares `minSdk=24` (Android 7.0), which does not imply testing on every device. APK installation and updates may require permission to install unknown apps. Background behavior and directory access are restricted by Android.
- **Request headers:** Add custom headers per task in the desktop dialog, the CLI (`-H`), or the API. They are stored with encrypted credentials, kept out of task snapshots, and sent only to the task's original origin; redirects to another host, port, or scheme drop them. Engine-controlled headers such as `Host`, `Range`, and `Content-Length` are rejected.
- **Older versions:** Refer to their own release notes and assets; the current matrix must not be applied retroactively.

## Quick start

### Graphical application

1. Start the application and confirm your download directory in Settings.
2. Create a task, paste a download URL, and adjust connections, speed limits, or scheduling if needed.
3. Use the task list to monitor progress, pause, resume, or open completed files.
4. Settings save automatically. Appearance changes preview immediately; inspect the status and retry if saving fails.

### Command line

```bash
# Standalone download; resume when the URL and output directory match a stored task
fdl download https://example.com/file.iso -o ./downloads -c 16

# These commands control a running app with its local interface enabled
fdl add https://example.com/file.zip
fdl list --json
fdl get <task-id>
fdl pause <task-id>
fdl resume <task-id>
fdl stats
```

`fdl cancel --delete-file <task-id>` removes both the task and its file; use it carefully. Standalone downloads use a separate `<data-directory>/cli` task store instead of modifying the GUI store. Changed redirects or signed URLs may prevent a match. Skipping an already completed task checks file size, not a fresh content hash. See `fdl --help` and `fdl download --help` for available options.

### Browser extension

1. Download and extract the extension ZIP, or use the source tree's `extension/` directory. The extension requests site access and Cookie permissions to hand off authenticated downloads; enable it only if you trust this purpose.
2. Open `chrome://extensions/` or `edge://extensions/`, enable Developer mode, and load the directory containing `manifest.json`.
3. Start Felldl, enable the local interface under Settings → Browser integration, and copy its port and Token.
4. Enter the same port and Token in the extension settings.

Restart the application after changing the local interface switch or port. A busy port may cause a fallback port to be used; trust the actual address shown in Settings. The extension handles supported HTTP/HTTPS downloads only. Cookies, Tokens, and authentication information are sensitive; redact them from public issues and logs.

### MCP integration

The embedded endpoint uses **Streamable HTTP**. With the app running and its local interface enabled, use the complete address shown in Settings in a client supporting this transport:

```text
http://127.0.0.1:8899/mcp?token=<YOUR_TOKEN>
```

The actual port may differ. The endpoint binds to loopback only and requires a Token. It does not expose a server-initiated SSE stream (`GET /mcp` returns 405). Token changes take effect immediately, so update clients too; the stdio bridge reads its Token at startup and should be restarted after a change. Client configuration formats differ; use your client's HTTP MCP configuration rather than copying another client's schema.

Clients supporting stdio only can use the bridge, for example:

```json
{
  "mcpServers": {
    "felldl": {
      "command": "/absolute/path/to/felldl-mcp",
      "args": []
    }
  }
}
```

On Windows, set `command` to the actual `.exe` path. The bridge requires a running Felldl instance. Port and Token resolution uses: `--port` / `--token` → `FELLDL_PORT` / `FELLDL_TOKEN` → application settings.

Tools cover adding, listing, inspecting, pausing, resuming, canceling, and reporting download statistics. To access an Android endpoint from a connected computer, use `adb forward tcp:8899 tcp:8899`; adjust the forwarded port and client address if there is a conflict.

## Build from source

Run these commands from the repository root. **Node.js 22** (matching CI) and the current stable Rust toolchain are recommended. The repository does not declare a tested minimum Rust version. Desktop builds also require the corresponding Tauri system dependencies; Windows needs MSVC build tools and WebView2.

```bash
npm --prefix ui ci

# Development with the repository's local Tauri CLI
./ui/node_modules/.bin/tauri dev

# Windows: build NSIS / MSI installers
./ui/node_modules/.bin/tauri build

# CLI and MCP bridge
cargo build --release --locked -p felldl-cli -p felldl-mcp
```

In Windows PowerShell, use `& .\ui\node_modules\.bin\tauri.cmd dev`, or replace `dev` with `build`. A portable build does not need the NSIS/WiX packaging tools:

```bash
npm --prefix ui run build
cargo build --release --locked -p felldl --features custom-protocol
```

The Windows portable binary is `target/release/felldl.exe`; installers are under `target/release/bundle/`. Release builds must embed the frontend, not distribute development resources that depend on `localhost:1420`.

### macOS & Linux

Build macOS `.dmg` packages on macOS. The Linux release workflow uses Ubuntu 22.04. System dependencies and commands are also recorded in the [release workflow](.github/workflows/release.yml):

```bash
# Debian / Ubuntu build dependencies
sudo apt-get update
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev patchelf libssl-dev file

# Choose the command matching the build host
./ui/node_modules/.bin/tauri build --bundles dmg
./ui/node_modules/.bin/tauri build --bundles deb,appimage
```

Platform configurations are in `src-tauri/tauri.macos.conf.json` and `src-tauri/tauri.linux.conf.json`. GitHub Actions builds the macOS dual-architecture and Linux release assets.

### Android

Use the version-controlled scripts from Windows PowerShell. Avoid hand-packing without the required generated environment and version information:

```powershell
# Set JAVA_HOME and ANDROID_HOME; prepare SDK / NDK / cargo-ndk
.\scripts\setup-android.ps1

# Build signed release packages for each architecture
.\scripts\build-android.ps1 -Release -Abi arm64
.\scripts\build-android.ps1 -Release -Abi x86_64
```

The setup script currently defaults to SDK platform 36, Build Tools 37.0.0, NDK 30.0.16248370, and CMake 4.1.2. Configure a JDK compatible with the current Gradle/AGP and set `JAVA_HOME`; the scripts say 17+, but the exact requirements depend on Gradle/AGP. Verify the build script's chosen NDK separately from Gradle/AGP's internal configuration. Script parameters allow adjustments; the scripts are authoritative.

Provide signing material through the ignored `src-tauri/gen/android/keystore.properties`, or the four environment variables `FELLDL_KEYSTORE_FILE`, `FELLDL_KEYSTORE_PASSWORD`, `FELLDL_KEY_ALIAS`, and `FELLDL_KEY_PASSWORD`; see `keystore.properties.example` in the same directory. Never commit keys, passwords, or update-signing private keys. APKs are written to `src-tauri/gen/android/app/build/outputs/apk/<abi>/release/`.

## Project structure

```text
felldl/
├── core/src/       # Download engine, protocols, local HTTP API, MCP, update verification
├── cli/            # Headless fdl client
├── mcp/            # stdio-to-local-API bridge
├── src-tauri/      # Desktop and Android shells, platform integration
├── ui/             # React 19 + TypeScript + Vite
├── extension/      # Chrome / Edge MV3 extension
├── scripts/        # Android setup/build and fallback push tools
├── releases/       # Version-controlled bilingual release notes
└── .github/        # CI, release workflow, guide, and template
```

## Validation & contributing

```bash
cargo fmt --all -- --check
cargo test --locked -p felldl-core --lib
cargo test --locked -p felldl-core --tests
cargo test --locked -p felldl-mcp
cargo test --locked -p felldl --lib
npm --prefix ui test
npm --prefix ui run build
```

Desktop tests require platform build dependencies. Ignored network-timeout or manual tests are not tests that have run. See [ci.yml](.github/workflows/ci.yml) for the actual CI scope. Each Release records its verified scope and untested areas instead of keeping a cumulative test count in the README.

When reporting an issue, include the application version, OS/architecture, reproduction steps, expected versus actual behavior, and redacted errors. Run relevant checks before submitting code. Keep Chinese and English descriptions aligned when changing behavior or documentation.

### Developer mode and logs

The **Developer** section in Settings can enable developer mode:

- Logs go to `logs/` inside the app data directory, split by day and rolled to a numbered file after 4 MB. The default retention is 7 days and is configurable.
- With developer mode off, only warnings/errors and crash reports are written, so normal use does not fill the disk.
- Rust panics additionally produce `crash-<time>-<pid>.log` with version, OS, panic location, backtrace, and recent log lines.
- JavaScript errors in the WebView (uncaught exceptions and unhandled rejections) are reported by the frontend into the same log.
- **Export diagnostics** writes a plain-text bundle (environment information, recent log, tails of every log and crash file), saved to the download directory by default.
- Logs are redacted before writing: tokens, passwords, cookies, Authorization headers, and credentials in URLs become `***`. Still worth a quick look before sharing.
- Times are UTC. On Android only Rust-side panics are captured; Java exceptions and system kills do not appear in crash reports.

## Releases & security boundaries

- `releases/v<version>.md` is the version-controlled source of release notes; GitHub Release uses the same body.
- Titles use `Felldl v<version>` with fixed, matching Chinese and English sections. See the [release guide](.github/RELEASING.md) and [Release template](.github/RELEASE_TEMPLATE.md).
- Ed25519 manifest signatures and file digests verify in-app updates. They do not guarantee the absence of all runtime risks and do not replace Apple/Windows code signing or Android installation certificates.
- Automatic update downloads support mirror fallback and resume, but third-party mirror availability is not guaranteed. Download manually from the version's Release if updating fails.
- `version.json` and the signed manifest identify the same published version and UTC timestamp. Documentation-only changes do not re-sign artifacts, move tags, or alter historical publication times.

## License

The [Cargo workspace](Cargo.toml) declares the MIT license.
