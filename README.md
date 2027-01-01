# The Small POS for Windows

**An offline-first Windows till for restaurants, cafes, and shops.** Take orders at the counter or at a table. Work is saved locally when the internet drops and syncs when the connection returns.

[Download the latest Windows installer](https://github.com/EpsylonBita/The-Small-POS/releases/latest) | [Product website](https://www.the-small.ai/)

![The Small pickup order example showing the menu and order total](docs/media/pickup-order-demo.png)

*Example pickup order in The Small.*

## Download and setup

Open the latest release, choose the signed Windows x64 `.exe` installer under **Assets**, and connect the app to your shop. For help, see [Support](SUPPORT.md).

## Developer documentation

`pos-tauri/` is the desktop source of truth for local development, packaging, updater artifacts, and support operations.

## Status Snapshot (2026-02-23)

- Native-only cutover is complete in `pos-tauri` (Tauri 2 + Rust runtime; no legacy desktop globals or preload surfaces).
- Desktop runtime path is bridge-only: renderer -> typed bridge -> Tauri commands/events -> Rust services.
- Offline-first behavior is active: local SQLite write + sync queue first, remote sync deferred while offline, automatic queue drain on reconnect.
- Security/native migration implementation is complete except for the planned 24-hour staging soak run.

## Runtime At A Glance

- Frontend: React 19 + TypeScript + Vite (`src/renderer/`)
- Desktop bridge: `src/lib/ipc-adapter.ts`, `src/lib/event-bridge.ts`
- Backend: Rust commands and service modules (`src-tauri/src/commands/`, `src-tauri/src/`)
- Data: SQLite (`pos.db`) + sync queue + keyring-backed credentials
- Packaging: Windows x64 NSIS bundle + signed updater manifest (`latest.json`)

## Project Layout

- `src-tauri/`: Rust backend, Tauri config/capabilities, build metadata
- `src/`: React renderer, bridge contracts, runtime adapters
- `scripts/`: parity/security checks, smoke runner, release helpers
- `docs/media/`: the picture on this page

## Prerequisites

- Node.js 22.12+
- npm
- Rust 1.94+ (CI uses 1.94.1)
- Windows target: `x86_64-pc-windows-msvc`
- Visual Studio Build Tools (for Windows native Rust dependencies)

## Quick Start

Use the private monorepo with the sibling shared package. Run these commands in pos-tauri.
The first command checks the Git root, HEAD, origin/master and the latest public Windows release
before installing anything. Preserve local work before updating a stale checkout. Local build
checks use the cached Git reference and never contact the network. The public source mirror
contains only the desktop subtree.

```bash
node scripts/check-version-baseline.mjs --remote
npm ci --prefix ../shared
npm ci
```

Run desktop app in dev:

```bash
npm run pos:tauri:dev
```

The desktop uses Tauri 2.13.1, its CLI 2.13.1 and the JavaScript API 2.13.0.
The native updater verifies the app version in the signed manifest. Run npm run
test:renderer and cargo check --locked --all-targets --manifest-path src-tauri/Cargo.toml
before packaging.

For an isolated setup preview on Windows, close other dev sessions on port 1420 and
use Start-POS-Preview.cmd in this directory. It checks the live baseline first and
uses the onboarding-preview feature and a separate application identifier.

### Agent door (dev only)

Lets an agent drive the running dev app through structured page elements instead of screenshots and pixel clicks.

This door is for test devices only. It is never a remote-support path; store support uses the in-app support code and visible session banner.

```bash
npm run pos:tauri:dev:agent
```

- The script is `pos:tauri:dev` plus `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222`.
- With it, the app's WebView2 serves the Chrome DevTools Protocol on `127.0.0.1:9222`, loopback only.
- The `pos-tauri-webview` server in the repository `.mcp.json` is the official Playwright MCP (`@playwright/mcp`, pinned) with `--cdp-endpoint http://127.0.0.1:9222`. Through it an agent can:
  - read the page as an accessibility snapshot;
  - click and type by element;
  - read console messages and network requests;
  - take screenshots;
  - emulate dark/light and reduced motion.
- When the app is not running with this script, the server's tools just fail to connect.

Limits:
- Release startup must strip `--remote-debugging-port` from inherited `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` before creating a WebView. `scripts/check-release-runtime-config.mjs` checks the native startup guard, including in the public source mirror.
- Native Windows dialogs and the print spooler are outside the WebView, so the door cannot reach them.
- Staff PINs and passwords are always typed by a person, never by the agent.

Type-check and production frontend build:

```bash
npm run type-check
npm run build
```

## Verification Gates

Run these before merge/release:

```bash
npm run parity:contract
npm run test:native-runtime
cargo check --keep-going --manifest-path src-tauri/Cargo.toml
```

Full packaged verification:

```bash
npm run pos:tauri:verify:win
```

## Build, Release, and Updater

Build Windows installer:

```bash
npm run pos:tauri:bundle:win
```

## Documentation

- [SUPPORT.md](SUPPORT.md): diagnostics, common incident playbooks, data locations

This page and the support page are also shown in the public repository, which holds only the program. The internal documents are listed in `docs/README.md` of the private repository.
