# Memrium Link — concept (draft, 2026-12-03)

A small, free, local ecosystem that joins the user's own devices: the desktop, the phone, later a tablet or an iPhone.
No cloud, no account, no relay server. Two devices that can reach each other by any IP path talk directly.

First visible result: in Files a phone appears as a device in the sidebar, with its home folder and a "Photos" shortcut.

## Principles

1. **Local only.** Traffic never leaves the user's own network or cable.
2. **Transport-agnostic.** Anything that carries IP works: home Wi-Fi, a phone hotspot, Wi-Fi Direct, USB (tethering or `adb forward`), Bluetooth PAN. The protocol never knows which.
3. **Platform-agnostic core.** One Rust crate (`link-core`) holds the protocol, crypto and framing, with no UI and no OS calls. Desktop, Android and a future iOS shell all link it.
4. **Peers, not client/server.** Any side can listen and any side can connect; a service is offered by whoever has the data. A phone that cannot listen (iOS in the background) connects out to the desktop instead.
5. **Capabilities.** Each peer announces the services it offers (`fs`, `clipboard`, `notify`, ...). Older and newer builds interoperate by ignoring what they do not know.
6. **Private by default.** Nothing is visible or readable until paired; every service is a switch on the device that owns the data; read-only is the default for files.

## Layers

```
 services     fs · thumbs · clipboard · share · notify · status · media · (camera, screen later)
 session      one connection, many streams (yamux-style), request/response + byte streams, postcard frames
 security     Noise handshake with pinned device keys (Ed25519 identity, X25519 session), ChaCha20-Poly1305
 transport    TCP over any IP path (QUIC later if roaming matters)
 discovery    mDNS/DNS-SD `_memrium-link._tcp`, QR / typed address, USB detection, BLE advert later
```

### Discovery
- mDNS service with TXT: protocol version, short device id (hash of the public key), display name, kind (`desktop|phone|tablet`).
- Fallbacks when mDNS is blocked (guest Wi-Fi, hotspot isolation): the QR code carries the address, or the user types it.
- USB: the desktop notices an authorised Android over adb/udev and sets up the forward itself. The phone appears with no Wi-Fi at all.
- An unpaired device answers only the pairing handshake.

### Pairing and trust
- Each device makes an Ed25519 key once. The trusted-device list is the whole trust model.
- Pairing: the desktop shows a QR (public-key fingerprint + one-time secret + address); the phone scans it, or the user types a 6-digit code. Both sides show the same short verification words.
- After pairing, the connection is Noise (IK with the pinned key), so there are no certificates, no CA and no passwords on the wire.
- Revoke on either side: the device is forgotten and the key is gone.

### Services (v1 set, ordered by value)
| service | what it does |
|---|---|
| `fs` | virtual file tree of the device: list, stat, read range, write, rename, delete, mkdir, change watch |
| `thumbs` | small previews of images and videos made on the owner side (the phone has MediaStore), cached on the receiver |
| `status` | name, battery, charging, storage, network; feeds the tray and the Files sidebar |
| `clipboard` | opt-in text/image sync, or an explicit "send to phone" |
| `share` | "send file/link to device", with the receiver's share sheet / Files inbox |
| `notify` | phone notifications mirrored on the desktop (needs the notification-listener permission) |
| `web` | Memrium Web's sync: bookmarks, history, open tabs, "send this page" (written 2026-12-05, `web/WEB.md`) |
| `location` | the phone's GPS position for the computer's Maps; off until the owner's switch "Share my location" (needs the location permission); the phone sends a `Report`: its satellite fix, its Wi-Fi/towers fix, the sky (satellites seen/used, C/N0) and the clock offset, each apart, so Maps can refuse jammed or faked satellites; the daemon writes them to `$XDG_RUNTIME_DIR/memrium-link/location.json` (0600, removed when the phone goes), nothing is stored (written 2026-12-21, not tried with a real phone) |
| `media` | play/pause/volume of the phone's player from the desktop, and the other way |
| later | camera as a Blink source, screen mirror, input, calls |

