#!/usr/bin/env bash
set -euo pipefail
pairs=$1 seed=$2 n=$3 minutes=$4
for x in "$pairs" "$seed" "$n" "$minutes"; do [[ $x =~ ^[1-9][0-9]*$ ]]; done
sha=$(git rev-parse HEAD)
dir="benchmark/_local/darc/$sha/$seed-$pairs-$n"
python scripts/darc_configs.py "$n"
mkdir -p "$dir"
python scripts/search_check.py --out "$dir/out" --sync "$dir/sync" \
  --check speed=benchmark/decks/speed_build.csv,data/darc-A2.toml \
  --current-config data/darc-A0.toml --pairs "$pairs" --workers 4 --rayon 1 \
  --search-n "$n" --seed "$seed" --max-minutes "$minutes"
