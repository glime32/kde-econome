// econome: two small battery savings and the charge log in one sleeping process.
//   - Bluetooth is rfkill-blocked after 10 min with nothing connected
//   - plugged in, full, and not in Conservation for 20 min: back to Conservation
//   - charge.rs: what the battery does while plugged in, and why (`journaux charge`)
//
// It waits on the system bus (UPower, BlueZ). The only timers: every 5 min while
// on AC (the charge mode has no signal), and the Bluetooth deadline when armed.
//
// Command line: econome            daemon
//               econome etat

mod charge;
mod journal;

use dbus::arg::{prop_cast, PropMap, RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::ObjectManager;
use dbus::blocking::Connection;
use dbus::channel::MatchingReceiver;
use dbus::message::MatchRule;
use std::fs;
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BAT: &str = "/sys/class/power_supply/BAT0";
const PROPS: &str = "org.freedesktop.DBus.Properties";
const MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const T: Duration = Duration::from_secs(5);
const AC_POLL: Duration = Duration::from_secs(5 * 60);
const BT_SETTLE: Duration = Duration::from_secs(2);

/// In seconds; "jamais" (never) gives None.
fn delay(value: Option<&str>, default_min: u64) -> Option<Duration> {
    if value == Some("jamais") {
        return None;
    }
    let secs = value.and_then(|v| v.parse().ok());
    Some(Duration::from_secs(secs.unwrap_or(default_min * 60)))
}

/// A day at most: libdbus counts milliseconds on 32 bits and aborts on a longer wait.
fn sleep_time(wake: Option<Instant>, now: Instant) -> Duration {
    const DAY: Duration = Duration::from_secs(86400);
    wake.map_or(DAY, |t| t.saturating_duration_since(now).min(DAY))
}

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default().trim().to_string()
}

fn on_battery() -> bool {
    let Ok(dir) = fs::read_dir("/sys/class/power_supply") else { return false };
    let mut mains = false;
    for entry in dir.flatten() {
        let p = entry.path();
        if read(&format!("{}/type", p.display())) == "Mains" {
            mains = true;
            if read(&format!("{}/online", p.display())) == "1" {
                return false;
            }
        }
    }
    mains
}

/// "Fast Standard [Long_Life]" -> "Long_Life"
fn charge_mode() -> Option<String> {
    let s = read(&format!("{BAT}/charge_types"));
    let word = s.split_whitespace().find(|w| w.starts_with('['))?;
    Some(word.trim_matches(['[', ']']).to_string())
}

fn capacity() -> u32 {
    read(&format!("{BAT}/capacity")).parse().unwrap_or(0)
}

fn notify(icon: &str, title: &str, body: &str) {
    let Ok(bus) = Connection::new_session() else { return };
    let mut hints = PropMap::new();
    hints.insert("transient".into(), Variant(Box::new(true) as Box<dyn RefArg>));
    let proxy = bus.with_proxy("org.freedesktop.Notifications", "/org/freedesktop/Notifications", T);
    let _: Result<(u32,), _> = proxy.method_call(
        "org.freedesktop.Notifications",
        "Notify",
        ("Économie d'énergie", 0u32, icon, title, body, Vec::<String>::new(), hints, 5000i32),
    );
}

// Bluetooth

/// true when an adapter is powered and no device is connected
fn bluetooth_idle(bus: &Connection) -> bool {
    let Ok(objects) = bus.with_proxy("org.bluez", "/", T).get_managed_objects() else { return false };
    let mut powered = false;
    for ifaces in objects.values() {
        if let Some(dev) = ifaces.get("org.bluez.Device1") {
            if prop_cast::<bool>(dev, "Connected") == Some(&true) {
                return false;
            }
        }
        if let Some(adapter) = ifaces.get("org.bluez.Adapter1") {
            powered |= prop_cast::<bool>(adapter, "Powered") == Some(&true);
        }
    }
    powered
}

/// Same as the Plasma toggle: soft-block every Bluetooth radio.
fn block_bluetooth() -> std::io::Result<()> {
    // struct rfkill_event { u32 idx; u8 type, op, soft, hard; }
    let mut ev = [0u8; 8];
    ev[4] = 2; // RFKILL_TYPE_BLUETOOTH
    ev[5] = 3; // RFKILL_OP_CHANGE_ALL
    ev[6] = 1;
    fs::OpenOptions::new().write(true).open("/dev/rfkill")?.write_all(&ev)
}

// Charge mode

fn back_to_conservation(full_since: &mut Option<Instant>, now: Instant, wait: Option<Duration>) {
    if charge_mode().is_none_or(|m| m == "Long_Life") || capacity() < 99 {
        *full_since = None;
        return;
    }
    let since = *full_since.get_or_insert(now);
    if wait.is_none_or(|w| now.duration_since(since) < w) {
        return;
    }
    *full_since = None;
    let ok = Command::new("sudo")
        .args(["-n", "/usr/local/bin/batterie-mode", "conservation"])
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        notify("security-high", "Conservation remise", "Batterie pleine et toujours branchée : la charge reste plafonnée pour la ménager.");
    }
}

