#!/usr/bin/env bash
# Checks the authentication model and replays its traces against the Rust service.
# Needs Docker (PostgreSQL) and the tools of scripts/setup-csrf-specs.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/csrf-tools.env
root="$PWD"
specs="$root/crates/gluon/tests/specs"
# quint-connect runs `quint` from PATH; run the pinned one on Bun like the CSRF checks.
bin="$root/target/formal-tools/bin"
mkdir -p "$bin"
printf '#!/bin/sh\nexec bun --bun "%s" "$@"\n' "$specs/node_modules/.bin/quint" > "$bin/quint"
chmod +x "$bin/quint"
export PATH="$bin:$PATH"
[[ "$(quint --version)" == "$QUINT_VERSION" ]]
model="$specs/auth_session.qnt"
quint typecheck "$model"
quint test "$model" --match '_test$' --max-samples=1 --seed=211
quint run "$model" --invariant=safety --max-steps=30 --max-samples=2000 --seed=211 --verbosity=1
quint run "$model" --step=replayStep --invariant=safety --max-steps=40 --max-samples=2000 \
  --seed=211 --verbosity=1
cargo test --locked -p gluon --features auth --test auth_mbt -- --ignored --nocapture
