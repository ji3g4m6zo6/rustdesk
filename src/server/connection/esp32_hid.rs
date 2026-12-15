use super::Connection;
use crate::{input::*, platform};
use base::{config::keys, message_proto::*};
use hbb_common::{
    anyhow::{anyhow, bail, ensure, Context, Result},
    config::Config,
    tokio::{sync::oneshot, task::spawn_blocking},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};
use winapi::um::{
    commapi::{GetCommState, SetCommState, SetCommTimeouts},
    winbase::{COMMTIMEOUTS, DCB},
    winuser::{GetKeyState, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, VK_CAPITAL},
};
use winreg::{enums::HKEY_LOCAL_MACHINE, types::FromRegValue, RegKey, RegValue};

const HID_CAPS_LOCK: u8 = 0x39;

fn caps_lock_on() -> bool {
    unsafe { GetKeyState(VK_CAPITAL) & 1 != 0 }
}

// The native client can send Caps Lock as a letter modifier without sending
// a physical lock key. Its absence on other keys says nothing about the lock.
fn letter_caps_lock(key: &rdev::Key, event: &KeyEvent) -> Option<bool> {
    ((event.down || event.press) && crate::keyboard::is_letter_rdev_key(key))
        .then(|| event.modifiers.contains(&ControlKey::CapsLock.into()))
}

fn port_number(name: &str) -> Option<u16> {
    let digits = name.strip_prefix("COM")?;
    let n: u16 = digits.parse().ok()?;
    (n > 0 && n.to_string() == digits).then_some(n)
}

fn detect_port(devices: impl Iterator<Item = io::Result<(String, RegValue)>>) -> Result<u16> {
    // Only consider live Silicon Labs USB bridges. Opening unrelated serial devices
    // can reset them, even if no HID report is ever written.
    let mut port = None;
    for item in devices {
        let (device, value) = item?;
        if device
            .to_ascii_lowercase()
            .strip_prefix(r"\device\silabser")
            .and_then(|id| id.parse::<u32>().ok())
            .is_none()
        {
            continue;
        }
        let name = String::from_reg_value(&value)?;
        let number = port_number(&name).context("Invalid CP210x port")?;
        ensure!(
            port.is_none(),
            "Multiple CP210x devices. Select the ESP32 COM port in Windows RustDesk settings"
        );
        port = Some(number);
    }
    port.context(
        "No CP210x device. Connect the ESP32 or select its COM port in Windows RustDesk settings",
    )
}

#[derive(Default)]
pub(super) struct Input {
    selected: String,
    bridge: Option<Bridge>,
}

impl Input {
    pub(super) fn mouse(&self, event: &MouseEvent) -> bool {
        if let Some(bridge) = &self.bridge {
            bridge.queue(Event::Mouse(event.mask, event.x, event.y));
            return true;
        }
        false
    }

    pub(super) fn key(&self, event: &KeyEvent, press: bool) -> bool {
        let Some(bridge) = &self.bridge else {
            return false;
        };
        if event.mode.enum_value() != Ok(KeyboardMode::Map) {
            return false;
        }
        let Some(key_event::Union::Chr(scan)) = event.union else {
            return false;
        };
        let key = rdev::win_key_from_scancode(scan);
        let Some(usage @ (4..=0xa4 | 0xe0..=0xe7)) =
            rdev::usb_hid_keycode_from_key(key).and_then(|n| u8::try_from(n).ok())
        else {
            return false;
        };
        bridge.queue(Event::Key {
            usage,
            down: event.down || press,
            press,
            caps_lock: letter_caps_lock(&key, event),
        });
        true
    }

    async fn sync(&mut self) -> Result<()> {
        let selected = Config::get_option(keys::OPTION_ESP32_HID_PORT);
        if self.selected != selected {
            // Remember a failed selection as well so the timer never repeatedly
            // opens a device or shows the same error during a session.
            self.selected = selected;
            if let Some(mut bridge) = self.bridge.take() {
                bridge.stop.store(true, Ordering::Release);
                drop(bridge.tx.take());
                (&mut bridge.done).await.context("ESP32 worker stopped")??;
            }
            if !self.selected.is_empty() {
                self.bridge = Some(Bridge::open(self.selected.clone()).await?);
            }
        } else if let Some(bridge) = self.bridge.as_mut() {
            let result = match bridge.done.try_recv() {
                Ok(Ok(())) => Err(anyhow!("ESP32 input queue full")),
                Ok(result) => result,
                Err(oneshot::error::TryRecvError::Closed) => Err(anyhow!("ESP32 worker stopped")),
                Err(oneshot::error::TryRecvError::Empty) => return Ok(()),
            };
            self.bridge = None;
            return result;
        }
        Ok(())
    }
}

