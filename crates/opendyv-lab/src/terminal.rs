use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, Ordering};

use anyhow::{Context as _, Result};
use opendyv_lab::record::Event;

static INTERRUPT: u8 = 0x03;

static KEYBOARD: AtomicI32 = AtomicI32::new(-1);

pub struct Terminal {
    master: File,
    ctrl: bool,
}

impl Terminal {
    pub fn spawn(command: &[OsString], exited: impl FnOnce(i32) + Send + 'static) -> Result<Self> {
        let (program, args) = command.split_first().context("--terminal needs a command after --")?;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty fills both descriptors on success, and null arguments select the defaults.
        if unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null(), null()) } != 0 {
            return Err(io::Error::last_os_error()).context("cannot open a pseudo-terminal");
        }
        // SAFETY: openpty returned two descriptors that nothing else owns.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: fcntl sets a flag on a descriptor this function owns.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error()).context("cannot mark the pseudo-terminal close-on-exec");
            }
        }
        let mut launch = Command::new(program);
        launch.args(args).stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
        // SAFETY: the hook runs between fork and exec and calls only async-signal-safe functions.
        unsafe {
            launch.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = launch.spawn().with_context(|| format!("cannot start {}", program.display()))?;
        drop(launch);
        type_ctrl_c_on_sigusr1(&master)?;
        let mut stdout = io::stdout();
        writeln!(stdout, "terminal child {}", child.id())?;
        stdout.flush()?;
        let mut output = master.try_clone()?;
        std::thread::Builder::new().name("lab-terminal".into()).spawn(move || {
            let mut buffer = [0; 4096];
            loop {
                match output.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if stdout.write_all(&buffer[..read]).and_then(|()| stdout.flush()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let status = child.wait().ok();
            exited(
                status
                    .and_then(|status| status.code().or_else(|| status.signal().map(|signal| 128 + signal)))
                    .unwrap_or(1),
            );
        })?;
        Ok(Self { master, ctrl: false })
    }

    pub fn handle(&mut self, event: &Event) -> Result<()> {
        let typed = match event {
            Event::Modifiers(modifiers) => {
                self.ctrl = modifiers.ctrl;
                return Ok(());
            }
            Event::Key { key, text, pressed: true, .. } => keystroke(key, text.as_deref(), self.ctrl),
            _ => None,
        };
        let Some(bytes) = typed else { return Ok(()) };
        match self.master.write_all(&bytes) {
            Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(()),
            written => written.context("cannot type into the pseudo-terminal"),
        }
    }
}

/// Lets the runner stand in for the local keyboard: SIGUSR1 types Ctrl+C into the terminal the
/// way a terminal emulator does, without a display server key event.
fn type_ctrl_c_on_sigusr1(master: &File) -> Result<()> {
    KEYBOARD.store(master.as_raw_fd(), Ordering::SeqCst);
    // SAFETY: the action is zeroed, then given a handler that only calls write(2), which is
    // async-signal-safe, on a descriptor the terminal keeps open for the life of the process.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = type_ctrl_c as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGUSR1, &action, null_mut()) != 0 {
            return Err(io::Error::last_os_error()).context("cannot take SIGUSR1 as a local Ctrl+C");
        }
    }
    Ok(())
}

extern "C" fn type_ctrl_c(_: libc::c_int) {
    let fd = KEYBOARD.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe and reads one byte from a static.
        unsafe { libc::write(fd, (&raw const INTERRUPT).cast(), 1) };
    }
}

fn keystroke(key: &str, text: Option<&str>, ctrl: bool) -> Option<Vec<u8>> {
    match (key.as_bytes(), key) {
        ([letter], _) if ctrl && letter.is_ascii_alphabetic() => Some(vec![letter.to_ascii_lowercase() & 0x1f]),
        _ if ctrl => None,
        (_, "Enter") => Some(b"\r".to_vec()),
        (_, "Backspace") => Some(vec![0x7f]),
        _ => text.filter(|text| !text.chars().any(char::is_control)).map(|text| text.as_bytes().to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_letters_become_control_characters_like_a_terminal_emulator() {
        assert_eq!(keystroke("c", Some("\u{3}"), true), Some(vec![0x03]));
        assert_eq!(keystroke("C", Some("C"), true), Some(vec![0x03]));
        assert_eq!(keystroke("d", None, true), Some(vec![0x04]));
        assert_eq!(keystroke("Enter", Some("\r"), true), None);
        assert_eq!(keystroke("c", Some("c"), false), Some(b"c".to_vec()));
        assert_eq!(keystroke("Enter", Some("\r"), false), Some(b"\r".to_vec()));
        assert_eq!(keystroke("Backspace", None, false), Some(vec![0x7f]));
        assert_eq!(keystroke("Control", None, false), None);
    }
}
