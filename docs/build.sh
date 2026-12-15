#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

"${MDBOOK:-mdbook}" build docs
