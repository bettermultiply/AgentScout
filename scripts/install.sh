#!/bin/sh
set -eu

REPO="${ASCOUT_REPO:-bettermultiply/AgentScout}"
VERSION="latest"
INSTALL_SERVICE=1
DO_UNINSTALL=0
PURGE=0

USER_BINDIR="${HOME}/.local/bin"
SYS_BINDIR="/usr/local/bin"
DATADIR="${HOME}/.local/share/ascout"
CONFIGDIR="${HOME}/.config/ascout"
SERVICE_PATH="/etc/systemd/system/ascout-runtime.service"
ARCHIVE_NAME="ascout-linux-x86_64.tar.gz"

usage() {
    cat <<'EOF'
Usage: install.sh [options]

Options:
  --version <tag>   Install a specific release tag (default: latest)
  --repo <o/r>      Override GitHub repository (default: bettermultiply/AgentScout)
  --no-service      Skip installing and starting the systemd runtime service
  --uninstall       Uninstall AScout (keeps ~/.config/ascout and runs)
  --purge           With --uninstall, also remove config, logs, and runs
  -h, --help        Show this help and exit
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] || { echo "error: --version requires a value" >&2; exit 1; }
            VERSION="$2"
            shift 2
            ;;
        --repo)
            [ "$#" -ge 2 ] || { echo "error: --repo requires a value" >&2; exit 1; }
            REPO="$2"
            shift 2
            ;;
        --no-service)
            INSTALL_SERVICE=0
            shift
            ;;
        --uninstall)
            DO_UNINSTALL=1
            shift
            ;;
        --purge)
            PURGE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [ "$DO_UNINSTALL" -eq 1 ]; then
    if [ -x "${DATADIR}/uninstall.sh" ]; then
        if [ "$PURGE" -eq 1 ]; then
            exec sh "${DATADIR}/uninstall.sh" --purge
        else
            exec sh "${DATADIR}/uninstall.sh"
        fi
    fi
    tmp_uninstall="$(mktemp)"
    trap 'rm -f "$tmp_uninstall"' EXIT INT TERM
    curl -fsSL "https://raw.githubusercontent.com/${REPO}/main/scripts/uninstall.sh" -o "$tmp_uninstall"
    if [ "$PURGE" -eq 1 ]; then
        exec sh "$tmp_uninstall" --purge
    else
        exec sh "$tmp_uninstall"
    fi
fi

if [ "$(id -u)" -eq 0 ]; then
    echo "error: run install.sh as your normal user account (not root); sudo will be requested only for system components." >&2
    exit 1
fi

os="$(uname -s)"
arch="$(uname -m)"
if [ "$os" != "Linux" ]; then
    echo "error: AScout currently supports Linux only (detected: $os)." >&2
    exit 1
fi
if [ "$arch" != "x86_64" ]; then
    echo "error: prebuilt bundles are currently provided for x86_64 only (detected: $arch)." >&2
    exit 1
fi

# Preflight checks for downloader and runtime dependencies.
missing=""
for cmd in curl tar sha256sum node python3 btrfs unshare; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        missing="${missing} ${cmd}"
    fi
done

if [ -n "$missing" ]; then
    echo "error: missing required tools:${missing}" >&2
    if command -v apt-get >/dev/null 2>&1; then
        echo "  Ubuntu/Debian: sudo apt-get update && sudo apt-get install -y curl tar coreutils nodejs python3 btrfs-progs util-linux" >&2
    elif command -v dnf >/dev/null 2>&1; then
        echo "  Fedora/RHEL:   sudo dnf install -y curl tar coreutils nodejs python3 btrfs-progs util-linux" >&2
    elif command -v pacman >/dev/null 2>&1; then
        echo "  Arch Linux:    sudo pacman -S --needed curl tar coreutils nodejs python btrfs-progs util-linux" >&2
    fi
    exit 1
fi

if [ "$VERSION" = "latest" ]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT INT TERM

echo "Downloading AScout (${VERSION}) from ${REPO}..."
curl -fsSL "${BASE_URL}/${ARCHIVE_NAME}" -o "${tmpdir}/${ARCHIVE_NAME}"
curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${tmpdir}/SHA256SUMS"

echo "Verifying checksum..."
(cd "$tmpdir" && sha256sum -c SHA256SUMS)

tar -xzf "${tmpdir}/${ARCHIVE_NAME}" -C "$tmpdir"
bundle="${tmpdir}/ascout-linux-x86_64"
if [ ! -d "$bundle" ]; then
    echo "error: unexpected archive layout (missing ascout-linux-x86_64/)" >&2
    exit 1
