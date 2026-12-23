//! Adaptateur Vail (et Vail Lite) : un manipulateur ou une clé branché en USB.
//!
//! L'adaptateur est un périphérique USB MIDI standard. Au branchement il est
//! en « mode clavier » (il envoie Ctrl gauche / Ctrl droit) ; on le passe en
//! mode MIDI avec `B0 00 00`, il répond en renvoyant le même message. Il fait
//! alors lui-même le travail du manipulateur électronique et envoie la note 0
//! pour chaque élément déjà cadencé (notes 1 et 2 : palettes brutes, quand il
//! est en mode « passthrough »).
//!
//! Réglages envoyés : `C0 nn` (type de manipulateur), `B0 01 nn` (durée du
//! point, nn × 2 ms), `B0 02 nn` (note du buzzer), `B0 05 nn` (buzzer). Les
//! trois premiers sont écrits dans la mémoire flash de l'adaptateur à chaque
//! message : on ne les envoie donc que s'ils changent.
//!
//! - Linux : lecture/écriture directe de `/dev/snd/midiC*D*` (ALSA rawmidi),
//!   sans dépendance de compilation.
//! - Windows / macOS : `midir`.
//! - Android : le service MIDI du système, voir `midi_android.rs`.

use crate::i18n::t;
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Intervalle entre deux recherches de ports MIDI.
const SCAN_EVERY: Duration = Duration::from_millis(1500);

const MIDI_MODE: [u8; 3] = [0xB0, 0, 0x00];
const KEYBOARD_MODE: [u8; 3] = [0xB0, 0, 0x7F];
const BUZZER_ON: [u8; 3] = [0xB0, 5, 0x7F];
const BUZZER_OFF: [u8; 3] = [0xB0, 5, 0x00];

/// Type de manipulateur géré par l'adaptateur (valeur du Program Change).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keyer {
    Straight,
    Bug,
    ElBug,
    SingleDot,
    Ultimatic,
    Plain,
    IambicA,
    IambicB,
    Keyahead,
}

impl Keyer {
    pub const ALL: [Keyer; 9] = [
        Keyer::Straight,
        Keyer::Bug,
        Keyer::ElBug,
        Keyer::SingleDot,
        Keyer::Ultimatic,
        Keyer::Plain,
        Keyer::IambicA,
        Keyer::IambicB,
        Keyer::Keyahead,
    ];

    fn program(self) -> u8 {
        match self {
            Keyer::Straight => 1,
            Keyer::Bug => 2,
            Keyer::ElBug => 3,
            Keyer::SingleDot => 4,
            Keyer::Ultimatic => 5,
            Keyer::Plain => 6,
            Keyer::IambicA => 7,
            Keyer::IambicB => 8,
            Keyer::Keyahead => 9,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Keyer::Straight => t("Manipulateur droit", "Straight key"),
            Keyer::Bug => t("Bug (points automatiques)", "Bug (automatic dots)"),
            Keyer::ElBug => t("Bug électronique", "Electric bug"),
            Keyer::SingleDot => t("Point unique", "Single dot"),
            Keyer::Ultimatic => "Ultimatic",
            Keyer::Plain => t("Iambique simple", "Plain iambic"),
            Keyer::IambicA => t("Iambique A", "Iambic A"),
            Keyer::IambicB => t("Iambique B", "Iambic B"),
            Keyer::Keyahead => "Keyahead",
        }
    }

    /// Les traits (et les points, pour le manipulateur droit) sont-ils
    /// formés à la main ?
    pub fn manual(self) -> bool {
        matches!(self, Keyer::Straight | Keyer::Bug)
    }
}

/// Réglages à appliquer à l'adaptateur.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Setup {
    pub keyer: Keyer,
    /// Durée du point, en millisecondes.
    pub dit_ms: f32,
    /// Le buzzer de l'adaptateur sert-il de retour sonore ?
    pub buzzer: bool,
    /// Hauteur du retour sonore (Hz), si le buzzer est utilisé.
    pub freq: f32,
}

/// Les mêmes réglages tels qu'ils partent sur le fil.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wire {
    program: u8,
    dit: u8,
    /// Note MIDI du buzzer ; `None` si on ne s'en sert pas (on n'y touche pas).
    note: Option<u8>,
    buzzer: bool,
}

