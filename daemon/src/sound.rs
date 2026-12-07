//! The phone's sound on this computer, over Bluetooth: once paired, the computer can be the phone's headphones (BlueZ
//! and PipeWire do the audio), but nobody connects the two by themselves. With the switch in the tray on, this does:
//! when the service starts, after sleep, when Bluetooth is switched on and when the phone comes back.

use std::{
    collections::HashMap,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use zbus::{
    blocking::Connection,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const BLUEZ: &str = "org.bluez";
const DEVICE: &str = "org.bluez.Device1";
const ADAPTER: &str = "org.bluez.Adapter1";
/// After something happened, when connecting is tried.
const TRIES: [Duration; 3] = [Duration::ZERO, Duration::from_secs(15), Duration::from_secs(60)];

/// The phone as Bluetooth knows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub path: OwnedObjectPath,
    pub connected: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Radio {
    /// the adapter, if the machine has one
    pub adapter: Option<OwnedObjectPath>,
    pub powered: bool,
    /// the paired Bluetooth device that is this phone
    pub phone: Option<Device>,
}

type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

fn flag(p: &HashMap<String, OwnedValue>, name: &str) -> bool {
    p.get(name).and_then(|v| bool::try_from(v).ok()).unwrap_or(false)
}

fn text<'a>(p: &'a HashMap<String, OwnedValue>, name: &str) -> &'a str {
    p.get(name).and_then(|v| <&str>::try_from(v).ok()).unwrap_or_default()
}

/// Which paired phone is the one of this name: the one called so, or the only phone there is.
pub fn pick<'a>(phones: &'a [(String, Device)], name: &str) -> Option<&'a Device> {
    phones
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .or_else(|| (phones.len() == 1).then(|| &phones[0]))
        .map(|(_, d)| d)
}

pub fn look(bus: &Connection, name: &str) -> Radio {
    let objects: Option<Objects> = bus
        .call_method(Some(BLUEZ), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &())
        .ok()
        .and_then(|r| r.body().deserialize().ok());
    let Some(objects) = objects else { return Radio::default() };
    let mut radio = Radio::default();
    let mut phones = Vec::new();
    for (path, interfaces) in &objects {
        if let Some(a) = interfaces.get(ADAPTER) {
            if radio.adapter.is_none() || flag(a, "Powered") {
                radio.adapter = Some(path.clone());
                radio.powered = flag(a, "Powered");
            }
        }
        if let Some(d) = interfaces.get(DEVICE) {
            if flag(d, "Paired") && text(d, "Icon") == "phone" {
                phones.push((text(d, "Alias").to_string(), Device { path: path.clone(), connected: flag(d, "Connected") }));
            }
        }
    }
    radio.phone = pick(&phones, name).cloned();
    radio
}

/// Takes the airplane-mode block off and switches the adapter on. Only done when the person asks for the sound.
pub fn power_on(bus: &Connection, adapter: &OwnedObjectPath) -> zbus::Result<()> {
    let _ = Command::new("rfkill").args(["unblock", "bluetooth"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    // the adapter needs a moment after the block is lifted
    let mut last = Ok(());
    for _ in 0..10 {
        last = bus.call_method(Some(BLUEZ), adapter, Some("org.freedesktop.DBus.Properties"), "Set", &(ADAPTER, "Powered", Value::from(true))).map(|_| ());
        if last.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    last
}

pub fn connect(bus: &Connection, device: &OwnedObjectPath) -> zbus::Result<()> {
    bus.call_method(Some(BLUEZ), device, Some(DEVICE), "Connect", &()).map(|_| ())
}

pub fn disconnect(bus: &Connection, device: &OwnedObjectPath) -> zbus::Result<()> {
    bus.call_method(Some(BLUEZ), device, Some(DEVICE), "Disconnect", &()).map(|_| ())
}

/// When to connect by ourselves. Connecting follows events and is tried a few times, never for ever; a person who
/// disconnects is left alone until they ask again.
#[derive(Default)]
pub struct Auto {
    due: Vec<Instant>,
    left_alone: bool,
    was_powered: bool,
    was_connected: bool,
    was_linked: bool,
}

impl Auto {
    /// Start, wake from sleep, the switch turned on, "connect now": try, whatever was said before.
    pub fn ask(&mut self, now: Instant) {
        self.left_alone = false;
        self.due = TRIES.iter().map(|d| now + *d).collect();
    }

    /// "Disconnect", or the switch turned off.
    pub fn leave(&mut self) {
        self.left_alone = true;
        self.due.clear();
    }

    /// True when it is time to connect.
    pub fn step(&mut self, now: Instant, wanted: bool, linked: bool, radio: &Radio) -> bool {
        let connected = radio.phone.as_ref().is_some_and(|d| d.connected);
        let came = (radio.powered && !self.was_powered) || (linked && !self.was_linked);
        // dropped while the phone is plainly here: somebody did that on purpose
        if self.was_connected && !connected && radio.powered && linked && self.was_linked {
            self.leave();
        }
        (self.was_powered, self.was_connected, self.was_linked) = (radio.powered, connected, linked);
        if came && !self.left_alone {
            self.ask(now);
        }
        if connected {
            self.due.clear();
        }
        if !wanted || !radio.powered || radio.phone.is_none() || connected || !self.due.first().is_some_and(|t| *t <= now) {
            return false;
        }
        self.due.retain(|t| *t > now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radio(powered: bool, connected: bool) -> Radio {
        let path = OwnedObjectPath::try_from("/org/bluez/hci0/dev_1").unwrap();
        Radio { adapter: None, powered, phone: Some(Device { path, connected }) }
    }

    #[test]
    fn the_phone_of_that_name_or_the_only_one() {
        let d = |n: &str| (n.to_string(), radio(true, false).phone.unwrap());
        assert!(pick(&[d("A"), d("Redmi")], "redmi").is_some());
        assert!(pick(&[d("Other")], "Redmi").is_some());
        assert!(pick(&[d("A"), d("B")], "Redmi").is_none());
    }

    #[test]
    fn tries_a_few_times_and_stops() {
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        let mut a = Auto::default();
        assert!(a.step(at(0), true, true, &radio(true, false)));
        assert!(!a.step(at(5), true, true, &radio(true, false)));
        assert!(a.step(at(16), true, true, &radio(true, false)));
        assert!(a.step(at(61), true, true, &radio(true, false)));
        assert!(!a.step(at(600), true, true, &radio(true, false)));
    }

    #[test]
    fn nothing_without_the_switch_or_bluetooth() {
        let t = Instant::now();
        assert!(!Auto::default().step(t, false, true, &radio(true, false)));
        let mut a = Auto::default();
        assert!(!a.step(t, true, true, &radio(false, false)));
        assert!(a.step(t + Duration::from_secs(3), true, true, &radio(true, false)), "switching Bluetooth on counts");
    }

    #[test]
    fn a_disconnect_on_purpose_is_respected_but_leaving_the_room_is_not() {
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        let mut a = Auto::default();
        a.step(at(0), true, true, &radio(true, true));
        assert!(!a.step(at(3), true, true, &radio(true, false)));
        // the cable or Wi-Fi coming back does not undo it
        a.step(at(6), true, false, &radio(true, false));
        assert!(!a.step(at(9), true, true, &radio(true, false)));
        a.ask(at(12));
        assert!(a.step(at(12), true, true, &radio(true, false)));
        // both gone at once, then the phone is back
        let mut b = Auto::default();
        b.step(at(0), true, true, &radio(true, true));
        b.step(at(3), true, false, &radio(true, false));
        assert!(b.step(at(100), true, true, &radio(true, false)));
    }
}
