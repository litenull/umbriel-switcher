use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::TriggerKey;

// Linux evdev constants
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;

const KEY_LEFTMETA: u16 = 125;
const KEY_RIGHTMETA: u16 = 126;
const KEY_RIGHTALT: u16 = 100;
const KEY_F23: u16 = 193;

const REL_WHEEL: u16 = 0x08;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const BTN_MISC: u16 = 0x100;
const BTN_MOUSE_MAX: u16 = 0x11f;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    /// Trigger modifier has been held cleanly for `hold_delay_ms` with no other keys/clicks.
    Show,
    /// Trigger modifier was released while the switcher was active.
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldPhase {
    Idle,
    Arming { trigger_code: u16, since: Instant },
    Suppressed { trigger_code: u16 },
    Active { trigger_code: u16 },
}

struct OpenedDevice {
    name: String,
    is_keyboard: bool,
    file: File,
}

struct HoldMachine {
    trigger: TriggerKey,
    hold_delay: Duration,
    double_tap_window: Duration,
    phase: HoldPhase,
    /// Timestamp of the last clean solo tap (down+up with no other keys/clicks) of a trigger key.
    last_clean_tap: Option<(u16, Instant)>,
}

impl HoldMachine {
    fn new(trigger: TriggerKey, hold_delay: Duration, double_tap_window: Duration) -> Self {
        Self {
            trigger,
            hold_delay,
            double_tap_window,
            phase: HoldPhase::Idle,
            last_clean_tap: None,
        }
    }

