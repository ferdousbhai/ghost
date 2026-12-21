#!/usr/bin/env bash
set -Eeuo pipefail

# The bar's QA scripts (dev/qa/*.jsonl, omui's scripted QA: README "Scripted QA" in omui), each in a fresh bar
# built with feature `qa`, against its own scratch ghostd and a shared stateless stand-in model (stand-in.sh). omui's
# own dev/qa.sh, from the revision Cargo.lock pins, runs each on a broadway display of its own with a private HOME,
# XDG directories and runtime, no session bus and no Wayland or X display, so no window opens anywhere and nothing of
# the desktop this is run from is read. Those directories (`OMUI_QA_ROOT`) are the scratch owner's that the script's
# ghostd runs as. `elsewhere.jsonl` reaches its ghostd as a ghost on another machine is reached: `GHOST_AT`, a
# stand-in for Tailscale Serve, no token and no daemon port of this machine's. `queued.jsonl` finds a turn another
# client started still running as the bar starts: one asked of its ghostd before, whose answer the stand-in holds;
# `steer.jsonl` steers the prompt it queues behind that turn into it.
# `offer.jsonl`, `offer-click.jsonl` and
# `offer-none.jsonl` are a bar on a machine with no model, no daemon and a home of its own, whose `tailscale`, first
# on its PATH, lists that stand-in as the owner's other machine, or lists none. `signed-out.jsonl` is a ghost whose
# only model's sign-in Omarchy found lapsed. Every bar has a stand-in for Omarchy's terminal first on its PATH, which
# notes the command a sign-in runs and opens nothing. Any failed command, GLib warning or critical fails the run. The
# gate (`.githooks/verify`) runs it.
#
#   dev/qa.sh [script.jsonl ...]           every script under dev/qa when none is named
#   GHOST_BAR_QA_BINARY=<path>          a bar already built with `--features qa`
#   GHOST_BAR_QA_SHOTS=<dir>            keep the scripts' shots there (they are written relative to it)
#   GHOST_BAR_QA_JOBS=<n>               parallel workers (default: min(nproc, 6))
#   OMUI_QA_TIMEOUT=120                 seconds before one script's run is stopped
here=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
STAND_IN_SKIP_BUILD=1
# shellcheck source=stand-in.sh
source "$here/stand-in.sh"
for command_name in curl jq; do
  command -v "$command_name" >/dev/null || { echo "qa: $command_name is required" >&2; exit 1; }