### Live windows (`window` service) — verified 2026-12-03
A phone app opens on the desktop as its own window in any shape, while the phone's own screen stays free.
- Mechanism (what `scrcpy --new-display` does): a virtual display of the window's size is created on the phone and one app is launched on it; its video (H.264 from `MediaCodec`) comes over a Link stream, touches/keys go back. Resizing the window resizes the display, so the app re-lays out as on a tablet.
- Needs shell privileges on the phone, not root: a server process started over Wireless debugging (Memrium enables it after pairing) or Shizuku. An ordinary app cannot launch other apps on its own virtual display.
- Tested on the Redmi Note 14S (HyperOS, Android 14, USB debugging): Settings and Telegram ran on a virtual display (id 4/5) while the phone stayed on its launcher; square 1080x1080 worked; dropping a file on the window pushed it to `/sdcard/Download/`.
- Not yet checked: input and text typing quality, Wireless debugging instead of a cable, latency on Wi-Fi, apps with `FLAG_SECURE` (black), audio of the app.
- Fallback when virtual displays are blocked (other vendors): whole-screen mirror with `MediaProjection` + an accessibility service for touches.
- Desktop: the stream is decoded and shown as a normal chebrium window, so it works with Exposé, the dock and Alt-Tab like any app.

#### Dropping into a phone window — prototype verified 2026-12-03
A picture dropped on a window goes to the phone, onto its clipboard as a `content://` image, and `KEYCODE_PASTE` is sent to the window's display: Telegram (Saved Messages, virtual display) opened its normal "send photo" preview. Prototype: `link/tools/phone-paste.sh <picture> [package]` + `PasteReceiver` (only adb may call it: `android.permission.DUMP`).
Smart drop to build: picture + program that accepts paste -> clipboard and paste at the drop point; otherwise `ACTION_SEND` into that program; text/links paste; other files share; empty space -> Download. The method is remembered per program. Needs Link writes and our own `window` service (scrcpy cannot be hooked). Open: which other apps accept image paste; cleaning up `Pictures/MemriumDrop`; restoring the previous clipboard.

#### Our own window: `memrium_phone` (2026-12-03, first version)
Smoothness (2026-12-03): decoding was measured at ~5 ms + ~2 ms conversion a frame (not the bottleneck). Pointer events now go to the phone as they happen (`finger.rs`) instead of once a drawn frame, and the wheel/touchpad drag a finger (eased at 120 Hz, lifted as cancelled) instead of Android's jumping scroll events. Awaiting the user's verdict.

`apps/phone/src`: a chebrium program that speaks the protocol of the installed scrcpy-server 4.0 over adb (not yet over Link): flex virtual display (resizes with the window), H.264 decoded in-process with `openh264` (the Redmi labels its stream level 1.0, which is rewritten; no flush between pictures; the ffmpeg command line was dropped because it holds frames), touch, wheel, right button = Back, typing (non-ASCII through a borrowed clipboard), drop = paste a picture into the focused field, with no click (the user found the extra tap a problem; phone copy removed after 10 min, previous text clipboard restored; a non-text clipboard cannot be read back), other files to Download. Verified headless with the calculator (picture only).

### Calls and messages (`notices` service)
Per-program choices (2026-12-03): System Settings > Phone (`shell/src/settings_phone.rs`, `shell/src/phonerules.rs`) writes `~/.config/memrium/phone.toml` (messages always/unless pair open/never, calls, pair, hide paired phone entries from launchers); the daemon (`daemon/src/rules.rs`) applies it live, opens the pair on click, and lists seen programs in `seen.toml`. Page verified headless; behaviour unit-tested only.
**First version written 2026-12-03** (`link/core/src/notices.rs`, `link/daemon/src/notices.rs`, `NoticeService.java`): the phone's notifications become desktop notifications. Programs that also run on the computer (Telegram, Discord, Signal, Viber, Slack, Element; `daemon/src/twins.rs`) are not shown while the computer's one is running. A call is critical, stays until the phone's own notification goes and carries its buttons; a click opens the phone app in a window. Needs "notification access", which the owner turns on in LinkActivity. Memory only, nothing logged; only events from the moment of connecting. A one-time code in any notification (SMS, a bank's push) is offered by Memrium Web to type into the page (`daemon/src/codes.rs`, 2026-12-14; not tried with a real phone, and newer Android versions may hide such texts from notification listeners). Not yet: typed replies, SMS/call history, call audio on the computer. Access granted and a test notification verified phone-to-desktop on 2026-12-03; not yet tried with a real call.

### Browser sync (`web` service)
**First version written 2026-12-05** (`link/core/src/web.rs`, `link/daemon/src/web.rs`, `web/core`,
`android/src/web.rs`): the phone offers `Watch` (a stream of "something changed") and `Exchange` (one opaque message
each way); the computer only asks. The phone answers `Off` while its owner's switch is off, the computer asks nothing
while its own is off. Details and merge rules: `web/WEB.md`, "Sync with the phone". Not yet tried with a real phone.

