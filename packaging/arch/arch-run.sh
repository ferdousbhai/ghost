#!/usr/bin/env bash
# Run a command in a disposable native Arch root (the Native packages CI).
set -euo pipefail
cd "$(dirname "$0")/../.."
(( EUID == 0 )) || { echo 'Run with sudo; arch-chroot needs mount privileges.' >&2; exit 1; }
command -v arch-chroot >/dev/null || { echo 'Install arch-install-scripts first.' >&2; exit 1; }
(( $# )) || { echo 'Usage: packaging/arch/arch-run.sh <command> [arguments...]' >&2; exit 1; }
architecture=$(uname -m)
# Each root is used only once its detached signature verifies against the key that signs it, kept beside this script
# and pinned here by fingerprint, never fetched beside the file it vouches for: Arch Linux's release key (Pierre
# Schmitz, as archlinux.org/download lists it) and the Arch Linux ARM Build System key.
case "$architecture" in
  x86_64)
    url=https://geo.mirror.pkgbuild.com/iso/latest/archlinux-bootstrap-x86_64.tar.zst
    key=packaging/arch/archlinux-release.asc fingerprint=3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C ;;
  aarch64)
    url=https://ca.us.mirror.archlinuxarm.org/os/ArchLinuxARM-aarch64-latest.tar.gz
    key=packaging/arch/archlinuxarm.asc fingerprint=68B3537F39A313B3E574D06777193F152BDBE6A6 ;;
  *) echo "Unsupported architecture: $architecture" >&2; exit 1 ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
curl --fail --location --retry 3 "$url" -o "$work/root.tar"
curl --fail --location --retry 3 "$url.sig" -o "$work/root.tar.sig"
mkdir -m 700 "$work/gnupg"
gpg --homedir "$work/gnupg" --batch --dearmor < "$key" > "$work/keyring.gpg"
# gpgv trusts every key in the keyring it is given, which holds this one alone; its status names the key that signed.
status=$(gpgv --homedir "$work/gnupg" --keyring "$work/keyring.gpg" --status-fd 1 "$work/root.tar.sig" "$work/root.tar" 2>/dev/null) \
  || { echo "The $architecture root's signature does not verify against $fingerprint; not using it." >&2; exit 1; }
[[ $(awk '$2 == "VALIDSIG" { print $NF }' <<< "$status") == "$fingerprint" ]] \
  || { echo "The $architecture root is not signed by $fingerprint; not using it." >&2; exit 1; }
gpgconf --homedir "$work/gnupg" --kill all 2>/dev/null || true
rm -rf "$work/gnupg" "$work/keyring.gpg" "$work/root.tar.sig"
mkdir "$work/root"
tar --extract --file "$work/root.tar" --directory "$work/root" --numeric-owner
rm "$work/root.tar"
root="$work/root"
[[ $architecture != x86_64 ]] || root+=/root.x86_64
# Mounts exist only in this namespace and vanish before the root is removed.
unshare --mount --propagation private bash -euo pipefail -s -- "$root" "$PWD" "$architecture" "$@" <<'CHROOT'
root=$1 source=$2 architecture=$3; shift 3
mount --bind "$root" "$root"
mkdir -p "$root/source" "$root/output" "$root/cache/cargo" "$root/cache/target"
cache="$source/.cache/native/$architecture"
mkdir -p "$source/dist" "$cache/cargo" "$cache/pacman" "$cache/target"
mount --bind "$source" "$root/source"
mount -o remount,bind,ro "$root/source"
mount --bind "$source/dist" "$root/output"
mount --bind "$cache/cargo" "$root/cache/cargo"
mount --bind "$cache/target" "$root/cache/target"
mount --bind "$cache/pacman" "$root/var/cache/pacman/pkg"
sccache_env=()
if [[ -n ${SCCACHE_BUCKET:-} && -n ${RUSTC_WRAPPER:-} && -x $RUSTC_WRAPPER ]]; then
  mkdir -p "$root/usr/local/bin"
  : > "$root/usr/local/bin/sccache"
  mount --bind "$RUSTC_WRAPPER" "$root/usr/local/bin/sccache"
  mount -o remount,bind,ro "$root/usr/local/bin/sccache"
  sccache_env=(-u RUSTC_WRAPPER SCCACHE_BIN=/usr/local/bin/sccache)
fi
if [[ $architecture == x86_64 ]]; then
  printf 'Server = https://geo.mirror.pkgbuild.com/$repo/os/$arch\n' > "$root/etc/pacman.d/mirrorlist"
else
  # One mirror, the bootstrap's: the balanced mirror.archlinuxarm.org can
  # answer with one mirror's package list and another's files, and a package
  # the list names is then a 404.
  printf 'Server = https://ca.us.mirror.archlinuxarm.org/$arch/$repo\n' > "$root/etc/pacman.d/mirrorlist"
fi
# arch-chroot otherwise bind-mounts the host /run, including its live buses.
rm -f "$root/etc/resolv.conf"
cp -L /etc/resolv.conf "$root/etc/resolv.conf"
mount -t tmpfs -o mode=0755 tmpfs /run
arch-chroot "$root" bash -euc '
  sed -i "/^\[options\]$/a DisableSandbox" /etc/pacman.conf
  sed -i "s/^#ParallelDownloads.*/ParallelDownloads = 10/" /etc/pacman.conf
  pacman-key --init
  if [[ $(uname -m) == aarch64 ]]; then
    pacman-key --populate archlinuxarm
    # Disposable chroot: never boots a kernel, so drop kernel/firmware/initramfs before upgrading
    # (IgnorePkg alone still lets systemd/kmod upgrades trigger the slow mkinitcpio hook).
    kernel=$(pacman -Qq | grep -E "^(linux-(aarch64|firmware)|mkinitcpio)" || true)
    [[ -z $kernel ]] || pacman -Rdd --noconfirm $kernel
  else
    pacman-key --populate archlinux
  fi
  pacman -Syu --noconfirm --needed curl gnupg shadow diffutils
  useradd -m builder
  chown -R builder:builder /output /cache/cargo /cache/target
'
# arch-chroot creates a PID namespace after mounting /proc. D-Bus needs the
# process IDs in /proc to match that namespace, notably for daemon tests.
arch-chroot "$root" unshare --mount --mount-proc env -u SUDO_USER -u SUDO_UID -u SUDO_GID "${sccache_env[@]}" GHOST_ARCH_ROOT=1 HOME=/root USER=root \
  bash -c 'cd /source; exec "$@"' arch-run "$@"
CHROOT