    fn on_event(&mut self, ev: InputEvent, is_kbd: bool, now: Instant) -> Option<TriggerEvent> {
        match ev.type_ {
            EV_KEY => {
                // Pointer button cancels arming & clears any pending clean tap
                if ev.code >= BTN_MISC && ev.code <= BTN_MOUSE_MAX {
                    if ev.value == 1 {
                        self.last_clean_tap = None;
                        if let HoldPhase::Arming { trigger_code, .. } = self.phase {
                            self.phase = HoldPhase::Suppressed { trigger_code };
                        }
                    }
                    return None;
                }

                if !is_kbd {
                    return None;
                }

                if is_trigger_code(self.trigger, ev.code) {
                    match ev.value {
                        // Press
                        1 => {
                            if matches!(self.phase, HoldPhase::Idle) {
                                // Tap-then-hold: if this same trigger key was cleanly tapped
                                // within double_tap_window, open instantly (0ms)!
                                let is_double_tap = !self.double_tap_window.is_zero()
                                    && self
                                        .last_clean_tap
                                        .map(|(code, at)| {
                                            code == ev.code
                                                && now.saturating_duration_since(at)
                                                    <= self.double_tap_window
                                        })
                                        .unwrap_or(false);
                                self.last_clean_tap = None;

                                let instant = self.hold_delay.is_zero() || is_double_tap;
                                if instant {
                                    self.phase = HoldPhase::Active {
                                        trigger_code: ev.code,
                                    };
                                    return Some(TriggerEvent::Show);
                                }

                                self.phase = HoldPhase::Arming {
                                    trigger_code: ev.code,
                                    since: now,
                                };
                            }
                        }
                        // Release
                        0 => match self.phase {
                            HoldPhase::Active { trigger_code } if trigger_code == ev.code => {
                                self.phase = HoldPhase::Idle;
                                self.last_clean_tap = None;
                                return Some(TriggerEvent::Release);
                            }
                            HoldPhase::Arming { trigger_code, .. } if trigger_code == ev.code => {
                                // Clean solo tap! Remember it so a quick second press opens instantly.
                                self.phase = HoldPhase::Idle;
                                self.last_clean_tap = Some((ev.code, now));
                            }
                            HoldPhase::Suppressed { trigger_code } if trigger_code == ev.code => {
                                // Another key was used (e.g. Cmd+Arrow / Cmd+C) -> NOT a clean tap.
                                self.phase = HoldPhase::Idle;
                                self.last_clean_tap = None;
                            }
                            _ => {}
                        },
                        // Repeat (2) -> ignore
                        _ => {}
                    }
                } else if ev.value == 1 {
                    // Any other key pressed cancels arming & clears any pending clean tap
                    self.last_clean_tap = None;
                    if let HoldPhase::Arming { trigger_code, .. } = self.phase {
                        self.phase = HoldPhase::Suppressed { trigger_code };
                    }
                }
            }
            EV_REL => {
                if matches!(
                    ev.code,
                    REL_WHEEL | REL_HWHEEL | REL_WHEEL_HI_RES | REL_HWHEEL_HI_RES
                ) && ev.value != 0
                {
                    self.last_clean_tap = None;
                    if let HoldPhase::Arming { trigger_code, .. } = self.phase {
                        self.phase = HoldPhase::Suppressed { trigger_code };
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn poll_timer(&mut self, now: Instant) -> Option<TriggerEvent> {
        if let HoldPhase::Arming {
            trigger_code,
            since,
        } = self.phase
        {
            if now.saturating_duration_since(since) >= self.hold_delay {
                self.phase = HoldPhase::Active { trigger_code };
                self.last_clean_tap = None;
                return Some(TriggerEvent::Show);
            }
        }
        None
    }

    fn timeout_ms(&self, now: Instant) -> libc::c_int {
        match self.phase {
            HoldPhase::Arming { since, .. } => {
                let rem = self
                    .hold_delay
                    .saturating_sub(now.saturating_duration_since(since));
                if rem.is_zero() {
                    0
                } else {
                    rem.as_millis().min(50) as libc::c_int
                }
            }
            _ => 500,
        }
    }
}

pub struct InputMonitor {
    pub rx: Receiver<TriggerEvent>,
    /// Pipe read end signaled whenever a TriggerEvent is queued, so Wayland `poll()` wakes immediately.
    pub wake_fd: RawFd,
}

impl InputMonitor {
    pub fn spawn(
        trigger: TriggerKey,
        hold_delay_ms: u64,
        double_tap_window_ms: u64,
    ) -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err("failed to create wakeup pipe".to_string());
        }
        let read_fd = fds[0];
        let write_fd = fds[1];

        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("evdev-monitor".into())
            .spawn(move || {
                monitor_loop(
                    trigger,
                    Duration::from_millis(hold_delay_ms),
                    Duration::from_millis(double_tap_window_ms),
                    tx,
                    write_fd,
                );
                unsafe {
                    libc::close(write_fd);
                }
            })
            .map_err(|e| format!("failed to spawn evdev thread: {e}"))?;

        Ok(Self {
            rx,
            wake_fd: read_fd,
        })
    }

    pub fn drain_wake(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.wake_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.wake_fd);
        }
    }
}

fn emit(tx: &Sender<TriggerEvent>, wake_fd: RawFd, ev: TriggerEvent) {
    if tx.send(ev).is_ok() {
        let b = [1u8; 1];
        unsafe {
            libc::write(wake_fd, b.as_ptr() as *const libc::c_void, 1);
        }
    }
}

fn is_trigger_code(trigger: TriggerKey, code: u16) -> bool {
    match trigger {
        TriggerKey::LeftSuper => code == KEY_LEFTMETA,
        TriggerKey::RightSuper => code == KEY_RIGHTMETA,
        TriggerKey::RightAlt => code == KEY_RIGHTALT,
        TriggerKey::BothSuper => code == KEY_LEFTMETA || code == KEY_RIGHTMETA,
        TriggerKey::Copilot => code == KEY_F23 || code == KEY_RIGHTMETA,
    }
}

fn monitor_loop(
    trigger: TriggerKey,
    hold_delay: Duration,
    double_tap_window: Duration,
    tx: Sender<TriggerEvent>,
    wake_fd: RawFd,
) {
    let mut devices = open_input_devices();
    if devices.is_empty() {
        eprintln!(
            "umbriel-switcher: warning: could not open any /dev/input/event* devices. \
             Ensure your user is in the `input` group."
        );
    } else {
        let names: Vec<&str> = devices
            .iter()
            .filter(|d| d.is_keyboard)
            .map(|d| d.name.as_str())
            .collect();
        eprintln!("umbriel-switcher: watching keyboards: {names:?}");
    }

    let mut machine = HoldMachine::new(trigger, hold_delay, double_tap_window);
    let mut last_rescan = Instant::now();
    let ev_size = std::mem::size_of::<InputEvent>();

    loop {
        if last_rescan.elapsed() >= Duration::from_secs(15)
            && matches!(machine.phase, HoldPhase::Idle)
        {
            devices = open_input_devices();
            last_rescan = Instant::now();
        }

        let timeout_ms = machine.timeout_ms(Instant::now());

        let mut pollfds: Vec<libc::pollfd> = devices
            .iter()
            .map(|d| libc::pollfd {
                fd: d.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        if pollfds.is_empty() {
            thread::sleep(Duration::from_millis(500));
            devices = open_input_devices();
            continue;
        }

        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms) };

        let mut need_rescan = false;
        if rc > 0 {
            let mut raw = [0u8; 24 * 16];
            for (idx, pfd) in pollfds.iter().enumerate() {
                if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    need_rescan = true;
                    continue;
                }
                if pfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                let is_kbd = devices[idx].is_keyboard;
                loop {
                    match devices[idx].file.read(&mut raw) {
                        Ok(n) if n >= ev_size => {
                            let count = n / ev_size;
                            for i in 0..count {
                                let ev = unsafe {
                                    std::ptr::read_unaligned(
                                        raw.as_ptr().add(i * ev_size) as *const InputEvent
                                    )
                                };
                                if let Some(trig) = machine.on_event(ev, is_kbd, Instant::now()) {
                                    emit(&tx, wake_fd, trig);
                                }
                            }
                        }
                        Ok(_) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            need_rescan = true;
                            break;
                        }
                    }
                }
            }
        }

