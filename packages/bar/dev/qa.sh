#!/usr/bin/env bash
set -Eeuo pipefail

# The bar's QA scripts (dev/qa/*.jsonl, omui's scripted QA: README "Scripted QA" in omui), each in a fresh bar
# built with feature `qa`, against one scratch ghostd and a stand-in model (stand-in.sh). omui's own dev/qa.sh, from
# the revision Cargo.lock pins, runs each on a broadway display of its own with a private HOME, XDG directories and
# runtime, no session bus and no Wayland or X display, so no window opens anywhere and nothing of the desktop this is
# run from is read. Those directories (`OMUI_QA_ROOT`) are the scratch owner's that the ghostd runs as.
# `elsewhere.jsonl` reaches that ghostd as a ghost on another machine is reached: `GHOST_AT`, a stand-in for Tailscale
# Serve, no token and no daemon port of this machine's. `offer.jsonl`, `offer-click.jsonl` and `offer-none.jsonl` are a
# bar on a machine with no model, no daemon and a home of its own, whose `tailscale`, first on its PATH, lists that
# stand-in as the owner's other machine, or lists none. Any failed command, GLib warning or critical fails the run.
# The gate (`.githooks/verify`) runs it.
#
#   dev/qa.sh [script.jsonl ...]           every script under dev/qa when none is named
#   GHOST_BAR_QA_BINARY=<path>          a bar already built with `--features qa`
#   GHOST_BAR_QA_SHOTS=<dir>            keep the scripts' shots there (they are written relative to it)
#   OMUI_QA_TIMEOUT=120                    seconds before one script's run is stopped
here=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
# shellcheck source=stand-in.sh
source "$here/stand-in.sh"
for command_name in curl jq; do
  command -v "$command_name" >/dev/null || { echo "qa: $command_name is required" >&2; exit 1; }
done
if (( $# )); then
  scripts=("$@")
else
  scripts=("$here"/qa/*.jsonl)
fi
for index in "${!scripts[@]}"; do scripts[index]=$(realpath -e -- "${scripts[index]}"); done

binary=${GHOST_BAR_QA_BINARY:-}
if [[ -z $binary ]]; then
  # A debug build: target/release stays the bar the package ships, without `qa`.
  (cd "$here/.." && cargo build --locked --features qa --quiet)
  binary=$here/../../../target/debug/ghost-bar
fi
binary=$(realpath -e -- "$binary")

# Offline, cargo has only the crates a build here downloaded, so the metadata is of this computer's platform alone.
host=$(rustc -vV | sed -n 's/^host: //p')
omui=$(cargo metadata --locked --offline --format-version 1 --filter-platform "$host" \
  --manifest-path "$here/../Cargo.toml" | jq -r '.packages[] | select(.name == "omui") | .manifest_path')
omui_qa=$(dirname -- "$omui")/dev/qa.sh
[[ -x $omui_qa ]] || { echo "qa: no dev/qa.sh beside $omui" >&2; exit 1; }

root=$(mktemp -d /tmp/ghost-bar-qa.XXXXXX)
daemon_pid=""
model_pid=""
serve_pid=""
qa_pid=""
cleanup() {
  local status=$?
  trap - EXIT INT TERM
  local pid
  # Only the PIDs this script started; omui's runner stops the bar and the display it started.
  for pid in "$qa_pid" "$serve_pid" "$daemon_pid" "$model_pid"; do
    [[ -z $pid ]] || kill -TERM "$pid" 2>/dev/null || true
  done
  for pid in "$qa_pid" "$serve_pid" "$daemon_pid" "$model_pid"; do
    [[ -z $pid ]] || wait "$pid" 2>/dev/null || true
  done
  [[ -z $root || $root != /tmp/ghost-bar-qa.* ]] || rm -rf -- "$root"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
chmod 700 "$root"
mkdir -p "$root/runtime" "$root/shots"
chmod 700 "$root/runtime"
export XDG_RUNTIME_DIR=$root/runtime
stand_in_home
stand_in_ghostd
stand_in_serve
shots=${GHOST_BAR_QA_SHOTS:-$root/shots}
mkdir -p "$shots"

failed=0
for script in "${scripts[@]}"; do
  echo "qa: ${script#"$here/"}"
  # In the background, waited for: bash runs a trap only once the foreground command ends. TZ fixes the times the bar
  # shows, which the scripts name widgets by.
  status=0
  elsewhere=()
  name=${script##*/}
  # The bar's home and XDG directories are the scratch owner's, where the ghostd's token is.
  qa_root=$root
  # A machine of its own, with nothing but a tailnet: no daemon, a config file that is not there yet, and a home
  # where Omarchy's engine has set no model up.
  machine=$root/machine-${name%.jsonl}
  no_model=(GHOSTD_CONFIG="$machine/config.json" GHOSTD_PORT=1 GHOSTD_API_TOKEN_FILE=/nonexistent/api-token PATH="$machine/bin:$PATH")
  # The bar fades away once the ghost has a message, and broadway gives a window hidden and shown again no keyboard:
  # only the script that is about the fade lets it, and presses no key after.
  stays=(GHOST_BAR_STAYS=1)
  [[ $name != fade.jsonl ]] || stays=()
  case $name in
    elsewhere.jsonl) elsewhere=(GHOST_AT="http://127.0.0.1:$serve_port" GHOSTD_PORT=1 GHOSTD_API_TOKEN_FILE=/nonexistent/api-token) ;;
    offer.jsonl | offer-click.jsonl) stand_in_tailnet "$machine" "http://localhost:$serve_port"; elsewhere=("${no_model[@]}"); qa_root=$machine ;;
    offer-none.jsonl) stand_in_tailnet "$machine"; elsewhere=("${no_model[@]}"); qa_root=$machine ;;
  esac
  (cd "$shots" && exec env "${elsewhere[@]}" "${stays[@]}" TZ=UTC OMUI_QA_ROOT="$qa_root" \
    "$omui_qa" "$binary" "$script") &
  qa_pid=$!
  wait "$qa_pid" || status=$?
  qa_pid=""
  # An answer read in the bar is read: the conversation says so, which is what puts the desktop's widget out.
  if (( status == 0 )) && [[ $name == bar.jsonl ]]; then
    unread=$(curl -fsS -H "Authorization: Bearer $(cat "$XDG_STATE_HOME/ghost/api-token")" "http://127.0.0.1:$GHOSTD_PORT/api/conversation" | grep -o '"unread":[a-z]*')
    [[ $unread == '"unread":false' ]] || { echo "qa: the conversation is still unread after its answer was on screen ($unread)"; status=1; }
  fi
  (( status == 0 )) || failed=1
done
(( failed == 0 )) || sed -n '1,40p' "$root/ghostd.log" >&2
exit "$failed"
