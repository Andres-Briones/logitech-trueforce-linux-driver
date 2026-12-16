#!/usr/bin/env bash
# Install the Logitech G923 driver (with the Forza Horizon patch) on
# ChimeraOS, and install it again after every ChimeraOS update. Run it as
# your normal user, from the clone it keeps in your home folder:
#
#     bash ~/logitech-trueforce-linux-driver/tools/chimeraos-setup.sh
#
# It asks for your password when it needs sudo. Do not run it with sudo.

set -euo pipefail

# ---- Settings: edit these two lines once -------------------------------
REPO_URL="https://github.com/Andres-Briones/logitech-trueforce-linux-driver"
BRANCH="my-setup"
# ------------------------------------------------------------------------

SRC_DIR="$HOME/logitech-trueforce-linux-driver"
KERNEL="$(uname -r)"

step() { printf '\n==> %s\n' "$*"; }
die() { printf '\nERROR: %s\n' "$*" >&2; exit 1; }

# Turn a kernel name such as 6.14.7-chos4-chimeraos-2 into the address of
# its headers package on the ChimeraOS kernel's GitHub releases page.
# Prints nothing for a kernel that is not named that way.
headers_url_for() {
	local kernel="$1"
	if [[ "$kernel" =~ ^([0-9.]+)-(chos[0-9]+)-chimeraos-([0-9]+)$ ]]; then
		local ver="${BASH_REMATCH[1]}" chos="${BASH_REMATCH[2]}" rel="${BASH_REMATCH[3]}"
		printf 'https://github.com/ChimeraOS/linux-chimeraos/releases/download/v%s-%s-%s/linux-chimeraos-headers-%s.%s-%s-x86_64.pkg.tar.zst\n' \
			"$ver" "$chos" "$rel" "$ver" "$chos" "$rel"
	fi
}

# Lets the script be checked without running it: prints the headers
# address for a kernel name and stops.
if [ "${1:-}" = "--headers-url" ]; then
	headers_url_for "${2:-$KERNEL}"
	exit 0
fi

[ "$EUID" -ne 0 ] || die "run this as your normal user, not with sudo."
[[ "$REPO_URL" != *YOUR_NAME* ]] || die "edit REPO_URL at the top of this script first."

step "Unlocking the system (frzr-unlock)"
sudo frzr-unlock || echo "frzr-unlock reported a problem; continuing in case the system is already unlocked."

step "Kernel headers for $KERNEL"
if [ -e "/usr/lib/modules/$KERNEL/build/Makefile" ]; then
	echo "Already installed."
else
	url="$(headers_url_for "$KERNEL")"
	if [ -z "$url" ]; then
		die "this kernel ($KERNEL) is not a linux-chimeraos kernel, so this script does not know where its headers are. ChimeraOS may have moved to a different kernel package. Install the matching headers by hand, then run this script again."
	fi
	tmp="$(mktemp -d)"
	echo "Downloading $url"
	curl -L --fail --retry 3 -o "$tmp/headers.pkg.tar.zst" "$url" \
		|| die "could not download the headers. Check the network, or whether that release still exists."
	sudo pacman -U --noconfirm "$tmp/headers.pkg.tar.zst"
	rm -rf "$tmp"
fi

step "Build tools"
# No full system upgrade here on purpose: ChimeraOS warns against it.
sudo pacman -S --needed --noconfirm base-devel dkms git fontconfig pkgconf

step "Rust (rustup, in your home folder)"
if [ -x "$HOME/.cargo/bin/rustup" ]; then
	"$HOME/.cargo/bin/rustup" update stable
else
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
fi
# shellcheck disable=SC1091
source "$HOME/.cargo/env"
cargo --version

step "Driver source ($BRANCH)"
if [ -d "$SRC_DIR/.git" ]; then
	git -C "$SRC_DIR" fetch origin "$BRANCH"
	git -C "$SRC_DIR" checkout "$BRANCH"
	git -C "$SRC_DIR" pull --ff-only origin "$BRANCH"
else
	git clone -b "$BRANCH" "$REPO_URL" "$SRC_DIR"
fi

step "Building and installing the driver and apps (this takes a while)"
cd "$SRC_DIR"
sudo ./tools/setup.sh

step "Pedal direction for Forza Horizon"
# The game expects the wheel's raw pedal direction, so the driver's own
# correction is switched off. Applied now and at every boot.
echo "options hid_logitech_dd g923_pedal_invert=N" | sudo tee /etc/modprobe.d/g923-pedals.conf >/dev/null
if [ -e /sys/module/hid_logitech_dd/parameters/g923_pedal_invert ]; then
	echo N | sudo tee /sys/module/hid_logitech_dd/parameters/g923_pedal_invert >/dev/null
fi

step "Checking the install"
./tools/setup.sh doctor || true

cat <<'EOF'

Done. Now:
  1. Reboot.
  2. Plug in the wheel and check:  lsusb | grep 046d   (expect c266)
  3. Steam settings survive updates, but if they are gone:
       launch option   logi-launch %command%
       Steam Input     disabled for the game
       in FH6          Data Out on, IP 127.0.0.1, port 20778
EOF
