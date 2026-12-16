use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::{fs, time::Duration};

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exclusivity {
    Exclusive,
    Shared,
    Unconfirmed,
}

#[derive(Debug)]
struct Account {
    name: Vec<u8>,
    uid: u32,
    gid: u32,
}

#[derive(Debug)]
struct Group {
    name: Vec<u8>,
    gid: u32,
    members: Vec<Vec<u8>>,
}

const REGULAR_MAX: u32 = 60000;

const REPLY_LIMIT: u64 = 1 << 20;

const GREETERS: &str = "org.gnome.DisplayManager";

const DROPINS: [&str; 5] =
    ["/etc/userdb", "/run/userdb", "/run/host/userdb", "/usr/local/lib/userdb", "/usr/lib/userdb"];

const PROVIDERS: [&str; 6] = [
    "io.systemd.DropIn",
    "io.systemd.DynamicUser",
    "io.systemd.Machine",
    "io.systemd.Multiplexer",
    "io.systemd.NameServiceSwitch",
    "org.gnome.DisplayManager",
];

pub(super) fn exclusivity(uid: u32, gid: u32) -> Exclusivity {
    let Some(registered) = fs::read_to_string("/etc/nsswitch.conf").ok().and_then(|conf| listable(&conf, gid, userdb))
    else {
        return Exclusivity::Unconfirmed;
    };
    let Some((users, groups)) = database::snapshot(gid) else { return Exclusivity::Unconfirmed };
    match classify(uid, gid, &users, &groups) {
        Exclusivity::Exclusive if registered.iter().any(|name| name == GREETERS) => {
            greeters(uid, gid, &users, &groups, |group| ask(GREETERS, group))
        }
        verdict => verdict,
    }
}

fn listable(conf: &str, gid: u32, userdb: impl FnOnce() -> Option<Vec<String>>) -> Option<Vec<String>> {
    let services = services(conf)?;
    if services.iter().all(|service| *service == "files") {
        return Some(Vec::new());
    }
    (gid <= REGULAR_MAX)
        .then(userdb)
        .flatten()
        .filter(|names| names.iter().all(|name| PROVIDERS.contains(&name.as_str())))
}

fn userdb() -> Option<Vec<String>> {
    let mut names = entries("/run/systemd/userdb", |entry| entry.file_name().into_string().ok())?;
    for dir in DROPINS {
        names.extend(entries(dir, |entry| entry.path().into_os_string().into_string().ok())?);
    }
    Some(names)
}

fn entries(dir: &str, name: impl Fn(fs::DirEntry) -> Option<String>) -> Option<Vec<String>> {
    match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
        Ok(entries) => entries.map(|entry| name(entry.ok()?)).collect(),
    }
}

fn services(conf: &str) -> Option<Vec<&str>> {
    let mut seen = [false; 2];
    let mut services = Vec::new();
    for line in conf.lines().map(str::trim_start).filter(|line| !line.starts_with('#')) {
        let Some((database, sources)) = line.split_once(':') else { continue };
        let database = database.trim();
        let required = ["passwd", "group"].iter().position(|name| database.eq_ignore_ascii_case(name));
        if required.is_none() && !database.eq_ignore_ascii_case("initgroups") {
            continue;
        }
        services.extend(listed(sources)?);
        if let Some(index) = required {
            seen[index] = true;
        }
    }
    (seen == [true; 2]).then_some(services)
}

fn listed(sources: &str) -> Option<Vec<&str>> {
    let mut rest = sources.trim_start();
    let mut services = Vec::new();
    while !rest.is_empty() {
        if let Some(action) = rest.strip_prefix('[') {
            let (criteria, after) = action.split_once(']')?;
            if !criteria.split_whitespace().collect::<String>().eq_ignore_ascii_case("SUCCESS=merge") {
                return None;
            }
            rest = after;
        } else {
            let end = rest.find(|c: char| c.is_whitespace() || c == '[').unwrap_or(rest.len());
            let service = &rest[..end];
            if !matches!(service, "files" | "systemd") {
                return None;
            }
            services.push(service);
            rest = &rest[end..];
        }
        rest = rest.trim_start();
    }
    (!services.is_empty()).then_some(services)
}

