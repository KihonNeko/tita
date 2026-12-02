//! Réglages utilisateur, sauvegardés en TOML dans ~/.config/tita/config.toml.

use crate::curriculum::Track;
use crate::midi::Keyer;
use crate::morse::Timing;
use anyhow::Result;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Fr,
    En,
}

/// Ce qu'on émet dans le mode émission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendKind {
    Chars,
    Words,
    Free,
}

/// Silence exigé avant de décoder un caractère, puis un espace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tolerance {
    /// Souple pour une manipulation à la main, standard sinon.
    Auto,
    Relaxed,
    Standard,
    Strict,
}

impl Tolerance {
    /// Tolérance effective pour ce type de manipulateur.
    pub fn resolve(self, keyer: Keyer) -> Tolerance {
        match self {
            Tolerance::Auto if keyer.manual() => Tolerance::Relaxed,
            Tolerance::Auto => Tolerance::Standard,
            other => other,
        }
    }

    /// (fin de caractère, espace entre mots), en durées de point.
    pub fn gaps(self, keyer: Keyer) -> (f32, f32) {
        match self.resolve(keyer) {
            Tolerance::Relaxed => (5.0, 10.0),
            Tolerance::Strict => (2.5, 6.0),
            _ => (3.0, 7.0),
        }
    }
}

/// D'où vient le son quand on manipule sur l'adaptateur.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sidetone {
    Computer,
    Adapter,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Parcours actif : leçons par lettres ou ordre Koch.
    pub track: Track,
    /// Vitesse des caractères (mots/minute).
    pub char_wpm: f32,
    /// Vitesse effective (Farnsworth), <= char_wpm.
    pub eff_wpm: f32,
    /// Fréquence du son (Hz).
    pub freq: f32,
    /// Volume 0..1.
    pub volume: f32,
    /// Durée d'une session chronométrée (secondes).
    pub session_secs: u32,
    /// Précision (0..1) à atteindre pour débloquer de nouveaux caractères.
    pub unlock_threshold: f32,
    /// Montrer le motif ·− après une erreur.
    pub show_pattern_on_error: bool,
    /// Langue des listes de mots.
    pub lang: Lang,
    /// Langue de l'interface (par défaut : celle du système).
    #[serde(default = "system_lang")]
    pub ui_lang: Lang,
    /// "auto" ; sous Linux aussi "pw-cat" ou "aplay".
    pub backend: String,
    /// Chercher une nouvelle version sur GitHub au lancement (une fois par jour).
    pub check_updates: bool,
    /// Émission : type d'exercice.
    pub send_kind: SendKind,
    /// Émission : nombre d'exercices par session.
    pub send_count: u32,
    /// Émission : vitesse visée (mots/minute).
    pub send_wpm: f32,
    /// Émission : type de manipulateur réglé sur l'adaptateur Vail.
    pub keyer: Keyer,
    /// Émission : tolérance du décodeur sur les silences.
    pub send_tolerance: Tolerance,
    /// Émission : retour sonore de l'adaptateur (ordinateur ou buzzer).
    pub sidetone: Sidetone,
    /// Contact en direct : indicatif d'entraînement (vide : tiré au premier lancement).
    pub callsign: String,
    /// Contact en direct : clé de l'API Claude pour le correspondant IA.
    /// En clair dans le fichier, d'où ses droits restreints (voir `save`).
    pub ai_key: String,
    /// Si vrai, `save` ne fait rien (tests).
    #[serde(skip)]
    pub ephemeral: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            track: Track::Lessons,
            char_wpm: 20.0,
            eff_wpm: 8.0,
            freq: 650.0,
            volume: 0.6,
            session_secs: 300,
            unlock_threshold: 0.90,
            show_pattern_on_error: true,
            lang: Lang::Fr,
            ui_lang: Lang::Fr,
            backend: "auto".into(),
            check_updates: true,
            send_kind: SendKind::Chars,
            send_count: 20,
            send_wpm: 20.0,
            keyer: Keyer::IambicB,
            send_tolerance: Tolerance::Auto,
            sidetone: Sidetone::Computer,
            callsign: String::new(),
            ai_key: String::new(),
            ephemeral: false,
        }
    }
}

