import Gdk from 'gi://Gdk?version=4.0';
import Gio from 'gi://Gio';
import Gtk from 'gi://Gtk?version=4.0';
import System from 'system';

const [logPath, fill] = System.programArgs;
const [red, green, blue] = [0, 2, 4].map(at => parseInt(fill.slice(at, at + 2), 16) / 255);
const log = Gio.File.new_for_path(logPath).create(Gio.FileCreateFlags.PRIVATE, null);
const encoder = new TextEncoder();

function write(record) {
    log.write_all(encoder.encode(`${JSON.stringify(record)}\n`), null);
    log.flush(null);
}

const app = new Gtk.Application({application_id: 'org.opendyv.LabTarget'});
app.connect('activate', () => {
    const window = new Gtk.ApplicationWindow({application: app, title: 'opendyv-lab-gnome'});
    const area = new Gtk.DrawingArea({hexpand: true, vexpand: true});
    area.set_draw_func((_area, cr) => {
        cr.setSourceRGB(red, green, blue);
        cr.paint();
        cr.$dispose();
    });
    area.connect('resize', (_area, width, height) => {
        const display = Gdk.Display.get_default();
        const seat = display.get_default_seat().get_capabilities();
        write({
            event: 'size',
            width,
            height,
            scale: window.get_surface().get_scale(),
            fullscreen: window.fullscreened,
            wayland: display.constructor.$gtype.name === 'GdkWaylandDisplay',
            pointer: (seat & Gdk.SeatCapabilities.POINTER) !== 0,
        });
    });
    const motion = new Gtk.EventControllerMotion();
    motion.connect('motion', (_controller, x, y) => write({event: 'motion', x, y}));
    area.add_controller(motion);
    const click = new Gtk.GestureClick({button: 0});
    for (const signal of ['pressed', 'released']) {
        click.connect(signal, (gesture, _presses, x, y) =>
            write({event: signal, button: gesture.get_current_button(), x, y}));
    }
    area.add_controller(click);
    window.set_child(area);
    window.fullscreen();
    window.present();
});
app.run([]);
