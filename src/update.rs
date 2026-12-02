//! Mise à jour depuis les publications GitHub : vérification au plus une fois
//! par jour, installation seulement sur demande.
//!
//! Aucune dépendance de compilation : `curl` et `tar` du système, présents
//! d'origine sous Windows 10 et suivants, macOS, et presque tout Linux. Sans
//! eux ou sans réseau, la vérification échoue en silence.

use crate::config;
use crate::stats;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::OnceLock;
use std::thread;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// Page à ouvrir pour une installation à la main.
pub const PAGE: &str = "https://github.com/KihonNeko/tita/releases";
const LATEST: &str = "https://api.github.com/repos/KihonNeko/tita/releases/latest";
/// Seule origine acceptée pour l'archive à installer.
const DOWNLOADS: &str = "https://github.com/KihonNeko/tita/releases/download/";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// Version sans le « v » de l'étiquette.
    pub version: String,
    /// Adresse de l'archive pour ce système.
    pub url: String,
}

/// Les messages sont produits à l'affichage : la langue est propre au thread
/// de l'interface, pas à celui qui télécharge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Network,
    /// La publication n'a pas d'archive pour ce système.
    NoBuild,
    Archive,
    /// Le programme téléchargé ne s'annonce pas comme la version attendue.
    Version(String),
    /// L'exécutable en place n'a pas pu être remplacé.
    Replace(String),
    /// Le système n'a pas pu prendre le téléchargement en charge.
    Handoff,
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Error::Network => crate::tr!(
                "Impossible de joindre GitHub (pas de réseau, ou « curl » absent).",
                "Could not reach GitHub (no network, or \"curl\" missing)."
            ),
            Error::NoBuild => crate::tr!(
                "Pas de version publiée pour ce système.",
                "No published build for this system."
            ),
            Error::Archive => crate::tr!(
                "L'archive téléchargée est illisible.",
                "The downloaded archive could not be read."
            ),
            Error::Version(found) => crate::tr!(
                "Le programme téléchargé ne démarre pas ici, ou n'est pas la version attendue ({found}).",
                "The downloaded program does not start here, or is not the expected version ({found})."
            ),
            Error::Replace(detail) => crate::tr!(
                "Impossible de remplacer le programme : {detail}",
                "Could not replace the program: {detail}"
            ),
            Error::Handoff => crate::tr!(
                "Impossible d'ouvrir le téléchargement (pas de navigateur ?).",
                "Could not open the download (no browser?)."
            ),
        }
    }
}

/// Ce que fournit une plateforme où `curl`, `tar` et le remplacement de
/// l'exécutable n'ont pas de sens (Android) : elle va chercher la réponse de
/// GitHub elle-même, et confie l'installation au système.
pub struct Platform {
    /// Fin du nom du fichier publié pour cette plateforme.
    pub asset_suffix: &'static str,
    /// Renvoie le texte servi à cette adresse.
    pub fetch: fn(&str) -> Result<String, Error>,
    /// Remet la publication au système, qui la télécharge et l'installe.
    pub install: fn(&Release) -> Result<(), Error>,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

/// À appeler une fois, avant toute vérification.
pub fn set_platform(platform: Platform) {
    let _ = PLATFORM.set(platform);
}

/// Vrai si l'installation est confiée au système : le programme n'est pas
/// remplacé sur place, et il n'y a rien à relancer tant que l'utilisateur
/// n'a pas ouvert le fichier téléchargé.
pub fn handed_off() -> bool {
    PLATFORM.get().is_some()
}

/// Fin du nom de l'archive publiée pour ce système (voir `release.yml`).
fn asset_suffix() -> Option<&'static str> {
    if let Some(p) = PLATFORM.get() {
        return Some(p.asset_suffix);
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x86_64.tar.gz"),
        ("macos", "aarch64") => Some("macos-arm64.tar.gz"),
        ("macos", "x86_64") => Some("macos-x86_64.tar.gz"),
        ("windows", "x86_64") => Some("windows-x86_64.zip"),
        _ => None,
    }
}

/// `v1.2.3-rc1` -> `[1, 2, 3]`. `None` si ce n'est pas une version.
fn version_key(v: &str) -> Option<[u64; 3]> {
    let v = v.trim().trim_start_matches('v');
    let core = v.split(['-', '+']).next()?;
    let mut key = [0u64; 3];
    let mut parts = core.split('.');
    for slot in &mut key {
        match parts.next() {
            Some(p) => *slot = p.parse().ok()?,
            None => break,
        }
    }
    (parts.next().is_none() && !core.is_empty()).then_some(key)
}