fi

# 1. User-level CLI & data files (no sudo needed).
mkdir -p "${USER_BINDIR}" "${DATADIR}" "${DATADIR}/runs" "${DATADIR}/pi-agent" "${CONFIGDIR}"
install -m 755 "${bundle}/bin/ascout-control-plane" "${USER_BINDIR}/ascout-control-plane"
ln -sfn ascout-control-plane "${USER_BINDIR}/ascout"

rm -rf "${DATADIR}/policies" "${DATADIR}/instrumentation" "${DATADIR}/pi"
cp -a "${bundle}/policies" "${DATADIR}/policies"
cp -a "${bundle}/instrumentation" "${DATADIR}/instrumentation"
cp -a "${bundle}/pi" "${DATADIR}/pi"
install -m 755 "${bundle}/uninstall.sh" "${DATADIR}/uninstall.sh"
ln -sfn "${DATADIR}/uninstall.sh" "${USER_BINDIR}/ascout-uninstall"

if [ ! -e "${CONFIGDIR}/config.toml" ]; then
    sed -e "s|^policy_dir = .*|policy_dir = \"${DATADIR}/policies\"|" \
        -e "s|^runs_dir = .*|runs_dir = \"${DATADIR}/runs\"|" \
        -e "s|^log_path = .*|log_path = \"${DATADIR}/ascout.log\"|" \
        -e "s|^# pi_root = .*|pi_root = \"${DATADIR}/pi\"|" \
        -e "s|^pi_root = .*|pi_root = \"${DATADIR}/pi\"|" \
        "${bundle}/config.example.toml" > "${CONFIGDIR}/config.toml"
    echo "Created default config at ${CONFIGDIR}/config.toml"
else
    echo "Keeping existing config at ${CONFIGDIR}/config.toml"
fi

# 2. Privileged runtime binaries & systemd service (single sudo elevation).
echo "Installing privileged runtime binaries into ${SYS_BINDIR} (sudo required)..."
sudo install -d -m 755 "${SYS_BINDIR}"
sudo install -m 755 "${bundle}/bin/ascout-runtime-adapter" "${SYS_BINDIR}/ascout-runtime-adapter"
sudo install -m 755 "${bundle}/bin/ascout-fs-holder" "${SYS_BINDIR}/ascout-fs-holder"

if [ "$INSTALL_SERVICE" -eq 1 ] && command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    uid="$(id -u)"
    gid="$(id -g)"
    service_tmp="${tmpdir}/ascout-runtime.service"
    cat > "$service_tmp" <<EOF
[Unit]
Description=AScout Privileged Runtime Adapter
After=local-fs.target

[Service]
Type=simple
RuntimeDirectory=ascout
RuntimeDirectoryMode=0755
StateDirectory=ascout
StateDirectoryMode=0755
ExecStart=${SYS_BINDIR}/ascout-runtime-adapter --listen unix:///run/ascout/runtime.sock --state-dir /var/lib/ascout/fs-state --caller ${uid}:${gid}
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
    sudo install -m 644 "$service_tmp" "${SERVICE_PATH}"
    sudo systemctl daemon-reload
    sudo systemctl enable --now ascout-runtime.service
    echo "Started systemd service: ascout-runtime.service"
elif [ "$INSTALL_SERVICE" -eq 1 ]; then
    echo "Note: systemd not detected; start the runtime adapter manually when needed:"
    echo "  sudo install -d -m 0755 /run/ascout /var/lib/ascout"
    echo "  sudo ${SYS_BINDIR}/ascout-runtime-adapter --listen unix:///run/ascout/runtime.sock --state-dir /var/lib/ascout/fs-state"
fi

# 3. PATH check & quickstart summary.
echo ""
echo "AScout installed successfully."
case ":${PATH}:" in
    *":${USER_BINDIR}:"*) ;;
    *)
        echo ""
        echo "Add ${USER_BINDIR} to your PATH:"
        echo "  export PATH=\"\$HOME/.local/bin:\$PATH\""
        ;;
esac
echo ""
echo "Next steps (run inside your project directory):"
echo "  ascout doctor          # verify runtime, Pi, and auth"
echo "  ascout                 # start terminal UI"
echo "  ascout --web --open    # start and open browser UI"
echo ""
echo "To uninstall later:"
echo "  ascout-uninstall          # remove binaries & service (keep config/runs)"
echo "  ascout-uninstall --purge  # remove everything (never touches ~/.pi/agent)"
