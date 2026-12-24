#!/usr/bin/env bash
# Sync `rust-formal-verification` skill across sibling repositories (`.agents/skills/...`)
# and/or the standalone `rust-formal-verification-skill` git checkout.
#
# Usage:
#   ./scripts/sync-skill.sh [--check] <target-repo-or-skill-dir> [<more-targets>...]
set -euo pipefail

SKILL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKILL_NAME="rust-formal-verification"

CHECK_ONLY=0
if [[ "${1:-}" == "--check" ]]; then
    CHECK_ONLY=1
    shift
fi

if [[ $# -eq 0 ]]; then
    echo "usage: $0 [--check] <target-repo-or-skill-dir> [...]" >&2
    exit 2
fi

for target in "$@"; do
    if [[ -f "$target/SKILL.md" ]]; then
        # Standalone skill repository checkout (SKILL.md at root).
        dest="$target"
    elif [[ -d "$target/.git" || -f "$target/Cargo.toml" ]]; then
        # Project repository checkout -> vendor into .agents/skills/<name>.
        dest="$target/.agents/skills/$SKILL_NAME"
    elif [[ "$(basename "$target")" == "$SKILL_NAME"* ]]; then
        dest="$target"
    else
        dest="$target/$SKILL_NAME"
    fi

    if [[ $CHECK_ONLY -eq 1 ]]; then
        diff -ru -x .git "$SKILL_DIR" "$dest"
        echo "OK (in sync): $dest"
    else
        mkdir -p "$dest"
        rsync -a --delete --exclude '.git' "$SKILL_DIR/" "$dest/"
        echo "Synced -> $dest"
    fi
done
