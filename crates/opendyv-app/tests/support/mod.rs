use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// A compositor that advertises `globals`, answers registry and sync requests, and records the
/// interface of every global a client binds.
pub struct FakeCompositor {
    binds: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl FakeCompositor {
    pub fn start(socket: &Path, globals: &'static [&'static str]) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let binds = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (recorded, stopped) = (Arc::clone(&binds), Arc::clone(&stop));
        let accepting = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let recorded = Arc::clone(&recorded);
                        thread::spawn(move || Self::serve(stream, globals, &recorded));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self { binds, stop, accepting: Some(accepting) }
    }

    fn serve(mut stream: UnixStream, globals: &[&str], binds: &Mutex<Vec<String>>) {
        let word = |bytes: &[u8], at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let message = |object: u32, opcode: u32, args: &[u8]| {
            let mut bytes = object.to_ne_bytes().to_vec();
            bytes.extend_from_slice(&(((8 + args.len()) as u32) << 16 | opcode).to_ne_bytes());
            bytes.extend_from_slice(args);
            bytes
        };
        let mut registries = Vec::new();
        let mut header = [0; 8];
        while stream.read_exact(&mut header).is_ok() {
            let (object, opcode) = (word(&header, 0), word(&header, 4) & 0xffff);
            let mut body = vec![0; (word(&header, 4) >> 16) as usize - 8];
            if stream.read_exact(&mut body).is_err() {
                return;
            }
            let replies = match (object, opcode) {
                (1, 1) => {
                    registries.push(word(&body, 0));
                    let announce = |(name, interface): (u32, &&str)| {
                        let mut args = name.to_ne_bytes().to_vec();
                        args.extend_from_slice(&(interface.len() as u32 + 1).to_ne_bytes());
                        args.extend_from_slice(interface.as_bytes());
                        args.resize(args.len() + (interface.len() + 1).div_ceil(4) * 4 - interface.len(), 0);
                        args.extend_from_slice(&1u32.to_ne_bytes());
                        message(word(&body, 0), 0, &args)
                    };
                    (1..).zip(globals).flat_map(announce).collect()
                }
                (1, 0) => [message(word(&body, 0), 0, &0u32.to_ne_bytes()), message(1, 1, &body[..4])].concat(),
                (registry, 0) if registries.contains(&registry) => {
                    let length = word(&body, 4) as usize;
                    binds.lock().unwrap().push(String::from_utf8_lossy(&body[8..8 + length - 1]).into_owned());
                    Vec::new()
                }
                _ => Vec::new(),
            };
            if stream.write_all(&replies).is_err() {
                return;
            }
        }
    }

    pub fn binds(&self) -> Vec<String> {
        self.binds.lock().unwrap().clone()
    }
}

impl Drop for FakeCompositor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
    }
}
