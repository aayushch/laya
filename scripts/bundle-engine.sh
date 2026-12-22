#!/usr/bin/env bash
# Bundle engine Python source and n8n workflows into Tauri resources.
# Used by both build.sh (local builds) and CI (GitHub Actions).
#
# Usage:
#   ./scripts/bundle-engine.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RESOURCES_DIR="$REPO_ROOT/ui/src-tauri/resources"
ENGINE_BUNDLE="$RESOURCES_DIR/engine"

echo "── Bundling engine source ──"

# Clean and recreate
rm -rf "$ENGINE_BUNDLE"
mkdir -p "$ENGINE_BUNDLE"
touch "$ENGINE_BUNDLE/.gitkeep"

# Copy engine Python source (the actual application code)
cp -R "$REPO_ROOT/engine/laya" "$ENGINE_BUNDLE/laya"

# Copy requirements files (used at first-run to create user's venv)
cp "$REPO_ROOT/engine/requirements.txt" "$ENGINE_BUNDLE/requirements.txt"
cp "$REPO_ROOT/engine/requirements-ml.txt" "$ENGINE_BUNDLE/requirements-ml.txt"
cp "$REPO_ROOT/engine/requirements-ocr.txt" "$ENGINE_BUNDLE/requirements-ocr.txt"

# Copy the lock files. First-run setup installs the exact versions pinned here;
# the requirements files above are what it resolves if a lock cannot be used.
cp "$REPO_ROOT/engine/requirements.lock" "$ENGINE_BUNDLE/requirements.lock"
cp "$REPO_ROOT/engine/requirements-ml.lock" "$ENGINE_BUNDLE/requirements-ml.lock"
cp "$REPO_ROOT/engine/requirements-ocr.lock" "$ENGINE_BUNDLE/requirements-ocr.lock"

# Declare which optional dependency sets this bundle includes.  The Rust
# sidecar reads this file at startup and reports a packaging error if any
# declared set's requirements file is missing.  Absent in dev builds (the
# engine/ directory has no manifest), so missing optional files there are
# silently treated as intentionally excluded.
printf 'ml\nocr\n' > "$ENGINE_BUNDLE/bundle-features.txt"

# Copy n8n workflows (imported into n8n on first run)
if [ -d "$REPO_ROOT/n8n/workflows" ]; then
    cp -R "$REPO_ROOT/n8n/workflows" "$ENGINE_BUNDLE/n8n_workflows"
    echo "  $(ls "$ENGINE_BUNDLE/n8n_workflows" | wc -l | tr -d ' ') n8n workflows bundled"
fi

# Remove any __pycache__ or .pyc files (avoids macOS code signature invalidation)
find "$ENGINE_BUNDLE" -type d -name "__pycache__" -exec rm -rf {} + 2>/dev/null || true
find "$ENGINE_BUNDLE" -name "*.pyc" -delete 2>/dev/null || true

echo "  Engine source: $ENGINE_BUNDLE/"
echo "  $(find "$ENGINE_BUNDLE/laya" -name '*.py' | wc -l | tr -d ' ') Python files bundled"
