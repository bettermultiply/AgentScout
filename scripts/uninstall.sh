#!/bin/sh
set -eu

PURGE=0
USER_BINDIR="${HOME}/.local/bin"
SYS_BINDIR="/usr/local/bin"
DATADIR="${HOME}/.local/share/ascout"
CONFIGDIR="${HOME}/.config/ascout"
SERVICE_PATH="/etc/systemd/system/ascout-runtime.service"
RUNTIME_DIR="/run/ascout"
STATE_ROOT="/var/lib/ascout"
STATE_DIR="${STATE_ROOT}/fs-state"

usage() {
    cat <<'EOF'
Usage: ascout uninstall [options]

Uninstall AScout cleanly without touching ~/.pi or ~/.pi/agent.

Options:
  --purge     Also remove ~/.config/ascout, runs, logs, and isolated pi-agent state
  -h, --help  Show this help and exit
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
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

if [ "$(id -u)" -eq 0 ]; then
    echo "error: run uninstall.sh as your normal user account (not root); sudo will be requested only for system components." >&2
    exit 1
fi

# 1. Refuse to uninstall while any AScout run holds a run.lock.
runs_dir="${DATADIR}/runs"
if [ -f "${CONFIGDIR}/config.toml" ]; then
    configured="$(sed -n 's|^[[:space:]]*runs_dir[[:space:]]*=[[:space:]]*"\([^"]*\)".*|\1|p' "${CONFIGDIR}/config.toml" | head -n1 || true)"
    if [ -n "$configured" ]; then
        runs_dir="$configured"
    fi
fi
case "$runs_dir" in
    "~/"*) runs_dir="${HOME}/${runs_dir#~/}" ;;
esac

if [ -d "$runs_dir" ] && command -v flock >/dev/null 2>&1; then
    for lock in "${runs_dir}"/run-*/run.lock; do
        [ -e "$lock" ] || continue
        if ! flock -n "$lock" -c true 2>/dev/null; then
            echo "error: active AScout run holds ${lock}. Stop the running session before uninstalling." >&2
            exit 1
        fi
    done
fi

# 2. Stop and remove systemd runtime service, clean /run/ascout, /var/lib/ascout/fs-state, and /usr/local/bin.
need_sudo=0
if [ -e "${SERVICE_PATH}" ] || [ -e "${SYS_BINDIR}/ascout-runtime-adapter" ] || [ -e "${SYS_BINDIR}/ascout-fs-holder" ] || [ -e "${RUNTIME_DIR}" ] || [ -e "${STATE_DIR}" ]; then
    need_sudo=1
fi

if [ "$need_sudo" -eq 1 ]; then
    echo "Removing system runtime service, state, and privileged binaries (sudo required)..."
    if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
        sudo systemctl disable --now ascout-runtime.service 2>/dev/null || true
    fi
    sudo rm -f "${SERVICE_PATH}"
    if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
        sudo systemctl daemon-reload 2>/dev/null || true
    fi

    # Unmount any leftover mounts under /var/lib/ascout/fs-state (deepest paths first).
    if [ -r /proc/mounts ]; then
        mounts="$(awk -v prefix="${STATE_DIR}" '$2 == prefix || index($2, prefix "/") == 1 { print $2 }' /proc/mounts | sort -r || true)"
        for target in $mounts; do
            sudo umount "$target" 2>/dev/null || sudo umount -l "$target" 2>/dev/null || true
        done
    fi

    sudo rm -rf "${RUNTIME_DIR}" "${STATE_DIR}"
    sudo rmdir "${STATE_ROOT}" 2>/dev/null || true
    sudo rm -f "${SYS_BINDIR}/ascout-runtime-adapter" "${SYS_BINDIR}/ascout-fs-holder"
fi

# 3. Remove user binaries and installed runtime assets.
rm -f "${USER_BINDIR}/ascout" "${USER_BINDIR}/ascout-control-plane" \
    "${USER_BINDIR}/ascout-runtime-adapter" "${USER_BINDIR}/ascout-fs-holder"
rm -rf "${DATADIR}/policies" "${DATADIR}/instrumentation" "${DATADIR}/pi" "${DATADIR}/uninstall.sh"

if [ "$PURGE" -eq 1 ]; then
    rm -rf "${CONFIGDIR}" "${DATADIR}"
    echo "Purged AScout binaries, service, configuration, logs, runs, and isolated Pi state."
    echo "Your own ~/.pi/agent directory was not modified."
else
    rmdir "${DATADIR}" 2>/dev/null || true
    echo "Removed AScout binaries, runtime service, and bundled assets."
    echo "Kept ${CONFIGDIR} and ${runs_dir} (re-run with --purge to remove them)."
    echo "Your own ~/.pi/agent directory was not modified."
fi
