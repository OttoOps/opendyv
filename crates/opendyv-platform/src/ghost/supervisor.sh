set -eu
umask 077
export XDG_RUNTIME_DIR="$1" DBUS_SESSION_BUS_ADDRESS="unix:path=$1/bus"
export XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=sway
export XDG_CONFIG_HOME="$1/config" XDG_CACHE_HOME="$1/cache" XDG_DATA_HOME="$1/data" XDG_STATE_HOME="$1/state"
bus_config=--session
if [ "${2-}" = confined ]; then
    bus_config="--config-file=$1/dbus.conf"
fi
if [ "${2-}" = cow ]; then
    printf 'cow\n'
else
    printf '%s\n' "$$"
fi
IFS= read -r start || exit 0
[ "$start" = start ] || exit 1
trap 'kill -STOP "$$"' PIPE
IFS= read -r supervisor_name < "/proc/$$/comm"
wait_for_launch() {
    # The forked child retains the shell's name until exec. The caller bounds this wait.
    while IFS= read -r name 2>/dev/null < "/proc/$1/comm" && [ "$name" = "$supervisor_name" ]; do
        sleep 0.01 || return 1
    done
    sleep 0.05
}
dbus-daemon "$bus_config" --nofork --nopidfile --address="$DBUS_SESSION_BUS_ADDRESS" </dev/null >/dev/null &
bus=$!
WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=1 WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
    sway --unsupported-gpu --config "$1/sway.conf" </dev/null >/dev/null &
sway=$!
while IFS= read -r WAYLAND_DISPLAY; do
    if [ -z "$WAYLAND_DISPLAY" ]; then
        if kill -0 "$bus" "$sway" 2>/dev/null; then printf 'alive\n'; else printf 'dead\n'; fi
        continue
    fi
    export WAYLAND_DISPLAY
    IFS= read -r count || break
    set --
    while [ "$count" -gt 0 ]; do
        IFS= read -r arg || break 2
        set -- "$@" "$arg"
        count=$((count - 1))
    done
    if kill -0 "$bus" "$sway" 2>/dev/null; then
        "$@" </dev/null >/dev/null &
        app=$!
        if ! wait_for_launch "$app"; then
            printf 'delay-failed\n'
        elif kill -0 "$app" 2>/dev/null || wait "$app"; then
            printf '%s\n' "$app"
        else
            printf 'failed %s\n' "$?"
        fi
    else
        printf 'dead\n'
    fi
done
# Keep adopted descendants attached to this subreaper until stale cleanup.
kill -STOP "$$"
