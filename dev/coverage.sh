#!/usr/bin/env bash
# Rust line coverage with cargo-llvm-cov: an HTML report plus a shields.io
# endpoint badge JSON, written into the given output directory. CI
# (.github/workflows/coverage.yml) runs this and publishes the output on the
# docs site (website/static/coverage, deployed by docs.yml).
#
# Usage:
#   bash dev/coverage.sh <out-dir>                          # run the suite once, write <out-dir>/html/ + badge.json
#   bash dev/coverage.sh --badge <percent> <out-dir> [label] # write badge.json only, no tests (for checks)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# Round a percent to one decimal (the badge's <P> format).
round1() { awk -v p="$1" 'BEGIN { printf "%.1f", p }'; }

# Percent (one decimal) -> shields.io colour.
badge_color() {
  awk -v p="$1" 'BEGIN {
    if (p >= 90)      print "brightgreen"
    else if (p >= 80) print "green"
    else if (p >= 70) print "yellowgreen"
    else if (p >= 60) print "yellow"
    else if (p >= 50) print "orange"
    else              print "red"
  }'
}

# Rounds the percent to one decimal, maps it to a colour and writes the
# shields.io endpoint badge JSON. Prints the rounded percent on stdout, or
# `unknown` when the percent is not a plain number (empty or odd report:
# jq yields `null`, a text summary may yield `Unknown`), in which case the
# badge reads unknown/lightgrey.
write_badge() { # write_badge <percent> <out-dir> <label>
  local percent="$1" out_dir="$2" label="$3" rounded color
  mkdir -p "$out_dir"
  if ! is_percent "$percent"; then
    printf '{"schemaVersion":1,"label":"%s","message":"unknown","color":"lightgrey"}\n' \
      "$label" >"$out_dir/badge.json"
    printf '%s\n' "unknown"
    return 0
  fi
  rounded="$(round1 "$percent")"
  color="$(badge_color "$rounded")"
  printf '{"schemaVersion":1,"label":"%s","message":"%s%%","color":"%s"}\n' \
    "$label" "$rounded" "$color" >"$out_dir/badge.json"
  printf '%s\n' "$rounded"
}

# True when the argument is a plain percent number (digits with an optional
# decimal part) rather than `null`, `Unknown` or anything else awk would
# compare as a string.
is_percent() { [[ "$1" =~ ^[0-9]+(\.[0-9]+)?$ ]]; }

# Metric for the step summary: one decimal when the percent is a plain
# number, `unknown` otherwise (never calls round1 on a non-number).
summary_metric() {
  if is_percent "$1"; then round1 "$1"; else printf '%s\n' "unknown"; fi
}

# One summary bullet: "- <name>: <P>%" or "- <name>: unknown".
summary_line() { # summary_line <name> <percent>
  local metric; metric="$(summary_metric "$2")"
  if [ "$metric" = "unknown" ]; then
    printf -- '- %s: unknown\n' "$1"
  else
    printf -- '- %s: %s%%\n' "$1" "$metric"
  fi
}