impl Setup {
    fn wire(&self) -> Wire {
        let dit = (self.dit_ms / 2.0).round().clamp(1.0, 127.0) as u8;
        let note = (69.0 + 12.0 * (self.freq.max(1.0) / 440.0).log2()).round().clamp(0.0, 127.0) as u8;
        Wire { program: self.keyer.program(), dit, note: self.buzzer.then_some(note), buzzer: self.buzzer }
    }
}

/// Messages à envoyer pour passer de `sent` (déjà appliqué) à `want`.
fn setup_messages(want: Wire, sent: Option<Wire>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if sent.map(|s| s.program) != Some(want.program) {
        out.push(vec![0xC0, want.program]);
    }
    if sent.map(|s| s.dit) != Some(want.dit) {
        out.push(vec![0xB0, 1, want.dit]);
    }
    if let Some(note) = want.note {
        if sent.and_then(|s| s.note) != Some(note) {
            out.push(vec![0xB0, 2, note]);
        }
    }
    if sent.map(|s| s.buzzer) != Some(want.buzzer) {
        out.push(if want.buzzer { BUZZER_ON } else { BUZZER_OFF }.to_vec());
    }
    out
}

/// Ce que l'interface reçoit.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Un adaptateur est reconnu (nom du port).
    Up(String),
    /// L'adaptateur a disparu.
    Down,
    /// Un port au nom d'adaptateur existe mais ne s'ouvre pas : pris par un
    /// autre logiciel, ou droits insuffisants.
    Blocked(String),
    /// Note 0 : manipulation déjà cadencée ; 1 : palette point ; 2 : palette
    /// trait. `at` est l'instant de réception, pris au plus près du port.
    Key { note: u8, down: bool, at: Instant },
}

/// Découpe un flux d'octets MIDI en messages de canal (statut courant
/// compris). Les messages système sont ignorés.
#[derive(Default)]
struct Parser {
    status: u8,
    data: [u8; 2],
    have: usize,
}

impl Parser {
    /// Renvoie `[statut, donnée 1, donnée 2]` quand un message est complet.
    fn feed(&mut self, b: u8) -> Option<[u8; 3]> {
        if b >= 0xF8 {
            return None; // temps réel : peut s'intercaler n'importe où
        }
        if b >= 0xF0 {
            self.status = 0;
            self.have = 0;
            return None;
        }
        if b & 0x80 != 0 {
            self.status = b;
            self.have = 0;
            return None;
        }
        if self.status == 0 {
            return None;
        }
        self.data[self.have] = b;
        self.have += 1;
        let need = if matches!(self.status & 0xF0, 0xC0 | 0xD0) { 1 } else { 2 };
        if self.have < need {
            return None;
        }
        self.have = 0;
        Some([self.status, self.data[0], if need == 2 { self.data[1] } else { 0 }])
    }
}

enum Incoming {
    Key { note: u8, down: bool },
    /// L'adaptateur a renvoyé notre changement de mode.
    Ack,
}

fn classify(m: [u8; 3]) -> Option<Incoming> {
    match m[0] & 0xF0 {
        0x90 if m[1] <= 2 => Some(Incoming::Key { note: m[1], down: m[2] > 0 }),
        0x80 if m[1] <= 2 => Some(Incoming::Key { note: m[1], down: false }),
        0xB0 if m[1] == 0 => Some(Incoming::Ack),
        _ => None,
    }
}

/// Instant d'un événement daté `stamp` par l'horloge du système, qui marque
/// `clock` à l'instant `now` (nanosecondes). Un horodatage absent, futur ou
/// plus vieux que `max` n'est pas cru : l'événement est daté de `now`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn backdate(now: Instant, clock: i64, stamp: i64, max: Duration) -> Instant {
    if stamp <= 0 || stamp > clock {
        return now;
    }
    let age = Duration::from_nanos((clock - stamp) as u64);
    if age > max { now } else { now.checked_sub(age).unwrap_or(now) }
}

