//! Journal de la charge (« journaux charge ») : chaque changement, et un relevé par minute quand la batterie charge.
//! Les watts du chargeur et la température viennent de chargeur-ec (root), par /run/chargeur-ec.

use crate::journal::{self, V};
use crate::{capacity, charge_mode, read, BAT};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const RELEVE: Duration = Duration::from_secs(55);
/// En dessous, une « décharge » chargeur branché n'est que le bruit de la jauge (0,04 à 0,2 W mesurés).
const BRUIT_W: f64 = 1.0;
/// Conservation ne relance pas la charge à partir de ce niveau.
const REPRISE: u32 = 75;

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Etat {
    branche: bool,
    statut: String,
    mode: String,
    profil: String,
    super_perf: bool,
    port: String,
    chargeur_w: Option<u32>,
}

pub struct Mesure {
    pct: u32,
    batterie_w: f64,
    volts: f64,
    degres: Option<f64>,
}

/// Ce que la batterie fait, et ce qui la bloque quand elle est branchée sans charger.
fn verdict(e: &Etat, m: &Mesure) -> (&'static str, &'static str) {
    if !e.branche {
        return ("debranche", "");
    }
    match e.statut.as_str() {
        "Charging" => return ("en_charge", ""),
        "Discharging" if m.batterie_w >= BRUIT_W => return ("se_vide_branche", "chargeur_depasse"),
        "Full" => return ("pleine", "pleine"),
        _ => {}
    }
    let cause = if m.pct >= 99 {
        "pleine"
    } else if e.mode == "Long_Life" && m.pct >= REPRISE {
        if e.super_perf { "super_perf_conservation" } else { "conservation" }
    } else if m.degres.is_some_and(|d| d >= 45.0) {
        "chaleur"
    } else {
        "micrologiciel"
    };
    ("bloquee", cause)
}

fn nombre(chemin: &str) -> f64 {
    read(chemin).parse().unwrap_or(0.0)
}

fn champ(texte: &str, cle: &str) -> Option<f64> {
    texte.split_whitespace().find_map(|m| m.strip_prefix(cle)?.strip_prefix('=')?.parse().ok())
}

fn port() -> String {
    let Ok(dir) = fs::read_dir("/sys/class/power_supply") else { return String::new() };
    dir.flatten()
        .filter_map(|d| Some(d.file_name().to_str()?.strip_prefix("ucsi-source-psy-")?.to_string()))
        .find(|n| read(&format!("/sys/class/power_supply/ucsi-source-psy-{n}/online")) == "1")
        .and_then(|n| n.rsplit(':').next().map(|p| format!("usb-c {}", p.trim_start_matches('0'))))
        .unwrap_or_default()
}

fn lire() -> (Etat, Mesure) {
    let ec = read("/run/chargeur-ec");
    let branche = read("/sys/class/power_supply/ADP1/online") == "1";
    let etat = Etat {
        branche,
        statut: read(&format!("{BAT}/status")),
        mode: charge_mode().unwrap_or_default(),
        profil: read("/sys/firmware/acpi/platform_profile"),
        super_perf: Path::new("/run/super-perf/depuis").exists(),
        port: port(),
        chargeur_w: champ(&ec, "watts").map(|w| w as u32),
    };
    let mesure = Mesure {
        pct: capacity(),
        batterie_w: nombre(&format!("{BAT}/power_now")) / 1e6,
        volts: nombre(&format!("{BAT}/voltage_now")) / 1e6,
        degres: champ(&ec, "degres"),
    };
    (etat, mesure)
}

#[derive(Default)]
pub struct Charge {
    avant: Option<(Etat, &'static str, &'static str)>,
    releve: Option<Instant>,
    psys: Option<(Instant, f64)>,
}

impl Charge {
    /// Watts du PC (RAPL psys, sans la charge de la batterie) depuis la mesure d'avant.
    fn pc_w(&mut self, now: Instant) -> Option<f64> {
        let uj = nombre("/sys/class/powercap/intel-rapl:1/energy_uj");
        let avant = self.psys.replace((now, uj));
        let (t, a) = avant?;
        let s = now.duration_since(t).as_secs_f64();
        (uj > a && s >= 1.0 && s < 300.0).then(|| (uj - a) / 1e6 / s)
    }