done
if (( $# )); then
  scripts=("$@")
else
  # Schedule the longest scenarios first so parallel workers finish together without stragglers.
  priority=(fade.jsonl queued.jsonl steer.jsonl bar.jsonl question-multi.jsonl)
  scripts=()
  for name in "${priority[@]}"; do
    [[ -f "$here/qa/$name" ]] && scripts+=("$here/qa/$name")
  done
  for path in "$here"/qa/*.jsonl; do
    base=${path##*/}
    skip=0
    for name in "${priority[@]}"; do
      [[ $base == "$name" ]] && { skip=1; break; }
    done
    (( skip )) || scripts+=("$path")
  done
fi
for index in "${!scripts[@]}"; do scripts[index]=$(realpath -e -- "${scripts[index]}"); done

binary=${GHOST_BAR_QA_BINARY:-}
if [[ -z $binary ]]; then
  # Debug builds for the QA bar and stand-in helper: target/release stays the bar the package ships, without `qa`.
  (cd "$stand_in_repo" && cargo build --locked --quiet -p ghost-bar --features ghost-bar/qa --bin ghost-bar -p ghostd --example stand_in)
  binary=$stand_in_target/debug/ghost-bar
else
  (cd "$stand_in_repo" && cargo build --locked --quiet -p ghostd --example stand_in)
fi
binary=$(realpath -e -- "$binary")
# The daemon stays the release binary that the gate just built and the package ships.
(cd "$stand_in_repo" && cargo build --release --locked --quiet -p ghostd --bin ghostd)

# Offline, cargo has only the crates a build here downloaded, so the metadata is of this computer's platform alone.
host=$(rustc -vV | sed -n 's/^host: //p')
omui=$(cargo metadata --locked --offline --format-version 1 --filter-platform "$host" \
  --manifest-path "$here/../Cargo.toml" | jq -r '.packages[] | select(.name == "omui") | .manifest_path')
omui_qa=$(dirname -- "$omui")/dev/qa.sh
[[ -x $omui_qa ]] || { echo "qa: no dev/qa.sh beside $omui" >&2; exit 1; }

parent_root=$(mktemp -d "${TMPDIR:-/tmp}/ghost-bar-qa.XXXXXX")
root=$parent_root
worker_pids=()
# shellcheck disable=SC2329
cleanup() {
  local status=$?
  trap - EXIT INT TERM
  local pid
  # Only the PIDs this script started; each worker stops its own ghostd, serve, bar, and broadway display.
  for pid in "${worker_pids[@]}"; do
    [[ -z $pid ]] || kill -TERM "$pid" 2>/dev/null || true
  done
  for pid in "${worker_pids[@]}"; do
    [[ -z $pid ]] || wait "$pid" 2>/dev/null || true
  done
  [[ -z $parent_root || $parent_root != */ghost-bar-qa.* ]] || rm -rf -- "$parent_root"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
chmod 700 "$parent_root"
mkdir -p "$parent_root/shots"
shots=${GHOST_BAR_QA_SHOTS:-$parent_root/shots}
mkdir -p "$shots"

jobs=${GHOST_BAR_QA_JOBS:-}
if [[ -z $jobs ]]; then
  jobs=$(nproc 2>/dev/null || echo 4)
  (( jobs > 6 )) && jobs=6
fi
(( jobs < 1 )) && jobs=1
(( jobs > ${#scripts[@]} )) && jobs=${#scripts[@]}

run_script() {
  local index=$1 script=$2 name=${2##*/}
  rc_file=$parent_root/rc-$index
  root=$parent_root/w-$index
  mkdir -p "$root/runtime"
  chmod 700 "$root" "$root/runtime"
  export XDG_RUNTIME_DIR=$root/runtime

  # Subshell-global so the EXIT trap always sees them, even on early set -e exits.
  daemon_pid="" serve_pid="" qa_pid=""
  local status=0
  # shellcheck disable=SC2329
  worker_cleanup() {
    local code=$?
    trap - EXIT INT TERM
    local pid
    for pid in "$qa_pid" "$serve_pid" "$daemon_pid"; do
      [[ -z $pid ]] || kill -TERM "$pid" 2>/dev/null || true
    done
    for pid in "$qa_pid" "$serve_pid" "$daemon_pid"; do
      [[ -z $pid ]] || wait "$pid" 2>/dev/null || true
    done
    [[ -f $rc_file ]] || printf '%s\n' "$code" > "$rc_file"
    exit "$code"
  }
  trap worker_cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  echo "qa: ${script#"$here/"}"
  # Omarchy's terminal, which a sign-in runs in: its command noted, nothing opened.
  mkdir -p "$root/terminal"
  printf '#!/bin/sh\nprintf "%%s\\n" "$*" >> %q\n' "$root/terminal.log" > "$root/terminal/omarchy-launch-floating-terminal-with-presentation"
  chmod 755 "$root/terminal/omarchy-launch-floating-terminal-with-presentation"
  export PATH="$root/terminal:$PATH"
  local elsewhere=() qa_root=$root machine=$root/machine
  local no_model=(HOME="$machine" GHOST_AGENT=/nonexistent GHOST_CLAUDE=/nonexistent GHOST_CODEX=/nonexistent LLAMA_BASE_URL=http://127.0.0.1:1 GHOSTD_CONFIG="$machine/config.json" GHOSTD_PORT=1 GHOSTD_API_TOKEN_FILE=/nonexistent/api-token PATH="$machine/bin:$PATH")
  stand_in_slow=0
  [[ $name != fade.jsonl ]] || stand_in_slow=1

  case $name in
    offer-none.jsonl)
      stand_in_tailnet "$machine"
      elsewhere=("${no_model[@]}")
      qa_root=$machine
      ;;
    offer.jsonl | offer-click.jsonl)
      stand_in_home
      stand_in_ghostd
      stand_in_serve
      stand_in_tailnet "$machine" "http://localhost:$serve_port"
      elsewhere=("${no_model[@]}")
      qa_root=$machine
      ;;
    elsewhere.jsonl)
      stand_in_home
      stand_in_ghostd
      stand_in_serve
      elsewhere=(GHOST_AT="http://127.0.0.1:$serve_port" GHOSTD_PORT=1 GHOSTD_API_TOKEN_FILE=/nonexistent/api-token)
      ;;
    signed-out.jsonl)
      stand_in_home
      # What `omarchy agent usage update` writes once it finds a sign-in lapsed.
      mkdir -p "$XDG_STATE_HOME/omarchy/agents/usage"
      printf '{"schemaVersion":1,"usageStatusText":"Sign-in expired","limits":[]}\n' > "$XDG_STATE_HOME/omarchy/agents/usage/agy.json"
      stand_in_ghostd
      ;;
    question-background.jsonl)
      stand_in_home
      stand_in_ghostd
      # Start a turn from another client that opens an `ask_question` and holds waiting on the owner.
      curl -sS -N --max-time 30 -H "Authorization: Bearer $(cat "$XDG_STATE_HOME/ghost/api-token")" \
        -H 'Content-Type: application/json' -d '{"prompt":"Which pier?"}' \
        "http://127.0.0.1:$GHOSTD_PORT/api/messages" 2>/dev/null \
        | awk '/"type":"question"/{print; fflush(); exit}' > "$root/elsewhere-q.sse" || true
      grep -q '"type":"question"' "$root/elsewhere-q.sse" || { echo "qa: the background question did not open"; exit 1; }
      ;;
    queued.jsonl|steer.jsonl)
      stand_in_home
      stand_in_ghostd
      # Asked as the web app or `ghost say` asks: disconnect as soon as `"type":"start"` arrives instead of sleeping 2s.
      curl -sS -N --max-time 5 -H "Authorization: Bearer $(cat "$XDG_STATE_HOME/ghost/api-token")" \
        -H 'Content-Type: application/json' -d '{"prompt":"Wait for the ferry."}' \
        "http://127.0.0.1:$GHOSTD_PORT/api/messages" 2>/dev/null \
        | awk '/"type":"start"/{print; fflush(); exit}' > "$root/elsewhere.sse" || true
      grep -q '"type":"start"' "$root/elsewhere.sse" || { echo "qa: the turn asked elsewhere did not start"; exit 1; }
      ;;
    *)
      stand_in_home
      stand_in_ghostd
      ;;
  esac

  # In the background, waited for: bash runs a trap only once the foreground command ends. TZ fixes the times the bar
  # shows, which the scripts name widgets by.
  (cd "$shots" && exec env "${elsewhere[@]}" TZ=UTC OMUI_QA_ROOT="$qa_root" \
    "$omui_qa" "$binary" "$script") &
  qa_pid=$!
  wait "$qa_pid" || status=$?
  qa_pid=""

  # An answer read in the bar is read: the conversation says so, which is what puts the desktop's widget out.
  if (( status == 0 )) && [[ $name == bar.jsonl ]]; then
    local unread
    unread=$(curl -fsS -H "Authorization: Bearer $(cat "$XDG_STATE_HOME/ghost/api-token")" \
      "http://127.0.0.1:$GHOSTD_PORT/api/conversation" | jq -r '.unread')
    [[ $unread == false ]] || { echo "qa: the conversation is still unread after its answer was on screen ($unread)"; status=1; }
  fi
  # A way in that signs in ran Omarchy's sign-in for that model, alone in Omarchy's terminal.
  if (( status == 0 )) && [[ $name == offer-none.jsonl || $name == signed-out.jsonl ]]; then
    local ran expected="omarchy agent account add claude"
    [[ $name == signed-out.jsonl ]] && expected="omarchy agent account add agy"
    ran=$(cat "$root/terminal.log" 2>/dev/null || true)
    [[ $ran == "$expected" ]] || { echo "qa: the sign-in ran \"$ran\", not \"$expected\""; status=1; }
  fi
  # The prompt the bar sent waited behind that turn, and was asked and answered after it.
  if (( status == 0 )) && [[ $name == queued.jsonl ]]; then
    local said
    said=$(curl -fsS -H "Authorization: Bearer $(cat "$XDG_STATE_HOME/ghost/api-token")" \
      "http://127.0.0.1:$GHOSTD_PORT/api/conversation/transcript" \
      | jq -c '[.messages[] | select(.role == "user" or .role == "assistant") | if .role == "user" then ([.content[]? | .text? // empty] | join(" ")) else "answer" end]')
    [[ $said == '["Wait for the ferry.","answer","Is the pier far?","answer"]' ]] \
      || { echo "qa: the prompt sent while a turn ran is not asked and answered after it: $said"; status=1; }
  fi
  if (( status == 0 )) && [[ $name == steer.jsonl ]]; then
    local steered
    steered=$(curl -fsS -H "Authorization: Bearer $(cat "$XDG_STATE_HOME/ghost/api-token")" \
      "http://127.0.0.1:$GHOSTD_PORT/api/conversation/transcript" \
      | jq -c '[.messages[] | select(.role == "user" or .role == "assistant") | if .role == "user" then ([.content[]? | .text? // empty] | join(" ")) else "answer" end]')
    [[ $steered == '["Wait for the ferry.","Is the pier far?","answer"]' ]] \
      || { echo "qa: the prompt steered into the running turn is not answered by that turn: $steered"; status=1; }
  fi
  if (( status != 0 )) && [[ -f $root/ghostd.log ]]; then
    sed -n '1,40p' "$root/ghostd.log" >&2
  fi
  printf '%s\n' "$status" > "$rc_file"
  exit "$status"
}

active=0
for index in "${!scripts[@]}"; do
  while (( active >= jobs )); do
    wait -n || true
    active=$((active - 1))
  done
  (run_script "$index" "${scripts[index]}") >"$parent_root/out-$index.log" 2>&1 &
  worker_pids+=("$!")
  active=$((active + 1))
done
for pid in "${worker_pids[@]}"; do
  wait "$pid" || true
done
worker_pids=()

failed=0
for index in "${!scripts[@]}"; do
  cat "$parent_root/out-$index.log"
  rc=$(cat "$parent_root/rc-$index" 2>/dev/null || echo 1)
  (( rc == 0 )) || failed=1
done
exit "$failed"