/// Le nom du port ressemble-t-il à une carte utilisée par l'adaptateur ?
fn known(name: &str) -> bool {
    let n = name.to_lowercase();
    ["vail", "trinkey", "xiao", "qt py", "qtpy"].iter().any(|k| n.contains(k))
}

// ─────────────────────────── Accès aux ports ───────────────────────────

/// Port MIDI trouvé par une recherche.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub id: String,
    pub name: String,
}

pub enum Msg {
    /// Octets reçus d'un port.
    Data { id: String, at: Instant, bytes: Vec<u8> },
    /// Le port ne répond plus.
    #[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
    Lost(String),
    Setup(Setup),
    Stop,
}

pub trait Port {
    /// Envoie un message complet. `false` si l'écriture a échoué.
    fn send(&mut self, bytes: &[u8]) -> bool;
}

pub trait Backend {
    type Port: Port;
    fn scan(&mut self) -> Vec<Found>;
    /// Ouvre le port en lecture et écriture ; les octets reçus partent dans `tx`.
    fn open(&mut self, found: &Found, tx: Sender<Msg>) -> Option<Self::Port>;
}

struct Open<P> {
    found: Found,
    port: P,
    parser: Parser,
    /// C'est bien un adaptateur : nom connu, ou il a répondu.
    confirmed: bool,
    sent: Option<Wire>,
}

struct Manager<B: Backend> {
    backend: B,
    open: Vec<Open<B::Port>>,
    want: Option<Setup>,
    out: Sender<Event>,
    /// Port déjà signalé comme impossible à ouvrir (un seul signalement).
    blocked: Option<String>,
}

impl<B: Backend> Manager<B> {
    fn rescan(&mut self, tx: &Sender<Msg>) {
        let found = self.backend.scan();
        let gone: Vec<String> = self
            .open
            .iter()
            .filter(|o| !found.contains(&o.found))
            .map(|o| o.found.id.clone())
            .collect();
        for id in gone {
            self.remove(&id);
        }
        // S'il y a un port au nom connu, on ne dérange pas les autres appareils.
        let any_known = found.iter().any(|f| known(&f.name));
        for f in found {
            if self.open.iter().any(|o| o.found.id == f.id) || (any_known && !known(&f.name)) {
                continue;
            }
            let confirmed = known(&f.name);
            let opened = self.backend.open(&f, tx.clone());
            let Some(port) = opened.and_then(|mut p| p.send(&MIDI_MODE).then_some(p)) else {
                if confirmed && self.blocked.as_deref() != Some(&f.id) {
                    let _ = self.out.send(Event::Blocked(f.name.clone()));
                    self.blocked = Some(f.id);
                }
                continue;
            };
            if self.blocked.as_deref() == Some(&f.id) {
                self.blocked = None;
            }
            self.open.push(Open { found: f, port, parser: Parser::default(), confirmed, sent: None });
            if confirmed {
                let i = self.open.len() - 1;
                self.announce(i);
            }
        }
    }

    fn announce(&mut self, i: usize) {
        let _ = self.out.send(Event::Up(self.open[i].found.name.clone()));
        self.apply(i);
    }

    /// Envoie au port `i` ce qui manque pour atteindre les réglages voulus.
    fn apply(&mut self, i: usize) {
        let Some(want) = self.want.map(|s| s.wire()) else { return };
        let o = &mut self.open[i];
        if !o.confirmed {
            return;
        }
        for m in setup_messages(want, o.sent) {
            o.port.send(&m);
        }
        // `note` : garder la dernière envoyée si on n'en envoie pas cette fois.
        o.sent = Some(Wire { note: want.note.or(o.sent.and_then(|s| s.note)), ..want });
    }

    fn remove(&mut self, id: &str) {
        if let Some(i) = self.open.iter().position(|o| o.found.id == id) {
            let o = self.open.remove(i);
            if o.confirmed && !self.open.iter().any(|o| o.confirmed) {
                let _ = self.out.send(Event::Down);
            }
        }
    }

    fn data(&mut self, id: &str, at: Instant, bytes: &[u8]) {
        let Some(i) = self.open.iter().position(|o| o.found.id == id) else { return };
        for b in bytes {
            let Some(incoming) = self.open[i].parser.feed(*b).and_then(classify) else { continue };
            if !self.open[i].confirmed {
                self.open[i].confirmed = true;
                self.announce(i);
            }
            if let Incoming::Key { note, down } = incoming {
                let _ = self.out.send(Event::Key { note, down, at });
            }
        }
    }

