//! Native read-only Valve Steam Controller (Triton, 4 back buttons: `L4`, `R4`, `L5`, `R5`)
//! HID back-button listener.
//!
//! Opens vendor HID endpoints (`VID 0x28DE`, `PID 0x1302..=0x1305`, `UsagePage 0xFF00`,
//! `Usage 0x0001`) via Win32 `CreateFileW(FILE_GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE)`
//! with overlapped `ReadFile`. This runs strictly read-only alongside Steam Input with zero
//! exclusive device lock and zero `SendInput`, allowing `L4`/`R4` to keep their in-game Steam
//! Input bindings untouched while `L5`/`R5` trigger Genshin Helper navigation actions via
//! tap / hold / optional double-tap gestures.

use gh_core::config::SteamControllerConfig;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows::Win32::UI::Input::{
    GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RID_DEVICE_INFO,
    RIDI_DEVICEINFO, RIDI_DEVICENAME, RIM_TYPEHID,
};
use windows::core::{HRESULT, PCWSTR};

/// Valve Corporation USB Vendor ID.
pub const VALVE_VID: u32 = 0x28DE;
/// Valve Steam Controller (Triton) Product IDs:
/// - `0x1302`: USB wired
/// - `0x1303`: Bluetooth LE
/// - `0x1304`: Proteus 2.4 GHz wireless dongle (4 slots `MI_02..MI_05`)
/// - `0x1305`: Nereid 2.4 GHz wireless dongle (4 slots `MI_02..MI_05`)
pub const TRITON_PIDS: [u32; 4] = [0x1302, 0x1303, 0x1304, 0x1305];
/// Vendor-defined HID Usage Page & Usage for Triton input state reports.
pub const TRITON_USAGE_PAGE: u16 = 0xFF00;
pub const TRITON_USAGE: u16 = 0x0001;
/// Triton controller state report IDs (`ID_TRITON_CONTROLLER_STATE*`).
pub const TRITON_STATE_REPORT_IDS: [u8; 3] = [0x42, 0x45, 0x47];

/// Digital back-button bitmasks in Triton's little-endian `u32` button field (`report[2..6]`).
/// Capacitive touch bits (`0x1000_0000`, `0x2000_0000`, etc.) are deliberately excluded.
pub const TRITON_HBUTTON_R4: u32 = 0x0000_0080;
pub const TRITON_LBUTTON_R5: u32 = 0x0000_0100;
pub const TRITON_HBUTTON_L4: u32 = 0x0002_0000;
pub const TRITON_LBUTTON_L5: u32 = 0x0004_0000;

/// Overlapped `ReadFile` buffer size (`>=` 54-byte dongle / 65-byte USB/BLE HID reports).
const HID_REPORT_BUF_LEN: usize = 128;
/// Maximum Win32 `WaitForMultipleObjects` handles (1 stop event + up to 63 endpoints).
const MAX_WAIT_ENDPOINTS: usize = 63;
/// Timer tick granularity when at least one HID endpoint is open (ms).
const ACTIVE_WAIT_MS: u32 = 25;
/// Idle poll timeout when no Steam Controller HID endpoint is currently connected (ms).
const IDLE_WAIT_MS: u32 = 2_000;
/// Hot-plug rescan cadence while disconnected vs connected.
const RESCAN_IDLE_INTERVAL: Duration = Duration::from_secs(3);
const RESCAN_CONNECTED_INTERVAL: Duration = Duration::from_secs(10);
/// Cap synchronous immediate-read drain per loop iteration to clear Windows HID ring buffer
/// (default 32 reports) without starving shutdown or timer ticks.
const MAX_IMMEDIATE_DRAIN: usize = 64;

/// Snapshot of the 4 digital back buttons parsed from a Triton HID state report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackButtonState {
    pub l4: bool,
    pub r4: bool,
    pub l5: bool,
    pub r5: bool,
}

