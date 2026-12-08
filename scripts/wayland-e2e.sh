#!/bin/bash
# Runs the Wayland recorder scenarios of tests/recorder_e2e_linux.rs in a
# headless Wayland session: sway (headless backend, pixman renderer) with
# xdg-desktop-portal and xdg-desktop-portal-wlr, so the ScreenCast portal grants
# the headless output without a picker. Works without a GPU (CI, VMs).
#
# Needs: sway, xwayland, xdg-desktop-portal, pipewire (running, or started here
# when none is), gstreamer1.0-tools, gstreamer1.0-pipewire, gstreamer1.0-plugins-
# good, ffmpeg, cargo, and the build tools of xdg-desktop-portal-wlr (meson,
# ninja-build, libpipewire-0.3-dev, libinih-dev, wayland-protocols,
# libwayland-dev, libdrm-dev, libgbm-dev, libsystemd-dev, scdoc).
#
# The distribution's xdg-desktop-portal-wlr insists on a DMA-BUF format, which a
# headless output has none of; a copy built here (cached in $XDPW_BUILD) accepts
# shared-memory frames alone.
#
# Usage: scripts/wayland-e2e.sh [cargo test arguments...]
# Environment: REPLAYRACK_E2E_AUDIO=1 and REPLAYRACK_E2E_CPU=1 as for the X11 run.
set -euo pipefail

here=$(cd "$(dirname "$0")/.." && pwd)
work=${WAYLAND_E2E_WORK:-/tmp/replayrack-wayland-e2e}
mkdir -p "$work"
export XDPW_BUILD=${XDPW_BUILD:-$work/xdpw}

if [ "${1:-}" = "--inner" ]; then
    # Inside sway: WAYLAND_DISPLAY and DISPLAY (Xwayland) are set.
    shift
    status=1
    export XDG_CURRENT_DESKTOP=sway
    "$XDPW_BUILD/build/xdg-desktop-portal-wlr" -r -l INFO > "$work/xdpw.log" 2>&1 &
    sleep 1
    /usr/libexec/xdg-desktop-portal -r > "$work/xdp.log" 2>&1 &
    # Until the frontend offers ScreenCast.
    for _ in $(seq 1 40); do
        if gdbus introspect --session --dest org.freedesktop.portal.Desktop \
            --object-path /org/freedesktop/portal/desktop 2>/dev/null | grep -q "portal.ScreenCast"; then
            break
        fi
        sleep 0.5
    done
    cd "$here"
    if REPLAYRACK_E2E_WAYLAND=1 cargo test --test recorder_e2e_linux -- --ignored --test-threads=1 --nocapture "$@" > "$work/inner.log" 2>&1; then
        status=0
    fi
    echo "$status" > "$work/status"
    swaymsg exit || true
    exit 0
fi

# The patched portal backend.
if [ ! -x "$XDPW_BUILD/build/xdg-desktop-portal-wlr" ]; then
    rm -rf "$XDPW_BUILD"
    git clone -q --depth 1 -b v0.7.1 https://github.com/emersion/xdg-desktop-portal-wlr.git "$XDPW_BUILD"
    sed -i 's/(cast->ctx->state->screencast_version >= 3 \&\&/(false \&\&/' "$XDPW_BUILD/src/screencast/screencast.c"
    grep -q "(false &&" "$XDPW_BUILD/src/screencast/screencast.c"
    meson setup "$XDPW_BUILD/build" "$XDPW_BUILD" -Dsd-bus-provider=libsystemd >/dev/null
    ninja -C "$XDPW_BUILD/build" >/dev/null
fi

# A PipeWire of our own when none runs (CI); with pipewire-pulse for ffmpeg.
export XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-$work/runtime}
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
own_pipewire=""
if ! pw-cli info 0 >/dev/null 2>&1; then
    pipewire & own_pipewire="$! "
    sleep 1
    wireplumber & own_pipewire="$own_pipewire$! "
    pipewire-pulse & own_pipewire="$own_pipewire$! "
    sleep 2
    # Null devices as the default output and input, so the sound test can run.
    pactl load-module module-null-sink sink_name=rrtest rate=48000 channels=2 >/dev/null || true
    pactl load-module module-null-sink sink_name=rrmic rate=48000 channels=2 >/dev/null || true
    pactl set-default-sink rrtest || true
    pactl set-default-source rrmic.monitor || true
fi

# The portal backend reads its config from here.
export XDG_CONFIG_HOME=$work/config
mkdir -p "$XDG_CONFIG_HOME/xdg-desktop-portal-wlr"
printf '[screencast]\nchooser_type=none\noutput_name=HEADLESS-1\nmax_fps=60\n' > "$XDG_CONFIG_HOME/xdg-desktop-portal-wlr/config"
cat > "$work/sway.conf" <<EOF
output HEADLESS-1 resolution 1280x720
xwayland enable
exec "$here/scripts/wayland-e2e.sh" --inner $*
EOF

rm -f "$work/status"
unset WAYLAND_DISPLAY DISPLAY
WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
    timeout "${WAYLAND_E2E_TIMEOUT:-1500}" dbus-run-session -- sway -c "$work/sway.conf" > "$work/sway.log" 2>&1 || true
if [ -n "$own_pipewire" ]; then
    kill $own_pipewire 2>/dev/null || true
fi
cat "$work/inner.log" 2>/dev/null || true
status=$(cat "$work/status" 2>/dev/null || echo 1)
if [ "$status" != 0 ]; then
    echo "--- xdp.log"; tail -20 "$work/xdp.log" 2>/dev/null || true
    echo "--- xdpw.log"; tail -20 "$work/xdpw.log" 2>/dev/null || true
    echo "--- sway.log"; tail -20 "$work/sway.log"
fi
exit "$status"
