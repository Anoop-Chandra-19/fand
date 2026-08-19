#!/usr/bin/env bash
# Install (or uninstall) fand system-wide. Run from the repo:
#
#   cargo build --release
#   sudo scripts/install.sh          # install/upgrade
#   sudo scripts/install.sh uninstall
#
# Installs the daemon and CLI, plus the GUI (binary, desktop entry, icons) if
# it has already been built — build it first to include it:
#
#   cd gui && npx tauri build
#
# Deliberately does NOT enable or start the service — do that yourself once
# the manual hardware test has passed:
#
#   sudo systemctl enable --now fand

set -euo pipefail

BIN_DIR=/usr/local/bin
SHARE_DIR=/usr/local/share
UNIT_PATH=/etc/systemd/system/fand.service
CONFIG_DIR=/etc/fand
GROUP=fand
GUI_BIN_REL=gui/src-tauri/target/release/fand-gui

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ ${EUID} -ne 0 ]]; then
    echo "error: must run as root (sudo scripts/install.sh)" >&2
    exit 1
fi

uninstall() {
    # Stopping triggers ExecStopPost --restore-auto, handing fans back to
    # firmware before the binary disappears. Do this for every loaded unit,
    # not only `active`: a crash loop may be `activating` during RestartSec.
    # A real stop failure must abort uninstall and preserve the recovery binary.
    if [[ -e "${UNIT_PATH}" ]] || systemctl cat fand >/dev/null 2>&1; then
        systemctl disable --now fand
    fi
    # Make one final, explicit firmware-auto sweep before removing the
    # recovery binary, including when the service was already inactive.
    if [[ -x "${BIN_DIR}/fand" ]]; then
        "${BIN_DIR}/fand" --restore-auto
    fi
    rm -f "${UNIT_PATH}" "${BIN_DIR}/fand" "${BIN_DIR}/fanctl" "${BIN_DIR}/fand-gui"
    rm -f "${SHARE_DIR}/applications/fand-gui.desktop"
    local size
    for size in 32 64 128 256; do
        rm -f "${SHARE_DIR}/icons/hicolor/${size}x${size}/apps/fand-gui.png"
    done
    gtk-update-icon-cache -qtf "${SHARE_DIR}/icons/hicolor" 2>/dev/null || true
    update-desktop-database -q "${SHARE_DIR}/applications" 2>/dev/null || true
    systemctl daemon-reload
    echo "uninstalled. Kept ${CONFIG_DIR}/ and the '${GROUP}' group; remove by hand if wanted."
}

# The GUI lives outside the cargo workspace and needs npm, so it is optional:
# a headless box installs the daemon and CLI without it. Installed only if it
# has already been built (`cd gui && npx tauri build`).
install_gui() {
    local gui_bin="${repo_dir}/${GUI_BIN_REL}"
    if [[ ! -x "${gui_bin}" ]]; then
        echo "skipped GUI (not built — run 'cd gui && npx tauri build' to include it)"
        return
    fi

    install -Dm755 "${gui_bin}" "${BIN_DIR}/fand-gui"

    local size
    for size in 32 64 128; do
        install -Dm644 "${repo_dir}/gui/src-tauri/icons/${size}x${size}.png" \
            "${SHARE_DIR}/icons/hicolor/${size}x${size}/apps/fand-gui.png"
    done
    # Tauri names the 256px icon "128x128@2x"; hicolor wants its real size.
    install -Dm644 "${repo_dir}/gui/src-tauri/icons/128x128@2x.png" \
        "${SHARE_DIR}/icons/hicolor/256x256/apps/fand-gui.png"

    # The repo's .desktop uses the themed name `Icon=fand-gui`, which is the
    # correct form for a distro package. It does not resolve for a /usr/local
    # install in every launcher: icon-theme lookup only searches directories
    # that contain an index.theme, and hicolor's belongs to the
    # hicolor-icon-theme package in /usr/share — an app must not ship its own
    # under /usr/local, since that path is searched FIRST and a partial index
    # would shadow the real one for every other app. GTK merges the prefixes
    # and finds the icon anyway; stricter launchers (vicinae) skip the whole
    # directory. So rewrite Icon= to an absolute path here, which the desktop
    # entry spec explicitly allows and which needs no theme lookup at all.
    local icon_path="${SHARE_DIR}/icons/hicolor/256x256/apps/fand-gui.png"
    install -Dm644 "${repo_dir}/gui/fand-gui.desktop" \
        "${SHARE_DIR}/applications/fand-gui.desktop"
    sed -i "s|^Icon=fand-gui$|Icon=${icon_path}|" \
        "${SHARE_DIR}/applications/fand-gui.desktop"

    # Best-effort cache refresh so the launcher picks it up without a re-login.
    gtk-update-icon-cache -qtf "${SHARE_DIR}/icons/hicolor" 2>/dev/null || true
    update-desktop-database -q "${SHARE_DIR}/applications" 2>/dev/null || true

    echo "installed GUI to ${BIN_DIR}/fand-gui (+ desktop entry and icons)"
}

