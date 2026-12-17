import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';

import * as Config from 'resource:///org/gnome/shell/misc/config.js';

const NAME = 'org.opendyv.LabShell';
const INTERFACE = `<node>
  <interface name="${NAME}">
    <method name="Describe"><arg type="s" direction="out"/></method>
  </interface>
</node>`;

let pointer = null;
let service = null;

function focusedWindow() {
    const window = global.display.focus_window;
    if (!window)
        return null;
    const rect = window.get_frame_rect();
    return {
        title: window.get_title(),
        app_id: window.get_gtk_application_id(),
        client: window.get_client_type() === Meta.WindowClientType.WAYLAND ? 'wayland' : 'x11',
        fullscreen: window.is_fullscreen(),
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        pid: window.get_pid(),
    };
}

function describe() {
    const display = global.display;
    const monitors = [];
    for (let index = 0; index < display.get_n_monitors(); index++) {
        const rect = display.get_monitor_geometry(index);
        monitors.push({
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            scale: display.get_monitor_scale(index),
        });
    }
    const [x, y] = global.get_pointer();
    return JSON.stringify({
        shell: Config.PACKAGE_VERSION,
        display: GLib.getenv('DISPLAY'),
        xauthority: GLib.getenv('XAUTHORITY'),
        stage: [global.stage.width, global.stage.height],
        monitors,
        pointer: pointer ? [x, y] : null,
        focus: focusedWindow(),
    });
}

export function init() {
    new Gio.Settings({schema_id: 'org.gnome.desktop.notifications'}).set_boolean('show-banners', false);
    new Gio.Settings({schema_id: 'org.gnome.desktop.interface'}).set_boolean('enable-hot-corners', false);
    const seat = global.stage.context.get_backend().get_default_seat();
    pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
    pointer.notify_absolute_motion(GLib.get_monotonic_time(), global.stage.width - 1, global.stage.height - 1);
}

export function run() {
    service = Gio.DBusExportedObject.wrapJSObject(INTERFACE, {Describe: describe});
    service.export(Gio.DBus.session, '/org/opendyv/LabShell');
    Gio.DBus.session.own_name(NAME, Gio.BusNameOwnerFlags.NONE, null, null);
    return new Promise(() => {});
}
