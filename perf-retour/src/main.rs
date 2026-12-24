// perf-retour: Performance picked by hand, then forgotten. Once the CPU has been
// quiet for a while, go back to Balanced on AC, and on battery to Balanced above 40 %,
// Power Saver at 40 % or less (his answers LB2a and LB3 of 18/12: no lag on battery).
// Unplugging while in Performance leaves it at once.
// On battery it also follows UPower: unplugged at 40 % or less, or Balanced when the
// battery goes down to 40 %, means Power Saver.
// On battery, quiet also means: no pen or finger on the screen, and no video or
// presentation keeping the screen on (his choice of 24/11: "vraiment calme", 7-10 min).
//
// It sleeps on the system bus (power-profiles-daemon). Only while Performance is
// active does it wake up, every 30 s, to read /proc/stat and the pen interrupt count.
// A program holding Performance (a game, gamemode...) is left alone.
//
// 3 s after each profile change it also checks the cores' EPP against what the profile
// should give (on 25/11 Balanced kept "performance" for 11 h after leaving Performance),
// fixes it through `sudo -n epp-remettre` and writes every check to
// ~/.local/state/perf-retour/historique.tsv (his answer OB2a, "et note l'historique").
//
// Command line: perf-retour              daemon
//               perf-retour etat
//               perf-retour historique
// Tuning (env): PERF_RETOUR_DELAI seconds of quiet on AC (480), PERF_RETOUR_DELAI_BATTERIE
//               on battery (480), PERF_RETOUR_SEUIL % of all cores below which it is
//               quiet (15), PERF_RETOUR_PAS (30), PERF_RETOUR_BAS battery % at or under
//               which battery means Power Saver (40)

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::{Connection, Proxy};
use dbus::channel::MatchingReceiver;
use dbus::message::MatchRule;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// `perf-retour etat | head` must not panic once the pipe is closed
macro_rules! out {
    ($($t:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

const PPD: &str = "org.freedesktop.UPower.PowerProfiles";
const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const PROPS: &str = "org.freedesktop.DBus.Properties";
const T: Duration = Duration::from_secs(5);
const EPP_HELPER: &str = "/usr/local/bin/epp-remettre";
const EPP_DELAY: Duration = Duration::from_secs(3);
const UPOWER: &str = "org.freedesktop.UPower";
// PowerDevil sets its battery profile right after unplugging: act after it
const UNPLUG_DELAY: Duration = Duration::from_secs(2);

struct Settings {
    quiet_for: Duration,
    quiet_on_battery: Duration,
    threshold: f64,
    step: Duration,
    low: u32,
}

fn env_num(var: &str, default: f64) -> f64 {
    std::env::var(var).ok().and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(default)
}

impl Settings {
    fn from_env() -> Self {
        Settings {
            quiet_for: Duration::from_secs_f64(env_num("PERF_RETOUR_DELAI", 480.0)),
            quiet_on_battery: Duration::from_secs_f64(env_num("PERF_RETOUR_DELAI_BATTERIE", 480.0)),
            threshold: env_num("PERF_RETOUR_SEUIL", 15.0),
            step: Duration::from_secs_f64(env_num("PERF_RETOUR_PAS", 30.0)),
            low: env_num("PERF_RETOUR_BAS", 40.0) as u32,
        }
    }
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

fn capacity() -> u32 {
    read("/sys/class/power_supply/BAT0/capacity").parse().unwrap_or(100)
}

/// (busy, total) jiffies over all cores, first line of /proc/stat
fn cpu_times() -> Option<(u64, u64)> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let v: Vec<u64> = stat.lines().next()?.split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    let total: u64 = v.iter().sum();
    Some((total - v[3] - v[4], total))
}

/// interrupts of the touch screen (Wacom: pen and finger), all cores added up
fn pen_count() -> u64 {
    let Ok(t) = fs::read_to_string("/proc/interrupts") else { return 0 };
    t.lines()
        .filter(|l| l.contains("WACF") || l.contains("Wacom"))
        .flat_map(|l| l.split_whitespace().skip(1).map_while(|x| x.parse::<u64>().ok()))
        .sum()
}

/// a video or a presentation keeping the screen on; the battery applet's manual
/// block is not him using the PC, and with the screens off nothing counts:
/// ecran-noir goes through kde-inhibit, which shows up under a translated name
fn screen_kept_on() -> Option<String> {
    let mut outputs = fs::read_dir("/sys/class/drm").ok()?.flatten();
    if !outputs.any(|o| read(&format!("{}/dpms", o.path().display())) == "On") {
        return None;
    }
    let bus = Connection::new_session().ok()?;
    let agent = bus.with_proxy("org.kde.Solid.PowerManagement", "/org/kde/Solid/PowerManagement/PolicyAgent", T);
    let list: Vec<(String, String, String, String, u32)> = agent.get("org.kde.Solid.PowerManagement.PolicyAgent", "ActiveInhibitions").ok()?;
    list.into_iter()
        .find(|(_, app, ..)| app != "org.kde.plasmashell")
        .map(|(_, app, ..)| app)
}

fn ppd(bus: &Connection) -> Proxy<'_, &Connection> {
    bus.with_proxy(PPD, PPD_PATH, T)
}

fn profile(bus: &Connection) -> Option<String> {
    ppd(bus).get::<String>(PPD, "ActiveProfile").ok()
}

fn held(bus: &Connection) -> bool {
    ppd(bus).get::<Vec<PropMap>>(PPD, "ActiveProfileHolds").is_ok_and(|h| !h.is_empty())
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

fn human(d: Duration) -> String {
    match d.as_secs() {
        s if s < 60 => format!("{s} s"),
        s => format!("{} min", s / 60),
    }
}

fn battery_target(low: u32) -> &'static str {
    if capacity() > low { "balanced" } else { "power-saver" }
}

fn leave_performance(bus: &Connection, low: u32, why: &str) {
    let target = if on_battery() { battery_target(low) } else { "balanced" };
    set_profile(bus, target, why);
}

fn set_profile(bus: &Connection, target: &str, why: &str) {
    let (icon, name) = match target {
        "power-saver" => ("battery-profile-powersave", "Économie"),
        _ => ("battery-profile-balanced", "Équilibré"),
    };
    match ppd(bus).set(PPD, "ActiveProfile", target.to_string()) {
        Ok(()) => {
            eprintln!("perf-retour : {name}, {why}");
            notify(icon, &format!("Retour en {name}"), &format!("{why}."));
        }
        Err(e) => eprintln!("perf-retour : impossible de passer en {target} : {e}"),
    }
}

/// what power-profiles-daemon 0.30 writes for each profile (battery aware)
fn expected_epp(profile: &str, battery: bool) -> Option<&'static str> {
    match profile {
        "performance" => Some("performance"),
        "balanced" if battery => Some("balance_power"),
        "balanced" => Some("balance_performance"),
        "power-saver" => Some("power"),
        _ => None,
    }
}

fn epp_values() -> Vec<String> {
    let mut cpus: Vec<(u32, String)> = fs::read_dir("/sys/devices/system/cpu")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let n: u32 = name.strip_prefix("cpu")?.parse().ok()?;
            let v = read(&format!("{}/cpufreq/energy_performance_preference", e.path().display()));
            (!v.is_empty()).then_some((n, v))
        })
        .collect();
    cpus.sort();
    cpus.into_iter().map(|(_, v)| v).collect()
}