install_all() {
    local release="${repo_dir}/target/release"
    local binary
    for binary in fand fanctl; do
        if [[ ! -x "${release}/${binary}" ]]; then
            # Building under sudo would leave a root-owned target/; build as
            # your own user first.
            echo "error: ${release}/${binary} not found — run 'cargo build --release' first (not as root)" >&2
            exit 1
        fi
    done

    # If a GUI build is present, verify every source asset before replacing
    # any installed binary so an incomplete tree cannot leave a partial upgrade.
    local gui_bin="${repo_dir}/${GUI_BIN_REL}"
    if [[ -x "${gui_bin}" ]]; then
        local gui_asset
        for gui_asset in \
            gui/fand-gui.desktop \
            gui/src-tauri/icons/32x32.png \
            gui/src-tauri/icons/64x64.png \
            gui/src-tauri/icons/128x128.png \
            gui/src-tauri/icons/128x128@2x.png; do
            if [[ ! -r "${repo_dir}/${gui_asset}" ]]; then
                echo "error: required GUI asset ${repo_dir}/${gui_asset} not found" >&2
                exit 1
            fi
        done
    fi

    getent group "${GROUP}" >/dev/null || groupadd --system "${GROUP}"
    # Socket clients (fanctl, GUI) need group membership; takes effect on
    # next login.
    if [[ -n "${SUDO_USER:-}" ]] && ! id -nG "${SUDO_USER}" | tr ' ' '\n' | grep -qx "${GROUP}"; then
        usermod -aG "${GROUP}" "${SUDO_USER}"
        echo "added ${SUDO_USER} to group '${GROUP}' (re-login for it to take effect)"
    fi

    install -Dm755 "${release}/fand" "${BIN_DIR}/fand"
    install -Dm755 "${release}/fanctl" "${BIN_DIR}/fanctl"

    install_gui

    # The example describes the author's machine, so it ships as a reference
    # to read, never as a config to run: a config naming hardware you do not
    # have would fail at first start, and one that happened to load could
    # drive your fans off the wrong sensor.
    install -Dm644 "${repo_dir}/config/fand.example.toml" "${CONFIG_DIR}/config.example.toml"
    echo "reference config -> ${CONFIG_DIR}/config.example.toml"

    install -Dm644 "${repo_dir}/systemd/fand.service" "${UNIT_PATH}"
    systemctl daemon-reload

    if [[ ! -e "${CONFIG_DIR}/config.toml" ]]; then
        cat <<EOF

installed, but there is no ${CONFIG_DIR}/config.toml yet. To write one for
this machine (no root needed for the first two):

  fanctl detect
  fanctl detect --toml > fand.toml
  \$EDITOR fand.toml            # name each header, set hard_min_pwm where needed
  sudo install -Dm644 fand.toml ${CONFIG_DIR}/config.toml
  sudo ${BIN_DIR}/fand --check

${CONFIG_DIR}/config.example.toml is a worked example to read alongside it.
EOF
        return
    fi

    echo "kept existing ${CONFIG_DIR}/config.toml"
    "${BIN_DIR}/fand" --check --config "${CONFIG_DIR}/config.toml"

    cat <<EOF

installed. Next steps (after the manual hardware test has passed):
  sudo systemctl enable --now fand
  systemctl status fand
EOF
}

case "${1:-install}" in
install) install_all ;;
uninstall) uninstall ;;
*)
    echo "usage: sudo scripts/install.sh [install|uninstall]" >&2
    exit 1
    ;;
esac