# Relative out-dirs resolve against the caller's directory (the cwd, not the
# repo root).
resolve_out_dir() { # resolve_out_dir <out-dir>
  case "$1" in
    /*) printf '%s\n' "$1" ;;
    *)  printf '%s\n' "$PWD/$1" ;;
  esac
}

# The usage lines, shared by the count checks and require_out_dir.
USAGE_BADGE="bash dev/coverage.sh --badge <percent> <out-dir> [label]"
USAGE_RUST="bash dev/coverage.sh <out-dir>"

# Rejects an empty out-dir argument: "" would resolve to "$PWD/".
require_out_dir() { # require_out_dir <out-dir> <usage>
  [ -n "$1" ] || { printf 'usage: %s\n' "$2" >&2; exit 2; }
}

if [ "${1:-}" = "--badge" ]; then
  { [ "$#" -eq 3 ] || [ "$#" -eq 4 ]; } \
    || { echo "usage: $USAGE_BADGE" >&2; exit 2; }
  require_out_dir "$3" "$USAGE_BADGE"
  write_badge "$2" "$3" "${4:-coverage}" >/dev/null
  exit 0
fi

[ "$#" -eq 1 ] || { echo "usage: $USAGE_RUST" >&2; exit 2; }
require_out_dir "$1" "$USAGE_RUST"
OUT_DIR="$(resolve_out_dir "$1")"

cd "$REPO_ROOT"

if ! command -v cargo >/dev/null 2>&1 || ! cargo llvm-cov --version >/dev/null 2>&1; then
  echo "cargo-llvm-cov is missing: install it (cargo install cargo-llvm-cov --locked)" >&2
  exit 2
fi
if ! command -v jq >/dev/null 2>&1; then
  echo "jq is missing: install it first" >&2
  exit 2
fi

# One test run (the same suite CI tests: cargo test --workspace); cargo-llvm-cov
# writes the HTML report into <out-dir>/html/.
cargo llvm-cov --workspace --locked --html --output-dir "$OUT_DIR"

# Totals from the same run, without re-running the tests.
report_summary="$(cargo llvm-cov report --json --summary-only)"
lines="$(jq -r '.data[0].totals.lines.percent' <<<"$report_summary")"
functions="$(jq -r '.data[0].totals.functions.percent' <<<"$report_summary")"
regions="$(jq -r '.data[0].totals.regions.percent' <<<"$report_summary")"

# Per-crate line coverage from the same report the totals come from: the
# --summary-only JSON carries .data[0].files[] too, and the full JSON would add
# per-file segments and functions (tens of MB, through a shell variable). The
# repo root is trimmed off each file name first (a literal trim, so a checkout
# whose own path contains a crates/ directory component cannot group the files
# under the wrong name), and the rest by its crates/<name>/ part, summing the
# covered and total lines of each crate. One "crate<TAB>count<TAB>covered"
# row per crate, sorted by name.
crate_rows="$(jq -r --arg root "$REPO_ROOT" '
  [ .data[0].files[]
    | . as $file
    | (($file.filename // "") | ltrimstr($root + "/"))
    | select(startswith("crates/"))
    | { crate: split("/")[1],
        count: ($file.summary.lines.count // 0),
        covered: ($file.summary.lines.covered // 0) } ]
  | group_by(.crate)
  | map({ crate: .[0].crate,
          count: ([.[].count] | add),
          covered: ([.[].covered] | add) })
  | sort_by(.crate)
  | .[]
  | "\(.crate)\t\(.count)\t\(.covered)"
' <<<"$report_summary")"

# Renders the rows as "crate: P%" (or "unknown" when a crate has no lines at
# all, where the percent would be a division by zero).
crate_table() { # crate_table
  local crate count covered pct
  # No row at all (no file matched crates/): the while loop below would still
  # run once on the empty here-string and print ": unknown".
  [ -n "$crate_rows" ] || return 0
  while IFS=$'\t' read -r crate count covered; do
    if [ "${count:-0}" -gt 0 ]; then
      pct="$(round1 "$(awk -v c="$covered" -v n="$count" 'BEGIN { printf "%.6f", c * 100 / n }')")"
      printf '%s: %s%%\n' "$crate" "$pct"
    else
      printf '%s: unknown\n' "$crate"
    fi
  done <<<"$crate_rows"
}

rounded="$(write_badge "$lines" "$OUT_DIR" "coverage")"
if [ "$rounded" = "unknown" ]; then
  echo "line coverage: unknown"
else
  echo "line coverage: ${rounded}%"
fi

table="$(crate_table)"
if [ -n "$table" ]; then
  echo "per-crate line coverage:"
  printf '%s\n' "$table"
fi

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "## Rust coverage (cargo-llvm-cov)"
    echo
    summary_line lines "$lines"
    summary_line functions "$functions"
    summary_line regions "$regions"
    if [ -n "$table" ]; then
      echo
      echo "### Per-crate line coverage"
      echo
      echo "| crate | line coverage |"
      echo "| --- | --- |"
      # "crate: P%" rows from crate_table as markdown table rows.
      while read -r row; do
        printf '| %s |\n' "${row/: / | }"
      done <<<"$table"
    fi
  } >>"$GITHUB_STEP_SUMMARY"
fi
