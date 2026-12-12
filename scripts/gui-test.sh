#!/usr/bin/env bash
# Headless GUI test of luneodeck-editor: a sway of its own (no window on your
# desktop), the daemon with a fake deck, and the editor on a copy of your
# config and an empty data dir (no icon libraries). Input goes only into
# that sway.
#
#   scripts/gui-test.sh start          build, start sway + daemon + editor
#   scripts/gui-test.sh restart        rebuild and restart the editor
#   scripts/gui-test.sh shot FILE      screenshot (grim args allowed before FILE)
#   scripts/gui-test.sh ptr STEPS…     pointer: click X Y [2], drag X Y X2 Y2, …
#   scripts/gui-test.sh key ARGS…      keys via wtype (-k Right, -P Control_L -k z -p Control_L)
#   scripts/gui-test.sh stop           stop everything
#
# Needs sway, grim, wtype. Size: 1400×860.
set -euo pipefail
cd "$(dirname "$0")/.."
W=1400 H=860
RUN="${XDG_RUNTIME_DIR:?}/luneodeck-gui-test"
mkdir -p "$RUN"

display() { cat "$RUN/display" 2>/dev/null || { echo "gui-test: not started" >&2; exit 1; }; }
pidkill() { [[ -f "$RUN/$1.pid" ]] && kill "$(cat "$RUN/$1.pid")" 2>/dev/null || true; rm -f "$RUN/$1.pid"; }
editor() {
  env -u DISPLAY WAYLAND_DISPLAY="$(display)" XDG_CONFIG_HOME="$RUN/cfg" XDG_DATA_HOME="$RUN/data" \
    nohup target/debug/luneodeck-editor >"$RUN/editor.log" 2>&1 &
  echo $! >"$RUN/editor.pid"
  sleep 2.5
}

case "${1:-}" in
  start)
    cargo build -q -p luneodeck-cli
    if target/debug/luneodeck status >/dev/null 2>&1; then
      echo "gui-test: a luneodeck daemon is running; stop it first" >&2; exit 1
    fi
    cargo build -q -p luneodeckd -p luneodeck-editor
    cargo build -q --release --manifest-path tools/vclick/Cargo.toml
    rm -rf "$RUN/cfg" "$RUN/data" && mkdir -p "$RUN/cfg" "$RUN/data"
    [[ -d "${XDG_CONFIG_HOME:-$HOME/.config}/luneodeck" ]] && cp -r "${XDG_CONFIG_HOME:-$HOME/.config}/luneodeck" "$RUN/cfg/"
    printf 'output HEADLESS-1 resolution %sx%s\ndefault_border none\n' "$W" "$H" >"$RUN/sway.conf"
    rm -f "$RUN/display"
    env -u DISPLAY -u WAYLAND_DISPLAY WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
      nohup sway -c "$RUN/sway.conf" >"$RUN/sway.log" 2>&1 &
    echo $! >"$RUN/sway.pid"
    # Ask this sway (by its pid-bound IPC socket) which display it serves:
    # other compositors may start at the same time.
    ipc="$XDG_RUNTIME_DIR/sway-ipc.$(id -u).$(cat "$RUN/sway.pid").sock"
    for _ in $(seq 50); do [[ -S $ipc ]] && break; sleep 0.1; done
    [[ -S $ipc ]] || { echo "gui-test: sway did not start, see $RUN/sway.log" >&2; exit 1; }
    swaymsg -s "$ipc" exec "printf %s \"\$WAYLAND_DISPLAY\" > '$RUN/display.new'" >/dev/null
    for _ in $(seq 50); do [[ -s $RUN/display.new ]] && break; sleep 0.1; done
    mv "$RUN/display.new" "$RUN/display"
    new=$(cat "$RUN/display")
    XDG_CONFIG_HOME="$RUN/cfg" XDG_DATA_HOME="$RUN/data" LUNEODECK_FAKE_DEVICE=1 nohup target/debug/luneodeckd >"$RUN/daemon.log" 2>&1 &
    echo $! >"$RUN/daemon.pid"
    sleep 2
    editor
    echo "gui-test: running on $new (config copy: $RUN/cfg, data: $RUN/data)"
    ;;
  restart)
    cargo build -q -p luneodeck-editor
    pidkill editor
    editor
    ;;
  shot) shift; WAYLAND_DISPLAY="$(display)" exec grim "$@" ;;
  ptr) shift; WAYLAND_DISPLAY="$(display)" exec tools/vclick/target/release/vclick "$W" "$H" "$@" ;;
  key) shift; WAYLAND_DISPLAY="$(display)" exec wtype -s 150 "$@" ;;
  stop)
    pidkill editor; pidkill daemon; pidkill sway
    rm -f "$RUN/display"
    ;;
  *) sed -n '2,15p' "$0"; exit 2 ;;
esac
