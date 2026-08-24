#!/usr/bin/env bash
set -euo pipefail

repo_root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
export PYTHONDONTWRITEBYTECODE=1

python3 -B -I "$repo_root/tests/differential/python_oracle.py"

# The CSV slice additionally drives a built marksheet CLI (see
# csv_oracle.py's module docstring for why this, unlike the formula slice
# above, is not a from-scratch reimplementation). This script does not build
# it: matching test-corpus/gate.py's convention, a missing binary is a
# clean, hinted failure (csv_oracle.py's resolve_binary) rather than an
# implicit build here — callers that need one built should build it first
# (CI reuses the release binary the corpus gate step already built).
exec python3 -B -I "$repo_root/tests/differential/csv_oracle.py"
