# Self-maintenance

Ghost uses no custom self-update machinery: git holds code history, journald holds logs, systemd restarts `ghostd`, and Trash handles conversation recovery. See `ghost help self` for the edit/test/commit/build/restart recipe. Tell the owner before switching from the package or restarting.

## Discover what is running

```sh
systemctl --user cat ghostd.service
command -v ghostd ghost-bar
ghost status
```

The package owns `/usr/bin/ghostd`, `/usr/bin/ghost`, and `/usr/bin/ghost-bar` (root-owned, read-only). Building a checkout does nothing until overridden below.

## Run ghostd from a clone

Requires `git`, GTK 4 (already installed with Ghost), and `cargo` (`omarchy-pkg-add rust`).

```sh
git clone https://github.com/ferdousbhai/ghost ~/src/ghost
cd ~/src/ghost && cargo build --release --locked
mkdir -p ~/.local/bin
ln -sf ~/src/ghost/target/release/ghost ~/.local/bin/ghost
mkdir -p ~/.config/systemd/user/ghostd.service.d
cat > ~/.config/systemd/user/ghostd.service.d/clone.conf <<'EOF'
[Service]
ExecStart=
ExecStart=%h/src/ghost/target/release/ghostd
EOF
systemctl --user daemon-reload
```

Gotchas:
- **Clone location**: `ghostd.service` sets `ProtectSystem=strict` with `ReadWritePaths=%h %t`, so the clone MUST live under `$HOME` (checkouts under `/opt` or `/srv` cannot be written by the daemon).
- **Empty `ExecStart=`**: required in the drop-in so systemd replaces rather than appends.
- **`~/.local/bin` precedence**: linking `ghost` there ensures `ghost help` matches the clone binary.
- **`ghost-bar`**: single-instance; launching a different version or rebuilt binary (`target/release/ghost-bar`) replaces the running instance automatically (`Ctrl+Q` exits it).

## Restarting yourself

Before scheduling a restart, verify that systemd's target `ExecStart` binary is executable and runs cleanly, and that `config.json` (if present) is valid JSON so a broken build or config never bricks `ghostd`:

```sh
bin=$(systemctl --user show ghostd.service -p ExecStart --value | sed -n 's/.*path=\([^ ;]*\).*/\1/p')
test -x "$bin" && "$bin" --version
cfg=${GHOSTD_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/ghost/config.json}
[ ! -f "$cfg" ] || jq empty "$cfg"
```

A plain `systemctl --user restart ghostd` kills the ghost's own parent turn. Schedule the restart via a transient `systemd-run --user` unit (exact command in `ghost help self`) whose description records the reason. Finish the turn and tell the owner first (restarting aborts any running turn). Use a dedicated clone so shared-tree peer edits are not deployed accidentally.

## Verify

```sh
journalctl --user -t ghostd -n 50
systemctl --user status ghostd
ghost status
```

`ghost status` reports commit, checkout root (or packaged), start time, `restart needed` whenever the binary on disk has a newer ctime than `startedAt` (dev builds share a version string, so `restart needed` is the real signal), any non-zero `systemd` restart/failure counters (`NRestarts`, `Result`, `ExecMainStatus`), and any recent web `client errors`. Check that none of those warnings appear after a restart.

## Canary before adopting

Never test against `~/.local/share/ghost`, port `7717`, or the live desktop. Run a scratch daemon on a free port:

```sh
task_canary_dir=$(mktemp -d /tmp/ghost-canary.XXXXXX)
GHOST_HOME="$task_canary_dir/ghost" \
GHOSTD_CONFIG="$task_canary_dir/config.json" \
XDG_STATE_HOME="$task_canary_dir/state" \
XDG_CACHE_HOME="$task_canary_dir/cache" \
  target/release/ghostd --port 7799
```

Point clients with `GHOSTD_PORT=7799` and `GHOSTD_API_TOKEN_FILE="$task_canary_dir/state/ghost/api-token"`. Kill the exact spawned PID before removing `$task_canary_dir`. Test `ghost-bar` only via `packages/bar/dev/qa.sh`.

## Rollback

- **Code**: `git revert <sha>`, `cargo build --release --locked`, restart via transient unit (`journalctl --user -u 'ghost-restart-*'` holds restart reasons). Never `rm -rf` a checkout.
- **Ghost home / conversation**: use `gio trash` / `gio trash --restore`, never `rm -r`.
- **System**: `omarchy-snapshot create` / `omarchy-snapshot restore` (requires sudo and snapper config).

## Back to the package

```sh
rm -f ~/.config/systemd/user/ghostd.service.d/clone.conf ~/.local/bin/ghost
systemctl --user daemon-reload
```

Restart `ghostd` via a transient unit. The clone stays intact on disk.

## Updates

While running from a clone, `omarchy update` updates the package without affecting the running clone binary. Pull, rebuild, and restart the clone manually when authorized; see [getting-started.md](getting-started.md#10-if-something-is-wrong) for packaged upgrades.