### Phone sound on the computer
Bluetooth (2026-12-03, verified by the user): after ordinary pairing PipeWire/BlueZ make the computer the phone's headphones, with nothing from us; better than scrcpy since it needs no cable and may carry calls.
2026-12-03: tried with the installed scrcpy (`scrcpy --no-video --no-control --no-window --audio-source=output` over adb). Phone playback comes out of the computer; the voice of phone calls cannot be captured on Android. Not yet part of Link (planned: a switch, and Wi-Fi).

### Phone apps in the desktop launcher (`apps` service)
**First version written 2026-12-03** (`link/core/src/apps.rs`, `link/daemon/src/appmenu.rs`, `LinkService.apps/appIcon`): on connect the daemon writes `memrium_phone.<package>.desktop` and badged icons; `MEMRIUM_PHONE_CMD` names the window program (dev: `link/tools/phone-window.sh`); `memrium_link forget <name>` removes them. Not yet: greying when away, raising an open window, live refresh on install, notifications. Verified with the Redmi: 100 programs; the calculator launched from its entry appears with its badged icon in the dock, title bar and menu bar (headless Memrium).

The phone's apps appear next to the desktop's in Kickoff, Launchpad, search and the dock, and launching one opens it as a live window.
- `apps` service: the phone sends its launchable packages (id, label, Memrium-theme icon) and a change event on install/remove. `memrium-mobile` already has this list (JNI `queryIntentActivities`, `icons.map` theme icons).
- Integration without touching the launchers: the daemon writes `memrium-phone-<package>.desktop` files (`Exec=memrium_link open <device> <package>`, a phone badge on the icon, a `X-Memrium-Device` key) and the icons into the icon cache. Everything that reads `.desktop` (Kickoff, Launchpad, Spotlight search, the dock, GTK/KDE programs) picks them up.
- Click: starts a `window` session for that package; if a window of it is already open, it is raised instead. Pinning to the dock, running indicators, Exposé and Alt-Tab work because each window has its own app id.
- Phone asleep or away: its apps are greyed with "Phone unavailable"; the last known list is kept.
- Per-app window size is remembered; notifications of the app are tied to its window and dock badge (needs `notify`).
- Limits: a cap on simultaneous windows and the encoder stops when the window is minimised (battery); an app already open on the phone's screen moves to the virtual display; `FLAG_SECURE` apps stay black. Unchecked: use with the phone locked.

### The phone as a folder
The device offers a **virtual root**, shown as its "home":
```
 <Phone name>/
   Photos      -> DCIM + Pictures (merged, newest first)
   Downloads
   Documents
   Music, Movies
   Internal storage   (the real /storage/emulated/0, when allowed)
   SD card            (if present)
```
The desktop does not care that these are Android paths: it only sees `fs` nodes. A future iPhone offers only "Photos" and an "Inbox", and the same UI works.

## Desktop side
- `memrium_link`, a user service: discovery, pairing, connection keeper, trust store (`~/.local/share/memrium/link/`).
- Its API is a D-Bus interface `org.memrium.Link` (same pattern as AppMenu and the secrets service): devices, status, open a service stream, pair, forget.
- **Files:** the phone is a place in the sidebar (name, battery, a small icon of the real device) with the Photos shortcut. Browsing, thumbnails, Quick Look, tabs and the copy-jobs system work on it as for any folder, through a `Location` that resolves to `link://<device>/<path>`.
- **Tray / Fettle:** device list, battery, "send file", pairing.
- **Phase 2: FUSE mount** at `~/Link/<phone>/`, so every program (terminal, GIMP, browsers, GTK/Qt file dialogs) sees the phone as a real folder. Built on the same `fs` client; Files does not depend on it.

## Android side
- Lives inside `memrium-mobile`; the launcher process is long-lived, so v1 runs the link server on a thread there.
- Needs "All files access" (`MANAGE_EXTERNAL_STORAGE`) for real paths: fine for a sideloaded app, and the user turns it on once. Media thumbnails come from MediaStore.
- v2: a tiny foreground service (a few lines of Java compiled to dex with `d8`, which the build-tools already ship) so Link also works when Memrium is not the launcher or the app was killed. A partial wake lock and Wi-Fi lock only while charging or when the user allows it.
- Doze: a sleeping phone is simply shown as "asleep" (last seen, last known battery). No push service, no FCM; the connection comes back when the screen turns on or the charger is plugged in.
- The same `link-core` can ship as a standalone small APK ("Memrium Link") for people who do not use the launcher.