    /// Rend l'adaptateur comme au branchement : buzzer actif, mode clavier.
    fn restore(&mut self) {
        for o in self.open.iter_mut().filter(|o| o.confirmed) {
            if o.sent.is_some_and(|s| !s.buzzer) {
                o.port.send(&BUZZER_ON);
            }
            o.port.send(&KEYBOARD_MODE);
        }
    }

    fn run(mut self, rx: Receiver<Msg>, tx: Sender<Msg>) {
        let mut next_scan = Instant::now();
        loop {
            if Instant::now() >= next_scan {
                self.rescan(&tx);
                next_scan = Instant::now() + SCAN_EVERY;
            }
            match rx.recv_timeout(next_scan.saturating_duration_since(Instant::now())) {
                Ok(Msg::Data { id, at, bytes }) => self.data(&id, at, &bytes),
                Ok(Msg::Lost(id)) => self.remove(&id),
                Ok(Msg::Setup(s)) => {
                    self.want = Some(s);
                    for i in 0..self.open.len() {
                        self.apply(i);
                    }
                }
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        self.restore();
    }
}

/// Liaison avec l'adaptateur : un thread cherche les ports, les ouvre et
/// relaie la manipulation. Tout est rendu à la destruction.
pub struct Midi {
    tx: Sender<Msg>,
    events: Receiver<Event>,
    thread: Option<JoinHandle<()>>,
}

impl Midi {
    pub fn start() -> Midi {
        Midi::with_backend(platform::backend)
    }

    /// `make` est appelé dans le thread : le backend n'a pas à être `Send`.
    fn with_backend<B: Backend + 'static>(make: impl FnOnce() -> B + Send + 'static) -> Midi {
        let (tx, rx) = mpsc::channel();
        let (out, events) = mpsc::channel();
        let tx2 = tx.clone();
        let thread = thread::spawn(move || {
            Manager { backend: make(), open: Vec::new(), want: None, out, blocked: None }.run(rx, tx2);
        });
        Midi { tx, events, thread: Some(thread) }
    }

    /// Réglages voulus : appliqués tout de suite aux adaptateurs présents,
    /// et à ceux qui seront branchés ensuite.
    pub fn configure(&self, setup: Setup) {
        let _ = self.tx.send(Msg::Setup(setup));
    }

    pub fn poll(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

impl Drop for Midi {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    //! ALSA rawmidi : chaque port est un fichier `/dev/snd/midiC<carte>D<n>`.

    use super::{Backend, Found, Msg, Port};
    use std::fs::{self, File, OpenOptions};
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    pub struct Raw {
        pub dir: PathBuf,
        pub cards: PathBuf,
    }

    pub fn backend() -> Raw {
        Raw { dir: "/dev/snd".into(), cards: "/proc/asound/cards".into() }
    }

    /// Nom d'une carte d'après `/proc/asound/cards` :
    /// ` 1 [M0             ]: USB-Audio - TRRS Trinkey M0`.
    fn card_name(cards: &str, card: &str) -> Option<String> {
        cards.lines().find_map(|l| {
            let (num, rest) = l.trim_start().split_once(' ')?;
            if num != card {
                return None;
            }
            let (_, name) = rest.split_once("]: ")?;
            Some(name.rsplit(" - ").next().unwrap_or(name).trim().to_string())
        })
    }

    impl Backend for Raw {
        type Port = RawPort;

        fn scan(&mut self) -> Vec<Found> {
            let cards = fs::read_to_string(&self.cards).unwrap_or_default();
            let Ok(dir) = fs::read_dir(&self.dir) else { return Vec::new() };
            let mut out: Vec<Found> = dir
                .flatten()
                .filter_map(|e| {
                    let file = e.file_name().into_string().ok()?;
                    let (card, dev) = file.strip_prefix("midiC")?.split_once('D')?;
                    let name = card_name(&cards, card).unwrap_or_else(|| format!("MIDI {card}:{dev}"));
                    Some(Found { id: e.path().to_string_lossy().into_owned(), name })
                })
                .collect();
            out.sort_by(|a, b| a.id.cmp(&b.id));
            out
        }

        fn open(&mut self, found: &Found, tx: Sender<Msg>) -> Option<RawPort> {
            // Non bloquant : un port occupé échoue au lieu d'attendre.
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&found.id)
                .ok()?;
            let mut reader = file.try_clone().ok()?;
            let stop = Arc::new(AtomicBool::new(false));
            let (stop2, id) = (stop.clone(), found.id.clone());
            thread::spawn(move || {
                let mut buf = [0u8; 64];
                while !stop2.load(Ordering::Relaxed) {
                    let mut pfd = libc::pollfd { fd: reader.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: `pfd` est une structure valide, vivante pendant l'appel.
                    let n = unsafe { libc::poll(&mut pfd, 1, 100) };
                    let at = Instant::now();
                    if n <= 0 {
                        continue;
                    }
                    let lost = if pfd.revents & libc::POLLIN != 0 {
                        match reader.read(&mut buf) {
                            Ok(0) => true,
                            Ok(n) => {
                                let data = Msg::Data { id: id.clone(), at, bytes: buf[..n].to_vec() };
                                tx.send(data).is_err()
                            }
                            Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
                        }
                    } else {
                        true // débranché
                    };
                    if lost {
                        let _ = tx.send(Msg::Lost(id));
                        break;
                    }
                }
            });
            Some(RawPort { file, stop })
        }
    }

    pub struct RawPort {
        file: File,
        stop: Arc<AtomicBool>,
    }

    impl Port for RawPort {
        fn send(&mut self, bytes: &[u8]) -> bool {
            self.file.write_all(bytes).is_ok()
        }
    }

    impl Drop for RawPort {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_card_names() {
            let cards = " 0 [PCH            ]: HDA-Intel - HDA Intel PCH\n\
                         \x20                     HDA Intel PCH at 0xf7f10000 irq 33\n\
                         \x2012 [M0             ]: USB-Audio - TRRS Trinkey M0\n\
                         \x20                     Adafruit TRRS Trinkey M0 at usb-0000:00:14.0-2\n";
            assert_eq!(card_name(cards, "12").as_deref(), Some("TRRS Trinkey M0"));
            assert_eq!(card_name(cards, "0").as_deref(), Some("HDA Intel PCH"));
            assert_eq!(card_name(cards, "1"), None);
        }
    }
}

#[cfg(target_os = "android")]
#[path = "midi_android.rs"]
mod platform;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod platform {
    //! CoreMIDI / WinMM via `midir`.

    use super::{Backend, Found, Msg, Port};
    use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};
    use std::sync::mpsc::Sender;
    use std::time::Instant;

    const CLIENT: &str = "tita";

    pub struct Native;

    pub fn backend() -> Native {
        Native
    }

    impl Backend for Native {
        type Port = NativePort;

        fn scan(&mut self) -> Vec<Found> {
            let Ok(input) = MidiInput::new(CLIENT) else { return Vec::new() };
            input
                .ports()
                .iter()
                .filter_map(|p| Some(Found { id: p.id(), name: input.port_name(p).ok()? }))
                .collect()
        }

        fn open(&mut self, found: &Found, tx: Sender<Msg>) -> Option<NativePort> {
            let mut input = MidiInput::new(CLIENT).ok()?;
            input.ignore(Ignore::All);
            let in_port = input.find_port_by_id(&found.id)?;
            let output = MidiOutput::new(CLIENT).ok()?;
            // La sortie du même appareil : même nom, ou à défaut la seule sortie.
            let outs = output.ports();
            let name_of = |i: usize| output.port_name(&outs[i]).unwrap_or_default();
            let same = (0..outs.len())
                .find(|i| name_of(*i) == found.name)
                .or_else(|| {
                    (0..outs.len()).find(|i| {
                        let n = name_of(*i);
                        !n.is_empty() && (n.contains(&found.name) || found.name.contains(&n))
                    })
                })
                .or((outs.len() == 1).then_some(0))?;
            let out = output.connect(&outs[same], CLIENT).ok()?;
            let id = found.id.clone();
            let conn = input
                .connect(
                    &in_port,
                    CLIENT,
                    move |_, bytes, _| {
                        let _ = tx.send(Msg::Data { id: id.clone(), at: Instant::now(), bytes: bytes.to_vec() });
                    },
                    (),
                )
                .ok()?;
            Some(NativePort { _conn: conn, out })
        }
    }

    pub struct NativePort {
        _conn: MidiInputConnection<()>,
        out: MidiOutputConnection,
    }

    impl Port for NativePort {
        fn send(&mut self, bytes: &[u8]) -> bool {
            self.out.send(bytes).is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Ports factices : tout ce qui est envoyé est noté dans `log`.
    struct Fake {
        ports: Arc<Mutex<Vec<Found>>>,
        log: Log,
        /// L'adaptateur renvoie-t-il le changement de mode ?
        echo: bool,
        /// Les ports refusent-ils de s'ouvrir (occupés) ?
        busy: bool,
    }

    struct FakePort {
        id: String,
        log: Log,
        tx: Sender<Msg>,
        echo: bool,
    }

    impl Port for FakePort {
        fn send(&mut self, bytes: &[u8]) -> bool {
            self.log.lock().unwrap().push((self.id.clone(), bytes.to_vec()));
            if self.echo && bytes[..2] == [0xB0, 0] {
                let _ = self.tx.send(Msg::Data { id: self.id.clone(), at: Instant::now(), bytes: bytes.to_vec() });
            }
            true
        }
    }

    impl Backend for Fake {
        type Port = FakePort;
        fn scan(&mut self) -> Vec<Found> {
            self.ports.lock().unwrap().clone()
        }
        fn open(&mut self, found: &Found, tx: Sender<Msg>) -> Option<FakePort> {
            if self.busy {
                return None;
            }
            Some(FakePort { id: found.id.clone(), log: self.log.clone(), tx, echo: self.echo })
        }
    }

    fn found(id: &str, name: &str) -> Found {
        Found { id: id.into(), name: name.into() }
    }

    fn manager(ports: &[Found], echo: bool) -> (Manager<Fake>, Receiver<Event>, Log, Sender<Msg>, Receiver<Msg>) {
        let log: Log = Default::default();
        let (out, events) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let backend = Fake { ports: Arc::new(Mutex::new(ports.to_vec())), log: log.clone(), echo, busy: false };
        (Manager { backend, open: Vec::new(), want: None, out, blocked: None }, events, log, tx, rx)
    }

    /// Fait traiter au gestionnaire les octets reçus en attente.
    fn pump(m: &mut Manager<Fake>, rx: &Receiver<Msg>) {
        while let Ok(msg) = rx.try_recv() {
            if let Msg::Data { id, at, bytes } = msg {
                m.data(&id, at, &bytes);
            }
        }
    }

    fn sent(log: &Log) -> Vec<Vec<u8>> {
        log.lock().unwrap().drain(..).map(|(_, b)| b).collect()
    }

    const SETUP: Setup = Setup { keyer: Keyer::IambicB, dit_ms: 60.0, buzzer: false, freq: 650.0 };

    #[test]
    fn parser_handles_running_status_and_realtime() {
        let mut p = Parser::default();
        let mut out = Vec::new();
        // Note on, octet temps réel au milieu, statut courant, PC (2 octets), sysex ignoré.
        for b in [0x90, 0x00, 0xF8, 0x7F, 0x00, 0x00, 0xC0, 0x08, 0xF0, 0x01, 0x02, 0xF7, 0x05, 0x80, 0x01, 0x00] {
            out.extend(p.feed(b));
        }
        assert_eq!(out, vec![[0x90, 0, 0x7F], [0x90, 0, 0], [0xC0, 8, 0], [0x80, 1, 0]]);
    }

    #[test]
    fn known_adapter_is_configured_once() {
        let (mut m, events, log, tx, _rx) = manager(&[found("a", "TRRS Trinkey M0"), found("b", "Piano")], false);
        m.want = Some(SETUP);
        m.rescan(&tx);
        assert_eq!(events.try_recv(), Ok(Event::Up("TRRS Trinkey M0".into())));
        // Mode MIDI, iambique B, point de 60 ms, buzzer coupé — rien au piano.
        assert_eq!(
            *log.lock().unwrap(),
            [&[0xB0, 0, 0][..], &[0xC0, 8], &[0xB0, 1, 30], &[0xB0, 5, 0]].map(|b| ("a".to_string(), b.to_vec()))
        );
        sent(&log);
        // Nouvelle recherche, mêmes réglages : aucune écriture.
        m.rescan(&tx);
        m.want = Some(SETUP);
        m.apply(0);
        assert!(sent(&log).is_empty());
        // Seule la vitesse change : un seul message.
        m.want = Some(Setup { dit_ms: 100.0, ..SETUP });
        m.apply(0);
        assert_eq!(sent(&log), vec![vec![0xB0, 1, 50]]);
        // Buzzer comme retour sonore : sa note (650 Hz ≈ mi 5) puis activation.
        m.want = Some(Setup { dit_ms: 100.0, buzzer: true, ..SETUP });
        m.apply(0);
        assert_eq!(sent(&log), vec![vec![0xB0, 2, 76], vec![0xB0, 5, 0x7F]]);
        // Retour à l'ordinateur puis au buzzer : la note n'est pas renvoyée.
        m.want = Some(Setup { dit_ms: 100.0, ..SETUP });
        m.apply(0);
        m.want = Some(Setup { dit_ms: 100.0, buzzer: true, ..SETUP });
        m.apply(0);
        assert_eq!(sent(&log), vec![vec![0xB0, 5, 0], vec![0xB0, 5, 0x7F]]);
    }

    #[test]
    fn unknown_port_is_only_configured_after_it_answers() {
        // Nom inconnu, sans réponse : on ne lui envoie que le changement de mode.
        let (mut m, events, log, tx, rx) = manager(&[found("x", "USB MIDI Interface")], false);
        m.want = Some(SETUP);
        m.rescan(&tx);
        pump(&mut m, &rx);
        assert_eq!(sent(&log), vec![vec![0xB0, 0, 0]]);
        assert!(events.try_recv().is_err());
        m.restore();
        assert!(sent(&log).is_empty(), "rien à rendre à un appareil inconnu");
        // Une manipulation (note 0) le fait reconnaître.
        m.data("x", Instant::now(), &[0x90, 0, 0x7F]);
        assert_eq!(events.try_recv(), Ok(Event::Up("USB MIDI Interface".into())));
        assert!(matches!(events.try_recv(), Ok(Event::Key { note: 0, down: true, .. })));
        assert_eq!(sent(&log).len(), 3);

        // Même nom inconnu, mais il répond au changement de mode.
        let (mut m, events, log, tx, rx) = manager(&[found("x", "Arduino Micro")], true);
        m.want = Some(SETUP);
        m.rescan(&tx);
        pump(&mut m, &rx);
        assert_eq!(events.try_recv(), Ok(Event::Up("Arduino Micro".into())));
        assert_eq!(sent(&log).len(), 4);
        // Les notes d'un autre instrument sont ignorées.
        m.data("x", Instant::now(), &[0x90, 60, 0x7F, 0x80, 60, 0]);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn keys_unplug_and_restore() {
        let (mut m, events, log, tx, _rx) = manager(&[found("a", "Seeeduino XIAO")], false);
        m.want = Some(SETUP);
        m.rescan(&tx);
        assert_eq!(events.try_recv(), Ok(Event::Up("Seeeduino XIAO".into())));
        let at = Instant::now();
        // Note on, puis « note on » de vélocité nulle = relâchement, puis palettes.
        m.data("a", at, &[0x90, 0, 0x7F, 0x90, 0, 0, 0x90, 1, 0x7F, 0x80, 2, 0]);
        let got: Vec<Event> = events.try_iter().collect();
        assert_eq!(
            got,
            vec![
                Event::Key { note: 0, down: true, at },
                Event::Key { note: 0, down: false, at },
                Event::Key { note: 1, down: true, at },
                Event::Key { note: 2, down: false, at },
            ]
        );
        sent(&log);
        // À la sortie : buzzer réactivé (on l'avait coupé) puis mode clavier.
        m.restore();
        assert_eq!(sent(&log), vec![vec![0xB0, 5, 0x7F], vec![0xB0, 0, 0x7F]]);
        // Débranché : signalé une fois, et reconnu à nouveau au rebranchement.
        let ports = m.backend.ports.clone();
        ports.lock().unwrap().clear();
        m.rescan(&tx);
        assert_eq!(events.try_recv(), Ok(Event::Down));
        ports.lock().unwrap().push(found("a", "Seeeduino XIAO"));
        m.rescan(&tx);
        assert_eq!(events.try_recv(), Ok(Event::Up("Seeeduino XIAO".into())));
        assert_eq!(sent(&log).len(), 4, "réglages renvoyés après rebranchement");
        m.remove("a");
        assert_eq!(events.try_recv(), Ok(Event::Down));
    }

    #[test]
    fn busy_adapter_is_reported_once() {
        let (mut m, events, log, tx, _rx) = manager(&[found("a", "QT Py M0"), found("b", "Piano")], false);
        m.backend.busy = true;
        m.rescan(&tx);
        m.rescan(&tx);
        assert_eq!(events.try_iter().collect::<Vec<_>>(), vec![Event::Blocked("QT Py M0".into())]);
        assert!(sent(&log).is_empty());
        // Libéré : il est ouvert à la recherche suivante.
        m.backend.busy = false;
        m.rescan(&tx);
        assert_eq!(events.try_recv(), Ok(Event::Up("QT Py M0".into())));
        assert!(m.blocked.is_none());
    }

    #[test]
    fn speed_and_tone_are_encoded_in_range() {
        let w = |dit_ms, freq| Setup { keyer: Keyer::Straight, dit_ms, buzzer: true, freq }.wire();
        assert_eq!(w(240.0, 440.0), Wire { program: 1, dit: 120, note: Some(69), buzzer: true });
        assert_eq!(w(1000.0, 20_000.0).dit, 127);
        assert_eq!(w(0.0, 0.0), Wire { program: 1, dit: 1, note: Some(0), buzzer: true });
        assert_eq!(Keyer::ALL.map(|k| k.program()), [1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }

    /// Bout en bout sur le vrai backend Linux, avec un tube nommé à la place
    /// du port : ce qu'on y écrit nous revient, comme la réponse de l'adaptateur.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_raw_port_end_to_end() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("tita-midi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("midiC7D0");
        let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `path` est une chaîne C valide.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        std::fs::write(dir.join("other"), b"").unwrap();

        let (d, cards) = (dir.clone(), dir.join("cards"));
        let midi = Midi::with_backend(move || platform::Raw { dir: d, cards });
        let wait = |want: &dyn Fn(&Event) -> bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                match midi.poll() {
                    Some(e) if want(&e) => return e,
                    _ => thread::sleep(Duration::from_millis(2)),
                }
            }
            panic!("événement attendu non reçu");
        };
        assert_eq!(wait(&|e| matches!(e, Event::Up(_))), Event::Up("MIDI 7:0".into()));
        let mut w = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        let before = Instant::now();
        w.write_all(&[0x90, 0, 0x7F]).unwrap();
        let Event::Key { note: 0, down: true, at } = wait(&|e| matches!(e, Event::Key { .. })) else {
            panic!("appui attendu");
        };
        assert!(at >= before && at.elapsed() < Duration::from_secs(5));
        w.write_all(&[0x80, 0, 0]).unwrap();
        assert!(matches!(wait(&|e| matches!(e, Event::Key { .. })), Event::Key { note: 0, down: false, .. }));
        drop(midi);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn system_timestamps_are_used_when_credible() {
        let now = Instant::now();
        let max = Duration::from_millis(500);
        let ms = 1_000_000i64;
        assert_eq!(backdate(now, 1000 * ms, 988 * ms, max), now - Duration::from_millis(12));
        // Absent, dans le futur, ou trop vieux : daté à la réception.
        for stamp in [0, -5, 1001 * ms, 400 * ms] {
            assert_eq!(backdate(now, 1000 * ms, stamp, max), now, "{stamp}");
        }
    }
}