fn watch(bus: &Connection, rule: MatchRule<'static>, flag: &Arc<AtomicBool>) -> Result<(), dbus::Error> {
    bus.add_match_no_cb(&rule.match_str())?;
    let flag = flag.clone();
    bus.start_receive(
        rule,
        Box::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            true
        }),
    );
    Ok(())
}

fn run() -> Result<(), dbus::Error> {
    let env = |var| std::env::var(var).ok();
    let bt_wait = delay(env("ECONOME_BT_DELAI").as_deref(), 10);
    let full_wait = delay(env("ECONOME_PLEIN_DELAI").as_deref(), 20);
    let bus = Connection::new_system()?;
    let power = Arc::new(AtomicBool::new(true));
    let bt = Arc::new(AtomicBool::new(true));
    let charge = Arc::new(AtomicBool::new(true));

    let upower = MatchRule::new_signal(PROPS, "PropertiesChanged")
        .with_sender("org.freedesktop.UPower")
        .with_path("/org/freedesktop/UPower");
    watch(&bus, upower.static_clone(), &power)?;
    let profile = MatchRule::new_signal(PROPS, "PropertiesChanged")
        .with_path("/org/freedesktop/UPower/PowerProfiles");
    watch(&bus, profile.static_clone(), &charge)?;
    // UPower refreshes the battery every 30 s: only listened to while plugged in
    let battery_rule = MatchRule::new_signal(PROPS, "PropertiesChanged")
        .with_path("/org/freedesktop/UPower/devices/battery_BAT0");
    watch(&bus, battery_rule.static_clone(), &charge)?;
    bus.remove_match_no_cb(&battery_rule.match_str())?;
    let bluez = MatchRule::new_signal(PROPS, "PropertiesChanged")
        .with_sender("org.bluez")
        .with_namespaced_path("/org/bluez");
    watch(&bus, bluez.static_clone(), &bt)?;
    for member in ["InterfacesAdded", "InterfacesRemoved"] {
        let rule = MatchRule::new_signal(MANAGER, member).with_sender("org.bluez");
        watch(&bus, rule.static_clone(), &bt)?;
    }

    let mut next_poll: Option<Instant> = None;
    let mut full_since: Option<Instant> = None;
    let mut bt_check: Option<Instant> = None;
    let mut bt_deadline: Option<Instant> = None;
    let mut log = charge::Charge::default();
    let mut plugged = false;

    loop {
        let now = Instant::now();
        if power.swap(false, Ordering::Relaxed) || next_poll.is_some_and(|t| t <= now) {
            let battery = on_battery();
            if battery {
                full_since = None;
            } else {
                back_to_conservation(&mut full_since, now, full_wait);
            }
            next_poll = (!battery).then(|| now + AC_POLL);
            charge.store(true, Ordering::Relaxed);
        }
        if charge.swap(false, Ordering::Relaxed) && log.noter(now) != plugged {
            plugged = !plugged;
            let rule = battery_rule.match_str();
            if plugged {
                bus.add_match_no_cb(&rule)?;
            } else {
                bus.remove_match_no_cb(&rule)?;
            }
        }

        if bt.swap(false, Ordering::Relaxed) {
            bt_check.get_or_insert(now + BT_SETTLE);
        }
        if bt_check.is_some_and(|t| t <= now) {
            bt_check = None;
            if bluetooth_idle(&bus) {
                bt_deadline = bt_deadline.or_else(|| now.checked_add(bt_wait?));
            } else {
                bt_deadline = None;
            }
        }
        if bt_deadline.is_some_and(|t| t <= now) {
            bt_deadline = None;
            if bluetooth_idle(&bus) && block_bluetooth().is_ok() {
                let min = bt_wait.unwrap_or_default().as_secs() / 60;
                notify("network-bluetooth-inactive", "Bluetooth coupé", &format!("Aucun appareil connecté depuis {min} min."));
            }
        }

        let wake = [next_poll, bt_check, bt_deadline].into_iter().flatten().min();
        bus.process(sleep_time(wake, Instant::now()))?;
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => {
            journal::ouvrir("charge", env!("CARGO_PKG_VERSION"));
            if let Err(e) = run() {
                eprintln!("econome : {e}");
                std::process::exit(1);
            }
        }
        ["etat"] => {
            let bt = Connection::new_system().is_ok_and(|b| bluetooth_idle(&b));
            println!("sur batterie : {}", if on_battery() { "oui" } else { "non" });
            println!("charge       : {} ({} %)", charge_mode().unwrap_or_else(|| "?".into()), capacity());
            println!("bluetooth    : {}", if bt { "allumé, rien de connecté" } else { "coupé ou utilisé" });
        }
        _ => {
            eprintln!("usage : econome [etat]");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays() {
        assert_eq!(delay(None, 10), Some(Duration::from_secs(600)));
        assert_eq!(delay(Some("30"), 10), Some(Duration::from_secs(30)));
        assert_eq!(delay(Some("jamais"), 10), None);
    }

    #[test]
    fn a_wait_always_fits_libdbus() {
        let now = Instant::now();
        let far = sleep_time(Some(now + Duration::from_secs(999_999_999)), now);
        assert!(i32::try_from(far.as_millis()).is_ok());
        assert_eq!(sleep_time(Some(now + AC_POLL), now), AC_POLL);
        assert_eq!(sleep_time(Some(now), now + AC_POLL), Duration::ZERO);
    }
}
