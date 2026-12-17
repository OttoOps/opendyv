import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import System from 'system';

const NAME = 'org.freedesktop.impl.portal.desktop.opendyvlab';
const PATH = '/org/freedesktop/portal/desktop';
const MUTTER_CAST = 'org.gnome.Mutter.ScreenCast';
const MUTTER_DESKTOP = 'org.gnome.Mutter.RemoteDesktop';
const MONITOR = 1;
const POINTER_AND_KEYBOARD = 3;
const CURSOR_MODES = 7;
const MUTTER_CURSOR = {1: 0, 2: 1, 4: 2};
const OK = 0;
const FAILED = 2;
const CALL_TIMEOUT = 5000;

const [connector, logPath] = System.programArgs;
const log = Gio.File.new_for_path(logPath).create(Gio.FileCreateFlags.PRIVATE, null);
const encoder = new TextEncoder();
const bus = Gio.DBus.session;
const sessions = new Map();

function record(event) {
    log.write_all(encoder.encode(`${JSON.stringify(event)}\n`), null);
    log.flush(null);
}

const SCREEN_CAST = `<node>
  <interface name="org.freedesktop.impl.portal.ScreenCast">
    <method name="CreateSession">
      <arg type="o" direction="in"/><arg type="o" direction="in"/><arg type="s" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/>
    </method>
    <method name="SelectSources">
      <arg type="o" direction="in"/><arg type="o" direction="in"/><arg type="s" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/>
    </method>
    <method name="Start">
      <arg type="o" direction="in"/><arg type="o" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="a{sv}" direction="in"/>
      <arg type="u" direction="out"/><arg type="a{sv}" direction="out"/>
    </method>
    <property name="AvailableSourceTypes" type="u" access="read"/>
    <property name="AvailableCursorModes" type="u" access="read"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>`;

const REMOTE_DESKTOP = `<node>
  <interface name="org.freedesktop.impl.portal.RemoteDesktop">
    <method name="CreateSession">
      <arg type="o" direction="in"/><arg type="o" direction="in"/><arg type="s" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/>
    </method>
    <method name="SelectDevices">
      <arg type="o" direction="in"/><arg type="o" direction="in"/><arg type="s" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/>
    </method>
    <method name="Start">
      <arg type="o" direction="in"/><arg type="o" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="a{sv}" direction="in"/>
      <arg type="u" direction="out"/><arg type="a{sv}" direction="out"/>
    </method>
    <method name="ConnectToEIS">
      <arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/>
      <arg type="h" direction="out"/>
    </method>
    <property name="AvailableDeviceTypes" type="u" access="read"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>`;

const SESSION = `<node>
  <interface name="org.freedesktop.impl.portal.Session">
    <method name="Close"/>
    <signal name="Closed"/>
    <property name="version" type="u" access="read"/>
  </interface>
</node>`;

function call(name, path, iface, method, args, type) {
    return new Promise((resolve, reject) => {
        bus.call(name, path, iface, method, args, type ? new GLib.VariantType(type) : null,
            Gio.DBusCallFlags.NONE, CALL_TIMEOUT, null, (connection, result) => {
                try {
                    resolve(connection.call_finish(result).deepUnpack());
                } catch (error) {
                    reject(error);
                }
            });
    });
}

function connectToEis(path) {
    return new Promise((resolve, reject) => {
        bus.call_with_unix_fd_list(MUTTER_DESKTOP, path, `${MUTTER_DESKTOP}.Session`, 'ConnectToEIS',
            new GLib.Variant('(a{sv})', [{}]), new GLib.VariantType('(h)'), Gio.DBusCallFlags.NONE,
            CALL_TIMEOUT, null, null, (connection, result) => {
                try {
                    const [reply, fds] = connection.call_with_unix_fd_list_finish(result);
                    resolve(fds.get(reply.deepUnpack()[0]));
                } catch (error) {
                    reject(error);
                }
            });
    });
}

