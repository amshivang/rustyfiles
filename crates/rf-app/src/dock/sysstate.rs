//! The system state the right island shows all the time, so it runs for as long as the dock does: sound (volume level and mute),
//! network (Ethernet, Wi-Fi bars, not connected) and battery (level, charging). All three come from `rf_win::sysstatus`, which calls
//! back from its own threads when Windows says something changed; here that is handed to the app's thread through a channel and kept
//! in a global that the island's symbols and the control centre read.
//!
//! Everything else the control centre shows (media, Bluetooth, brightness) runs only while the panel is open and lives in its view.

use futures::StreamExt;
use gpui_kit::assets::IconName as L;
use gpui_kit::*;
use rf_win::sysstatus::Subscription;
use rf_win::sysstatus::audio::{self, AudioSnapshot};
use rf_win::sysstatus::network::{self, NetworkSnapshot};
use rf_win::sysstatus::power::{self, BatterySnapshot};

use super::cc_model;
use super::right::RightIsland;

pub struct SysState {
    pub audio: Option<AudioSnapshot>,
    pub network: Option<NetworkSnapshot>,
    /// The battery as last read (issue 149: the dock had no battery symbol, and Windows' own is not shown while it runs).
    pub battery: BatterySnapshot,
    _subs: Vec<Subscription>,
}

impl Global for SysState {}

enum Event {
    Audio(AudioSnapshot),
    Network(NetworkSnapshot),
    Battery(BatterySnapshot),
}

/// Replaces `current` when `next` differs, returning whether the island needs to redraw.
fn apply_battery(current: &mut BatterySnapshot, next: BatterySnapshot) -> bool {
    if *current == next {
        return false;
    }
    *current = next;
    true
}

/// Starts following the sound, the network and the battery. Called once, when the dock's islands exist.
pub fn start(right: Entity<RightIsland>, cx: &mut App) {
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Event>();
    let to_audio = tx.clone();
    let a = audio::subscribe(move |s| {
        let _ = to_audio.unbounded_send(Event::Audio(s.clone()));
    });
    let to_network = tx.clone();
    let n = network::subscribe(move |s| {
        let _ = to_network.unbounded_send(Event::Network(s.clone()));
    });
    let battery = power::read();
    let laptop = battery.present;
    let mut subs = vec![a, n];
    // Subscribe to Windows' power setting notifications so charger plug/unplug updates the dock icon immediately (issue 1698).
    if laptop {
        let to_battery = tx.clone();
        subs.push(power::subscribe(move |b| {
            let _ = to_battery.unbounded_send(Event::Battery(b));
        }));
    }
    cx.set_global(SysState { audio: audio::snapshot(), network: network::snapshot(), battery, _subs: subs });
    // Keep a 30 s fallback re-read on laptops in case a driver updates `BatteryFlag` slightly after the power-source notification.
    if laptop {
        let right = right.clone();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(30)).await;
                let now = cx.background_executor().spawn(async { power::read() }).await;
                cx.update(|cx| {
                    let changed = cx.try_global::<SysState>().is_some_and(|s| s.battery != now);
                    if changed {
                        cx.update_global::<SysState, _>(|s, _| s.battery = now);
                        right.update(cx, |_, cx| cx.notify());
                    }
                });
            }
        })
        .detach();
    }
    cx.spawn(async move |cx| {
        while let Some(ev) = rx.next().await {
            cx.update(|cx| {
                // (updating the global tells whoever observes it: the control centre, while it is open)
                let changed = cx.update_global::<SysState, _>(|s, _| match ev {
                    Event::Audio(a) => {
                        s.audio = Some(a);
                        true
                    }
                    Event::Network(n) => {
                        s.network = Some(n);
                        true
                    }
                    Event::Battery(b) => apply_battery(&mut s.battery, b),
                });
                if changed {
                    right.update(cx, |_, cx| cx.notify());
                }
            });
        }
    })
    .detach();
}

pub fn audio(cx: &App) -> Option<AudioSnapshot> {
    cx.try_global::<SysState>().and_then(|s| s.audio.clone())
}

pub fn network(cx: &App) -> Option<NetworkSnapshot> {
    cx.try_global::<SysState>().and_then(|s| s.network.clone())
}

/// The right island's network symbol: what the machine is connected through (before the first reading, the full Wi-Fi symbol).
pub fn network_icon(cx: &App) -> L {
    network(cx).map_or(L::Wifi, |n| cc_model::network_icon(network::glyph(&n)))
}

/// Whether the machine has a battery (the right island shows the battery button only then).
pub fn has_battery(cx: &App) -> bool {
    cx.try_global::<SysState>().is_some_and(|s| s.battery.present)
}

/// The battery button's symbol: the level in steps, charging, low.
pub fn battery_icon(cx: &App) -> L {
    cx.try_global::<SysState>().map_or(L::Battery, |s| cc_model::battery_icon(&s.battery))
}

/// The battery button's tooltip: the level and what it is doing, and the time left when Windows says.
pub fn battery_tip(cx: &App) -> String {
    let Some(b) = cx.try_global::<SysState>().map(|s| s.battery) else { return crate::t!("Pil").to_string() };
    let t = cc_model::battery_text(&b, cc_model::Words::current());
    match b.minutes_left.filter(|_| !b.on_ac && !b.charging) {
        Some(m) => format!("{} · {}", t.subtitle, crate::t!("{h} sa {m} dk kaldı").replace("{h}", &(m / 60).to_string()).replace("{m}", &(m % 60).to_string())),
        None => t.subtitle.to_string(),
    }
}

/// The right island's volume symbol: the level in steps, muted, or no sound device (before the first reading, two waves).
pub fn volume_icon(cx: &App) -> L {
    audio(cx).map_or(L::Volume2, |a| cc_model::volume_icon(audio::glyph(&a)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_update_only_notifies_when_charging_or_reading_changes() {
        let mut current = rf_win::sysstatus::power::from_status(1, 9, 80, 0, u32::MAX);
        assert!(!apply_battery(&mut current, current));
        let unplugged = rf_win::sysstatus::power::from_status(0, 1, 80, 0, 7200);
        assert!(apply_battery(&mut current, unplugged));
        assert!(!current.charging && !current.on_ac);
        let plugged_in = rf_win::sysstatus::power::from_status(1, 9, 80, 0, u32::MAX);
        assert!(apply_battery(&mut current, plugged_in));
        assert!(current.charging && current.on_ac);
    }
}