/// Parses digital back-button states from a raw Steam Controller (Triton) HID input report.
///
/// Returns `None` for non-state reports (e.g. battery/heartbeat/status reports) or truncated
/// buffers shorter than 6 bytes.
pub fn parse_triton_back_buttons(report: &[u8]) -> Option<BackButtonState> {
    if report.len() < 6 || !TRITON_STATE_REPORT_IDS.contains(&report[0]) {
        return None;
    }
    let mask = u32::from_le_bytes([report[2], report[3], report[4], report[5]]);
    Some(BackButtonState {
        l4: (mask & TRITON_HBUTTON_L4) != 0,
        r4: (mask & TRITON_HBUTTON_R4) != 0,
        l5: (mask & TRITON_LBUTTON_L5) != 0,
        r5: (mask & TRITON_LBUTTON_R5) != 0,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackButton {
    L5 = 0,
    R5 = 1,
    L4 = 2,
    R4 = 3,
}

const ALL_BUTTONS: [BackButton; 4] = [
    BackButton::L5,
    BackButton::R5,
    BackButton::L4,
    BackButton::R4,
];

#[derive(Debug, Clone, Copy, Default)]
struct ButtonSlotState {
    is_down: bool,
    pressed_at_ms: u64,
    hold_fired: bool,
    suppressed_release: bool,
    pending_tap_at_ms: Option<u64>,
}

impl ButtonSlotState {
    fn cancel_gesture(&mut self) {
        self.pending_tap_at_ms = None;
        if self.is_down {
            self.suppressed_release = true;
            self.hold_fired = true;
        }
    }

    fn flush_tap(&mut self, now_ms: u64, double_tap_ms: u64, tap: &str, actions: &mut Vec<String>) {
        if let Some(prev_tap_ms) = self.pending_tap_at_ms
            && now_ms.saturating_sub(prev_tap_ms) >= double_tap_ms
        {
            self.pending_tap_at_ms = None;
            if !tap.is_empty() {
                actions.push(tap.to_owned());
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GestureMode {
    Single,
    ChordCandidate,
    Chord,
}

/// Pure deterministic gesture state machine for the 4 Steam Controller back buttons.
///
/// Supports per-button `tap`, `hold` (fires immediately once `hold_ms` elapses while held,
/// suppressing release `tap`), and optional `double_tap`. When `double_tap` is empty for a
/// button, `tap` fires immediately on release with zero extra delay.
/// If bound, the L5+R5 chord consumes both presses until both buttons are released.
#[derive(Debug, Clone)]
pub struct BackButtonGestureEngine {
    config: SteamControllerConfig,
    slots: [ButtonSlotState; 4],
    chord: ButtonSlotState,
}

impl BackButtonGestureEngine {
    pub fn new(config: SteamControllerConfig) -> Self {
        Self {
            config,
            slots: [ButtonSlotState::default(); 4],
            chord: ButtonSlotState::default(),
        }
    }

    pub fn update_config(&mut self, config: SteamControllerConfig) {
        self.config = config;
        // Avoid firing a surprise gesture for presses held across config reload.
        for slot in &mut self.slots {
            slot.cancel_gesture();
        }
        self.chord.cancel_gesture();
    }

    /// Returns the last observed button state across all 4 back buttons.
    pub fn current_state(&self) -> BackButtonState {
        BackButtonState {
            l5: self.slots[BackButton::L5 as usize].is_down,
            r5: self.slots[BackButton::R5 as usize].is_down,
            l4: self.slots[BackButton::L4 as usize].is_down,
            r4: self.slots[BackButton::R4 as usize].is_down,
        }
    }

    /// Advances the gesture state machine with a fresh `BackButtonState` sample at `now_ms`.
    ///
    /// When `active` is `false` (engine in standby or game/HUD not in foreground) or
    /// `config.enabled` is `false`, pending gestures are cleared and currently-held buttons are
    /// latched as suppressed so returning to the game never fires stale presses.
    pub fn update(&mut self, state: BackButtonState, now_ms: u64, active: bool) -> Vec<String> {
        let pressed_arr = [state.l5, state.r5, state.l4, state.r4];
        if !active || !self.config.enabled {
            for (slot, pressed) in self.slots.iter_mut().zip(pressed_arr) {
                slot.is_down = pressed;
                slot.hold_fired = pressed;
                slot.suppressed_release = pressed;
                slot.pending_tap_at_ms = None;
            }
            // Cancel dispatch, but keep consuming chord presses until both buttons are up.
            self.chord.is_down &= state.l5 || state.r5;
            self.chord.cancel_gesture();
            return Vec::new();
        }

        let mut actions = Vec::new();
        let chord_actions = (
            self.config.l5r5_tap.as_str(),
            self.config.l5r5_hold.as_str(),
            self.config.l5r5_double_tap.as_str(),
        );
        let chord_enabled = chord_actions != ("", "", "");
        let chord_was_down = self.chord.is_down;
        let chord_formed = chord_enabled && !chord_was_down && self.forms_chord(state, now_ms);
        for btn in ALL_BUTTONS {
            let idx = btn as usize;
            let pressed = pressed_arr[idx];
            let bindings = Self::actions_for(&self.config, btn);
            let slot = &mut self.slots[idx];
            if idx < 2 && (chord_was_down || chord_formed) {
                // No single gesture from these presses. An older, completed tap
                // still gets to expire normally while the chord is active.
                slot.flush_tap(now_ms, self.config.double_tap_ms, bindings.0, &mut actions);
                slot.is_down = pressed;
                slot.suppressed_release = pressed;
                slot.hold_fired = pressed;
            } else {
                let mode = if idx < 2 && chord_enabled {
                    GestureMode::ChordCandidate
                } else {
                    GestureMode::Single
                };
                Self::step_slot(
                    slot,
                    pressed,
                    bindings,
                    now_ms,
                    &self.config,
                    mode,
                    &mut actions,
                );
            }
        }
        if chord_enabled || chord_was_down {
            Self::step_slot(
                &mut self.chord,
                chord_formed || (chord_was_down && (state.l5 || state.r5)),
                chord_actions,
                now_ms,
                &self.config,
                GestureMode::Chord,
                &mut actions,
            );
        }
        actions
    }

    fn forms_chord(&self, state: BackButtonState, now_ms: u64) -> bool {
        let [l5, r5, ..] = &self.slots;
        if !state.l5 || !state.r5 {
            return false;
        }
        match (l5.is_down, r5.is_down) {
            (false, false) => true,
            (true, false) => {
                !l5.suppressed_release
                    && now_ms.saturating_sub(l5.pressed_at_ms) <= self.config.chord_ms
            }
            (false, true) => {
                !r5.suppressed_release
                    && now_ms.saturating_sub(r5.pressed_at_ms) <= self.config.chord_ms
            }
            (true, true) => false,
        }
    }

    fn step_slot(
        slot: &mut ButtonSlotState,
        pressed: bool,
        (tap_act, hold_act, dbl_act): (&str, &str, &str),
        now_ms: u64,
        config: &SteamControllerConfig,
        mode: GestureMode,
        actions: &mut Vec<String>,
    ) {
        if tap_act.is_empty() && hold_act.is_empty() && dbl_act.is_empty() {
            if mode == GestureMode::ChordCandidate && pressed && !slot.is_down {
                slot.pressed_at_ms = now_ms;
            }
            slot.suppressed_release &= pressed && slot.is_down && mode != GestureMode::Single;
            slot.is_down = pressed;
            slot.hold_fired = false;
            slot.pending_tap_at_ms = None;
            return;
        }

        let was_down = slot.is_down;
        if mode == GestureMode::ChordCandidate
            && was_down
            && (!pressed || now_ms.saturating_sub(slot.pressed_at_ms) > config.chord_ms)
            && slot.pending_tap_at_ms.take().is_some()
        {
            // Equality is still eligible for a chord (multiple reports can share a timestamp).
            slot.suppressed_release = true;
            actions.push(dbl_act.to_owned());
        }
        match (was_down, pressed) {
            // Rising edge: button pressed down
            (false, true) => {
                slot.is_down = true;
                slot.pressed_at_ms = now_ms;
                slot.hold_fired = false;
                slot.suppressed_release = false;

                if let Some(prev_tap_ms) = slot.pending_tap_at_ms.take() {
                    if !dbl_act.is_empty()
                        && now_ms.saturating_sub(prev_tap_ms) <= config.double_tap_ms
                    {
                        if mode == GestureMode::ChordCandidate {
                            // Keep the earlier tap intact until we can commit the pair.
                            slot.pending_tap_at_ms = Some(prev_tap_ms);
                        } else {
                            slot.suppressed_release = true;
                            actions.push(dbl_act.to_owned());
                        }
                    } else if !tap_act.is_empty() {
                        // Previous tap already aged past the double-tap window.
                        actions.push(tap_act.to_owned());
                    }
                }
            }
            // Held down: check hold threshold
            (true, true) => {
                if !slot.hold_fired
                    && !slot.suppressed_release
                    && !hold_act.is_empty()
                    && now_ms.saturating_sub(slot.pressed_at_ms) >= config.hold_ms
                {
                    slot.hold_fired = true;
                    slot.pending_tap_at_ms = None;
                    actions.push(hold_act.to_owned());
                }
            }
            // Falling edge: button released
            (true, false) => {
                slot.is_down = false;
                if !slot.hold_fired
                    && !slot.suppressed_release
                    && (!tap_act.is_empty() || (mode == GestureMode::Chord && !dbl_act.is_empty()))
                {
                    if dbl_act.is_empty() {
                        actions.push(tap_act.to_owned());
                    } else {
                        slot.pending_tap_at_ms = Some(now_ms);
                    }
                }
                slot.hold_fired = false;
                slot.suppressed_release = false;
            }
            // Idle: flush expired pending single-tap (when double-tap is configured)
            (false, false) => {
                slot.flush_tap(now_ms, config.double_tap_ms, tap_act, actions);
            }
        }
    }

    fn provisional_double_wait_ms(&self, now_ms: u64) -> u32 {
        if self.chord.is_down {
            return ACTIVE_WAIT_MS;
        }
        // A pending tap on a down slot can only be an uncommitted L5/R5 double tap.
        self.slots[..2]
            .iter()
            .filter(|slot| slot.is_down && slot.pending_tap_at_ms.is_some())
            .map(|slot| {
                self.config
                    .chord_ms
                    .saturating_add(1)
                    .saturating_sub(now_ms.saturating_sub(slot.pressed_at_ms))
            })
            .fold(u64::from(ACTIVE_WAIT_MS), u64::min) as u32
    }

    /// Evaluates hold and double-tap expiration timers using the last observed button state.
    pub fn poll_timers(&mut self, now_ms: u64, active: bool) -> Vec<String> {
        let cur = self.current_state();
        self.update(cur, now_ms, active)
    }

    fn actions_for(config: &SteamControllerConfig, btn: BackButton) -> (&str, &str, &str) {
        match btn {
            BackButton::L5 => (
                &config.l5_tap,
                &config.l5_hold,
                &config.l5_double_tap,
            ),
            BackButton::R5 => (
                &config.r5_tap,
                &config.r5_hold,
                &config.r5_double_tap,
            ),
            BackButton::L4 => (
                &config.l4_tap,
                &config.l4_hold,
                &config.l4_double_tap,
            ),
            BackButton::R4 => (
                &config.r4_tap,
                &config.r4_hold,
                &config.r4_double_tap,
            ),
        }
    }
}

/// Wrapper for Win32 `HANDLE` shared between the owner (`stop()`) and the HID worker thread.
#[derive(Clone, Copy)]
struct SendHandle(HANDLE);

// SAFETY: Win32 event `HANDLE`s (`CreateEventW` / `SetEvent` / `WaitForMultipleObjects`) are
// kernel synchronization objects designed for cross-thread signaling and waiting.
unsafe impl Send for SendHandle {}
// SAFETY: Same as `Send` — kernel event handles are thread-safe to signal/wait concurrently.
unsafe impl Sync for SendHandle {}

enum ReadStart {
    Immediate(usize),
    Pending,
    Error,
}

/// Single open read-only overlapped HID endpoint for a Triton controller slot.
///
/// `overlapped` and `buf` are heap-allocated (`Box`) so their addresses remain stable across
/// `Vec<HidEndpoint>` moves while the Windows kernel holds pointers for pending overlapped I/O.
struct HidEndpoint {
    path_w: Vec<u16>,
    file: HANDLE,
    event: HANDLE,
    overlapped: Box<OVERLAPPED>,
    buf: Box<[u8; HID_REPORT_BUF_LEN]>,
    pending: bool,
    engine: BackButtonGestureEngine,
    config_gen: u64,
}

impl HidEndpoint {
    fn open(path_w: Vec<u16>, config: SteamControllerConfig, config_gen: u64) -> Option<Self> {
        // SAFETY: `path_w` is NUL-terminated UTF-16 from `GetRawInputDeviceInfoW`.
        // Opened strictly read-only with full read/write sharing so Steam Input is unaffected.
        let file = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .ok()?;
        if file.is_invalid() {
            return None;
        }

        // SAFETY: Manual-reset unnamed event for overlapped `ReadFile` completion signaling.
        let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(ev) if !ev.is_invalid() => ev,
            _ => {
                // SAFETY: `file` is a valid handle owned exclusively by this function on error.
                let _ = unsafe { CloseHandle(file) };
                return None;
            }
        };

        let mut overlapped = Box::new(OVERLAPPED::default());
        overlapped.hEvent = event;

        Some(Self {
            path_w,
            file,
            event,
            overlapped,
            buf: Box::new([0u8; HID_REPORT_BUF_LEN]),
            pending: false,
            engine: BackButtonGestureEngine::new(config),
            config_gen,
        })
    }

    fn start_read(&mut self) -> ReadStart {
        *self.overlapped = OVERLAPPED::default();
        self.overlapped.hEvent = self.event;
        // SAFETY: `self.event` is a valid manual-reset event owned by `self`.
        let _ = unsafe { ResetEvent(self.event) };

        let mut bytes_read: u32 = 0;
        // SAFETY: `self.file`, `self.buf`, and `self.overlapped` remain pinned on the heap and
        // live until `Drop` cancels any pending overlapped I/O before deallocation.
        let res = unsafe {
            ReadFile(
                self.file,
                Some(&mut self.buf[..]),
                Some(&mut bytes_read),
                Some(&mut *self.overlapped),
            )
        };
        match res {
            Ok(()) => {
                self.pending = false;
                ReadStart::Immediate(bytes_read as usize)
            }
            Err(err) => {
                // SAFETY: Checking thread-local last error immediately after `ReadFile`.
                let last = unsafe { GetLastError() };
                if err.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) || last == ERROR_IO_PENDING
                {
                    self.pending = true;
                    ReadStart::Pending
                } else {
                    self.pending = false;
                    ReadStart::Error
                }
            }
        }
    }

    fn complete_read(&mut self) -> Option<usize> {
        let mut transferred: u32 = 0;
        // SAFETY: Called only after `self.event` became signaled for `self.overlapped`.
        let res = unsafe {
            GetOverlappedResult(self.file, &*self.overlapped, &mut transferred, false)
        };
        self.pending = false;
        res.ok().map(|()| transferred as usize)
    }

    fn sync_config(&mut self, shared_cfg: &Mutex<SteamControllerConfig>, current_gen: u64) {
        if self.config_gen != current_gen {
            let cfg = shared_cfg
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.engine.update_config(cfg);
            self.config_gen = current_gen;
        }
    }
}

impl Drop for HidEndpoint {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: Cancel and wait for pending overlapped I/O BEFORE `self.buf` and
            // `self.overlapped` are deallocated so Windows never writes into freed memory.
            let _ = unsafe { CancelIoEx(self.file, Some(&*self.overlapped)) };
            let mut transferred: u32 = 0;
            let _ = unsafe {
                GetOverlappedResult(self.file, &*self.overlapped, &mut transferred, true)
            };
            self.pending = false;
        }
        if !self.event.is_invalid() && !self.event.0.is_null() {
            // SAFETY: `self.event` is uniquely owned by `self`.
            let _ = unsafe { CloseHandle(self.event) };
            self.event = INVALID_HANDLE_VALUE;
        }
        if !self.file.is_invalid() && !self.file.0.is_null() {
            // SAFETY: `self.file` is uniquely owned by `self` and all I/O has completed.
            let _ = unsafe { CloseHandle(self.file) };
            self.file = INVALID_HANDLE_VALUE;
        }
    }
}

/// Enumerates all attached Steam Controller (Triton) vendor HID device paths (`UTF-16`, NUL-terminated).
fn enumerate_triton_device_paths() -> Vec<Vec<u16>> {
    let mut num_devices: u32 = 0;
    let elem_size = size_of::<RAWINPUTDEVICELIST>() as u32;
    // SAFETY: Standard two-pass Win32 `GetRawInputDeviceList` query.
    let rc = unsafe { GetRawInputDeviceList(None, &mut num_devices, elem_size) };
    if rc == u32::MAX || num_devices == 0 {
        return Vec::new();
    }

    let mut list = vec![RAWINPUTDEVICELIST::default(); num_devices as usize];
    // SAFETY: `list` has capacity for `num_devices` elements of `RAWINPUTDEVICELIST`.
    let count = unsafe {
        GetRawInputDeviceList(Some(list.as_mut_ptr()), &mut num_devices, elem_size)
    };
    if count == u32::MAX {
        return Vec::new();
    }

    let mut paths = Vec::new();
    for dev in list.iter().take(count as usize) {
        if dev.dwType != RIM_TYPEHID {
            continue;
        }
        let mut info = RID_DEVICE_INFO {
            cbSize: size_of::<RID_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        let mut info_size = size_of::<RID_DEVICE_INFO>() as u32;
        // SAFETY: `info` is properly sized with `cbSize` set for `RIDI_DEVICEINFO`.
        let info_rc = unsafe {
            GetRawInputDeviceInfoW(
                Some(dev.hDevice),
                RIDI_DEVICEINFO,
                Some((&mut info as *mut RID_DEVICE_INFO).cast::<c_void>()),
                &mut info_size,
            )
        };
        if info_rc == u32::MAX {
            continue;
        }
        // SAFETY: `dev.dwType == RIM_TYPEHID`, so the `hid` union variant is active.
        let hid = unsafe { info.Anonymous.hid };
        if hid.dwVendorId != VALVE_VID
            || !TRITON_PIDS.contains(&hid.dwProductId)
            || hid.usUsagePage != TRITON_USAGE_PAGE
            || hid.usUsage != TRITON_USAGE
        {
            continue;
        }

        let mut name_chars: u32 = 0;
        // SAFETY: Pass 1 retrieves required UTF-16 character count for `RIDI_DEVICENAME`.
        let _ = unsafe {
            GetRawInputDeviceInfoW(Some(dev.hDevice), RIDI_DEVICENAME, None, &mut name_chars)
        };
        if name_chars == 0 || name_chars > 4096 {
            continue;
        }
        let mut name_buf = vec![0u16; name_chars as usize + 1];
        let mut buf_chars = name_chars;
        // SAFETY: `name_buf` holds at least `buf_chars` UTF-16 code units plus trailing NUL.
        let name_rc = unsafe {
            GetRawInputDeviceInfoW(
                Some(dev.hDevice),
                RIDI_DEVICENAME,
                Some(name_buf.as_mut_ptr().cast::<c_void>()),
                &mut buf_chars,
            )
        };
        if name_rc == u32::MAX || name_rc == 0 {
            continue;
        }
        // Normalize to exact NUL-terminated UTF-16 slice for reliable path deduplication.
        if let Some(nul_pos) = name_buf.iter().position(|&c| c == 0) {
            name_buf.truncate(nul_pos + 1);
        } else {
            name_buf.push(0);
        }
        if !paths.contains(&name_buf) {
            paths.push(name_buf);
        }
    }
    paths
}

pub type SteamActionCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type SteamForegroundPredicate = Arc<dyn Fn() -> bool + Send + Sync>;

/// Background read-only HID listener for Valve Steam Controller (Triton) back buttons.
pub struct SteamControllerListener {
    config: Arc<Mutex<SteamControllerConfig>>,
    config_gen: Arc<AtomicU64>,
    active: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    stop_event: SendHandle,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl SteamControllerListener {
    /// Creates and starts a background read-only HID listener thread.
    ///
    /// - `initial_config`: initial `SteamControllerConfig` (from `config.json`).
    /// - `initial_active`: whether the engine starts active (not in standby).
    /// - `is_foreground`: predicate returning `true` when Genshin Impact or the HUD is active.
    /// - `on_action`: callback invoked with action names like `"nav_mark"`, `"nav_next"`,
    ///   `"nav_guide"`, `"nav_prev"`.
    pub fn start(
        initial_config: SteamControllerConfig,
        initial_active: bool,
        is_foreground: SteamForegroundPredicate,
        on_action: SteamActionCallback,
    ) -> Self {
        // SAFETY: Unnamed manual-reset event used to wake `WaitForMultipleObjects` on shutdown.
        let stop_event_handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .unwrap_or(INVALID_HANDLE_VALUE);
        let stop_event = SendHandle(stop_event_handle);

        let config = Arc::new(Mutex::new(initial_config));
        let config_gen = Arc::new(AtomicU64::new(0));
        let active = Arc::new(AtomicBool::new(initial_active));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let worker = if !stop_event_handle.is_invalid() && !stop_event_handle.0.is_null() {
            let cfg_c = Arc::clone(&config);
            let gen_c = Arc::clone(&config_gen);
            let act_c = Arc::clone(&active);
            let stop_c = Arc::clone(&stop_flag);
            thread::Builder::new()
                .name("gh-steam-hid".to_owned())
                .spawn(move || {
                    hid_worker_loop(
                        cfg_c,
                        gen_c,
                        act_c,
                        stop_c,
                        stop_event,
                        is_foreground,
                        on_action,
                    );
                })
                .ok()
        } else {
            None
        };

        Self {
            config,
            config_gen,
            active,
            stop_flag,
            stop_event,
            worker: Mutex::new(worker),
        }
    }

    /// Enables or disables action dispatching (e.g. engine standby toggle).
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// Live-updates the button mapping / timing config without restarting the HID thread.
    pub fn update_config(&self, new_cfg: SteamControllerConfig) {
        *self.config.lock().unwrap_or_else(|e| e.into_inner()) = new_cfg;
        self.config_gen.fetch_add(1, Ordering::Release);
    }

    /// Signals the background HID thread to stop, cancels all overlapped reads, and joins it.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if !self.stop_event.0.is_invalid() && !self.stop_event.0.0.is_null() {
            // SAFETY: `self.stop_event` stays valid until `Drop` after the worker is joined.
            let _ = unsafe { SetEvent(self.stop_event.0) };
        }
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(jh) = handle {
            let _ = jh.join();
        }
    }
}

impl Drop for SteamControllerListener {
    fn drop(&mut self) {
        self.stop();
        if !self.stop_event.0.is_invalid() && !self.stop_event.0.0.is_null() {
            // SAFETY: Worker thread has already been joined by `self.stop()`.
            let _ = unsafe { CloseHandle(self.stop_event.0) };
            self.stop_event = SendHandle(INVALID_HANDLE_VALUE);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn hid_worker_loop(
    config: Arc<Mutex<SteamControllerConfig>>,
    config_gen: Arc<AtomicU64>,
    active_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    stop_event: SendHandle,
    is_foreground: SteamForegroundPredicate,
    on_action: SteamActionCallback,
) {
    let origin = Instant::now();
    let mut endpoints: Vec<HidEndpoint> = Vec::new();
    let mut last_scan = Instant::now();
    let mut need_rescan = true;

    let dispatch_actions = |actions: Vec<String>| {
        for act in actions {
            if !act.is_empty() {
                on_action(&act);
            }
        }
    };

    let is_dispatch_active = |cfg: &Mutex<SteamControllerConfig>| -> bool {
        if !active_flag.load(Ordering::Acquire) {
            return false;
        }
        let enabled = cfg.lock().unwrap_or_else(|e| e.into_inner()).enabled;
        enabled && is_foreground()
    };

    // Drains any immediately queued HID packets until an overlapped read is pending.
    // Returns `false` if the endpoint errored (disconnected) or never reached pending state.
    let arm_read = |ep: &mut HidEndpoint, can_fire: bool| -> bool {
        for _ in 0..MAX_IMMEDIATE_DRAIN {
            match ep.start_read() {
                ReadStart::Pending => return true,
                ReadStart::Immediate(m) => {
                    let t_ms = origin.elapsed().as_millis() as u64;
                    if let Some(btn) = parse_triton_back_buttons(&ep.buf[..m]) {
                        let acts = ep.engine.update(btn, t_ms, can_fire);
                        dispatch_actions(acts);
                    }
                }
                ReadStart::Error => return false,
            }
        }
        matches!(ep.start_read(), ReadStart::Pending)
    };

    while !stop_flag.load(Ordering::Acquire) {
        let cur_gen = config_gen.load(Ordering::Acquire);
        let scan_interval = if endpoints.is_empty() {
            RESCAN_IDLE_INTERVAL
        } else {
            RESCAN_CONNECTED_INTERVAL
        };
        if need_rescan || last_scan.elapsed() >= scan_interval {
            last_scan = Instant::now();
            need_rescan = false;
            let cfg_snap = config.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if cfg_snap.enabled {
                let paths = enumerate_triton_device_paths();
                for path in paths {
                    if endpoints.len() >= MAX_WAIT_ENDPOINTS {
                        break;
                    }
                    if endpoints.iter().any(|ep| ep.path_w == path) {
                        continue;
                    }
                    if let Some(mut ep) = HidEndpoint::open(path, cfg_snap.clone(), cur_gen) {
                        // Drain stale pre-open HID ring buffer with `can_fire = false` so
                        // old buffered presses never trigger on connect.
                        if arm_read(&mut ep, false) {
                            endpoints.push(ep);
                        }
                    }
                }
            } else if !endpoints.is_empty() {
                endpoints.clear();
            }
        }

        // Build wait handle array: index 0 = stop_event, indices 1.. = open HID endpoints.
        let mut handles = Vec::with_capacity(1 + endpoints.len());
        handles.push(stop_event.0);
        for ep in &endpoints {
            handles.push(ep.event);
        }

        let wait_ms = if endpoints.is_empty() {
            IDLE_WAIT_MS
        } else {
            let now_ms = origin.elapsed().as_millis() as u64;
            endpoints
                .iter()
                .map(|ep| ep.engine.provisional_double_wait_ms(now_ms))
                .fold(ACTIVE_WAIT_MS, u32::min)
        };
        // SAFETY: `handles` contains valid kernel event handles (`1..=64`).
        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
        if stop_flag.load(Ordering::Acquire) || wait_res == WAIT_OBJECT_0 {
            break;
        }

        let now_ms = origin.elapsed().as_millis() as u64;
        let cur_gen = config_gen.load(Ordering::Acquire);
        let can_fire = is_dispatch_active(&config);

        if let Some(ep_offset) = wait_res.0.checked_sub(WAIT_OBJECT_0.0 + 1)
            && (ep_offset as usize) < endpoints.len()
        {
            let ep_idx = ep_offset as usize;
            let mut ep_failed = false;

            if let Some(ep) = endpoints.get_mut(ep_idx) {
                ep.sync_config(&config, cur_gen);
                if let Some(n) = ep.complete_read() {
                    if let Some(btn) = parse_triton_back_buttons(&ep.buf[..n]) {
                        let acts = ep.engine.update(btn, now_ms, can_fire);
                        dispatch_actions(acts);
                    }
                    if !arm_read(ep, can_fire) {
                        ep_failed = true;
                    }
                } else {
                    ep_failed = true;
                }
            }

            if ep_failed {
                endpoints.remove(ep_idx);
                need_rescan = true;
            }
        } else if wait_res != WAIT_TIMEOUT {
            // Unexpected wait failure: drop endpoints and rescan cleanly.
            endpoints.clear();
            need_rescan = true;
        }

        // Tick hold & double-tap expiration timers across all endpoints.
        for ep in &mut endpoints {
            ep.sync_config(&config, cur_gen);
            let acts = ep.engine.poll_timers(now_ms, can_fire);
            dispatch_actions(acts);
        }
    }

    // Explicitly drop endpoints so all overlapped I/O is cancelled before thread exit.
    drop(endpoints);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_triton_report(report_id: u8, buttons: u32) -> [u8; 54] {
        let mut pkt = [0u8; 54];
        pkt[0] = report_id;
        pkt[1] = 0x2A; // seq_num
        pkt[2..6].copy_from_slice(&buttons.to_le_bytes());
        pkt
    }

    #[test]
    fn parses_triton_back_buttons_and_ignores_touch_and_other_reports() {
        // Idle packet with capacitive grip touch bits set (must NOT trigger any back button).
        let touch_only = make_triton_report(0x42, 0x3110_0000);
        assert_eq!(
            parse_triton_back_buttons(&touch_only),
            Some(BackButtonState::default())
        );

        // Verified hardware captures: L5 = 0x0004_0000, R5 = 0x0000_0100
        let l5_pkt = make_triton_report(0x42, TRITON_LBUTTON_L5);
        assert_eq!(
            parse_triton_back_buttons(&l5_pkt),
            Some(BackButtonState {
                l5: true,
                ..Default::default()
            })
        );

        let r5_pkt = make_triton_report(0x42, TRITON_LBUTTON_R5);
        assert_eq!(
            parse_triton_back_buttons(&r5_pkt),
            Some(BackButtonState {
                r5: true,
                ..Default::default()
            })
        );

        // BLE (0x45) and Timestamp (0x47) state reports with L4 + R4 combined.
        let combo_ble = make_triton_report(0x45, TRITON_HBUTTON_L4 | TRITON_HBUTTON_R4);
        assert_eq!(
            parse_triton_back_buttons(&combo_ble),
            Some(BackButtonState {
                l4: true,
                r4: true,
                ..Default::default()
            })
        );
        let ts_pkt = make_triton_report(0x47, TRITON_LBUTTON_L5 | TRITON_LBUTTON_R5);
        assert_eq!(
            parse_triton_back_buttons(&ts_pkt),
            Some(BackButtonState {
                l5: true,
                r5: true,
                ..Default::default()
            })
        );

        // Non-state reports and truncated packets are rejected.
        let status_pkt = make_triton_report(0x7B, TRITON_LBUTTON_L5);
        assert_eq!(parse_triton_back_buttons(&status_pkt), None);
        assert_eq!(parse_triton_back_buttons(&[0x42, 0x01, 0x00]), None);
    }

    #[test]
    fn default_mapping_l5_and_r5_tap_and_hold_leave_l4_r4_untouched() {
        let mut engine = BackButtonGestureEngine::new(SteamControllerConfig::default());
        let idle = BackButtonState::default();
        let l5 = BackButtonState {
            l5: true,
            ..Default::default()
        };
        let r5 = BackButtonState {
            r5: true,
            ..Default::default()
        };
        let l4_r4 = BackButtonState {
            l4: true,
            r4: true,
            ..Default::default()
        };

        // L4 & R4 are unbound by default -> never fire on tap or long hold.
        assert!(engine.update(l4_r4, 100, true).is_empty());
        assert!(engine.update(l4_r4, 1000, true).is_empty());
        assert!(engine.update(idle, 1100, true).is_empty());

        // L5 tap (< 350ms) -> immediate `nav_mark` on release.
        assert!(engine.update(l5, 2000, true).is_empty());
        assert!(engine.update(l5, 2120, true).is_empty());
        assert_eq!(engine.update(idle, 2150, true), vec!["nav_mark"]);

        // L5 hold (>= 350ms) -> `nav_next` fires at threshold, release does NOT double-fire tap.
        assert!(engine.update(l5, 3000, true).is_empty());
        assert!(engine.update(l5, 3349, true).is_empty());
        assert_eq!(engine.update(l5, 3350, true), vec!["nav_next"]);
        assert!(engine.update(l5, 3600, true).is_empty());
        assert!(engine.update(idle, 3650, true).is_empty());

        // R5 tap (< 350ms) -> immediate `nav_guide` on release.
        assert!(engine.update(r5, 4000, true).is_empty());
        assert_eq!(engine.update(idle, 4120, true), vec!["nav_guide"]);

        // R5 hold (>= 350ms via poll_timers with no new packets) -> `nav_prev`.
        assert!(engine.update(r5, 5000, true).is_empty());
        assert!(engine.poll_timers(5300, true).is_empty());
        assert_eq!(engine.poll_timers(5350, true), vec!["nav_prev"]);
        assert!(engine.update(idle, 5500, true).is_empty());
    }

    #[test]
    fn double_tap_gesture_and_single_tap_fallback_work() {
        let cfg = SteamControllerConfig {
            l5_double_tap: "nav_undo".to_owned(),
            double_tap_ms: 250,
            ..Default::default()
        };
        let mut engine = BackButtonGestureEngine::new(cfg);

        let idle = BackButtonState::default();
        let l5 = BackButtonState {
            l5: true,
            ..Default::default()
        };

        // Single tap waits for double_tap_ms before firing `nav_mark`.
        assert!(engine.update(l5, 100, true).is_empty());
        assert!(engine.update(idle, 180, true).is_empty());
        assert!(engine.poll_timers(400, true).is_empty());
        assert_eq!(engine.poll_timers(430, true), vec!["nav_mark"]);

        // Double tap within 250ms fires `nav_undo` immediately on 2nd press, nothing on release.
        assert!(engine.update(l5, 1000, true).is_empty());
        assert!(engine.update(idle, 1060, true).is_empty());
        assert_eq!(engine.update(l5, 1180, true), vec!["nav_undo"]);
        assert!(engine.update(l5, 1600, true).is_empty()); // suppressed hold too
        assert!(engine.update(idle, 1650, true).is_empty());
    }

    #[test]
    fn inactive_or_unfocused_suppresses_and_does_not_leak_held_presses() {
        let mut engine = BackButtonGestureEngine::new(SteamControllerConfig::default());
        let idle = BackButtonState::default();
        let l5 = BackButtonState {
            l5: true,
            ..Default::default()
        };

        // Pressed while game is NOT in foreground -> must not fire.
        assert!(engine.update(l5, 100, false).is_empty());
        assert!(engine.update(l5, 600, false).is_empty());
        // Game regains focus while L5 is still physically held -> still suppressed until released.
        assert!(engine.update(l5, 700, true).is_empty());
        assert!(engine.update(idle, 750, true).is_empty());

        // Fresh press once focused works normally.
        assert!(engine.update(l5, 900, true).is_empty());
        assert_eq!(engine.update(idle, 980, true), vec!["nav_mark"]);
    }

    #[test]
    fn r5_guide_source_double_tap_preserves_single_tap_and_l5() {
        let mut engine = BackButtonGestureEngine::new(SteamControllerConfig {
            r5_double_tap: "nav_guide_source".to_owned(),
            double_tap_ms: 250,
            ..Default::default()
        });
        let idle = BackButtonState::default();
        let r5 = BackButtonState { r5: true, ..idle };
        let l5 = BackButtonState { l5: true, ..idle };
        assert!(engine.update(r5, 100, true).is_empty());
        assert!(engine.update(idle, 150, true).is_empty());
        assert_eq!(engine.update(r5, 200, true), vec!["nav_guide_source"]);
        assert!(engine.poll_timers(600, true).is_empty());
        assert!(engine.update(idle, 610, true).is_empty());
        assert!(engine.update(r5, 640, true).is_empty());
        assert!(engine.update(idle, 690, true).is_empty());
        assert!(engine.poll_timers(939, true).is_empty());
        assert_eq!(engine.poll_timers(940, true), vec!["nav_guide"]);
        assert!(engine.update(l5, 1000, true).is_empty());
        assert_eq!(engine.update(idle, 1060, true), vec!["nav_mark"]);
        assert!(engine.update(l5, 1100, true).is_empty());
        assert_eq!(engine.poll_timers(1450, true), vec!["nav_next"]);
        assert!(engine.update(idle, 1500, true).is_empty());

        for (buttons, ms) in [(r5, 1600), (idle, 1650), (r5, 1700)] {
            assert!(engine.update(buttons, ms, false).is_empty());
        }
        assert!(engine.poll_timers(2100, true).is_empty());
        assert!(engine.update(idle, 2150, true).is_empty());
        assert!(engine.poll_timers(2500, true).is_empty());
    }

    fn chord_config(json: &str) -> SteamControllerConfig {
        serde_json::from_str(json).unwrap()
    }

    fn lr(mask: u8) -> BackButtonState {
        BackButtonState {
            l5: mask & 1 != 0,
            r5: mask & 2 != 0,
            l4: mask & 4 != 0,
            r4: mask & 8 != 0,
        }
    }

    #[test]
    fn chord_tap_waits_for_both_releases_and_swallows_represses() {
        for (first, last) in [(0, 1), (1, 2), (2, 1)] {
            let mut engine = BackButtonGestureEngine::new(chord_config(r#"{"l5r5_tap":"chord"}"#));
            for (ms, mask) in [(100, first), (180, 3), (200, last), (210, 3), (220, last)] {
                assert!(engine.update(lr(mask), ms, true).is_empty());
            }
            assert_eq!(engine.update(lr(0), 230, true), ["chord"]);
            assert!(engine.poll_timers(600, true).is_empty());
        }
    }

    #[test]
    fn chord_cancels_both_candidates_but_preserves_their_earlier_taps() {
        let mut engine = BackButtonGestureEngine::new(chord_config(
            r#"{"l5r5_tap":"chord","l5_double_tap":"l5_double","r5_double_tap":"r5_double"}"#,
        ));
        for (ms, mask) in [(0, 1), (10, 0), (20, 2), (30, 0), (100, 1), (180, 3)] {
            assert!(engine.update(lr(mask), ms, true).is_empty(), "{ms}");
        }
        assert!(engine.update(lr(1), 200, true).is_empty());
        assert_eq!(engine.poll_timers(310, true), ["nav_mark"]);
        assert_eq!(engine.poll_timers(330, true), ["nav_guide"]);
        assert_eq!(engine.update(lr(0), 400, true), ["chord"]);
        assert!(engine.poll_timers(1000, true).is_empty());
    }

    #[test]
    fn single_double_tap_resolves_on_release_or_when_overlap_is_no_longer_possible() {
        for (next_ms, mask) in [(130, 0), (181, 3)] {
            let mut engine = BackButtonGestureEngine::new(chord_config(
                r#"{"l5r5_tap":"chord","l5_double_tap":"l5_double"}"#,
            ));
            for (ms, mask) in [(0, 1), (10, 0), (100, 1), (129, 1)] {
                assert!(engine.update(lr(mask), ms, true).is_empty(), "{ms}");
            }
            assert_eq!(engine.update(lr(mask), next_ms, true), ["l5_double"]);
            let expected: &[&str] = if mask == 3 { &["nav_guide"] } else { &[] };
            assert_eq!(engine.update(lr(0), 250, true), expected);
        }
    }

    #[test]
    fn double_tap_timeout_wakes_at_first_unambiguous_tick() {
        let mut engine = BackButtonGestureEngine::new(chord_config(
            r#"{"l5r5_tap":"chord","l5_double_tap":"l5_double"}"#,
        ));
        for (ms, mask) in [(0, 1), (10, 0), (100, 1)] {
            assert!(engine.update(lr(mask), ms, true).is_empty());
        }
        assert_eq!(engine.provisional_double_wait_ms(100), ACTIVE_WAIT_MS);
        assert_eq!(engine.provisional_double_wait_ms(175), 6);
        assert!(engine.poll_timers(180, true).is_empty());
        assert_eq!(engine.provisional_double_wait_ms(180), 1);
        // A report after the timer tick may still share its timestamp.
        assert!(engine.update(lr(3), 180, true).is_empty());
        assert_eq!(engine.provisional_double_wait_ms(181), ACTIVE_WAIT_MS);
        assert_eq!(engine.update(lr(0), 200, true), ["chord"]);
    }

    #[test]
    fn chord_double_tap_only_binding_fires_on_second_formation() {
        let mut engine = BackButtonGestureEngine::new(chord_config(
            r#"{"l5r5_double_tap":"chord_double","l5_tap":"","l5_hold":""}"#,
        ));
        for (ms, mask) in [(0, 1), (10, 3), (30, 0), (100, 2)] {
            assert!(engine.update(lr(mask), ms, true).is_empty());
        }
        assert_eq!(engine.update(lr(3), 110, true), ["chord_double"]);
        assert!(engine.update(lr(0), 150, true).is_empty());
        assert!(engine.poll_timers(500, true).is_empty());
    }

    #[test]
    fn resetting_mid_chord_cancels_the_gesture_until_both_buttons_are_up() {
        let cfg = chord_config(r#"{"l5r5_tap":"chord","l5r5_hold":"chord_hold","hold_ms":120}"#);
        for reset_config in [false, true] {
            let mut engine = BackButtonGestureEngine::new(cfg.clone());
            assert!(engine.update(lr(3), 100, true).is_empty());
            if reset_config {
                engine.update_config(cfg.clone());
            } else {
                assert!(engine.poll_timers(120, false).is_empty());
            }
            for (ms, mask) in [(300, 1), (310, 3), (450, 3), (500, 0), (600, 3)] {
                assert!(engine.update(lr(mask), ms, true).is_empty(), "{ms}");
            }
            assert_eq!(engine.update(lr(0), 650, true), ["chord"]);
        }
    }

    #[test]
    fn unbound_button_held_across_focus_cannot_start_a_chord() {
        let mut engine = BackButtonGestureEngine::new(chord_config(
            r#"{"l5r5_tap":"chord","l5_tap":"","l5_hold":""}"#,
        ));
        assert!(engine.update(lr(1), 0, false).is_empty());
        assert!(engine.update(lr(1), 10, true).is_empty());
        assert!(engine.update(lr(3), 20, true).is_empty());
        assert_eq!(engine.update(lr(0), 30, true), ["nav_guide"]);
    }

    // Frozen update logic from 868cf9d. Keep it independent of step_slot / chord arbitration.
    impl BackButtonGestureEngine {
        fn legacy_update(
            &mut self,
            state: BackButtonState,
            now_ms: u64,
            active: bool,
        ) -> Vec<String> {
            let pressed_arr = [state.l5, state.r5, state.l4, state.r4];
            if !active || !self.config.enabled {
                for (slot, pressed) in self.slots.iter_mut().zip(pressed_arr) {
                    slot.is_down = pressed;
                    slot.hold_fired = pressed;
                    slot.suppressed_release = pressed;
                    slot.pending_tap_at_ms = None;
                }
                return Vec::new();
            }

            let mut actions = Vec::new();
            for btn in ALL_BUTTONS {
                let idx = btn as usize;
                let pressed = pressed_arr[idx];
                let (tap_act, hold_act, dbl_act) = Self::actions_for(&self.config, btn);
                let slot = &mut self.slots[idx];

                if tap_act.is_empty() && hold_act.is_empty() && dbl_act.is_empty() {
                    slot.is_down = pressed;
                    slot.hold_fired = false;
                    slot.suppressed_release = false;
                    slot.pending_tap_at_ms = None;
                    continue;
                }

                let was_down = slot.is_down;
                match (was_down, pressed) {
                    // Rising edge: button pressed down
                    (false, true) => {
                        slot.is_down = true;
                        slot.pressed_at_ms = now_ms;
                        slot.hold_fired = false;
                        slot.suppressed_release = false;

                        if let Some(prev_tap_ms) = slot.pending_tap_at_ms.take() {
                            if !dbl_act.is_empty()
                                && now_ms.saturating_sub(prev_tap_ms) <= self.config.double_tap_ms
                            {
                                slot.suppressed_release = true;
                                actions.push(dbl_act.to_owned());
                            } else if !tap_act.is_empty() {
                                // Previous tap already aged past the double-tap window.
                                actions.push(tap_act.to_owned());
                            }
                        }
                    }
                    // Held down: check hold threshold
                    (true, true) => {
                        if !slot.hold_fired
                            && !slot.suppressed_release
                            && !hold_act.is_empty()
                            && now_ms.saturating_sub(slot.pressed_at_ms) >= self.config.hold_ms
                        {
                            slot.hold_fired = true;
                            slot.pending_tap_at_ms = None;
                            actions.push(hold_act.to_owned());
                        }
                    }
                    // Falling edge: button released
                    (true, false) => {
                        slot.is_down = false;
                        if !slot.hold_fired && !slot.suppressed_release && !tap_act.is_empty() {
                            if dbl_act.is_empty() {
                                actions.push(tap_act.to_owned());
                            } else {
                                slot.pending_tap_at_ms = Some(now_ms);
                            }
                        }
                        slot.hold_fired = false;
                        slot.suppressed_release = false;
                    }
                    // Idle: flush expired pending single-tap (when double-tap is configured)
                    (false, false) => {
                        if let Some(prev_tap_ms) = slot.pending_tap_at_ms
                            && now_ms.saturating_sub(prev_tap_ms) >= self.config.double_tap_ms
                        {
                            slot.pending_tap_at_ms = None;
                            if !tap_act.is_empty() {
                                actions.push(tap_act.to_owned());
                            }
                        }
                    }
                }
            }
            actions
        }
    }

    fn next_word(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        *seed >> 32
    }

    #[test]
    fn unbound_chord_matches_legacy_over_generated_reports() {
        let mut seed = 0x5ca1_ab1e;
        let bindings = |mask, action: &str| {
            if mask & 1u64 == 0 {
                String::new()
            } else {
                action.to_owned()
            }
        };
        for trial in 0..96 {
            let bits = next_word(&mut seed);
            let cfg = SteamControllerConfig {
                enabled: trial % 8 != 0,
                hold_ms: [120, 350, 2000][trial % 3],
                double_tap_ms: [100, 300, 1000][trial % 3],
                l5_tap: bindings(bits, "l5_tap"),
                l5_hold: bindings(bits >> 1, "l5_hold"),
                l5_double_tap: bindings(bits >> 2, "l5_double"),
                r5_tap: bindings(bits >> 3, "r5_tap"),
                r5_hold: bindings(bits >> 4, "r5_hold"),
                r5_double_tap: bindings(bits >> 5, "r5_double"),
                l4_tap: bindings(bits >> 6, "l4_tap"),
                l4_hold: bindings(bits >> 7, "l4_hold"),
                l4_double_tap: bindings(bits >> 8, "l4_double"),
                r4_tap: bindings(bits >> 9, "r4_tap"),
                r4_hold: bindings(bits >> 10, "r4_hold"),
                r4_double_tap: bindings(bits >> 11, "r4_double"),
                ..Default::default()
            };
            let mut reference = BackButtonGestureEngine::new(cfg.clone());
            let mut engine = BackButtonGestureEngine::new(cfg);
            let (mut now, mut mask) = (0, 0);
            for report in 0..256 {
                let word = next_word(&mut seed);
                now += [0, 1, 25, 30, 80, 119, 120, 299, 300, 2000][word as usize % 10];
                if word & 0x10 == 0 {
                    mask = (word >> 8) as u8 & 15;
                }
                let state = lr(mask);
                let active = word & 0x60 != 0;
                assert_eq!(
                    engine.update(state, now, active),
                    reference.legacy_update(state, now, active),
                    "trial {trial}, report {report}, t={now}, mask={mask}, active={active}"
                );
                assert_eq!(engine.current_state(), state);
            }
        }
    }

    #[test]
    fn generated_chords_emit_one_gesture_without_single_button_leaks() {
        let mut seed = 0x91ce_0080;
        for trial in 0..512 {
            let chord_ms = 30 + next_word(&mut seed) % 90;
            let hold_ms = 120 + next_word(&mut seed) % 150;
            let mut engine = BackButtonGestureEngine::new(SteamControllerConfig {
                chord_ms,
                hold_ms,
                l5_double_tap: "l5_double".to_owned(),
                r5_double_tap: "r5_double".to_owned(),
                l5r5_tap: "chord_tap".to_owned(),
                l5r5_hold: "chord_hold".to_owned(),
                ..Default::default()
            });
            let mut update = |ms, mask| engine.update(lr(mask), ms, true);
            let first = 1 + (next_word(&mut seed) % 2) as u8;
            let delay = match trial % 3 {
                0 => 0,
                1 => chord_ms,
                _ => next_word(&mut seed) % (chord_ms + 1),
            };
            let formed = 20 + delay;
            let long = trial % 2 == 0;
            if delay != 0 {
                assert!(update(20, first).is_empty());
            }
            assert!(update(formed, 3).is_empty());
            // No all-up report here, even when either side is released and re-pressed.
            for dt in [1, hold_ms / 2, hold_ms - 1] {
                let mask = 1 + (next_word(&mut seed) % 3) as u8;
                assert!(update(formed + dt, mask).is_empty(), "trial {trial}, +{dt}");
            }
            let end = if long {
                assert_eq!(update(formed + hold_ms, first), ["chord_hold"]);
                assert!(update(formed + hold_ms + 1, 3).is_empty());
                formed + hold_ms + 2
            } else {
                formed + hold_ms
            };
            let expected: &[&str] = if long { &[] } else { &["chord_tap"] };
            assert_eq!(update(end, 0), expected, "trial {trial}");
            assert!(update(end + 1500, 0).is_empty());
        }
    }

    #[test]
    #[ignore = "release-only micro-benchmark; run with --ignored --nocapture"]
    fn bench_gesture_update_per_hid_report() {
        use std::hint::black_box;

        let mut seed = 0x15c0_ffee;
        let reports: Vec<_> = (0..32_768)
            .scan(0, |mask, ms| {
                // Mostly repeated HID reports, with a randomized transition every 32 ms.
                if ms % 32 == 0 {
                    *mask = next_word(&mut seed) as u8 & 3;
                }
                Some((ms, lr(*mask)))
            })
            .collect();
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..32 {
            for bound in [round % 2, 1 - round % 2] {
                let mut engine = BackButtonGestureEngine::new(SteamControllerConfig {
                    l5_double_tap: "l5_double".to_owned(),
                    l5r5_tap: if bound == 0 { "" } else { "chord_tap" }.to_owned(),
                    ..Default::default()
                });
                let started = Instant::now();
                for &(ms, state) in black_box(&reports) {
                    black_box(engine.update(black_box(state), black_box(ms), true));
                }
                let elapsed = started.elapsed();
                if round != 0 {
                    samples[bound].push(elapsed.as_secs_f64() * 1e9 / reports.len() as f64);
                }
            }
        }
        let [unbound, bound] = samples.each_mut().map(|samples| {
            samples.sort_unstable_by(f64::total_cmp);
            samples[samples.len() / 2]
        });
        println!("median ns/HID report: unbound {unbound:.2}, chord bound {bound:.2}");
    }

    #[test]
    fn listener_starts_and_stops_cleanly() {
        let cfg = SteamControllerConfig {
            enabled: false,
            ..Default::default()
        };
        let listener = SteamControllerListener::start(
            cfg.clone(),
            true,
            Arc::new(|| false),
            Arc::new(|_| {}),
        );
        listener.set_active(false);
        listener.update_config(cfg);
        listener.stop();
    }
}
