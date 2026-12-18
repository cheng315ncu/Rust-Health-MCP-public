#!/usr/bin/env bash
set -euo pipefail
scripts=$(cd "$(dirname "$0")" && pwd)
export PYTHONPATH="${RUNNER_TEMP:?}/smoke-deps"
python3 -m pip install --disable-pip-version-check --only-binary=:all: --target "$PYTHONPATH" 'jsonschema==4.23.0'
python3 "$scripts/test_smoke.py"
python3 "$scripts/smoke-test.py" "$1"