/// Réglages imposés par la plateforme quand elle n'a ni variables de langue
/// ni dossiers utilisateur classiques (Android).
static PLATFORM_LANG: OnceLock<Lang> = OnceLock::new();
static PLATFORM_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Indique la langue du système. À appeler avant `Config::load`.
pub fn set_system_lang(lang: Lang) {
    let _ = PLATFORM_LANG.set(lang);
}

/// Range réglages et statistiques dans `dir` plutôt que dans les dossiers
/// utilisateur. À appeler avant tout chargement.
pub fn set_data_dir(dir: PathBuf) {
    let _ = PLATFORM_DIR.set(dir);
}

/// Français si la langue du système est le français, anglais sinon.
fn system_lang() -> Lang {
    if let Some(lang) = PLATFORM_LANG.get() {
        return *lang;
    }
    let var = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
    match var {
        Some(v) if v.to_lowercase().starts_with("fr") => Lang::Fr,
        _ => Lang::En,
    }
}

fn dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("", "", "tita")
}

/// Fichier des réglages.
fn path() -> Option<PathBuf> {
    match PLATFORM_DIR.get() {
        Some(dir) => Some(dir.join("config.toml")),
        None => dirs().map(|d| d.config_dir().join("config.toml")),
    }
}

/// Fichier `name` dans le dossier des données (statistiques).
pub fn data_file(name: &str) -> Option<PathBuf> {
    match PLATFORM_DIR.get() {
        Some(dir) => Some(dir.join(name)),
        None => dirs().map(|d| d.data_dir().join(name)),
    }
}

impl Config {
    pub fn timing(&self) -> Timing {
        Timing::new(self.char_wpm, self.eff_wpm)
    }

    pub fn load() -> Config {
        // Fichier absent = texte vide : les valeurs par défaut par champ
        // s'appliquent (dont la langue du système).
        let text = path().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
        toml::from_str(&text)
            .or_else(|_| toml::from_str(""))
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        if self.ephemeral {
            return Ok(());
        }
        if let Some(p) = path() {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?;
            }
            write_private(&p, &toml::to_string_pretty(self)?)?;
        }
        Ok(())
    }

    /// Clé de l'API Claude : celle des réglages, sinon la variable
    /// d'environnement `ANTHROPIC_API_KEY`.
    pub fn api_key(&self) -> Option<String> {
        let own = clean_key(&self.ai_key);
        if !own.is_empty() {
            return Some(own);
        }
        std::env::var(KEY_ENV).ok().map(|k| clean_key(&k)).filter(|k| !k.is_empty())
    }

    /// La clé utilisée vient-elle de l'environnement plutôt que des réglages ?
    pub fn key_from_env(&self) -> bool {
        clean_key(&self.ai_key).is_empty() && self.api_key().is_some()
    }
}

pub const KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Ne garde d'une clé que ses caractères imprimables, sans espaces ni
/// guillemets : elle peut alors être passée telle quelle à `curl`.
pub fn clean_key(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\\' | '\'')).collect()
}

/// Écrit `text` dans un fichier lisible par son seul propriétaire : le
/// fichier de réglages peut contenir une clé d'API.
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        // Un fichier déjà là garde ses anciens droits : on les resserre.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(text.as_bytes())
    }
    #[cfg(not(unix))]
    fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_cleaned_and_fall_back_to_nothing() {
        assert_eq!(clean_key("  sk-ant-abc_123-XYZ \n"), "sk-ant-abc_123-XYZ");
        assert_eq!(clean_key("sk\"ant\\'é key"), "skantkey");
        let mut c = Config { ephemeral: true, ..Config::default() };
        c.ai_key = " sk-ant-test ".into();
        assert_eq!(c.api_key().as_deref(), Some("sk-ant-test"));
        assert!(!c.key_from_env());
    }

    #[test]
    fn old_config_files_still_load() {
        let c: Config = toml::from_str("char_wpm = 18.0\n").unwrap();
        assert_eq!(c.char_wpm, 18.0);
        assert!(c.ai_key.is_empty() && c.callsign.is_empty());
        let text = toml::to_string_pretty(&Config { ai_key: "k".into(), ..Config::default() }).unwrap();
        assert!(text.contains("ai_key = \"k\""));
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tita-cfg-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, "ai_key = \"secret\"\n").unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "ai_key = \"secret\"\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