        if let Some(trig) = machine.poll_timer(Instant::now()) {
            emit(&tx, wake_fd, trig);
        }

        if need_rescan {
            devices = open_input_devices();
            last_rescan = Instant::now();
        }
    }
}

fn open_input_devices() -> Vec<OpenedDevice> {
    let mut kbds = Vec::new();
    let mut ptrs = Vec::new();

    let Ok(rd) = fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("event"))
                .unwrap_or(false)
        })
        .collect();
    entries.sort();

    for path in entries {
        let Ok(file) = open_nonblock(&path) else {
            continue;
        };
        let name = read_device_name(&path);
        let lower = name.to_ascii_lowercase();
        if lower.contains("ydotool") {
            continue;
        }
        let is_kbd = device_has_key(&path, KEY_LEFTMETA)
            || device_has_key(&path, KEY_RIGHTMETA)
            || device_has_key(&path, KEY_RIGHTALT);
        let is_ptr = device_has_rel(&path) || device_has_key(&path, BTN_MISC + 0x10); // BTN_LEFT = 0x110

        if is_kbd {
            kbds.push(OpenedDevice {
                name,
                is_keyboard: true,
                file,
            });
        } else if is_ptr {
            ptrs.push(OpenedDevice {
                name,
                is_keyboard: false,
                file,
            });
        }
    }

    // If keyd virtual keyboard is present, prefer it exclusively for keyboard events so we
    // never see duplicate/unmapped events from physical keyboards.
    let has_keyd = kbds
        .iter()
        .any(|d| d.name.eq_ignore_ascii_case("keyd virtual keyboard"));
    if has_keyd {
        kbds.retain(|d| d.name.eq_ignore_ascii_case("keyd virtual keyboard"));
    }

    kbds.extend(ptrs);
    kbds
}

fn open_nonblock(path: &PathBuf) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

