#!/usr/bin/env bash
# Writes the licenses of the dependencies, and of the Web UI's htmx and fonts, to THIRD-PARTY-LICENSES, which the
# image carries. Run after a dependency change. Needs cargo-about (`cargo install cargo-about --features cli`).
# Configured by about.toml and about.hbs.
set -euo pipefail
cd "$(dirname "$0")"

command -v cargo-about >/dev/null || { echo "missing tool: cargo-about" >&2; exit 1; }

{
    cargo about generate --fail about.hbs
    for asset in "htmx 2.0.11:htmx-LICENSE" "Inter:inter-OFL.txt" "Space Grotesk:space-grotesk-OFL.txt"; do
        printf '\n================================================================================\n'
        printf 'Web UI: %s\n\n' "${asset%%:*}"
        cat "src/web/static/${asset#*:}"
    done
} >THIRD-PARTY-LICENSES
