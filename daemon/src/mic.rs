//! The phone as this computer's microphone. Bluetooth gives a computer no way to a phone's microphone, so it comes over
//! adb (a cable, or Wireless debugging) with `scrcpy`, which is made to play into a virtual PipeWire device: programs see
//! a microphone called "Phone microphone", which is the default one while it is on.
//!
//! It is never switched on by itself and not remembered: after a restart the phone's microphone is off.

use std::{
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Where scrcpy plays, and what programs record from.
const FEED: &str = "memrium_phone_mic_feed";
const SOURCE: &str = "memrium_phone_mic";

pub struct Mic {
    device: Child,
    stream: Child,
    since: Instant,
}

/// A child that ends when we do, however we end: a microphone must not stay on after its switch is gone.
fn tied(mut command: Command) -> std::io::Result<Child> {
    command.stdin(Stdio::null()).stdout(Stdio::null());
    // SAFETY: prctl is async-signal-safe; the daemon's signals are blocked in it, and its children must receive them
    unsafe {
        command.pre_exec(|| {
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    command.spawn()
}

/// The virtual microphone: what is played into the feed comes out of the source.
fn device() -> std::io::Result<Child> {
    let mut c = Command::new("pw-loopback");
    c.arg(format!("--capture-props=media.class=Audio/Sink node.name={FEED} node.description=\"Phone microphone (input)\""));
    c.arg(format!("--playback-props=media.class=Audio/Source node.name={SOURCE} node.description=\"Phone microphone\""));
    tied(c)
}

fn node_id(name: &str) -> Option<u32> {
    let out = Command::new("pw-cli").args(["info", name]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    parse_id(&String::from_utf8_lossy(&out.stdout))
}

/// The first `id: 52` of what `pw-cli info` prints.
fn parse_id(info: &str) -> Option<u32> {
    info.lines().find_map(|l| l.trim_start_matches(['*', ' ', '\t']).strip_prefix("id:")?.trim().parse().ok())
}

/// scrcpy reading `source` of the phone and playing it into the feed.
fn stream(source: &str) -> std::io::Result<Child> {
    let mut c = Command::new("scrcpy");
    c.args(["--no-video", "--no-control", "--no-window", "--audio-buffer=60"]).arg(format!("--audio-source={source}"));
    c.env("ADB", crate::adb()).env("SDL_AUDIODRIVER", "pulseaudio").env("SDL_AUDIO_DRIVER", "pulseaudio").env("PULSE_SINK", FEED);
    tied(c)
}

fn end(child: &mut Child) {
    // asked first, so that scrcpy takes its server on the phone down with it
    // SAFETY: a signal to our own child, which is not yet reaped
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let asked = Instant::now();
    while asked.elapsed() < Duration::from_secs(2) {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Mic {
    pub fn start() -> Result<Mic, String> {
        Mic::start_from(&std::env::var("MEMRIUM_MIC_SOURCE").unwrap_or_else(|_| "mic".into()))
    }

    fn start_from(source: &str) -> Result<Mic, String> {
        let mut dev = device().map_err(|e| format!("pw-loopback: {e}"))?;
        let mut id = None;
        for _ in 0..30 {
            thread::sleep(Duration::from_millis(100));
            id = node_id(SOURCE);
            if id.is_some() {
                break;
            }
        }
        let Some(id) = id else {
            end(&mut dev);
            return Err("the virtual microphone did not appear".into());
        };
        let stream = match stream(source) {
            Ok(s) => s,
            Err(e) => {
                end(&mut dev);
                return Err(format!("scrcpy: {e}"));
            }
        };
        // (the sound system goes back to the microphone chosen before by itself when this one is gone)
        let _ = Command::new("wpctl").args(["set-default", &id.to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).status();
        Ok(Mic { device: dev, stream, since: Instant::now() })
    }

    /// `Err` once it has stopped by itself, saying whether it ever got going.
    pub fn check(&mut self) -> Result<(), &'static str> {
        if matches!(self.stream.try_wait(), Ok(None)) && matches!(self.device.try_wait(), Ok(None)) {
            return Ok(());
        }
        Err(if self.since.elapsed() < Duration::from_secs(8) {
            "The phone's microphone needs the USB cable or Wireless debugging."
        } else {
            "The phone's microphone was disconnected."
        })
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        end(&mut self.stream);
        end(&mut self.device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_read() {
        assert_eq!(parse_id("\tid: 52\n\tpermissions: rwxm\n"), Some(52));
        assert_eq!(parse_id("*\tid: 7\n"), Some(7));
        assert_eq!(parse_id("Error: unknown\n"), None);
    }

    /// Needs a phone on adb: `cargo test --release -- --ignored`, with `MEMRIUM_TEST_SOURCE` (`output` records no room).
    #[test]
    #[ignore]
    fn live_route() {
        let mut mic = Mic::start_from(&std::env::var("MEMRIUM_TEST_SOURCE").unwrap_or_else(|_| "output".into())).unwrap();
        thread::sleep(Duration::from_secs(6));
        mic.check().unwrap();
        let links = Command::new("pw-link").arg("-l").output().unwrap();
        println!("{}", String::from_utf8_lossy(&links.stdout).lines().filter(|l| l.contains("memrium") || l.contains("scrcpy")).collect::<Vec<_>>().join("\n"));
        println!("default source now: {}", String::from_utf8_lossy(&Command::new("pw-metadata").args(["-n", "default", "0", "default.audio.source"]).output().unwrap().stdout));
    }
}