/// "performance ×8" or "balance_performance ×4, performance ×4"
fn summary(values: &[String]) -> String {
    let mut parts: Vec<(String, usize)> = Vec::new();
    for v in values {
        match parts.last_mut() {
            Some((p, n)) if p == v => *n += 1,
            _ => parts.push((v.clone(), 1)),
        }
    }
    parts.iter().map(|(v, n)| format!("{v} ×{n}")).collect::<Vec<_>>().join(", ")
}

fn history_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state"));
    base.join("perf-retour/historique.tsv")
}

fn write_history(line: &str) {
    let path = history_path();
    let _ = fs::create_dir_all(path.parent().unwrap());
    let new = !path.exists();
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        if new {
            let _ = writeln!(f, "date\tprofil\tcourant\tattendu\tvu\tgros cœurs isolés\tsuite");
        }
        let _ = writeln!(f, "{line}");
    }
}

fn check_epp(profile: &str) {
    let battery = on_battery();
    let Some(want) = expected_epp(profile, battery) else { return };
    let seen = epp_values();
    if seen.is_empty() {
        return;
    }
    let outcome = if seen.iter().all(|v| v == want) {
        "ok".to_string()
    } else {
        let fixed = Command::new("sudo").args(["-n", EPP_HELPER, want]).status().is_ok_and(|s| s.success())
            && epp_values().iter().all(|v| v == want);
        let outcome = if fixed { "corrigé" } else { "pas corrigé (règle sudo absente ?)" };
        eprintln!("perf-retour : EPP {} en {profile}, attendu {want} : {outcome}", summary(&seen));
        outcome.to_string()
    };
    let date = Command::new("date").arg("+%F %T").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let isolated = read("/sys/fs/cgroup/cpuset.cpus.isolated");
    write_history(&format!(
        "{date}\t{profile}\t{}\t{want}\t{}\t{}\t{outcome}",
        if battery { "batterie" } else { "secteur" },
        summary(&seen),
        if isolated.is_empty() { "-" } else { &isolated }
    ));
}

