//! The phone as a second screen, over the cable: the Memrium shell offers a monitor on a socket of its own
//! (`memrium-vmon.sock`, see the compositor's `vmon.rs`) and the phone's app shows it full screen. This carries the
//! bytes between the two: the phone reaches us at its own 127.0.0.1 (`adb reverse`), proves it is the one we started
//! (a word given to the app over adb), and from then on both directions are passed on as they are.
//! Nothing of this is kept: the second screen is on only while the switch in the tray is.

use std::{
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const ACTIVITY: &str = "ua.memrium.mobile/.ScreenActivity";
/// How long the phone's app has to come back to us.
const PATIENCE: Duration = Duration::from_secs(15);

/// The shell's socket, while a shell that can do this runs.
pub fn socket() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("memrium-vmon.sock");
    p.exists().then_some(p)
}

#[derive(Default)]
struct Shared {
    /// switched off from here: whatever ends afterwards is not worth a word
    stopped: bool,
    /// both ends, to cut them
    phone: Option<TcpStream>,
    shell: Option<UnixStream>,
    /// the session ended: why
    ended: Option<&'static str>,
}

impl Shared {
    fn cut(&self) {
        if let Some(p) = &self.phone {
            let _ = p.shutdown(Shutdown::Both);
        }
        if let Some(s) = &self.shell {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

pub struct Screen {
    shared: Arc<Mutex<Shared>>,
    port: u16,
    adb: PathBuf,
}

fn word() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The phone's first line must be the word it was started with.
fn knows(phone: &mut impl Read, word: &str) -> bool {
    let mut line = vec![0u8; word.len() + 1];
    phone.read_exact(&mut line).is_ok() && line.pop() == Some(b'\n') && line == word.as_bytes()
}

fn carry(shared: &Arc<Mutex<Shared>>, listener: TcpListener, word: &str, shell: PathBuf) -> Result<(), &'static str> {
    let began = Instant::now();
    let mut phone = loop {
        if shared.lock().unwrap().stopped {
            return Ok(());
        }
        match listener.accept() {
            Ok((mut s, _)) => {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                if knows(&mut s, word) {
                    let _ = s.set_read_timeout(None);
                    break s;
                }
            }
            Err(_) if began.elapsed() < PATIENCE => thread::sleep(Duration::from_millis(100)),
            Err(_) => return Err("The phone did not answer. Is the newest Memrium app installed on it?"),
        }
    };
    let _ = phone.set_nodelay(true);
    let mut to_shell = UnixStream::connect(shell).map_err(|_| "The desktop does not answer.")?;
    let mut from_shell = to_shell.try_clone().map_err(|_| "The desktop does not answer.")?;
    let mut to_phone = phone.try_clone().map_err(|_| "The connection to the phone failed.")?;
    {
        let mut s = shared.lock().unwrap();
        s.phone = phone.try_clone().ok();
        s.shell = to_shell.try_clone().ok();
        if s.stopped {
            s.cut();
            return Ok(());
        }
    }
    let back = {
        let shared = shared.clone();
        thread::spawn(move || {
            let _ = std::io::copy(&mut from_shell, &mut to_phone);
            shared.lock().unwrap().cut();
        })
    };
    let _ = std::io::copy(&mut phone, &mut to_shell);
    let _ = to_shell.flush();
    shared.lock().unwrap().cut();
    let _ = back.join();
    Err("The phone closed the second screen.")
}

impl Screen {
    pub fn start(adb: PathBuf) -> Result<Screen, &'static str> {
        let shell = socket().ok_or("This needs the Memrium desktop.")?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|_| "No free port.")?;
        listener.set_nonblocking(true).map_err(|_| "No free port.")?;
        let port = listener.local_addr().map_err(|_| "No free port.")?.port();
        let word = word().map_err(|_| "No random numbers.")?;
        let tcp = format!("tcp:{port}");
        let reversed = Command::new(&adb).args(["reverse", &tcp, &tcp]).output().is_ok_and(|o| o.status.success());
        if !reversed {
            return Err("The phone is not reachable over the cable (USB debugging).");
        }
        let screen = Screen { shared: Arc::default(), port, adb };
        let port = port.to_string();
        // (am ends well even when it starts nothing: its words tell)
        let started = Command::new(&screen.adb)
            .args(["shell", "am", "start", "-n", ACTIVITY, "--ei", "port", &port, "--es", "word", &word])
            .output()
            .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stderr).contains("Error") && !String::from_utf8_lossy(&o.stdout).contains("Error:"));
        if !started {
            return Err("The phone's app has no second screen yet: install the newest Memrium app.");
        }
        let shared = screen.shared.clone();
        thread::spawn(move || {
            if let Err(why) = carry(&shared, listener, &word, shell) {
                shared.lock().unwrap().ended = Some(why);
            }
        });
        Ok(screen)
    }

    /// Err: it ended by itself, and why.
    pub fn check(&self) -> Result<(), &'static str> {
        match self.shared.lock().unwrap().ended {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        {
            let mut s = self.shared.lock().unwrap();
            s.stopped = true;
            s.cut();
        }
        let _ = Command::new(&self.adb).args(["reverse", "--remove", &format!("tcp:{}", self.port)]).output();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_phone_that_was_started_gets_in() {
        assert!(knows(&mut &b"abc\nrest"[..], "abc"));
        assert!(!knows(&mut &b"abd\n"[..], "abc"));
        assert!(!knows(&mut &b"abcd"[..], "abc"));
        assert!(!knows(&mut &b"ab"[..], "abc"));
    }

    /// With a shell offering the monitor and `MEMRIUM_ADB` standing in for adb (it plays the phone):
    /// `cargo test -p memrium-link -- --ignored live_screen`
    #[test]
    #[ignore]
    fn live_screen() {
        let screen = Screen::start(std::env::var_os("MEMRIUM_ADB").expect("a stand-in for adb").into()).unwrap();
        thread::sleep(Duration::from_secs(6));
        println!("{:?}", screen.check());
    }
}