/// `latest` est-elle une version strictement plus récente que `current` ?
pub fn newer(latest: &str, current: &str) -> bool {
    match (version_key(latest), version_key(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Lit la réponse de GitHub. `Ok(None)` : rien de plus récent que `current`.
fn parse_release(json: &str, current: &str, suffix: Option<&str>) -> Result<Option<Release>, Error> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|_| Error::Network)?;
    let tag = v["tag_name"].as_str().ok_or(Error::Network)?;
    if !newer(tag, current) {
        return Ok(None);
    }
    let suffix = suffix.ok_or(Error::NoBuild)?;
    let url = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(suffix)))
        .and_then(|a| a["browser_download_url"].as_str())
        .filter(|u| u.starts_with(DOWNLOADS))
        .ok_or(Error::NoBuild)?;
    Ok(Some(Release { version: tag.trim_start_matches('v').to_string(), url: url.to_string() }))
}

/// Outil du système. Sous Windows on prend celui de System32 : un `tar` venu
/// d'un autre environnement (Git Bash...) ne sait pas lire les `.zip`.
pub(crate) fn tool(name: &str) -> Command {
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        let path = Path::new(&root).join("System32").join(format!("{name}.exe"));
        if path.exists() {
            return quiet(Command::new(path));
        }
    }
    quiet(Command::new(name))
}

/// Rien ne doit s'écrire par-dessus l'interface.
fn quiet(mut c: Command) -> Command {
    c.stdin(Stdio::null()).stderr(Stdio::null());
    c
}

/// Cherche la dernière publication. `Ok(None)` : tita est à jour.
pub fn check() -> Result<Option<Release>, Error> {
    if let Some(p) = PLATFORM.get() {
        return parse_release(&(p.fetch)(LATEST)?, CURRENT, Some(p.asset_suffix));
    }
    let out = tool("curl")
        .args(["-fsSL", "--max-time", "10", "-H", "Accept: application/vnd.github+json", LATEST])
        .output()
        .map_err(|_| Error::Network)?;
    if !out.status.success() {
        return Err(Error::Network);
    }
    parse_release(&String::from_utf8_lossy(&out.stdout), CURRENT, asset_suffix())
}

