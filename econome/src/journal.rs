//! Une ligne JSON par événement, dans ~/.local/state/journaux/APPLI/. Même module que glime32/journaux.
#![allow(dead_code)]

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_JOUR: u64 = 5_000_000;
const MAX_TEXTE: usize = 500;

pub enum V {
    T(String),
    N(f64),
    B(bool),
}

impl From<&str> for V {
    fn from(v: &str) -> V {
        V::T(v.to_string())
    }
}
impl From<String> for V {
    fn from(v: String) -> V {
        V::T(v)
    }
}
impl From<bool> for V {
    fn from(v: bool) -> V {
        V::B(v)
    }
}
macro_rules! nombres { ($($t:ty)*) => { $(impl From<$t> for V { fn from(v: $t) -> V { V::N(v as f64) } })* } }
nombres!(f64 f32 i64 i32 u64 u32 u16 u8 usize);

struct Moi {
    appli: String,
    version: String,
    session: String,
}
static MOI: OnceLock<Moi> = OnceLock::new();

/// À appeler une fois au démarrage : note `demarrage` avec la version.
pub fn ouvrir(appli: &str, version: &str) {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let _ = MOI.set(Moi { appli: appli.into(), version: version.into(), session: base36(ms ^ ((std::process::id() as u64) << 20)) });
    noter("demarrage", &[]);
}

pub fn noter(evenement: &str, details: &[(&str, V)]) {
    ecrire("", evenement, details);
}

pub fn alerte(evenement: &str, details: &[(&str, V)]) {
    ecrire("alerte", evenement, details);
}

pub fn erreur(evenement: &str, details: &[(&str, V)]) {
    ecrire("erreur", evenement, details);
}

fn ecrire(niveau: &str, evenement: &str, details: &[(&str, V)]) {
    let Some(moi) = MOI.get() else { return };
    let l = ligne(&moi.appli, &moi.version, &moi.session, niveau, evenement, details);
    ajouter(&moi.appli, &l);
}

pub fn ligne(appli: &str, version: &str, session: &str, niveau: &str, evenement: &str, details: &[(&str, V)]) -> String {
    let mut o = String::with_capacity(200);
    let _ = write!(o, "{{\"t\":\"{}\",\"a\":\"{appli}\",\"v\":\"", maintenant());
    echapper(&mut o, version);
    let _ = write!(o, "\",\"s\":\"{session}\"");
    if !niveau.is_empty() {
        let _ = write!(o, ",\"n\":\"{niveau}\"");
    }
    o.push_str(",\"e\":\"");
    echapper(&mut o, evenement);
    o.push_str("\",\"d\":{");
    for (i, (cle, v)) in details.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o.push('"');
        echapper(&mut o, cle);
        o.push_str("\":");
        match v {
            _ if interdite(cle) => o.push_str("\"(caché)\""),
            V::N(n) if n.is_finite() => {
                let _ = write!(o, "{}", (n * 1000.0).round() / 1000.0);
            }
            V::N(_) => o.push_str("null"),
            V::B(b) => {
                let _ = write!(o, "{b}");
            }
            V::T(t) => {
                o.push('"');
                echapper(&mut o, &nettoyer(t));
                o.push('"');
            }
        }
    }
    o.push_str("}}\n");
    o
}

pub fn dossier(appli: &str) -> PathBuf {
    let base = std::env::var_os("JOURNAUX_DOSSIER").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state/journaux")
    });
    base.join(appli)
}

/// Un seul write en O_APPEND : plusieurs processus peuvent écrire dans le même fichier.
pub fn ajouter(appli: &str, lignes: &str) {
    let d = dossier(appli);
    let f = d.join(format!("{}.jsonl", &maintenant()[..10]));
    let ouvrir = || OpenOptions::new().create(true).append(true).open(&f);
    let Ok(mut w) = ouvrir().or_else(|_| fs::create_dir_all(&d).and_then(|_| ouvrir())) else { return };
    let taille = w.metadata().map_or(0, |m| m.len());
    if taille < MAX_JOUR {
        let _ = w.write_all(lignes.as_bytes());
        if taille + lignes.len() as u64 >= MAX_JOUR {
            let _ = w.write_all(ligne(appli, "", "", "alerte", "journal_plein", &[]).as_bytes());
        }
    }
}