fn run() -> Result<(), dbus::Error> {
    let s = Settings::from_env();
    let bus = Connection::new_system()?;
    let changed = Arc::new(AtomicBool::new(true));

    let rule = MatchRule::new_signal(PROPS, "PropertiesChanged").with_sender(PPD).with_path(PPD_PATH);
    bus.add_match_no_cb(&rule.match_str())?;
    let flag = changed.clone();
    bus.start_receive(
        rule.static_clone(),
        Box::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            true
        }),
    );

    let power = Arc::new(AtomicBool::new(false));
    let rule = MatchRule::new_signal(PROPS, "PropertiesChanged").with_sender(UPOWER);
    bus.add_match_no_cb(&rule.match_str())?;
    let flag = power.clone();
    bus.start_receive(
        rule.static_clone(),
        Box::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            true
        }),
    );
    let mut power_battery = on_battery();
    let mut power_capacity = capacity();
    let mut low_at: Option<Instant> = None;

    let mut watching = false;
    let mut last: Option<(Instant, u64, u64)> = None;
    let mut quiet_since: Option<Instant> = None;
    let mut battery = on_battery();
    let mut pen = pen_count();
    let mut current = profile(&bus);
    let mut check_at = Some(Instant::now() + EPP_DELAY);

    loop {
        if changed.swap(false, Ordering::Relaxed) {
            let now_profile = profile(&bus);
            if now_profile != current {
                current = now_profile;
                check_at = Some(Instant::now() + EPP_DELAY);
            }
            let perf = current.as_deref() == Some("performance");
            if perf != watching {
                watching = perf;
                quiet_since = None;
                last = cpu_times().map(|(b, t)| (Instant::now(), b, t));
                battery = on_battery();
                pen = pen_count();
            }
        }

        if power.swap(false, Ordering::Relaxed) {
            let (bat, cap) = (on_battery(), capacity());
            if bat && !power_battery {
                low_at = Some(Instant::now() + UNPLUG_DELAY);
            } else if bat && power_capacity > s.low && cap <= s.low && current.as_deref() == Some("balanced") && !held(&bus) {
                set_profile(&bus, "power-saver", &format!("Batterie à {cap} %"));
            }
            power_battery = bat;
            power_capacity = cap;
        }

        let now = Instant::now();
        if low_at.is_some_and(|t| now >= t) {
            low_at = None;
            let cap = capacity();
            if on_battery() && cap <= s.low && profile(&bus).as_deref() == Some("balanced") && !held(&bus) {
                set_profile(&bus, "power-saver", &format!("Débranché à {cap} %"));
            }
        }
        if check_at.is_some_and(|t| now >= t) {
            check_at = None;
            if let Some(p) = &current {
                check_epp(p);
            }
        }
        if let Some((at, busy0, total0)) = last.filter(|_| watching) {
            if now >= at + s.step {
                // iowait can go backwards in /proc/stat, hence the saturating subs
                let (busy, total) = cpu_times().unwrap_or((busy0, total0));
                let load = 100.0 * busy.saturating_sub(busy0) as f64 / total.saturating_sub(total0).max(1) as f64;
                last = Some((now, busy, total));
                let unplugged = !battery && on_battery();
                battery = on_battery();
                let touched = std::mem::replace(&mut pen, pen_count()) != pen;
                let wait = if battery { s.quiet_on_battery } else { s.quiet_for };
                if held(&bus) {
                    quiet_since = None;
                } else if unplugged {
                    quiet_since = None;
                    leave_performance(&bus, s.low, "Débranché en Performance");
                } else if total > total0 && load < s.threshold && !(battery && touched) {
                    let since = *quiet_since.get_or_insert(at);
                    if now - since >= wait {
                        match screen_kept_on().filter(|_| battery) {
                            // a video is on: start counting again from now
                            Some(app) => {
                                eprintln!("perf-retour : reste en Performance, {app} garde l'écran allumé");
                                quiet_since = Some(now);
                            }
                            None => {
                                quiet_since = None;
                                leave_performance(&bus, s.low, &format!("Performance sans usage depuis {}", human(wait)));
                            }
                        }
                    }
                } else {
                    quiet_since = None;
                }
            }
        }

        let mut timeout = match last.filter(|_| watching) {
            Some((at, _, _)) => (at + s.step).saturating_duration_since(Instant::now()),
            None => Duration::from_secs(86400),
        };
        for t in [check_at, low_at].into_iter().flatten() {
            timeout = timeout.min(t.saturating_duration_since(Instant::now()));
        }
        bus.process(timeout)?;
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {
            if let Err(e) = run() {
                eprintln!("perf-retour : {e}");
                std::process::exit(1);
            }
        }
        ["etat"] => {
            let s = Settings::from_env();
            let bus = Connection::new_system().ok();
            let prof = bus.as_ref().and_then(profile).unwrap_or_else(|| "?".into());
            let hold = bus.as_ref().is_some_and(held);
            out!("profil   : {prof}{}", if hold { " (réservé par un programme)" } else { "" });
            if on_battery() {
                out!("retour   : après {} sous {} % de CPU, sans stylet ni vidéo, vers Équilibré au-dessus de {} %, Économie dessous (batterie à {} %)", human(s.quiet_on_battery), s.threshold, s.low, capacity());
            } else {
                out!("retour   : après {} sous {} % de CPU, vers Équilibré (secteur) ; au débranchement, tout de suite Équilibré au-dessus de {} %, Économie dessous", human(s.quiet_for), s.threshold, s.low);
            }
            out!("stylet   : {} interruptions · écran gardé allumé par : {}", pen_count(), screen_kept_on().unwrap_or_else(|| "personne".into()));
            let want = expected_epp(&prof, on_battery()).unwrap_or("?");
            out!("EPP      : {} (attendu {want})", summary(&epp_values()));
            let hist = fs::read_to_string(history_path()).unwrap_or_default();
            let lines: Vec<&str> = hist.lines().skip(1).collect();
            let fixes = lines.iter().filter(|l| !l.ends_with("\tok")).count();
            out!("historique : {} vérifications, {fixes} corrections ({})", lines.len(), history_path().display());
        }
        ["historique"] => {
            let _ = std::io::stdout().write_all(fs::read_to_string(history_path()).unwrap_or_default().as_bytes());
        }
        _ => {
            eprintln!("usage : perf-retour [etat|historique]");
            std::process::exit(2);
        }
    }
}
