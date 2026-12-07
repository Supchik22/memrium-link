//! This computer's mouse and keyboard on the phone, without showing its screen. The server of `scrcpy` runs on the phone
//! (over adb, no root, no video) and makes a virtual HID mouse and keyboard there; the shell sends what is done with
//! the real ones over a socket in the runtime directory while the pointer is "on the phone".
//!
//! The socket's name says on which side of the screen the phone lies (`memrium-phone-right.sock` or `-left`), and it
//! is there only while the switch is on and the phone answers. The devices exist only while a client is connected (a
//! hardware keyboard that stayed would keep the phone's own one hidden).
//!
//! The client's lines: `m dx dy` motion, `b code 0|1` a mouse button, `w down right` scroll in notches, `k code 0|1`
//! a key (both codes as in `linux/input-event-codes.h`). The first line it gets is `ok <width of the phone's screen>`.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const JAR: &str = "/data/local/tmp/memrium-hands.jar";
const MOUSE: u16 = 1;
const KEYBOARD: u16 = 2;

/// Five buttons, X, Y, wheel, horizontal wheel: five bytes a report.
const MOUSE_DESC: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06,
    0x05, 0x0C, 0x0A, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xC0, 0xC0,
];

/// The boot keyboard: modifiers, a spare byte, six keys.
const KEYBOARD_DESC: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xC0,
];

/// The HID usage of a key given by its evdev code; modifiers are 0xE0..=0xE7.
fn usage(code: u32) -> Option<u8> {
    // evdev 1..=88 in order, 0 where there is none
    const LOW: [u8; 89] = [
        0, 0x29, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2E, 0x2A, 0x2B, 0x14, 0x1A, 0x08, 0x15, 0x17, 0x1C, 0x18, 0x0C, 0x12, 0x13, 0x2F, 0x30, 0x28, 0xE0, 0x04, 0x16, 0x07, 0x09, 0x0A, 0x0B, 0x0D, 0x0E, 0x0F, 0x33, 0x34, 0x35, 0xE1, 0x31, 0x1D, 0x1B, 0x06, 0x19, 0x05, 0x11, 0x10, 0x36,
        0x37, 0x38, 0xE5, 0x55, 0xE2, 0x2C, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x53, 0x47, 0x5F, 0x60, 0x61, 0x56, 0x5C, 0x5D, 0x5E, 0x57, 0x59, 0x5A, 0x5B, 0x62, 0x63, 0, 0, 0x64, 0x44, 0x45,
    ];
    let u = match code {
        0..=88 => LOW[code as usize],
        96 => 0x58,
        97 => 0xE4,
        98 => 0x54,
        99 => 0x46,
        100 => 0xE6,
        102 => 0x4A,
        103 => 0x52,
        104 => 0x4B,
        105 => 0x50,
        106 => 0x4F,
        107 => 0x4D,
        108 => 0x51,
        109 => 0x4E,
        110 => 0x49,
        111 => 0x4C,
        119 => 0x48,
        125 => 0xE3,
        126 => 0xE7,
        127 => 0x65,
        _ => 0,
    };
    (u != 0).then_some(u)
}

/// What the virtual devices hold down, and the reports that say so.
#[derive(Default)]
struct Devices {
    buttons: u8,
    modifiers: u8,
    keys: Vec<u8>,
}

fn create(id: u16, name: &str, desc: &[u8]) -> Vec<u8> {
    let mut m = vec![12];
    m.extend(id.to_be_bytes());
    m.extend([0; 4]); // vendor, product
    m.push(name.len() as u8);
    m.extend(name.as_bytes());
    m.extend((desc.len() as u16).to_be_bytes());
    m.extend(desc);
    m
}

fn input(id: u16, data: &[u8]) -> Vec<u8> {
    let mut m = vec![13];
    m.extend(id.to_be_bytes());
    m.extend((data.len() as u16).to_be_bytes());
    m.extend(data);
    m
}

fn destroy(id: u16) -> Vec<u8> {
    let mut m = vec![14];
    m.extend(id.to_be_bytes());
    m
}

impl Devices {
    fn mouse(&self, x: i8, y: i8, wheel: i8, pan: i8) -> Vec<u8> {
        input(MOUSE, &[self.buttons, x as u8, y as u8, wheel as u8, pan as u8])
    }

    fn keyboard(&self) -> Vec<u8> {
        let mut r = [self.modifiers, 0, 0, 0, 0, 0, 0, 0];
        for (slot, k) in r[2..].iter_mut().zip(&self.keys) {
            *slot = *k;
        }
        input(KEYBOARD, &r)
    }

