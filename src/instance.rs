//! Single instance. The first Ferrule process in a session owns a named mutex and listens on
//! a named pipe; later launches send their command line (and working directory) through the
//! pipe, let the first process take the foreground, and exit.
//!
//! `--standalone` skips all of this (a separate process with no tray or hotkey), which is
//! handy for running a debug build next to an installed one.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A forwarded launch: the arguments after the program name, and where it was started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

impl Request {
    pub fn current() -> Self {
        Self { args: std::env::args().skip(1).collect(), cwd: std::env::current_dir().ok() }
    }

    pub fn has_flag(&self, flag: &str) -> bool {
        self.args.iter().any(|a| a.eq_ignore_ascii_case(flag))
    }

    /// The first argument that isn't a `--flag`.
    pub fn target(&self) -> Option<&str> {
        self.args.iter().map(String::as_str).find(|a| !a.starts_with("--"))
    }
}

/// Largest forwarded message accepted (a command line is far smaller).
const MAX_REQUEST: u64 = 64 * 1024;

pub enum Claim {
    /// This process is the first one; it should listen for forwarded launches.
    Primary(Listener),
    /// Another Ferrule is running.
    Secondary,
}

/// Mutex and pipe names: per user, and separated by `FERRULE_CONFIG_DIR` so a test
/// configuration never talks to the everyday instance.
fn names() -> (String, String) {
    use std::hash::{Hash, Hasher};
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let mut suffix = String::new();
    if let Some(dir) = std::env::var_os("FERRULE_CONFIG_DIR") {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        dir.to_string_lossy().to_lowercase().hash(&mut h);
        suffix = format!("-{:x}", h.finish());
    }
    (format!(r"Local\Ferrule-{user}{suffix}"), format!(r"\\.\pipe\Ferrule-{user}{suffix}"))
}

pub fn decode(bytes: &[u8]) -> Option<Request> {
    serde_json::from_slice(bytes).ok()
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::io::{Read, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};

    use windows::Win32::Foundation::*;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND};
    use windows::Win32::System::Pipes::*;
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    use windows::core::PCWSTR;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct Listener {
        pipe: String,
    }

    pub fn claim() -> Claim {
        let (mutex, pipe) = names();
        claim_named(&mutex, pipe)
    }

    pub(super) fn claim_named(mutex: &str, pipe: String) -> Claim {
        let name = wide(mutex);
        unsafe {
            match CreateMutexW(None, false, PCWSTR(name.as_ptr())) {
                // Kept open (leaked) for the life of the process.
                Ok(_) if GetLastError() == ERROR_ALREADY_EXISTS => Claim::Secondary,
                Ok(_) => Claim::Primary(Listener { pipe }),
                // Can't tell; run on our own rather than not at all.
                Err(_) => Claim::Primary(Listener { pipe }),
            }
        }
    }

    impl Listener {
        /// Accepts forwarded launches on a background thread for the life of the process.
        pub fn start(self, on_request: impl Fn(Request) + Send + 'static) {
            std::thread::Builder::new()
                .name("ferrule-instance".into())
                .spawn(move || {
                    let name = wide(&self.pipe);
                    let mut first = true;
                    let mut failures = 0;
                    loop {
                        let mut mode = PIPE_ACCESS_INBOUND;
                        if first {
                            // Refuses to start if someone else already created our pipe.
                            mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
                        }
                        let h = unsafe {
                            CreateNamedPipeW(
                                PCWSTR(name.as_ptr()),
                                mode,
                                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                                PIPE_UNLIMITED_INSTANCES,
                                0,
                                MAX_REQUEST as u32,
                                0,
                                None,
                            )
                        };
                        if h.is_invalid() {
                            failures += 1;
                            if failures > 5 {
                                eprintln!("ferrule: couldn't listen for other launches");
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            continue;
                        }
                        first = false;
                        failures = 0;
                        let connected = unsafe { ConnectNamedPipe(h, None) }.is_ok()
                            || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                        // The File closes the handle.
                        let file = unsafe { std::fs::File::from_raw_handle(h.0) };
                        if !connected {
                            continue;
                        }
                        let mut buf = Vec::new();
                        if file.take(MAX_REQUEST).read_to_end(&mut buf).is_ok() {
                            if let Some(req) = decode(&buf) {
                                on_request(req);
                            }
                        }
                    }
                })
                .expect("spawn instance listener");
        }
    }

    /// Sends `req` to the running instance. False if it couldn't be reached (then this
    /// process should just run by itself).
    pub fn forward(req: &Request) -> bool {
        forward_to(&names().1, req)
    }

    pub(super) fn forward_to(pipe: &str, req: &Request) -> bool {
        let Ok(json) = serde_json::to_vec(req) else { return false };
        // The first instance may still be starting up: retry for a few seconds.
        for _ in 0..50 {
            match std::fs::OpenOptions::new().write(true).open(pipe) {
                Ok(mut file) => {
                    let mut pid = 0u32;
                    unsafe {
                        if GetNamedPipeServerProcessId(HANDLE(file.as_raw_handle()), &mut pid).is_ok() {
                            // We were launched by the user, so we may hand the foreground on.
                            let _ = AllowSetForegroundWindow(pid);
                        }
                    }
                    return file.write_all(&json).is_ok();
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
        false
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub struct Listener;
    pub fn claim() -> Claim {
        Claim::Primary(Listener)
    }
    impl Listener {
        pub fn start(self, _: impl Fn(Request) + Send + 'static) {}
    }
    pub fn forward(_: &Request) -> bool {
        false
    }
}

pub use imp::*;

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_and_find_the_target() {
        let r = Request { args: vec!["--search".into(), r"D:\x y".into()], cwd: Some(PathBuf::from(r"C:\w")) };
        let back = decode(&serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        assert!(back.has_flag("--SEARCH"));
        assert_eq!(back.target(), Some(r"D:\x y"));
        assert!(decode(b"not json").is_none());
    }

    #[test]
    fn forwarded_launch_reaches_the_listener() {
        // Private names so the test never talks to a real Ferrule.
        let id = std::process::id();
        let (mutex, pipe) = (format!(r"Local\FerruleTest-{id}"), format!(r"\\.\pipe\FerruleTest-{id}"));
        let Claim::Primary(listener) = claim_named(&mutex, pipe.clone()) else { panic!("test instance already running") };
        assert!(matches!(claim_named(&mutex, pipe.clone()), Claim::Secondary), "same mutex name");
        let (tx, rx) = std::sync::mpsc::channel();
        listener.start(move |r| {
            let _ = tx.send(r);
        });
        let req = Request { args: vec!["C:\\".into()], cwd: None };
        assert!(forward_to(&pipe, &req));
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), req);
    }
}
