#!/bin/sh
# Non-destructive launchd install stub.
# Prints the operator steps. Does not copy a plist or call launchctl.

set -eu

ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
PLIST="$ROOT/ops/launchd/dev.ballast.engine.plist"

echo "ballast launchd install stub"
echo "repository: $ROOT"
echo "template: $PLIST"
echo
echo "No files were copied. launchctl was not called."
echo "Replace __BALLAST_ENGINE_BIN__, __BALLAST_REPO_ROOT__, and __BALLAST_HOME__ before any future install."
echo "Keep BALLAST_MODE=paper and RunAtLoad false; KeepAlive=true supervises the 24/7 paper daemon."

if command -v plutil >/dev/null 2>&1; then
  plutil -lint "$PLIST"
else
  echo "plutil is not available on this machine; plist lint skipped."
fi