/// Télécharge la publication et remplace l'exécutable en cours. Le programme
/// qui tourne continue sur l'ancien ; le nouveau sert au prochain lancement.
pub fn install(rel: &Release) -> Result<(), Error> {
    if !rel.url.starts_with(DOWNLOADS) {
        return Err(Error::NoBuild);
    }
    if let Some(p) = PLATFORM.get() {
        return (p.install)(rel);
    }
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| Error::Replace(e.to_string()))?;
    let work = std::env::temp_dir().join(format!("tita-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|e| Error::Replace(e.to_string()))?;
    let result = (|| {
        let archive = work.join("archive");
        let got = tool("curl")
            .args(["-fsSL", "--max-time", "300", "-o"])
            .arg(&archive)
            .arg(&rel.url)
            .stdout(Stdio::null())
            .status();
        if !got.is_ok_and(|s| s.success()) {
            return Err(Error::Network);
        }
        install_archive(&archive, &work, &exe, &rel.version)
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// Extrait `archive` dans `work`, vérifie le programme obtenu, puis le met à
/// la place de `exe`.
fn install_archive(archive: &Path, work: &Path, exe: &Path, version: &str) -> Result<(), Error> {
    let extracted = tool("tar").arg("-xf").arg(archive).arg("-C").arg(work).stdout(Stdio::null()).status();
    let new = work.join(format!("tita{}", std::env::consts::EXE_SUFFIX));
    if !extracted.is_ok_and(|s| s.success()) || !new.is_file() {
        return Err(Error::Archive);
    }
    // Avant de toucher à l'existant : le nouveau programme démarre-t-il sur
    // cette machine, et est-ce bien la version annoncée ? (Sinon la mise à
    // jour serait reproposée sans fin.)
    let announced = quiet(Command::new(&new))
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if announced != format!("tita {version}") {
        return Err(Error::Version(if announced.is_empty() { "?".into() } else { announced }));
    }
    replace(&new, exe)
}

/// `tita.exe` -> `tita.exe.old`, à côté de l'exécutable.
fn sibling(exe: &Path, ext: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(ext);
    exe.with_file_name(name)
}

fn replace(new: &Path, exe: &Path) -> Result<(), Error> {
    let fail = |e: std::io::Error| Error::Replace(format!("{} ({e})", exe.display()));
    // Copie à côté de la cible : le renommage final se fait sur le même disque.
    let staged = sibling(exe, "new");
    fs::copy(new, &staged).map_err(fail)?;
    let swapped = if cfg!(windows) {
        // Un programme en cours ne peut pas être écrasé, mais il peut être
        // renommé : l'ancien est mis de côté et supprimé au lancement suivant.
        let old = sibling(exe, "old");
        let _ = fs::remove_file(&old);
        fs::rename(exe, &old).and_then(|_| {
            fs::rename(&staged, exe).inspect_err(|_| {
                let _ = fs::rename(&old, exe);
            })
        })
    } else {
        fs::rename(&staged, exe)
    };
    swapped.map_err(|e| {
        let _ = fs::remove_file(&staged);
        fail(e)
    })
}

/// Supprime l'ancien exécutable laissé par une mise à jour (Windows).
pub fn cleanup_old() {
    if let Ok(exe) = std::env::current_exe().and_then(fs::canonicalize) {
        let _ = fs::remove_file(sibling(&exe, "old"));
    }
}

// ───────────────────────── Vérification en arrière-plan ─────────────────────────

/// Résultat de la dernière vérification, gardé d'un lancement à l'autre.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Cache {
    /// Date locale AAAA-MM-JJ de la dernière vérification réussie.
    checked: String,
    latest: Option<Release>,
}

impl Cache {
    fn path() -> Option<PathBuf> {
        config::data_file("update.json")
    }

    fn load() -> Cache {
        Cache::path()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        if let (Some(p), Ok(text)) = (Cache::path(), serde_json::to_string(self)) {
            if let Some(dir) = p.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(p, text);
        }
    }

    /// Mise à jour connue et toujours d'actualité pour la version `current`.
    fn available(&self, current: &str) -> Option<Release> {
        self.latest.clone().filter(|r| newer(&r.version, current))
    }
}

/// Ce que l'interface sait des mises à jour.
#[derive(Default)]
pub struct Updates {
    pub available: Option<Release>,
    rx: Option<Receiver<Option<Release>>>,
}

impl Updates {
    /// Reprend le dernier résultat connu et, si la dernière vérification date
    /// d'un autre jour, en lance une sans bloquer le démarrage.
    pub fn start(enabled: bool) -> Updates {
        if !enabled {
            return Updates::default();
        }
        let cache = Cache::load();
        let available = cache.available(CURRENT);
        let today = stats::today();
        if cache.checked == today {
            return Updates { available, rx: None };
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // Échec (hors ligne...) : rien n'est noté, on réessaiera au prochain lancement.
            if let Ok(latest) = check() {
                Cache { checked: today, latest: latest.clone() }.save();
                let _ = tx.send(latest);
            }
        });
        Updates { available, rx: Some(rx) }
    }

    /// À appeler régulièrement : récupère le résultat de la vérification.
    pub fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(latest) => {
                self.available = latest;
                self.rx = None;
            }
            Err(TryRecvError::Disconnected) => self.rx = None,
            Err(TryRecvError::Empty) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: &str = r#"{
        "tag_name": "v0.3.0",
        "assets": [
            {"name": "tita-v0.3.0-linux-x86_64.tar.gz",
             "browser_download_url": "https://github.com/KihonNeko/tita/releases/download/v0.3.0/tita-v0.3.0-linux-x86_64.tar.gz"},
            {"name": "tita-v0.3.0-windows-x86_64.zip",
             "browser_download_url": "https://github.com/KihonNeko/tita/releases/download/v0.3.0/tita-v0.3.0-windows-x86_64.zip"},
            {"name": "tita-v0.3.0-macos-arm64.tar.gz",
             "browser_download_url": "https://example.com/tita-v0.3.0-macos-arm64.tar.gz"}
        ]
    }"#;

    #[test]
    fn compares_versions() {
        assert!(newer("v0.3.0", "0.2.0"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("1.0", "0.99.99"));
        assert!(newer("v0.3.1-rc1", "0.3.0"));
        assert!(!newer("v0.2.0", "0.2.0"));
        assert!(!newer("0.2", "0.2.0"));
        assert!(!newer("v0.1.9", "0.2.0"));
        // Ce qui n'est pas une version ne déclenche jamais de mise à jour.
        for bad in ["", "latest", "v", "1.2.3.4", "1..2", "-1.0"] {
            assert!(!newer(bad, "0.2.0"), "{bad}");
        }
    }

    #[test]
    fn reads_the_release_for_this_system() {
        let rel = parse_release(JSON, "0.2.0", Some("windows-x86_64.zip")).unwrap().unwrap();
        assert_eq!(rel.version, "0.3.0");
        assert!(rel.url.ends_with("/v0.3.0/tita-v0.3.0-windows-x86_64.zip"));
        // Déjà à jour, ou en avance sur la dernière publication : rien.
        assert_eq!(parse_release(JSON, "0.3.0", Some("windows-x86_64.zip")), Ok(None));
        assert_eq!(parse_release(JSON, "0.4.0", None), Ok(None));
        // Plus récent mais rien pour ce système, ou archive hébergée ailleurs.
        assert_eq!(parse_release(JSON, "0.2.0", None), Err(Error::NoBuild));
        assert_eq!(parse_release(JSON, "0.2.0", Some("linux-aarch64.tar.gz")), Err(Error::NoBuild));
        assert_eq!(parse_release(JSON, "0.2.0", Some("macos-arm64.tar.gz")), Err(Error::NoBuild));
        // Réponse inattendue (limite de requêtes, page d'erreur...).
        assert_eq!(parse_release("{\"message\": \"rate limited\"}", "0.2.0", None), Err(Error::Network));
        assert_eq!(parse_release("<html>", "0.2.0", None), Err(Error::Network));
        assert!(asset_suffix().is_none_or(|s| s.ends_with(".tar.gz") || s.ends_with(".zip")));
    }

    #[test]
    fn cache_only_offers_what_is_still_newer() {
        let rel = Release { version: "0.3.0".into(), url: format!("{DOWNLOADS}v0.3.0/x") };
        let cache = Cache { checked: "2026-12-01".into(), latest: Some(rel.clone()) };
        assert_eq!(cache.available("0.2.0"), Some(rel));
        // Une fois la mise à jour faite, l'ancien résultat ne propose plus rien.
        assert_eq!(cache.available("0.3.0"), None);
        assert_eq!(Cache::default().available("0.2.0"), None);
        let text = serde_json::to_string(&cache).unwrap();
        assert_eq!(serde_json::from_str::<Cache>(&text).unwrap(), cache);
        assert_eq!(serde_json::from_str::<Cache>("{}").unwrap(), Cache::default());
        // Désactivée : ni résultat ni vérification.
        let mut u = Updates::start(false);
        u.poll();
        assert!(u.available.is_none() && u.rx.is_none());
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tita-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn replaces_the_executable_in_place() {
        let dir = temp("replace");
        let exe = dir.join(format!("tita{}", std::env::consts::EXE_SUFFIX));
        let new = dir.join("downloaded");
        fs::write(&exe, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        replace(&new, &exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert!(!sibling(&exe, "new").exists());
        // Sous Windows l'ancien est mis de côté ; ailleurs il est remplacé d'un coup.
        assert_eq!(sibling(&exe, "old").exists(), cfg!(windows));

        // Dossier où l'on ne peut pas écrire : erreur claire, l'existant est intact.
        let missing = dir.join("nowhere").join("tita");
        let err = replace(&new, &missing).unwrap_err();
        assert!(matches!(&err, Error::Replace(d) if d.contains("nowhere")), "{err:?}");
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Archive comme celles des publications, avec un faux `tita` qui annonce
    /// sa version.
    #[cfg(unix)]
    #[test]
    fn installs_from_an_archive_only_if_the_version_matches() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("archive");
        let (dist, work) = (dir.join("dist"), dir.join("work"));
        fs::create_dir_all(&dist).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(dist.join("tita"), "#!/bin/sh\necho 'tita 9.9.9'\n").unwrap();
        fs::set_permissions(dist.join("tita"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dist.join("README.md"), "x").unwrap();
        let archive = dir.join("tita.tar.gz");
        let made = Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(&dist).arg(".").status().unwrap();
        assert!(made.success());
        let exe = dir.join("tita");
        fs::write(&exe, b"old").unwrap();

        // Version annoncée différente de celle attendue : on ne touche à rien.
        let err = install_archive(&archive, &work, &exe, "9.9.8").unwrap_err();
        assert_eq!(err, Error::Version("tita 9.9.9".into()));
        assert_eq!(fs::read(&exe).unwrap(), b"old");

        install_archive(&archive, &work, &exe, "9.9.9").unwrap();
        assert!(fs::read_to_string(&exe).unwrap().contains("9.9.9"));
        assert!(fs::metadata(&exe).unwrap().permissions().mode() & 0o111 != 0, "resté exécutable");

        // Fichier qui n'est pas une archive.
        fs::write(&archive, b"not an archive").unwrap();
        fs::remove_file(work.join("tita")).unwrap();
        assert_eq!(install_archive(&archive, &work, &exe, "9.9.9"), Err(Error::Archive));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_archives_from_elsewhere() {
        let rel = Release { version: "9.9.9".into(), url: "https://example.com/tita.tar.gz".into() };
        assert_eq!(install(&rel), Err(Error::NoBuild));
    }

    #[test]
    fn messages_follow_the_language() {
        use crate::config::Lang;
        let errors = [
            Error::Network,
            Error::NoBuild,
            Error::Archive,
            Error::Version("tita 0.1.0".into()),
            Error::Replace("/usr/bin/tita (denied)".into()),
        ];
        for e in &errors {
            assert!(e.message().contains(['é', 'è', 'à', 'ê']) || e.message().contains("Impossible"), "{e:?}");
        }
        crate::i18n::set(Lang::En);
        for e in &errors {
            let m = e.message();
            assert!(m.is_ascii(), "{m}");
        }
        assert!(Error::Version("tita 0.1.0".into()).message().contains("tita 0.1.0"));
        crate::i18n::set(Lang::Fr);
    }
}