    /// The control messages for one line of the client.
    fn line(&mut self, line: &str) -> Vec<u8> {
        let mut it = line.split_ascii_whitespace();
        let (Some(what), Some(a), Some(b)) = (it.next(), it.next().and_then(|v| v.parse::<i32>().ok()), it.next().and_then(|v| v.parse::<i32>().ok())) else { return Vec::new() };
        match what {
            "m" => {
                let (mut x, mut y) = (a.clamp(-4000, 4000), b.clamp(-4000, 4000));
                let mut out = Vec::new();
                while x != 0 || y != 0 {
                    let (sx, sy) = (x.clamp(-127, 127), y.clamp(-127, 127));
                    out.extend(self.mouse(sx as i8, sy as i8, 0, 0));
                    x -= sx;
                    y -= sy;
                }
                out
            }
            // (a wheel turned down is negative in HID)
            "w" => self.mouse(0, 0, (-a).clamp(-127, 127) as i8, b.clamp(-127, 127) as i8),
            "b" => {
                // BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA
                let Some(bit) = (a - 0x110).try_into().ok().filter(|n: &u8| *n < 5) else { return Vec::new() };
                self.buttons = if b != 0 { self.buttons | 1 << bit } else { self.buttons & !(1 << bit) };
                self.mouse(0, 0, 0, 0)
            }
            "k" => {
                let Some(u) = usage(a.max(0) as u32) else { return Vec::new() };
                if u >= 0xE0 {
                    let bit = 1 << (u - 0xE0);
                    self.modifiers = if b != 0 { self.modifiers | bit } else { self.modifiers & !bit };
                } else {
                    self.keys.retain(|k| *k != u);
                    if b != 0 && self.keys.len() < 6 {
                        self.keys.push(u);
                    }
                }
                self.keyboard()
            }
            _ => Vec::new(),
        }
    }
}

// ---------------------------------------------------------------- the server on the phone

struct Server {
    shell: Child,
    control: TcpStream,
    port: u16,
    width: u32,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.control.shutdown(Shutdown::Both);
        let _ = self.shell.kill();
        let _ = self.shell.wait();
        let _ = adb(&["forward", "--remove", &format!("tcp:{}", self.port)]);
    }
}