impl Connection<'_> {
    pub(super) async fn sync_esp32_hid(&mut self) {
        if !self.services_subed || !self.is_authed_remote_conn() || !self.peer_keyboard_enabled() {
            return;
        }
        if let Err(error) = self.esp32_hid.sync().await {
            let mut message = Message::new();
            message.set_message_box(MessageBox {
                msgtype: "nook-nocancel-hasclose".into(),
                title: "ESP32 BLE HID".into(),
                text: format!("{error:#}. Using standard RustDesk input."),
                ..Default::default()
            });
            self.send(message).await;
        }
    }
}

enum Event {
    Key {
        usage: u8,
        down: bool,
        press: bool,
        caps_lock: Option<bool>,
    },
    Mouse(i32, i32, i32),
}

struct Bridge {
    tx: Option<SyncSender<Event>>,
    stop: Arc<AtomicBool>,
    done: oneshot::Receiver<Result<()>>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Bridge {
    async fn open(name: String) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(128);
        let (ready_tx, ready) = oneshot::channel();
        let (done_tx, done) = oneshot::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let bridge = Self {
            tx: Some(tx),
            stop: stop.clone(),
            done,
        };
        spawn_blocking(move || {
            let mut serial = match Serial::open(&name) {
                Ok(serial) => serial,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            let result = if ready_tx.send(Ok(())).is_ok() {
                serial.run(rx, &stop)
            } else {
                Ok(())
            };
            let release = serial.expect("END", "OK");
            drop(serial);
            let _ = done_tx.send(result.and(release));
        });
        ready.await??;
        Ok(bridge)
    }

    fn queue(&self, event: Event) {
        if let Some(tx) = &self.tx {
            if tx.try_send(event).is_err() {
                // Losing a release would leave a key held. Stop and release the whole report.
                self.stop.store(true, Ordering::Release);
            }
        }
    }
}

struct Serial(BufReader<File>);

impl Serial {
    fn open(name: &str) -> Result<Self> {
        ensure!(
            platform::is_physical_console_session() == Some(true),
            "ESP32 requires the physical Windows desktop"
        );
        let port = if name == "auto" {
            let devices = RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey(r"HARDWARE\DEVICEMAP\SERIALCOMM")
                .context("No serial ports available")?;
            detect_port(devices.enum_values())?
        } else {
            port_number(name).context("Invalid ESP32 COM port")?
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(format!(r"\\.\COM{port}"))
            .with_context(|| format!("Open COM{port}"))?;
        let handle = file.as_raw_handle().cast();
        // CP210x boards connect DTR/RTS to reset and boot. Keep both deasserted.
        unsafe {
            let mut dcb: DCB = std::mem::zeroed();
            dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
            if GetCommState(handle, &mut dcb) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            dcb.BaudRate = 115200;
            dcb.BitFields = 1; // fBinary, no parity or flow control
            dcb.ByteSize = 8;
            dcb.Parity = 0;
            dcb.StopBits = 0;
            let mut timeouts = COMMTIMEOUTS {
                ReadIntervalTimeout: u32::MAX,
                ReadTotalTimeoutMultiplier: u32::MAX,
                ReadTotalTimeoutConstant: 100,
                WriteTotalTimeoutMultiplier: 0,
                WriteTotalTimeoutConstant: 250,
            };
            if SetCommState(handle, &mut dcb) == 0 || SetCommTimeouts(handle, &mut timeouts) == 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        let mut serial = Self(BufReader::new(file));
        // Opening some USB bridges resets the ESP32. Allow one boot before the handshake.
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match serial.exchange("STATUS") {
                Ok(reply) if reply == "READY" => break,
                Ok(reply) if reply == "DISCONNECTED" && Instant::now() < until => (),
                Ok(reply) => bail!("COM{port}: {reply}"),
                Err(e) if Instant::now() >= until => return Err(e),
                Err(_) => (),
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        serial.expect("BEGIN", "OK")?;
        Ok(serial)
    }

    fn exchange(&mut self, command: &str) -> Result<String> {
        writeln!(self.0.get_mut(), "{command}")?;
        let deadline = Instant::now() + Duration::from_millis(750);
        let mut line = Vec::new();
        while Instant::now() < deadline {
            let buf = self.0.fill_buf()?;
            let len = buf
                .iter()
                .position(|&b| b == b'\n')
                .map_or(buf.len(), |i| i + 1);
            line.extend_from_slice(&buf[..len]);
            self.0.consume(len);
            ensure!(line.len() <= 1024, "Invalid ESP32 reply");
            if line.ends_with(b"\n") {
                if let Some(reply) = String::from_utf8_lossy(&line).trim().strip_prefix("RDH1 ") {
                    return Ok(reply.to_owned());
                }
                line.clear();
            }
        }
        bail!("ESP32 reply timed out")
    }

    fn expect(&mut self, command: &str, expected: &str) -> Result<()> {
        let reply = self.exchange(command)?;
        ensure!(reply == expected, "ESP32: {reply}");
        Ok(())
    }

    fn report(&mut self, kind: char, data: &[u8]) -> Result<()> {
        self.expect(&format!("{kind} {}", hex::encode(data)), "OK")
    }

    fn send_key(&mut self, state: &mut Reports, usage: u8, down: bool) -> Result<()> {
        if let Some(report) = state.key(usage, down) {
            let before = (usage == HID_CAPS_LOCK && down).then(caps_lock_on);
            self.report('K', &report)?;
            if let Some(before) = before {
                // The serial ACK can precede Windows applying the BLE report.
                // A second letter must not immediately toggle the lock back.
                let until = Instant::now() + Duration::from_millis(150);
                while caps_lock_on() == before && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        Ok(())
    }

    fn run(&mut self, rx: Receiver<Event>, stop: &AtomicBool) -> Result<()> {
        let mut state = Reports::default();
        let mut pending = None;
        let interval = Duration::from_millis(400);
        let mut next_ping = Instant::now() + interval;
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            ensure!(
                platform::is_physical_console_session() == Some(true),
                "Windows desktop changed"
            );
            // Repeated key-downs and fractional scrolling can produce events without reports.
            if Instant::now() >= next_ping {
                self.expect("PING", "OK")?;
                next_ping = Instant::now() + interval;
            }
            let mut event = match pending.take().map(Ok).unwrap_or_else(|| {
                rx.recv_timeout(next_ping.saturating_duration_since(Instant::now()))
            }) {
                Ok(event) => event,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Err(RecvTimeoutError::Timeout) => continue,
            };
            // Combine adjacent moves only. A button, scroll or key delimits the movement.
            if let Event::Mouse(mask, x, y) = &mut event {
                if *mask == MOUSE_TYPE_MOVE || *mask == MOUSE_TYPE_MOVE_RELATIVE {
                    for _ in 0..64 {
                        match rx.try_recv() {
                            Ok(Event::Mouse(next, dx, dy)) if next == *mask => {
                                if next == MOUSE_TYPE_MOVE {
                                    *x = dx;
                                    *y = dy;
                                } else {
                                    *x = x.saturating_add(dx);
                                    *y = y.saturating_add(dy);
                                }
                            }
                            Ok(other) => {
                                pending = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            match event {
                Event::Key {
                    usage,
                    down,
                    press,
                    caps_lock,
                } => {
                    if caps_lock.is_some_and(|on| on != caps_lock_on()) {
                        self.send_key(&mut state, HID_CAPS_LOCK, true)?;
                        self.send_key(&mut state, HID_CAPS_LOCK, false)?;
                        if stop.load(Ordering::Acquire) {
                            return Ok(());
                        }
                    }
                    self.send_key(&mut state, usage, down)?;
                    if press {
                        self.send_key(&mut state, usage, false)?;
                    }
                }
                Event::Mouse(mask, x, y) => state.mouse(self, mask, x, y, stop)?,
            }
        }
    }
}

#[derive(Default)]
struct Reports {
    modifiers: u8,
    held: Vec<u8>,
    buttons: u8,
    absolute: Option<(u16, u16)>,
    wheel_remainder: i32,
}

impl Reports {
    fn key(&mut self, key: u8, down: bool) -> Option<[u8; 8]> {
        if (0xe0..=0xe7).contains(&key) {
            let bit = 1 << (key - 0xe0);
            if (self.modifiers & bit != 0) == down {
                return None;
            }
            if down {
                self.modifiers |= bit;
            } else {
                self.modifiers &= !bit;
            }
        } else {
            if self.held.contains(&key) == down {
                return None;
            }
            if down {
                self.held.push(key);
            } else {
                self.held.retain(|v| *v != key);
            }
        }
        let mut report = [0; 8];
        report[0] = self.modifiers;
        for (slot, usage) in report[2..].iter_mut().zip(&self.held) {
            *slot = *usage;
        }
        Some(report)
    }

    fn mouse(
        &mut self,
        serial: &mut Serial,
        mask: i32,
        x: i32,
        y: i32,
        stop: &AtomicBool,
    ) -> Result<()> {
        let kind = mask & MOUSE_TYPE_MASK;
        let mut wheel = 0;
        let (mut dx, mut dy) = (0, 0);
        match kind {
            MOUSE_TYPE_MOVE => {
                let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
                let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
                if width <= 0 || height <= 0 {
                    return Ok(());
                }
                self.absolute = Some((scale(x, width), scale(y, height)));
            }
            MOUSE_TYPE_MOVE_RELATIVE => {
                self.absolute = None;
                dx = x.clamp(-4096, 4096);
                dy = y.clamp(-4096, 4096);
            }
            MOUSE_TYPE_DOWN => self.buttons |= (mask >> 3) as u8 & 31,
            MOUSE_TYPE_UP => self.buttons &= !((mask >> 3) as u8 & 31),
            MOUSE_TYPE_WHEEL => wheel = y.clamp(-127, 127),
            MOUSE_TYPE_TRACKPAD => {
                self.wheel_remainder += y.clamp(-32767, 32767);
                wheel = (self.wheel_remainder / 120).clamp(-127, 127);
                self.wheel_remainder %= 120;
                if wheel == 0 {
                    return Ok(());
                }
            }
            _ => return Ok(()),
        }
        if let Some((px, py)) = self.absolute {
            let [xl, xh] = px.to_le_bytes();
            let [yl, yh] = py.to_le_bytes();
            serial.report('A', &[self.buttons, xl, xh, yl, yh, wheel as u8])
        } else {
            let steps = (dx.abs().max(dy.abs()) + 126) / 127;
            for remaining in (1..=steps.max(1)).rev() {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                let sx = dx / remaining;
                let sy = dy / remaining;
                serial.report('R', &[self.buttons, sx as u8, sy as u8, wheel as u8])?;
                dx -= sx;
                dy -= sy;
            }
            Ok(())
        }
    }
}

fn scale(position: i32, extent: i32) -> u16 {
    if extent <= 1 {
        return 0;
    }
    let max = i64::from(extent - 1);
    let position = i64::from(position).clamp(0, max);
    ((position * 32767 + max / 2) / max) as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use winreg::types::ToRegValue;

    #[test]
    fn caps_lock_follows_letters_without_a_separate_lock_key() {
        let mut event = KeyEvent::new();
        event.down = true;
        assert_eq!(letter_caps_lock(&rdev::Key::KeyA, &event), Some(false));
        event.modifiers.push(ControlKey::CapsLock.into());
        assert_eq!(letter_caps_lock(&rdev::Key::KeyA, &event), Some(true));
        assert_eq!(letter_caps_lock(&rdev::Key::ShiftLeft, &event), None);
        event.down = false;
        assert_eq!(letter_caps_lock(&rdev::Key::KeyA, &event), None);
    }

    #[test]
    fn auto_selects_only_a_single_live_cp210x_port() {
        let devices = [
            (r"\Device\Serial0", "COM1"),
            (r"\Device\Silabser0", "COM12"),
            (r"\Device\Silabser1", "COM3"),
        ];
        let detect = |n| {
            detect_port(
                devices
                    .iter()
                    .take(n)
                    .map(|(device, port)| Ok((device.to_string(), port.to_reg_value()))),
            )
        };
        assert!(detect(1).is_err());
        assert_eq!(detect(2).unwrap(), 12);
        assert!(detect(3).is_err());
    }

    #[test]
    fn releases_one_key_while_shift_stays_held() {
        let mut r = Reports::default();
        assert_eq!(r.key(0xe1, true), Some([2, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(r.key(4, true), Some([2, 0, 4, 0, 0, 0, 0, 0]));
        assert_eq!(r.key(4, false), Some([2, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(r.key(0xe1, false), Some([0; 8]));
    }

    #[test]
    fn primary_display_edges_match_hid_range() {
        assert_eq!(scale(-1, 1920), 0);
        assert_eq!(scale(0, 1920), 0);
        assert_eq!(scale(1919, 1920), 32767);
        assert_eq!(scale(1920, 1920), 32767);
        assert_eq!(scale(1080, 1080), 32767);
        assert_eq!(scale(0, 1), 0);
    }
}