fn classify(uid: u32, gid: u32, users: &[Account], groups: &[Group]) -> Exclusivity {
    let Some(user) = users.iter().find(|user| user.uid == uid) else { return Exclusivity::Unconfirmed };
    if user.gid != gid {
        return Exclusivity::Shared;
    }
    let mut entries = groups.iter().filter(|group| group.gid == gid).peekable();
    if entries.peek().is_none() {
        return Exclusivity::Unconfirmed;
    }
    let members: Vec<&[u8]> = entries.flat_map(|group| group.members.iter().map(Vec::as_slice)).collect();
    if users.iter().any(|other| other.uid != uid && (other.gid == gid || members.contains(&other.name.as_slice()))) {
        return Exclusivity::Shared;
    }
    if members.iter().any(|member| !users.iter().any(|user| user.name == *member)) {
        return Exclusivity::Unconfirmed;
    }
    Exclusivity::Exclusive
}

fn greeters(
    uid: u32,
    gid: u32,
    users: &[Account],
    groups: &[Group],
    mut members: impl FnMut(&str) -> Option<Vec<String>>,
) -> Exclusivity {
    let own: Vec<&[u8]> = users.iter().filter(|user| user.uid == uid).map(|user| user.name.as_slice()).collect();
    let mut names: Vec<&[u8]> =
        groups.iter().filter(|group| group.gid == gid).map(|group| group.name.as_slice()).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let Some(found) = std::str::from_utf8(name).ok().and_then(&mut members) else {
            return Exclusivity::Unconfirmed;
        };
        if found.iter().any(|member| !own.contains(&member.as_bytes())) {
            return Exclusivity::Shared;
        }
    }
    Exclusivity::Exclusive
}

fn ask(service: &str, group: &str) -> Option<Vec<String>> {
    let stream = connect(&format!("/run/systemd/userdb/{service}"))?;
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    members(stream, service, group)
}