## Other platforms
- **iOS:** no background server and no file-system access, so it is a client of the desktop: send photos to the desktop, receive files into an Inbox, clipboard. Swift shell + `link-core` as a static library. The protocol's peer symmetry is what makes this possible.
- **Linux/Windows/macOS peers**: the desktop daemon is the Linux one; others are the same core with a thin shell.

## Security notes
- Unpaired = invisible except for pairing. All frames authenticated and encrypted; key pinned per device, so a hostile Wi-Fi gains nothing.
- Per-service permissions live on the owner device and are shown there ("Memrium on Desktop can read your photos"), with a global kill switch.
- Writes and deletes from the desktop ask nothing by default on a paired device the user enabled write for; the default is read-only.
- Rate limits and a maximum frame size to avoid a paired-but-buggy peer hurting the phone.

## Milestones
1. **M0 core — done 2026-12-03** (`link/core`, crate `link-core`): Noise `XX` / `XXpsk3` (pairing) via `snow`, key as identity, trust file, QR invite text, multiplexed streams, read-only `fs` with a virtual root; 7 loopback tests, a two-process check (`cargo run --example link`), `cargo check` for `aarch64-linux-android`. Still missing: per-stream flow control, reconnect, writes.
2. **M1 browse — done 2026-12-03, verified with the Redmi over USB (~11 MB/s; Wi-Fi not tried).** `link/daemon` (`memrium_link [--usb]`, `pair [--adb]`, `status`) mounts a phone read-only through FUSE at `$XDG_RUNTIME_DIR/memrium-link/<name>` (this pulled the FUSE mount forward: Files and every other program work unchanged); Files lists the phone and its Photos under Devices. Android: `LinkService` + `LinkActivity` (Java, dex built by `android/build.sh`) + `android/src/link.rs`; all of internal storage; pairing asks for confirmation on the phone. Rediscovery by UDP broadcast on port 47470 instead of mDNS, no D-Bus yet.
   Original goal: `memrium_link` daemon + pairing by QR; Android `fs` read-only; phone in the Files sidebar with its virtual root, list and open.
3. **M2 photos — thumbnails and gallery done 2026-12-03, writes 2026-12-04** (`FsChange`; the mount is writable, the phone refuses unless its switch "Let the computer change files" is on; off by default): `fs` `Thumb` request (the phone decodes with `ImageDecoder` / `MediaMetadataRetriever`, 512 px JPEG, ~35 KB), served by the mount at the hidden path `<mount>/.thumbs/<path>`; Files has a Gallery view (date groups, square tiles) that uses it. Still to do: copy-job progress to the phone checked in Files, write test on a real phone.
   Original goal: thumbnails, Photos shortcut, copy to/from through the Files copy jobs with progress, writes.
4. **M3 everyday:** `status` in tray, `share`, clipboard, notifications.
5. **M4 FUSE** mount; **M5 USB** transport; foreground service on Android.
6. **M6 other platforms** (iOS client), camera-as-Blink-source, screen mirror.

## Open decisions
- Product name (`Memrium Link` is a working title).
- (decided) `snow`; `link-core` lives in `link/`, its own workspace like `android/`, ready to become its own repository.
- Whether the phone's real Internal storage is shown from day one or only the media folders.

## The phone as a second screen (first version, 2026-12-04)
Off by default; switched on by hand in the phone's tray menu ("Use the phone as a second screen"), over the cable only,
and not remembered across restarts of the service.

- Compositor (`shell/src/bin/memrium_compositor/vmon.rs`): while a program is connected to
  `$XDG_RUNTIME_DIR/memrium-vmon.sock` the desktop has one more monitor to the right of the others, 1440 px wide
  (`MEMRIUM_VMON_WIDTH`) in the phone's proportions. Changed parts go out as JPEG, at most about 33 a second, two on
  the way at a time; the pointer is sent beside the picture; touches move the pointer. When it goes, windows left on it
  come back to the main monitor.
- Service (`link/daemon/src/screen.rs`): `adb reverse`, starts the app's `ScreenActivity` with a port and a one-time
  word, then passes bytes both ways.
- App (`ScreenActivity.java`): full screen; tap = click, moving finger = drag, long press = right button, two fingers =
  scroll. Leaving the screen switches the monitor off. Only adb may start it (`android.permission.DUMP`).

Next: H.264 instead of JPEG, Wi-Fi over the Link session, a size choice, a keyboard from the phone.