class Session {
    constructor(handle, kind) {
        this.handle = handle;
        this.kind = kind;
        this.desktop = null;
        this.cast = null;
        this.starting = null;
        this.signals = [];
        this.exported = Gio.DBusExportedObject.wrapJSObject(SESSION, this);
        this.exported.export(bus, handle);
        sessions.set(handle, this);
        record({event: 'created', kind});
    }

    get version() {
        return 1;
    }

    Close() {
        this.close('client');
    }

    async close(by) {
        if (!sessions.delete(this.handle))
            return;
        if (by !== 'client')
            this.exported.emit_signal('Closed', null);
        this.exported.unexport();
        await this.starting?.catch(() => {});
        for (const id of this.signals)
            bus.signal_unsubscribe(id);
        if (by !== 'mutter')
            await this.stop();
        record({event: 'closed', kind: this.kind, by});
    }

    stop() {
        const [name, path] = this.cast ? [MUTTER_CAST, this.cast] : [MUTTER_DESKTOP, this.desktop];
        if (!path)
            return Promise.resolve();
        return call(name, path, `${name}.Session`, 'Stop', null, null)
            .catch(error => record({event: 'error', error: `stopping the ${this.kind} session: ${error}`}));
    }

    start(starting) {
        this.starting = starting;
        return starting;
    }

    started() {
        if (!sessions.has(this.handle))
            throw new Error(`the ${this.kind} session closed while it started`);
    }

    watch(name, path, iface, signal, handler) {
        this.signals.push(bus.signal_subscribe(name, iface, signal, path, null, Gio.DBusSignalFlags.NONE,
            (_c, _s, _p, _i, _n, parameters) => handler(parameters.deepUnpack())));
    }
}

function fail(invocation, error) {
    record({event: 'error', error: `${error}`});
    invocation.return_value(new GLib.Variant('(ua{sv})', [FAILED, {}]));
}

function ok(invocation, results = {}) {
    invocation.return_value(new GLib.Variant('(ua{sv})', [OK, results]));
}

async function startCast(session) {
    const [cast] = await call(MUTTER_CAST, '/org/gnome/Mutter/ScreenCast', MUTTER_CAST, 'CreateSession',
        new GLib.Variant('(a{sv})', [{}]), '(o)');
    session.cast = cast;
    session.started();
    session.watch(MUTTER_CAST, cast, `${MUTTER_CAST}.Session`, 'Closed', () => session.close('mutter'));
    const [stream] = await call(MUTTER_CAST, cast, `${MUTTER_CAST}.Session`, 'RecordMonitor',
        new GLib.Variant('(sa{sv})', [connector, {'cursor-mode': new GLib.Variant('u', MUTTER_CURSOR[session.cursor] ?? 0)}]), '(o)');
    const node = new Promise((resolve, reject) => {
        session.watch(MUTTER_CAST, stream, `${MUTTER_CAST}.Stream`, 'PipeWireStreamAdded', ([id]) => resolve(id));
        GLib.timeout_add(GLib.PRIORITY_DEFAULT, CALL_TIMEOUT, () => {
            reject(new Error(`Mutter announced no PipeWire stream within ${CALL_TIMEOUT} ms`));
            return GLib.SOURCE_REMOVE;
        });
    });
    node.catch(() => {});
    await call(MUTTER_CAST, cast, `${MUTTER_CAST}.Session`, 'Start', null, null);
    const id = await node;
    const [parameters] = await call(MUTTER_CAST, stream, 'org.freedesktop.DBus.Properties', 'Get',
        new GLib.Variant('(ss)', [`${MUTTER_CAST}.Stream`, 'Parameters']), '(v)');
    const {position, size} = parameters.deepUnpack();
    const [x, y] = position.deepUnpack();
    const [width, height] = size.deepUnpack();
    record({event: 'cast', node: id, x, y, width, height});
    return [[id, {
        position: new GLib.Variant('(ii)', [x, y]),
        size: new GLib.Variant('(ii)', [width, height]),
        source_type: new GLib.Variant('u', MONITOR),
    }]];
}