    pub fn noter(&mut self, now: Instant) -> bool {
        let (e, m) = lire();
        let (fait, cause) = verdict(&e, &m);
        let pc = self.pc_w(now);
        let mut d: Vec<(&str, V)> = vec![
            ("etat", fait.into()),
            ("cause", cause.into()),
            ("pct", m.pct.into()),
            ("batterie_w", m.batterie_w.into()),
            ("volts", m.volts.into()),
            ("mode", e.mode.as_str().into()),
            ("profil", e.profil.as_str().into()),
            ("super_perf", e.super_perf.into()),
            ("port", e.port.as_str().into()),
        ];
        for (cle, v) in [("chargeur_w", e.chargeur_w.map(f64::from)), ("degres", m.degres), ("pc_w", pc)] {
            if let Some(v) = v {
                d.push((cle, v.into()));
            }
        }
        if let Some(pc) = pc.filter(|_| fait == "en_charge") {
            d.push(("total_w", (pc + m.batterie_w).into()));
        }

        let evenement = match &self.avant {
            None => Some("etat"),
            Some((a, ..)) if a.branche != e.branche => Some(if e.branche { "branche" } else { "debranche" }),
            Some((_, f, c)) if (*f, *c) != (fait, cause) => Some("charge"),
            Some((a, ..)) if a.super_perf != e.super_perf => Some("super_perf"),
            Some((a, ..)) if a.mode != e.mode => Some("mode"),
            Some((a, ..)) if a.chargeur_w != e.chargeur_w || a.port != e.port => Some("chargeur"),
            Some((a, ..)) if a.profil != e.profil => Some("profil"),
            _ => None,
        };
        if let Some((_, f, _)) = self.avant.as_ref().filter(|(_, f, _)| *f != fait) {
            d.push(("avant", (*f).into()));
        }
        // l'état que KDE et la carte lisent comme « chargeur trop faible »
        let trop_faible = e.branche && e.statut == "Discharging";
        let etait_faible = self.avant.as_ref().is_some_and(|(a, ..)| a.branche && a.statut == "Discharging");
        if trop_faible && !etait_faible {
            d.push(("vrai", (m.batterie_w >= BRUIT_W).into()));
            journal::alerte("chargeur_trop_faible", &d);
            self.releve = Some(now);
        } else if let Some(nom) = evenement {
            journal::noter(nom, &d);
            self.releve = Some(now);
        } else if (fait == "en_charge" || e.super_perf) && self.releve.is_none_or(|t| now.duration_since(t) >= RELEVE) {
            journal::noter("releve", &d);
            self.releve = Some(now);
        }
        let branche = e.branche;
        self.avant = Some((e, fait, cause));
        branche
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cas(statut: &str, mode: &str, super_perf: bool, pct: u32, w: f64, degres: Option<f64>) -> (&'static str, &'static str) {
        let e = Etat { branche: true, statut: statut.into(), mode: mode.into(), super_perf, ..Etat::default() };
        verdict(&e, &Mesure { pct, batterie_w: w, volts: 8.0, degres })
    }

    #[test]
    fn verdicts() {
        assert_eq!(cas("Charging", "Long_Life", true, 60, 44.0, None), ("en_charge", ""));
        assert_eq!(cas("Discharging", "Long_Life", true, 78, 0.05, None), ("bloquee", "super_perf_conservation"));
        assert_eq!(cas("Discharging", "Long_Life", true, 78, 6.0, None), ("se_vide_branche", "chargeur_depasse"));
        assert_eq!(cas("Not charging", "Long_Life", false, 80, 0.0, None), ("bloquee", "conservation"));
        assert_eq!(cas("Not charging", "Standard", false, 60, 0.0, Some(47.0)), ("bloquee", "chaleur"));
        assert_eq!(cas("Not charging", "Long_Life", false, 60, 0.0, Some(30.0)), ("bloquee", "micrologiciel"));
        assert_eq!(cas("Not charging", "Fast", false, 100, 0.0, None), ("bloquee", "pleine"));
        assert_eq!(verdict(&Etat::default(), &Mesure { pct: 50, batterie_w: 5.0, volts: 7.7, degres: None }), ("debranche", ""));
    }

    #[test]
    fn champs() {
        assert_eq!(champ("watts=100 degres=36.4", "watts"), Some(100.0));
        assert_eq!(champ("watts=100 degres=36.4", "degres"), Some(36.4));
        assert_eq!(champ("", "watts"), None);
    }
}
