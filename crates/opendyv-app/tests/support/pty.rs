use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

fn cloexec(fd: &OwnedFd) {
    assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
}

pub fn open() -> (File, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    let opened = unsafe {
        libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    cloexec(&master);
    cloexec(&slave);
    (File::from(master), slave)
}
