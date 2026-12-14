#!/usr/bin/env bash
# Run the live check (tests/live.rs) against a real model. See
# docs/live-check.md.
#
# The preferred endpoint comes from the environment:
#   SYBIL_LIVE_PROVIDER      ollama | openai          (default: ollama)
#   SYBIL_LIVE_BASE_URL      e.g. http://bg10:8000/v1  (unset: use the fallback)
#   SYBIL_LIVE_MODEL         the model name the endpoint knows
#   SYBIL_LIVE_API_KEY_ENV   the NAME of the variable holding its key, if any
#
# If it is unset or does not answer, the check falls back to a local Ollama
# serving SYBIL_LIVE_FALLBACK_MODEL (default qwen3:8b), starting `ollama
# serve` if nothing is listening and pulling the model if it is missing.
#
# Options:
#   --no-fallback   fail instead of falling back
#   --xshell-main   build against xshell's current main instead of the pinned
#                   commit; Cargo.lock is restored afterwards
#
# Results go to target/live-check/<time>/: report.json, summary.md,
# exchanges.jsonl (every model request and answer) and test.log.
set -euo pipefail

fallback=1
xshell_main=0
for argument in "$@"; do
  case "$argument" in
    --no-fallback) fallback=0 ;;
    --xshell-main) xshell_main=1 ;;
    -h | --help) sed -n '2,/^set -e/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "live-check: unknown option $argument" >&2; exit 2 ;;
  esac
done

repository="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repository"
results="${SYBIL_LIVE_RESULTS:-$repository/target/live-check/$(date -u +%Y%m%dT%H%M%SZ)}"
mkdir -p "$results"

fallback_model="${SYBIL_LIVE_FALLBACK_MODEL:-qwen3:8b}"
ollama_url="${SYBIL_LIVE_OLLAMA_URL:-http://127.0.0.1:11434}"
ollama_context="${SYBIL_LIVE_OLLAMA_CONTEXT:-32768}"

cleanup=()
on_exit() {
  for command in ${cleanup[@]+"${cleanup[@]}"}; do eval "$command" || true; done
}
trap on_exit EXIT

say() { echo "live-check: $*" >&2; }

# Whether an endpoint answers. $1 provider, $2 base URL, $3 key variable name.
answers() {
  local provider="$1" root="${2%/}" key_env="${3:-}"
  root="${root%/v1}"
  local headers=()
  if [[ -n "$key_env" ]]; then
    if [[ -z "${!key_env:-}" ]]; then
      say "$key_env is not set"
      return 1
    fi
    headers=(-H "Authorization: Bearer ${!key_env}")
  fi
  case "$provider" in
    ollama) curl -fsS -m 10 ${headers[@]+"${headers[@]}"} "$root/api/tags" >/dev/null 2>&1 ;;
    openai) curl -fsS -m 10 ${headers[@]+"${headers[@]}"} "$root/v1/models" >/dev/null 2>&1 ;;
    *) say "unknown provider $provider"; return 1 ;;
  esac
}

provider="${SYBIL_LIVE_PROVIDER:-ollama}"
base_url="${SYBIL_LIVE_BASE_URL:-}"
model="${SYBIL_LIVE_MODEL:-}"
key_env="${SYBIL_LIVE_API_KEY_ENV:-}"
source="preferred"

if [[ -n "$base_url" ]] && [[ -z "$model" ]]; then
  say "SYBIL_LIVE_BASE_URL is set but SYBIL_LIVE_MODEL is not"
  exit 2
fi
if [[ -z "$base_url" ]] || ! answers "$provider" "$base_url" "$key_env"; then
  if [[ -n "$base_url" ]]; then
    say "the preferred endpoint ($provider at $base_url) does not answer"
  fi
  if [[ "$fallback" == 0 ]]; then
    say "no fallback (--no-fallback)"
    exit 1
  fi
  source="fallback"
  provider="ollama"
  base_url="$ollama_url"
  model="$fallback_model"
  key_env=""
  if answers ollama "$ollama_url"; then
    say "using the Ollama already running at $ollama_url; its context length is its own" \
      "(set OLLAMA_CONTEXT_LENGTH=$ollama_context where it is started; the default of 4096 is too small)"
  else
    command -v ollama >/dev/null || { say "ollama is not installed"; exit 1; }
    host="${ollama_url#http://}"
    say "starting ollama serve on $host with a $ollama_context-token context"
    OLLAMA_HOST="$host" OLLAMA_CONTEXT_LENGTH="$ollama_context" \
      ollama serve >"$results/ollama.log" 2>&1 &
    ollama_pid=$!
    cleanup+=("kill $ollama_pid")
    for _ in $(seq 60); do
      answers ollama "$ollama_url" && break
      sleep 0.5
    done
    answers ollama "$ollama_url" || { say "ollama did not start; see $results/ollama.log"; exit 1; }
  fi
  export OLLAMA_HOST="${ollama_url#http://}"
  if ! ollama show "$model" >/dev/null 2>&1; then
    say "pulling $model"
    ollama pull "$model" >&2
  fi
  ollama list | awk -v model="$model" '$1 == model { print "model id: " $2 }' >"$results/model.txt"
fi

{
  echo "source: $source"
  echo "provider: $provider"
  echo "base_url: $base_url"
  echo "model: $model"
  echo "xshell: $([[ "$xshell_main" == 1 ]] && echo main || echo pinned)"
} >>"$results/model.txt"
say "using $model ($provider at $base_url, $source)"

if [[ "$xshell_main" == 1 ]]; then
  cp Cargo.lock "$results/Cargo.lock.pinned"
  cleanup+=("cp '$results/Cargo.lock.pinned' '$repository/Cargo.lock'")
  cargo update -p xshell-core 2>&1 | grep -E 'xshell-core' >&2 || true
  grep -A2 'name = "xshell-core"' Cargo.lock | sed -n 's/^source = .*#/xshell commit: /p' \
    >>"$results/model.txt"
fi

status=0
SYBIL_LIVE_PROVIDER="$provider" \
SYBIL_LIVE_BASE_URL="$base_url" \
SYBIL_LIVE_MODEL="$model" \
SYBIL_LIVE_API_KEY_ENV="$key_env" \
SYBIL_LIVE_REPORT="$results" \
  cargo test --test live -- --ignored --nocapture 2>&1 | tee "$results/test.log" || status=$?

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  {
    [[ -f "$results/summary.md" ]] && cat "$results/summary.md" || echo "No report: the check did not finish."
    echo
    echo '```'
    cat "$results/model.txt"
    echo '```'
  } >>"$GITHUB_STEP_SUMMARY"
fi
say "results in $results"
exit "$status"