#[cfg(target_os = "linux")]
fn connect(path: &str) -> Option<UnixStream> {
    use std::os::fd::{FromRawFd, OwnedFd};

    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if path.len() >= address.sun_path.len() {
        return None;
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(path.bytes()) {
        *slot = libc::c_char::from_ne_bytes([byte]);
    }
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return None;
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let size = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    if unsafe { libc::connect(fd, (&raw const address).cast(), size) } != 0 {
        return None;
    }
    let stream = UnixStream::from(socket);
    stream.set_nonblocking(false).ok()?;
    Some(stream)
}

#[cfg(not(target_os = "linux"))]
fn connect(_path: &str) -> Option<UnixStream> {
    None
}

fn members(mut stream: impl Read + Write, service: &str, group: &str) -> Option<Vec<String>> {
    let call = json!({
        "method": "io.systemd.UserDatabase.GetMemberships",
        "parameters": { "groupName": group, "service": service },
        "more": true,
    });
    let mut request = serde_json::to_vec(&call).ok()?;
    request.push(0);
    stream.write_all(&request).ok()?;
    let mut replies = BufReader::new(stream.take(REPLY_LIMIT));
    let mut names = Vec::new();
    loop {
        let mut message = Vec::new();
        replies.read_until(0, &mut message).ok()?;
        message.pop().filter(|end| *end == 0)?;
        let reply: Value = serde_json::from_slice(&message).ok()?;
        match reply.get("error") {
            Some(error) if names.is_empty() && error == "io.systemd.UserDatabase.NoRecordFound" => return Some(names),
            Some(_) => return None,
            None => names.push(reply.get("parameters")?.get("userName")?.as_str()?.to_owned()),
        }
        if reply.get("continues") != Some(&Value::Bool(true)) {
            return Some(names);
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod database {
    use std::ffi::{CStr, c_char, c_int};
    use std::mem::MaybeUninit;

    use super::{Account, Group};

    const LIMIT: usize = 1 << 20;

    pub(super) fn snapshot(gid: u32) -> Option<(Vec<Account>, Vec<Group>)> {
        let mut users = Vec::new();
        enumerate(libc::setpwent, libc::getpwent_r, libc::endpwent, |entry: &libc::passwd| {
            users.push(Account {
                name: unsafe { CStr::from_ptr(entry.pw_name) }.to_bytes().to_vec(),
                uid: entry.pw_uid,
                gid: entry.pw_gid,
            });
        })?;
        let mut groups = Vec::new();
        enumerate(libc::setgrent, libc::getgrent_r, libc::endgrent, |entry: &libc::group| {
            if entry.gr_gid != gid {
                return;
            }
            let mut members = Vec::new();
            let mut cursor = entry.gr_mem;
            while !cursor.is_null() && !unsafe { *cursor }.is_null() {
                members.push(unsafe { CStr::from_ptr(*cursor) }.to_bytes().to_vec());
                cursor = unsafe { cursor.add(1) };
            }
            let name = unsafe { CStr::from_ptr(entry.gr_name) }.to_bytes().to_vec();
            groups.push(Group { name, gid, members });
        })?;
        Some((users, groups))
    }

    fn enumerate<T>(
        open: unsafe extern "C" fn(),
        next: unsafe extern "C" fn(*mut T, *mut c_char, usize, *mut *mut T) -> c_int,
        close: unsafe extern "C" fn(),
        mut visit: impl FnMut(&T),
    ) -> Option<()> {
        struct Close(unsafe extern "C" fn());
        impl Drop for Close {
            fn drop(&mut self) {
                unsafe { (self.0)() }
            }
        }
        unsafe { open() };
        let _close = Close(close);
        let mut buffer = vec![0 as c_char; 16 * 1024];
        loop {
            let mut entry = MaybeUninit::<T>::uninit();
            let mut result = std::ptr::null_mut();
            match unsafe { next(entry.as_mut_ptr(), buffer.as_mut_ptr(), buffer.len(), &mut result) } {
                0 if !result.is_null() => visit(unsafe { &*result }),
                0 | libc::ENOENT => return Some(()),
                libc::ERANGE if buffer.len() < LIMIT => buffer.resize(buffer.len() * 2, 0),
                _ => return None,
            }
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod database {
    use super::{Account, Group};

    pub(super) fn snapshot(_gid: u32) -> Option<(Vec<Account>, Vec<Group>)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(name: &str, uid: u32, gid: u32) -> Account {
        Account { name: name.into(), uid, gid }
    }

    fn group(gid: u32, members: &[&str]) -> Group {
        Group {
            name: format!("group{gid}").into_bytes(),
            gid,
            members: members.iter().map(|name| name.as_bytes().to_vec()).collect(),
        }
    }

    struct Wire {
        request: Vec<u8>,
        replies: io::Cursor<Vec<u8>>,
    }

    impl Read for Wire {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.replies.read(buffer)
        }
    }

    impl Write for Wire {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.request.write(buffer)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn reply(replies: &str) -> (Option<Vec<String>>, Vec<u8>) {
        let mut wire = Wire { request: Vec::new(), replies: io::Cursor::new(replies.as_bytes().to_vec()) };
        let names = members(&mut wire, GREETERS, "alice");
        (names, wire.request)
    }

    #[test]
    fn only_enumerable_account_sources_can_confirm_a_private_group() {
        let enumerable = |conf| listable(conf, 1000, || Some(Vec::new())).is_some();
        for conf in [
            "passwd:         files systemd\ngroup:          files systemd\nshadow: files sss\n",
            "passwd: files systemd\ngroup: files [SUCCESS=merge] systemd\n",
            "# passwd: sss\n  passwd:files\ngroup: files [ success = MERGE ] systemd\ninitgroups: files\n",
        ] {
            assert!(enumerable(conf), "{conf}");
        }
        for conf in [
            "passwd: files systemd sss\ngroup: files systemd sss\n",
            "passwd: files\ngroup: files ldap\n",
            "passwd: files\ngroup: files\ninitgroups: files winbind\n",
            "passwd: compat\ngroup: compat\n",
            "passwd: files [NOTFOUND=return] systemd\ngroup: files\n",
            "passwd: files # sss\ngroup: files\n",
            "passwd: files\ngroup: files [SUCCESS=merge\n",
            "passwd: files\ngroup:\n",
            "passwd: files\n",
            "passwd: files\ngroup: files\nGROUP: sss\n",
            "",
        ] {
            assert!(!enumerable(conf), "{conf}");
        }
    }

    #[test]
    fn systemd_sources_confirm_only_regular_group_ids() {
        let systemd = "passwd: files systemd\ngroup: files [SUCCESS=merge] systemd\n";
        let files = "passwd: files\ngroup: files\n";
        let stock = || Some(vec!["io.systemd.DynamicUser".to_string(), "org.gnome.DisplayManager".to_string()]);
        for gid in [0, 1000, 60000] {
            assert_eq!(listable(systemd, gid, stock), stock(), "{gid}");
            assert_eq!(listable(systemd, gid, || Some(Vec::new())), Some(Vec::new()), "{gid}");
        }
        for gid in [60001, 60513, 61184, 65519, 524288] {
            assert_eq!(listable(systemd, gid, stock), None, "{gid}");
            assert_eq!(listable(files, gid, || None), Some(Vec::new()), "{gid}");
        }
    }

    #[test]
    fn homed_drop_ins_and_unknown_userdb_services_leave_systemd_sources_unconfirmed() {
        let systemd = "passwd: files systemd\ngroup: files systemd\n";
        for extra in
            ["com.example.Directory", "io.systemd.Home", "/etc/userdb/bob.user", "/usr/lib/userdb/bob:alice.membership"]
        {
            let names = || Some(vec!["io.systemd.DynamicUser".to_string(), extra.to_string()]);
            assert_eq!(listable(systemd, 1000, names), None, "{extra}");
            assert_eq!(listable("passwd: files\ngroup: files\n", 1000, names), Some(Vec::new()), "{extra}");
        }
        assert_eq!(listable(systemd, 1000, || None), None);
    }

    #[test]
    fn greeter_accounts_in_the_group_make_it_shared() {
        let users = [user("alice", 1000, 1000), user("alice2", 1000, 1000)];
        let mut alice = group(1000, &[]);
        alice.name = b"alice".to_vec();
        let groups = [alice, group(1000, &[]), group(1000, &[])];
        let mut asked = Vec::new();
        let verdict = greeters(1000, 1000, &users, &groups, |name| {
            asked.push(name.to_string());
            Some(Vec::new())
        });
        assert_eq!((verdict, asked), (Exclusivity::Exclusive, vec!["alice".to_string(), "group1000".to_string()]));
        let own = || Some(vec!["alice".to_string(), "alice2".to_string()]);
        assert_eq!(greeters(1000, 1000, &users, &groups, |_| own()), Exclusivity::Exclusive);
        let greeter = || Some(vec!["alice".to_string(), "gdm-greeter".to_string()]);
        assert_eq!(greeters(1000, 1000, &users, &groups, |_| greeter()), Exclusivity::Shared);
        assert_eq!(greeters(1000, 1000, &users, &groups, |_| None), Exclusivity::Unconfirmed);
        let mut unnamed = group(1000, &[]);
        unnamed.name = vec![0xff];
        assert_eq!(greeters(1000, 1000, &users, &[unnamed], |_| Some(Vec::new())), Exclusivity::Unconfirmed);
    }

    #[test]
    fn only_a_complete_userdb_answer_lists_the_members() {
        let (names, request) = reply("{\"error\":\"io.systemd.UserDatabase.NoRecordFound\"}\0");
        assert_eq!(names, Some(Vec::new()));
        assert_eq!(request.last(), Some(&0));
        let call: Value = serde_json::from_slice(&request[..request.len() - 1]).unwrap();
        assert_eq!(
            call,
            json!({
                "method": "io.systemd.UserDatabase.GetMemberships",
                "parameters": { "groupName": "alice", "service": GREETERS },
                "more": true,
            })
        );
        let two = "{\"parameters\":{\"userName\":\"gdm-greeter\",\"groupName\":\"alice\"},\"continues\":true}\0\
                   {\"parameters\":{\"userName\":\"gdm-greeter-2\",\"groupName\":\"alice\"}}\0";
        assert_eq!(reply(two).0, Some(vec!["gdm-greeter".to_string(), "gdm-greeter-2".to_string()]));
        let oversized = format!("{{\"parameters\":{{\"userName\":\"{}\"}}}}\0", "a".repeat(1 << 20));
        for broken in [
            "{\"error\":\"io.systemd.UserDatabase.BadService\"}\0",
            "{\"error\":\"io.systemd.UserDatabase.NoRecordFound\"}",
            "{\"parameters\":{\"userName\":\"gdm-greeter\"},\"continues\":true}\0",
            "{\"parameters\":{\"userName\":\"gdm-greeter\"},\"continues\":true}\0{\"error\":\"io.systemd.UserDatabase.NoRecordFound\"}\0",
            "{\"parameters\":{}}\0",
            "not json\0",
            "",
            &oversized,
        ] {
            assert_eq!(reply(broken).0, None, "{broken:.80}");
        }
    }

    #[test]
    fn a_private_group_belongs_to_the_user_alone() {
        let users = [user("root", 0, 0), user("alice", 1000, 1000), user("bob", 1001, 1001)];
        assert_eq!(classify(1000, 1000, &users, &[group(0, &["alice"]), group(1000, &[])]), Exclusivity::Exclusive);
        assert_eq!(classify(1000, 1000, &users, &[group(1000, &["alice"])]), Exclusivity::Exclusive);
        let alias = [user("alice", 1000, 1000), user("alice2", 1000, 1000)];
        assert_eq!(classify(1000, 1000, &alias, &[group(1000, &["alice2"])]), Exclusivity::Exclusive);
    }

    #[test]
    fn a_group_anyone_else_can_hold_is_shared() {
        let users = [user("alice", 1000, 1000), user("bob", 1001, 1000), user("carol", 1002, 1002)];
        assert_eq!(classify(1000, 1000, &users, &[group(1000, &[])]), Exclusivity::Shared);
        let users = [user("alice", 1000, 1000), user("carol", 1002, 1002)];
        assert_eq!(classify(1000, 1000, &users, &[group(1000, &["carol"])]), Exclusivity::Shared);
        assert_eq!(classify(1000, 1000, &users, &[group(1000, &[]), group(1000, &["carol"])]), Exclusivity::Shared);
        assert_eq!(classify(1000, 1002, &users, &[group(1002, &[])]), Exclusivity::Shared);
        let renamed = [user("alice", 1000, 1000), user("alice", 1003, 1003)];
        assert_eq!(classify(1000, 1000, &renamed, &[group(1000, &["alice"])]), Exclusivity::Shared);
    }

    #[test]
    fn missing_accounts_leave_the_group_unconfirmed() {
        let users = [user("alice", 1000, 1000)];
        assert_eq!(classify(1001, 1000, &users, &[group(1000, &[])]), Exclusivity::Unconfirmed);
        assert_eq!(classify(1000, 1000, &users, &[group(1001, &[])]), Exclusivity::Unconfirmed);
        assert_eq!(classify(1000, 1000, &users, &[group(1000, &["ghost"])]), Exclusivity::Unconfirmed);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_userdb_service_that_stops_accepting_fails_closed_at_once() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service");
        let listener = UnixListener::bind(&path).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let path = path.to_str().unwrap();
        let _queued = connect(path).expect("the first connection fits the backlog");
        let (sender, receiver) = std::sync::mpsc::channel();
        let owned = path.to_string();
        std::thread::spawn(move || sender.send(connect(&owned).is_none()));
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn system_lookup_never_confirms_a_group_the_user_does_not_own() {
        let uid = unsafe { libc::geteuid() };
        assert_ne!(exclusivity(uid, u32::MAX - 1), Exclusivity::Exclusive);
    }
}