fn read_device_name(dev_path: &PathBuf) -> String {
    let Some(ev_name) = dev_path.file_name().and_then(|n| n.to_str()) else {
        return String::new();
    };
    let sys = format!("/sys/class/input/{ev_name}/device/name");
    fs::read_to_string(sys)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn device_has_key(dev_path: &PathBuf, code: u16) -> bool {
    let Some(ev_name) = dev_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let sys = format!("/sys/class/input/{ev_name}/device/capabilities/key");
    let Ok(text) = fs::read_to_string(sys) else {
        return false;
    };
    bit_set_in_hex_mask(&text, code as usize)
}

fn device_has_rel(dev_path: &PathBuf) -> bool {
    let Some(ev_name) = dev_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let sys = format!("/sys/class/input/{ev_name}/device/capabilities/rel");
    let Ok(text) = fs::read_to_string(sys) else {
        return false;
    };
    bit_set_in_hex_mask(&text, REL_WHEEL as usize)
}

fn bit_set_in_hex_mask(mask: &str, bit: usize) -> bool {
    let words: Vec<u64> = mask
        .split_whitespace()
        .rev()
        .filter_map(|w| u64::from_str_radix(w, 16).ok())
        .collect();
    let bits_per_word = std::mem::size_of::<usize>() * 8;
    let word_idx = bit / bits_per_word;
    let bit_idx = bit % bits_per_word;
    words
        .get(word_idx)
        .map(|w| (w & (1u64 << bit_idx)) != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_ev(code: u16, value: i32) -> InputEvent {
        InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: EV_KEY,
            code,
            value,
        }
    }

    #[test]
    fn tap_then_hold_opens_instantly() {
        let mut m = HoldMachine::new(
            TriggerKey::LeftSuper,
            Duration::from_millis(200),
            Duration::from_millis(280),
        );
        let t0 = Instant::now();
        // Clean solo tap (down + up at 60ms)
        assert_eq!(m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0), None);
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 0), true, t0 + Duration::from_millis(60)),
            None
        );
        // Second press at 160ms -> instant Show!
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0 + Duration::from_millis(160)),
            Some(TriggerEvent::Show)
        );
        // Release -> Release
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 0), true, t0 + Duration::from_millis(500)),
            Some(TriggerEvent::Release)
        );
    }

    #[test]
    fn repeated_cmd_arrow_never_triggers_double_tap() {
        let mut m = HoldMachine::new(
            TriggerKey::LeftSuper,
            Duration::from_millis(200),
            Duration::from_millis(280),
        );
        let t0 = Instant::now();
        // Cmd + Right arrow
        assert_eq!(m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0), None);
        assert_eq!(
            m.on_event(key_ev(106, 1), true, t0 + Duration::from_millis(80)),
            None
        );
        assert_eq!(
            m.on_event(key_ev(106, 0), true, t0 + Duration::from_millis(110)),
            None
        );
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 0), true, t0 + Duration::from_millis(130)),
            None
        );
        // Immediately press Cmd again at 190ms -> must NOT instant-open!
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0 + Duration::from_millis(190)),
            None
        );
        // Still armed, not active yet at 300ms (only 110ms held)
        assert_eq!(m.poll_timer(t0 + Duration::from_millis(300)), None);
        // Fires normally after 200ms hold (at 390ms)
        assert_eq!(
            m.poll_timer(t0 + Duration::from_millis(390)),
            Some(TriggerEvent::Show)
        );
    }

    #[test]
    fn copilot_chord_triggers_and_releases_cleanly() {
        let mut m = HoldMachine::new(
            TriggerKey::Copilot,
            Duration::from_millis(0),
            Duration::from_millis(0),
        );
        let t0 = Instant::now();
        // Hardware Copilot macro sends LeftMeta + LeftShift + F23
        assert_eq!(m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0), None);
        assert_eq!(m.on_event(key_ev(42, 1), true, t0), None);
        assert_eq!(m.on_event(key_ev(KEY_F23, 1), true, t0), Some(TriggerEvent::Show));
        // Letter press while held does not cancel
        assert_eq!(
            m.on_event(key_ev(31, 1), true, t0 + Duration::from_millis(40)),
            None
        );
        // Release emits Release on F23 up
        assert_eq!(
            m.on_event(key_ev(KEY_F23, 0), true, t0 + Duration::from_millis(120)),
            Some(TriggerEvent::Release)
        );
        assert_eq!(m.on_event(key_ev(42, 0), true, t0 + Duration::from_millis(121)), None);
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 0), true, t0 + Duration::from_millis(122)),
            None
        );
    }

    #[test]
    fn zero_delay_right_super_triggers_immediately() {
        let mut m = HoldMachine::new(
            TriggerKey::RightSuper,
            Duration::from_millis(0),
            Duration::from_millis(0),
        );
        let t0 = Instant::now();
        // Left Super is ignored
        assert_eq!(m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0), None);
        // Right Super opens immediately on key down
        assert_eq!(
            m.on_event(key_ev(KEY_RIGHTMETA, 1), true, t0 + Duration::from_millis(10)),
            Some(TriggerEvent::Show)
        );
        // Pressing another key does not cancel Active
        assert_eq!(
            m.on_event(key_ev(31, 1), true, t0 + Duration::from_millis(20)),
            None
        );
        // Release emits Release
        assert_eq!(
            m.on_event(key_ev(KEY_RIGHTMETA, 0), true, t0 + Duration::from_millis(50)),
            Some(TriggerEvent::Release)
        );
    }

    #[test]
    fn key_between_taps_cancels_double_tap() {
        let mut m = HoldMachine::new(
            TriggerKey::LeftSuper,
            Duration::from_millis(200),
            Duration::from_millis(280),
        );
        let t0 = Instant::now();
        m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0);
        m.on_event(key_ev(KEY_LEFTMETA, 0), true, t0 + Duration::from_millis(40));
        // Type 'a' between taps
        m.on_event(key_ev(30, 1), true, t0 + Duration::from_millis(90));
        // Second Cmd press within 280ms does NOT instant-open
        assert_eq!(
            m.on_event(key_ev(KEY_LEFTMETA, 1), true, t0 + Duration::from_millis(140)),
            None
        );
    }
}