pub fn interdite(cle: &str) -> bool {
    let c = cle.to_lowercase();
    ["passe", "password", "token", "jeton", "secret", "cookie", "message", "contact", "url", "adresse", "ssid", "titre", "title", "caption", "historique", "recherche", "presse_papiers"]
        .iter()
        .any(|m| c == *m || c.starts_with(&format!("{m}_")) || c.ends_with(&format!("_{m}")))
}

/// Coupe à 500 caractères ; une adresse web perd tout après le site, une adresse e-mail est cachée.
pub fn nettoyer(t: &str) -> String {
    let mut o = String::with_capacity(t.len().min(MAX_TEXTE + 8));
    for (i, mot) in t.split(' ').enumerate() {
        if i > 0 {
            o.push(' ');
        }
        if let Some(p) = mot.find("://") {
            let suite = &mot[p + 3..];
            let hote = suite.find(['/', '?', '#', '"', '\'', ')', '>']).unwrap_or(suite.len());
            let site = suite[..hote].rsplit('@').next().unwrap_or("");
            let _ = write!(o, "{}{}", &mot[..p + 3], site);
            if hote < suite.len() {
                o.push_str("/…");
            }
        } else if mot.find('@').is_some_and(|p| p > 0 && mot[p..].contains('.')) {
            o.push_str("(e-mail)");
        } else {
            o.push_str(mot);
        }
        if o.len() > MAX_TEXTE {
            let mut n = MAX_TEXTE;
            while !o.is_char_boundary(n) {
                n -= 1;
            }
            o.truncate(n);
            o.push('…');
            break;
        }
    }
    o
}

fn echapper(o: &mut String, t: &str) {
    for c in t.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push(' '),
            c if (c as u32) < 0x20 => {}
            c => o.push(c),
        }
    }
}

pub fn base36(mut n: u64) -> String {
    let mut o = Vec::new();
    while n > 0 {
        o.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
    }
    o.reverse();
    let t = String::from_utf8(o).unwrap_or_default();
    t[t.len().saturating_sub(6)..].to_string()
}

#[repr(C)]
#[derive(Default)]
struct Tm {
    sec: i32,
    min: i32,
    heure: i32,
    jour: i32,
    mois: i32,
    annee: i32,
    semaine: i32,
    jour_annee: i32,
    ete: i32,
    decalage: i64,
    zone: usize,
}
unsafe extern "C" {
    fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
}

pub fn maintenant() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    heure(d.as_secs() as i64, d.subsec_millis())
}

pub fn heure(secondes: i64, ms: u32) -> String {
    let mut tm = Tm::default();
    unsafe { localtime_r(&secondes, &mut tm) };
    let z = tm.decalage / 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{ms:03}{}{:02}:{:02}",
        tm.annee + 1900, tm.mois + 1, tm.jour, tm.heure, tm.min, tm.sec,
        if z < 0 { '-' } else { '+' }, z.abs() / 60, z.abs() % 60
    )
}

unsafe extern "C" {
    fn mktime(tm: *mut Tm) -> i64;
}

/// Secondes depuis 1970 pour une heure locale ; les jours hors du mois sont acceptés.
pub fn epoque(annee: i32, mois: i32, jour: i32, heure: i32, min: i32, sec: i32) -> i64 {
    let mut tm = Tm { annee: annee - 1900, mois: mois - 1, jour, heure, min, sec, ete: -1, ..Tm::default() };
    unsafe { mktime(&mut tm) }
}