fn adb(args: &[&str]) -> io::Result<String> {
    let out = Command::new(crate::adb()).args(args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        return Err(io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The server's file and version: they come with the `scrcpy` that is installed, and must match.
fn installed() -> io::Result<(PathBuf, String)> {
    let scrcpy = crate::tray::program("scrcpy").ok_or_else(|| io::Error::other("scrcpy is not installed"))?;
    let jar = match std::env::var_os("SCRCPY_SERVER_PATH") {
        Some(p) => p.into(),
        None => std::fs::canonicalize(&scrcpy)?.parent().and_then(|bin| bin.parent()).map(|p| p.join("share/scrcpy/scrcpy-server")).ok_or_else(|| io::Error::other("no scrcpy-server"))?,
    };
    let out = Command::new(&scrcpy).arg("--version").stdin(Stdio::null()).output()?;
    let version = String::from_utf8_lossy(&out.stdout).split_ascii_whitespace().nth(1).map(str::to_string).ok_or_else(|| io::Error::other("scrcpy says no version"))?;
    Ok((jar, version))
}

/// The shorter side of `Physical size: 1080x2400` (an override, when there is one, comes after and counts).
fn parse_width(wm: &str) -> Option<u32> {
    let size = wm.lines().filter_map(|l| l.split_once("size:")).last()?.1.trim();
    let (w, h) = size.split_once('x')?;
    Some(w.parse::<u32>().ok()?.min(h.parse().ok()?))
}

fn launch() -> io::Result<Server> {
    let (jar, version) = installed()?;
    adb(&["push", &jar.to_string_lossy(), JAR])?;
    let width = adb(&["shell", "wm", "size"]).ok().and_then(|s| parse_width(&s)).unwrap_or(1080);
    let scid = (std::process::id() ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos())) & 0x7fff_ffff;
    let port: u16 = adb(&["forward", "tcp:0", &format!("localabstract:scrcpy_{scid:08x}")])?.parse().map_err(io::Error::other)?;
    let shell = Command::new(crate::adb())
        .args(["shell", &format!("CLASSPATH={JAR} app_process / com.genymobile.scrcpy.Server {version} scid={scid:08x} tunnel_forward=true video=false audio=false control=true power_on=false clipboard_autosync=false send_device_meta=false cleanup=false log_level=warn")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    let mut shell = shell;
    let since = Instant::now();
    loop {
        // (until the server listens, adb takes the connection and drops it at once)
        if let Ok(mut control) = TcpStream::connect(("127.0.0.1", port)) {
            control.set_read_timeout(Some(Duration::from_secs(2)))?;
            if control.read_exact(&mut [0]).is_ok() {
                control.set_read_timeout(None)?;
                control.set_nodelay(true)?;
                control.set_write_timeout(Some(Duration::from_secs(1)))?;
                // what the phone says back (keyboard lights) is read away
                let mut back = control.try_clone()?;
                thread::spawn(move || io::copy(&mut back, &mut io::sink()));
                return Ok(Server { shell, control, port, width });
            }
        }
        if since.elapsed() > Duration::from_secs(8) || !matches!(shell.try_wait(), Ok(None)) {
            let _ = shell.kill();
            let _ = shell.wait();
            let _ = adb(&["forward", "--remove", &format!("tcp:{port}")]);
            return Err(io::Error::other("the server on the phone did not start"));
        }
        thread::sleep(Duration::from_millis(150));
    }
}

/// One stay of the pointer on the phone.
fn serve(client: UnixStream, server: &mut Server) -> io::Result<()> {
    let mut control = server.control.try_clone()?;
    (&client).write_all(format!("ok {}\n", server.width).as_bytes())?;
    control.write_all(&create(MOUSE, "Memrium mouse", MOUSE_DESC))?;
    control.write_all(&create(KEYBOARD, "Memrium keyboard", KEYBOARD_DESC))?;
    let mut devices = Devices::default();
    for line in BufReader::new(client).lines() {
        let Ok(line) = line else { break };
        control.write_all(&devices.line(&line))?;
    }
    // (taking a device away releases all it holds)
    control.write_all(&destroy(MOUSE))?;
    control.write_all(&destroy(KEYBOARD))
}

pub fn socket_path(left: bool) -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(dir).join(if left { "memrium-phone-left.sock" } else { "memrium-phone-right.sock" }))
}

/// The switch while it is on. Dropping it takes the socket away and ends the server.
pub struct Hands {
    pub left: bool,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<io::Result<()>>>,
}

impl Hands {
    pub fn start(left: bool) -> Hands {
        let (stop, done) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (s, d) = (stop.clone(), done.clone());
        let thread = thread::spawn(move || {
            let r = run(left, &s);
            d.store(true, Ordering::SeqCst);
            r
        });
        Hands { left, stop, done, thread: Some(thread) }
    }

    /// Why it ended, once it has: the phone went away, or never answered.
    pub fn ended(&mut self) -> Option<String> {
        if !self.done.load(Ordering::SeqCst) {
            return None;
        }
        Some(match self.thread.take()?.join() {
            Ok(Err(e)) => e.to_string(),
            _ => "it stopped".into(),
        })
    }
}

impl Drop for Hands {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(left: bool, stop: &AtomicBool) -> io::Result<()> {
    let mut server = launch()?;
    let path = socket_path(left).ok_or_else(|| io::Error::other("no XDG_RUNTIME_DIR"))?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let result = loop {
        if stop.load(Ordering::SeqCst) {
            break Ok(());
        }
        if !matches!(server.shell.try_wait(), Ok(None)) {
            break Err(io::Error::other("the phone went away"));
        }
        match listener.accept() {
            Ok((client, _)) => {
                client.set_nonblocking(false)?;
                // a thread lets the switch end a stay too
                let watch = client.try_clone()?;
                let over = AtomicBool::new(false);
                let served = thread::scope(|scope| {
                    scope.spawn(|| {
                        while !over.load(Ordering::SeqCst) {
                            if stop.load(Ordering::SeqCst) {
                                let _ = watch.shutdown(Shutdown::Both);
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                    });
                    let r = serve(client, &mut server);
                    let _ = watch.shutdown(Shutdown::Both);
                    over.store(true, Ordering::SeqCst);
                    r
                });
                if let Err(e) = served {
                    break Err(e);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(100)),
            Err(e) => break Err(e),
        }
    };
    let _ = std::fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_become_reports() {
        let mut d = Devices::default();
        // a long motion takes several reports
        assert_eq!(d.line("m 200 -3").len(), 2 * 10);
        assert_eq!(d.line("b 272 1"), input(MOUSE, &[1, 0, 0, 0, 0]));
        assert_eq!(d.line("w 1 0"), input(MOUSE, &[1, 0, 0, 0xFF, 0]));
        // left shift, then A
        assert_eq!(d.line("k 42 1"), input(KEYBOARD, &[2, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(d.line("k 30 1"), input(KEYBOARD, &[2, 0, 4, 0, 0, 0, 0, 0]));
        assert_eq!(d.line("k 30 0"), input(KEYBOARD, &[2, 0, 0, 0, 0, 0, 0, 0]));
        assert!(d.line("nonsense").is_empty() && d.line("b 5 1").is_empty());
        assert_eq!((usage(16), usage(57), usage(88), usage(105)), (Some(0x14), Some(0x2C), Some(0x45), Some(0x50)));
        assert_eq!(parse_width("Physical size: 1080x2400"), Some(1080));
        assert_eq!(parse_width("Physical size: 1080x2400\nOverride size: 720x1600"), Some(720));
    }

    /// With the phone on the cable: the pointer is moved in a small square and a key is not pressed at all.
    #[test]
    #[ignore]
    fn live_hands() {
        let mut server = launch().unwrap();
        println!("width {}", server.width);
        let (mine, theirs) = UnixStream::pair().unwrap();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(800));
            for step in ["m 60 0", "m 0 60", "m -60 0", "m 0 -60"] {
                writeln!(&mine, "{step}").unwrap();
                thread::sleep(Duration::from_millis(300));
            }
            let devices = adb(&["shell", "dumpsys input | grep -m4 -o 'Memrium [a-z]*'"]).unwrap_or_default();
            println!("{devices}");
            devices
        });
        serve(theirs, &mut server).unwrap();
        assert!(t.join().unwrap().contains("Memrium mouse"), "the phone sees the mouse");
        assert!(matches!(server.shell.try_wait(), Ok(None)), "the server stays for the next time");
    }
}
