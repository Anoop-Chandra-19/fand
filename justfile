_default:
    @just --list --unsorted

alias setup := sync

# Fetch every dependency so the project builds offline (idempotent)
sync: _tools _sync-cargo _sync-node
    @echo "✓ ready — try 'just dev-mock' or 'just ci-all'"

# Fail early and clearly if a required toolchain is missing
_tools:
    #!/usr/bin/env bash
    set -euo pipefail
    missing=()
    for tool in cargo npm node; do
        command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
    done
    if [ ${#missing[@]} -gt 0 ]; then
        echo "missing required tools: ${missing[*]}" >&2
        echo "install with: sudo pacman -S rustup nodejs npm" >&2
        exit 1
    fi

# Both cargo projects: the workspace, and the out-of-workspace Tauri backend
_sync-cargo:
    cargo fetch --locked
    cd gui/src-tauri && cargo fetch --locked

# npm ci wipes node_modules, so only run it when the lockfile is newer
[working-directory: 'gui']
_sync-node:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ node_modules/.package-lock.json -nt package-lock.json ]; then
        echo "gui deps already in sync"
    else
        npm ci
    fi

# GUI + repo-built fand --dry-run (real sensors, no hardware writes)
dev:
    scripts/dev.sh real

# GUI + mock daemon: normal|heat-ramp|flappy|restart
dev-mock scenario="normal":
    SCENARIO={{scenario}} scripts/dev.sh mock

# Format all Rust code
fmt:
    cargo fmt --all

# Check the whole workspace
check:
    cargo check --workspace

# Test the whole workspace
test:
    cargo test --workspace

# Run Clippy on all workspace targets
clippy:
    cargo clippy --workspace --all-targets

# Run fmt, check, test, and clippy (Rust only)
ci: fmt check test clippy

# Everything CI covers, GUI frontend included
ci-all: sync ci gui-check

# Typecheck + build the GUI frontend (tsc + vite), no bundle
[working-directory: 'gui']
gui-check:
    npm run build

# Build the release GUI binary that scripts/install.sh picks up
[working-directory: 'gui']
gui-build:
    npx tauri build

# Install GUI node dependencies from the lockfile
[working-directory: 'gui']
gui-deps:
    npm ci

# Test one crate: just t fand-core
t crate:
    cargo test -p {{crate}}

# Test fand-core mix logic
mix-test:
    cargo test -p fand-core mix
