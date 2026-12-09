//! The battery: percent, charging, battery saver. `GetSystemPowerStatus` for the reading and `PowerSettingRegisterNotification` for
//! the changes, in its CALLBACK form (no window needed; Windows calls a function of ours on a thread of its own). The machine this
//! was written on is a desktop with no battery: `present` is false there and the panel leaves the tile out (and registers nothing).
//!
//! Multiple followers share one Windows registration through a [`Hub`] (both the dock's right island and the control centre follow
//! it; issue 1698): Windows keeps calling back until the last follower leaves.

use std::ffi::c_void;
use std::sync::OnceLock;

use parking_lot::Mutex;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::core::{GUID, s, w};

use super::{Hub, Subscription};

/// What the interface draws the battery from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BatterySnapshot {
    /// The machine has a battery.
    pub present: bool,
    /// 0..=100; `None`: Windows does not know.
    pub percent: Option<u8>,
    pub charging: bool,
    /// Plugged in (it may be full, not charging).
    pub on_ac: bool,
    /// Battery saver is on.
    pub saver: bool,
    /// Minutes left on the battery, when Windows says.
    pub minutes_left: Option<u32>,
}

/// The pure part: a `SYSTEM_POWER_STATUS` as its fields.
pub fn from_status(ac_line: u8, battery_flag: u8, percent: u8, system_flag: u8, seconds_left: u32) -> BatterySnapshot {
    // BatteryFlag: 128 no system battery, 255 unknown; bit 8 (value 8) charging
    let present = battery_flag != 255 && battery_flag & 128 == 0;
    if !present {
        return BatterySnapshot::default();
    }
    BatterySnapshot {
        present: true,
        percent: (percent <= 100).then_some(percent),
        charging: battery_flag & 8 != 0,
        on_ac: ac_line == 1,
        saver: system_flag & 1 != 0,
        // 0xFFFFFFFF: unknown (also while on AC)
        minutes_left: (seconds_left != u32::MAX).then_some(seconds_left / 60),
    }
}

/// Reads the battery now (cheap; no blocking to speak of).
pub fn read() -> BatterySnapshot {
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_err() {
        return BatterySnapshot::default();
    }
    from_status(s.ACLineStatus, s.BatteryFlag, s.BatteryLifePercent, s.SystemStatusFlag, s.BatteryLifeTime)
}

static HUB: OnceLock<Hub<BatterySnapshot>> = OnceLock::new();

#[derive(Default)]
struct Registrations {
    followers: usize,
    handles: Vec<usize>,
}

static REGS: Mutex<Registrations> = Mutex::new(Registrations { followers: 0, handles: Vec::new() });

/// Adds one follower to `slot`, calling `open` when the first follower arrives.
fn acquire(slot: &Mutex<Registrations>, open: impl FnOnce() -> Vec<usize>) {
    let mut g = slot.lock();
    if g.followers == 0 {
        g.handles = open();
    }
    g.followers += 1;
}

/// Removes one follower from `slot`, returning the handles to unregister once the last follower leaves.
fn release(slot: &Mutex<Registrations>) -> Option<Vec<usize>> {
    let mut g = slot.lock();
    g.followers = g.followers.saturating_sub(1);
    (g.followers == 0).then(|| std::mem::take(&mut g.handles))
}

/// Windows' callback. The system calls it on a thread of its own; it reads the battery again and tells every follower.
unsafe extern "system" fn on_power(_context: *const c_void, _kind: u32, _setting: *const c_void) -> u32 {
    if let Some(hub) = HUB.get() {
        hub.publish(read());
    }
    0
}

/// `GUID_BATTERY_PERCENTAGE_REMAINING`, `GUID_ACDC_POWER_SOURCE`, `GUID_POWER_SAVING_STATUS`.
const SETTINGS: [GUID; 3] = [
    GUID::from_u128(0xa7ad8041_b45a_4cae_87a3_eecbb468a9e1),
    GUID::from_u128(0x5d3e9a59_e9d5_4b00_a6bd_ff34ff516548),
    GUID::from_u128(0xe00958c0_c213_4ace_ac77_fecced2eeea5),
];

/// The notification flag for "the recipient is a callback" (`DEVICE_NOTIFY_CALLBACK`).
const DEVICE_NOTIFY_CALLBACK: u32 = 2;

type RegisterPowerFn = unsafe extern "system" fn(*const GUID, u32, *const c_void, *mut usize) -> u32;
type UnregisterPowerFn = unsafe extern "system" fn(usize) -> u32;

struct PowerApi {
    register: RegisterPowerFn,
    unregister: UnregisterPowerFn,
}

/// `PowerSettingRegisterNotification` / `PowerSettingUnregisterNotification` in `powrprof.dll`: unlike `RegisterPowerSettingNotification`
/// in `user32.dll` (which only accepts window or service handles and rejects `DEVICE_NOTIFY_CALLBACK` with `ERROR_INVALID_PARAMETER`,
/// issue 1698), these actually deliver power setting changes to a callback without a window.
fn api() -> Option<&'static PowerApi> {
    static API: OnceLock<Option<PowerApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = LoadLibraryW(w!("powrprof.dll")).ok()?;
        let reg = GetProcAddress(lib, s!("PowerSettingRegisterNotification"))?;
        let unreg = GetProcAddress(lib, s!("PowerSettingUnregisterNotification"))?;
        Some(PowerApi {
            register: std::mem::transmute::<unsafe extern "system" fn() -> isize, RegisterPowerFn>(reg),
            unregister: std::mem::transmute::<unsafe extern "system" fn() -> isize, UnregisterPowerFn>(unreg),
        })
    })
    .as_ref()
}