async function startDesktop(session) {
    const [desktop] = await call(MUTTER_DESKTOP, '/org/gnome/Mutter/RemoteDesktop', MUTTER_DESKTOP, 'CreateSession',
        null, '(o)');
    session.desktop = desktop;
    session.started();
    session.watch(MUTTER_DESKTOP, desktop, `${MUTTER_DESKTOP}.Session`, 'Closed', () => session.close('mutter'));
    await call(MUTTER_DESKTOP, desktop, `${MUTTER_DESKTOP}.Session`, 'Start', null, null);
}

const portal = {
    get AvailableSourceTypes() {
        return MONITOR;
    },
    get AvailableCursorModes() {
        return CURSOR_MODES;
    },
    get AvailableDeviceTypes() {
        return POINTER_AND_KEYBOARD;
    },
    get version() {
        return 2;
    },
};

const screenCast = {
    ...portal,
    CreateSessionAsync([, sessionHandle], invocation) {
        new Session(sessionHandle, 'screencast');
        ok(invocation, {session_id: new GLib.Variant('s', sessionHandle)});
    },
    SelectSourcesAsync([, sessionHandle, , options], invocation) {
        const session = sessions.get(sessionHandle);
        if (!session)
            return fail(invocation, `no session ${sessionHandle}`);
        session.cursor = options.cursor_mode?.deepUnpack();
        record({event: 'select-sources', types: options.types?.deepUnpack(), cursor: session.cursor});
        ok(invocation);
    },
    StartAsync([, sessionHandle], invocation) {
        const session = sessions.get(sessionHandle);
        if (!session)
            return fail(invocation, `no session ${sessionHandle}`);
        session.start(startCast(session)).then(streams => ok(invocation, {
            streams: new GLib.Variant('a(ua{sv})', streams),
            persist_mode: new GLib.Variant('u', 0),
        }), error => fail(invocation, error));
    },
};

const remoteDesktop = {
    ...portal,
    CreateSessionAsync([, sessionHandle], invocation) {
        new Session(sessionHandle, 'remote-desktop');
        ok(invocation, {session_id: new GLib.Variant('s', sessionHandle)});
    },
    SelectDevicesAsync([, sessionHandle, , options], invocation) {
        if (!sessions.has(sessionHandle))
            return fail(invocation, `no session ${sessionHandle}`);
        record({event: 'select-devices', types: options.types?.deepUnpack()});
        ok(invocation);
    },
    StartAsync([, sessionHandle], invocation) {
        const session = sessions.get(sessionHandle);
        if (!session)
            return fail(invocation, `no session ${sessionHandle}`);
        session.start(startDesktop(session)).then(() => {
            record({event: 'remote-desktop'});
            ok(invocation, {devices: new GLib.Variant('u', POINTER_AND_KEYBOARD)});
        }, error => fail(invocation, error));
    },
    ConnectToEISAsync([sessionHandle], invocation) {
        const session = sessions.get(sessionHandle);
        if (!session?.desktop) {
            invocation.return_dbus_error('org.freedesktop.portal.Error.Failed', 'no started session');
            return;
        }
        connectToEis(session.desktop).then(fd => {
            const fds = Gio.UnixFDList.new_from_array([fd]);
            invocation.return_value_with_unix_fd_list(new GLib.Variant('(h)', [0]), fds);
            record({event: 'eis'});
        }, error => invocation.return_dbus_error('org.freedesktop.portal.Error.Failed', `${error}`));
    },
};

const exported = [[SCREEN_CAST, screenCast], [REMOTE_DESKTOP, remoteDesktop]].map(([xml, implementation]) => {
    const object = Gio.DBusExportedObject.wrapJSObject(xml, implementation);
    object.export(bus, PATH);
    return object;
});

const loop = new GLib.MainLoop(null, false);
Gio.bus_own_name_on_connection(bus, NAME, Gio.BusNameOwnerFlags.DO_NOT_QUEUE,
    () => record({event: 'ready'}), () => {
        record({event: 'lost-name'});
        loop.quit();
    });
loop.run();
exported.forEach(object => object.unexport());