fn register_all() -> Vec<usize> {
    let Some(api) = api() else {
        log::debug!("power: PowerSettingRegisterNotification is unavailable");
        return Vec::new();
    };
    // The parameters are what the "recipient" handle points at; Windows may read them again later, so they live for the process (one
    // small block, made once; they only name the callback and carry no context).
    static PARAMS: OnceLock<usize> = OnceLock::new();
    let params = *PARAMS.get_or_init(|| Box::into_raw(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS { Callback: Some(on_power), Context: std::ptr::null_mut() })) as usize);
    let mut handles = Vec::new();
    for g in &SETTINGS {
        let mut handle: usize = 0;
        let err = unsafe { (api.register)(g, DEVICE_NOTIFY_CALLBACK, params as *const c_void, &mut handle) };
        if err == 0 && handle != 0 {
            handles.push(handle);
        } else {
            log::debug!("power: no notification for {g:?}: error {err}");
        }
    }
    handles
}

fn unregister_all(handles: Vec<usize>) {
    let Some(api) = api() else { return };
    for h in handles {
        unsafe {
            let _ = (api.unregister)(h);
        }
    }
}

/// Follows the battery: `callback` is told the reading at once and when the percentage, the power source or battery saver changes (from
/// a thread of Windows'). Registers nothing on a machine without a battery. Multiple followers share the Windows registration.
pub fn subscribe(callback: impl Fn(BatterySnapshot) + Send + Sync + 'static) -> Subscription {
    let snap = read();
    if !snap.present {
        return Subscription::new(|| {});
    }
    let hub = HUB.get_or_init(Hub::new);
    hub.publish(snap);
    let sub = hub.subscribe(move |b| callback(*b));
    acquire(&REGS, register_all);
    Subscription::new(move || {
        drop(sub);
        if let Some(handles) = release(&REGS) {
            unregister_all(handles);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_has_no_battery() {
        // AC on, "no system battery" (128), percent unknown (255), no saver, no time
        assert_eq!(from_status(1, 128, 255, 0, u32::MAX), BatterySnapshot::default());
        assert!(!from_status(1, 128, 255, 0, u32::MAX).present);
    }

    #[test]
    fn a_laptop_on_battery_and_on_the_charger() {
        // on battery, 63 %, high (1), 2 h 5 min left
        let a = from_status(0, 1, 63, 0, 7500);
        assert_eq!(a, BatterySnapshot { present: true, percent: Some(63), charging: false, on_ac: false, saver: false, minutes_left: Some(125) });
        // plugged in and charging (flag 8 | 1), no time known
        let b = from_status(1, 9, 80, 0, u32::MAX);
        assert!(b.present && b.charging && b.on_ac);
        assert_eq!(b.minutes_left, None);
        // plugged in, full, not charging
        let c = from_status(1, 1, 100, 0, u32::MAX);
        assert!(c.present && !c.charging && c.on_ac);
    }

    #[test]
    fn multiple_followers_share_one_registration_until_the_last_leaves() {
        let slot = Mutex::new(Registrations::default());
        let mut opens = 0;
        acquire(&slot, || {
            opens += 1;
            vec![11, 12]
        });
        // opening the control centre while the dock is already following does not register a second time
        acquire(&slot, || {
            opens += 1;
            vec![99]
        });
        assert_eq!(opens, 1);
        assert!(release(&slot).is_none(), "closing one follower keeps the handles for the other");
        assert_eq!(release(&slot), Some(vec![11, 12]), "the last follower unregisters");
        assert!(release(&slot).is_none(), "releasing from an empty slot is harmless");
        acquire(&slot, || {
            opens += 1;
            vec![21]
        });
        assert_eq!(opens, 2);
        assert_eq!(release(&slot), Some(vec![21]));
    }

    #[test]
    fn hub_delivers_battery_changes_to_both_followers_and_dropping_one_keeps_the_other() {
        let dock_seen = Mutex::new(Vec::new());
        let panel_seen = Mutex::new(Vec::new());
        let dock_seen_ref = std::sync::Arc::new(dock_seen);
        let panel_seen_ref = std::sync::Arc::new(panel_seen);
        let hub: Hub<BatterySnapshot> = Hub::new();
        let initial = from_status(1, 9, 50, 0, u32::MAX);
        hub.publish(initial);
        let d = dock_seen_ref.clone();
        let dock_sub = hub.subscribe(move |b| d.lock().push(b.charging));
        let p = panel_seen_ref.clone();
        let panel_sub = hub.subscribe(move |b| p.lock().push(b.charging));
        drop(panel_sub);
        // unplugging the charger after the control centre closed still reaches the dock
        hub.publish(from_status(0, 1, 50, 0, 7200));
        drop(dock_sub);
        assert_eq!(*dock_seen_ref.lock(), vec![true, false]);
        assert_eq!(*panel_seen_ref.lock(), vec![true]);
    }

    #[test]
    fn battery_saver_is_a_flag() {
        assert!(from_status(0, 2, 18, 1, 600).saver);
        assert!(!from_status(0, 2, 18, 0, 600).saver);
    }

    #[test]
    fn a_battery_that_does_not_know_its_level_has_no_percent() {
        // flag 255 (unknown) with percent 255 is "no battery information": treated as none; a present battery with an unreadable
        // percent is a battery without a number
        assert!(!from_status(1, 255, 255, 0, u32::MAX).present);
        let s = from_status(0, 1, 255, 0, u32::MAX);
        assert!(s.present && s.percent.is_none());
    }
}
