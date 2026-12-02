//! Émission : l'utilisateur manipule, l'appli décode son rythme.
//!
//! Un écran de préparation (exercice, vitesse, manipulateur, tolérance), puis
//! une série d'exercices : caractères, mots, ou émission libre.
//!
//! Trois façons de manipuler, utilisables en même temps :
//! - un adaptateur Vail ou Vail Lite en USB MIDI (voir `crate::midi`) : il
//!   cadence lui-même les éléments, on ne fait que les mesurer ;
//! - manipulateur droit (Espace ou Ctrl maintenu), seulement si le terminal
//!   signale le relâchement des touches (protocole clavier étendu « kitty ») ;
//!   Ctrl est aussi ce qu'envoie l'adaptateur resté en mode clavier ;
//! - deux touches (`.`/`j`/← pour le point, `-`/`k`/→ pour le trait), partout.

use crate::app::{Ctx, Nav, Screen, Summary};
use crate::config::{SendKind, Sidetone, Tolerance};
use crate::data;
use crate::i18n::t;
use crate::midi::{self, Keyer, Midi};
use crate::morse::{self, Seg, Timing};
use crate::picker;
use crate::ui::{self, bold, dim};
use crossterm::event::{
    KeyCode, KeyEvent, KeyboardEnhancementFlags, ModifierKeyCode, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};

// ───────────────────────── Décodeur de rythme (pur) ─────────────────────────

/// Silences (en points) qui terminent un caractère, puis ajoutent un espace,
/// tant que la tolérance n'en décide pas autrement.
const CHAR_GAP_UNITS: f32 = 3.0;
const WORD_GAP_UNITS: f32 = 7.0;
/// Un appui plus long que ce nombre de points est un trait.
const DASH_THRESHOLD_UNITS: f32 = 2.0;
/// Bornes de l'adaptation au rythme réel, relatives au point nominal.
const ADAPT_MIN: f32 = 0.5;
const ADAPT_MAX: f32 = 2.5;
/// Poids d'un nouvel appui dans l'estimation du point.
const ADAPT_RATE: f32 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elem {
    Dot,
    Dash,
}

impl Elem {
    fn symbol(self) -> char {
        match self {
            Elem::Dot => '.',
            Elem::Dash => '-',
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// Caractère terminé ; `ch` vaut `None` si le motif n'existe pas.
    Char { ch: Option<char>, pattern: String },
    /// Silence long : espace entre deux mots.
    Space,
}

/// Durées relevées sur une manipulation à la main (ou par l'adaptateur) :
/// de quoi juger la régularité, indépendamment de la vitesse.
#[derive(Clone, Debug, Default)]
pub struct Rhythm {
    dits: Vec<f32>,
    dahs: Vec<f32>,
    /// Silences entre deux éléments d'un même caractère.
    gaps: Vec<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RhythmReport {
    /// Note d'ensemble, 0..1.
    pub score: f32,
    /// Justesse des durées : un point vaut 1, un trait 3.
    pub elements: f32,
    /// Justesse des silences entre éléments (1 point), s'il y en a eu.
    pub spacing: Option<f32>,
    /// Vitesse réelle, d'après la durée moyenne du point.
    pub wpm: f32,
    /// Durée moyenne d'un trait rapportée à celle d'un point (idéal : 3).
    pub ratio: Option<f32>,
}

impl RhythmReport {
    pub fn grade(&self) -> char {
        match self.score {
            s if s >= 0.9 => 'A',
            s if s >= 0.8 => 'B',
            s if s >= 0.7 => 'C',
            s if s >= 0.6 => 'D',
            _ => 'F',
        }
    }
}

impl Rhythm {
    /// En dessous, trop peu d'éléments pour juger.
    const MIN_ELEMENTS: usize = 8;

    /// Chaque durée est comparée au point moyen de l'opérateur, pas à la
    /// vitesse réglée : émettre lentement mais régulièrement reste juste.
    pub fn report(&self) -> Option<RhythmReport> {
        let n = self.dits.len() + self.dahs.len();
        if n < Self::MIN_ELEMENTS {
            return None;
        }
        let (dits, dahs): (f32, f32) = (self.dits.iter().sum(), self.dahs.iter().sum());
        let unit = (dits + dahs) / (self.dits.len() + 3 * self.dahs.len()) as f32;
        if unit <= 0.0 {
            return None;
        }
        let acc = |d: f32, ideal: f32| 1.0 - ((d - ideal).abs() / ideal).min(1.0);
        let elements = (self.dits.iter().map(|d| acc(*d, unit)).sum::<f32>()
            + self.dahs.iter().map(|d| acc(*d, 3.0 * unit)).sum::<f32>())
            / n as f32;
        let spacing = (!self.gaps.is_empty())
            .then(|| self.gaps.iter().map(|g| acc(*g, unit)).sum::<f32>() / self.gaps.len() as f32);
        let ratio = (dits > 0.0 && dahs > 0.0)
            .then(|| (dahs / self.dahs.len() as f32) / (dits / self.dits.len() as f32));
        Some(RhythmReport {
            score: spacing.map_or(elements, |s| 0.6 * elements + 0.4 * s),
            elements,
            spacing,
            wpm: 1.2 / unit,
            ratio,
        })
    }
}

/// Transforme des instants d'appui/relâchement en éléments, puis en caractères.
/// Aucune horloge interne : tous les instants sont fournis par l'appelant.
pub struct Decoder {
    /// Durée nominale du point.
    base: Duration,
    /// Durée du point estimée d'après le rythme réel (manipulateur droit).
    unit: Duration,
    /// Unité servant à mesurer le silence en cours.
    gap_unit: Duration,
    /// Silences (en points) : fin de caractère, espace entre mots.
    char_gap: f32,
    word_gap: f32,
    pattern: String,
    down: Option<Instant>,
    /// Fin (audible) du dernier élément.
    last_end: Option<Instant>,
    /// Le dernier élément a-t-il été mesuré (et non ajouté tout fait) ?
    last_keyed: bool,
    space_due: bool,
    rhythm: Rhythm,
}

impl Decoder {
    pub fn new(dit: Duration) -> Self {
        let dit = dit.max(Duration::from_millis(1));
        Decoder {
            base: dit,
            unit: dit,
            gap_unit: dit,
            char_gap: CHAR_GAP_UNITS,
            word_gap: WORD_GAP_UNITS,
            pattern: String::new(),
            down: None,
            last_end: None,
            last_keyed: false,
            space_due: false,
            rhythm: Rhythm::default(),
        }
    }

    /// Règle les silences (en points) qui terminent un caractère et un mot.
    pub fn set_gaps(&mut self, char_gap: f32, word_gap: f32) {
        self.char_gap = char_gap.max(1.5);
        self.word_gap = word_gap.max(self.char_gap);
    }

    pub fn rhythm(&self) -> &Rhythm {
        &self.rhythm
    }

    /// Durée du point actuellement estimée.
    #[cfg(test)]
    pub fn unit(&self) -> Duration {
        self.unit
    }

    /// Motif en cours de saisie (`.` et `-`).
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Instant du début de l'appui en cours, s'il y en a un.
    pub fn down_since(&self) -> Option<Instant> {
        self.down
    }

    /// Manipulateur enfoncé. Sans effet s'il l'est déjà (répétitions clavier).
    pub fn key_down(&mut self, now: Instant) {
        if self.down.is_some() {
            return;
        }
        self.down = Some(now);
        if let (false, true, Some(end)) = (self.pattern.is_empty(), self.last_keyed, self.last_end) {
            self.rhythm.gaps.push(now.saturating_duration_since(end).as_secs_f32());
        }
    }

    /// Manipulateur relâché : classe l'appui en point ou trait.
    pub fn key_up(&mut self, now: Instant) -> Option<Elem> {
        let start = self.down.take()?;
        let held = now.saturating_duration_since(start);
        let elem = if held.as_secs_f32() < DASH_THRESHOLD_UNITS * self.unit.as_secs_f32() {
            Elem::Dot
        } else {
            Elem::Dash
        };
        // Adaptation légère : le point estimé glisse vers le rythme observé.
        let base = self.base.as_secs_f32();
        let sample = match elem {
            Elem::Dot => held.as_secs_f32(),
            Elem::Dash => held.as_secs_f32() / 3.0,
        }
        .clamp(ADAPT_MIN * base, ADAPT_MAX * base);
        let unit = (1.0 - ADAPT_RATE) * self.unit.as_secs_f32() + ADAPT_RATE * sample;
        self.unit = Duration::from_secs_f32(unit.clamp(ADAPT_MIN * base, ADAPT_MAX * base));
        self.gap_unit = self.unit;
        match elem {
            Elem::Dot => self.rhythm.dits.push(held.as_secs_f32()),
            Elem::Dash => self.rhythm.dahs.push(held.as_secs_f32()),
        }
        self.pattern.push(elem.symbol());
        self.last_end = Some(now);
        self.last_keyed = true;
        Some(elem)
    }

    /// Abandonne l'appui en cours sans produire d'élément.
    pub fn cancel_key(&mut self) {
        self.down = None;
    }

    /// Ajoute un élément déjà classé (mode deux touches) dont le son se termine
    /// à `end` (éventuellement dans le futur). Les silences se mesurent alors
    /// avec le point nominal.
    pub fn push(&mut self, elem: Elem, end: Instant) {
        self.pattern.push(elem.symbol());
        self.last_end = Some(end);
        self.last_keyed = false;
        self.gap_unit = self.base;
    }

    /// À appeler régulièrement : renvoie un caractère terminé ou un espace
    /// quand le silence depuis le dernier élément est assez long.
    pub fn poll(&mut self, now: Instant) -> Option<Decoded> {
        if self.down.is_some() {
            return None;
        }
        let silence = now.saturating_duration_since(self.last_end?).as_secs_f32();
        let unit = self.gap_unit.as_secs_f32();
        if !self.pattern.is_empty() {
            if silence >= self.char_gap * unit {
                let pattern = std::mem::take(&mut self.pattern);
                self.space_due = true;
                return Some(Decoded::Char { ch: morse::decode(&pattern), pattern });
            }
        } else if self.space_due && silence >= self.word_gap * unit {
            self.space_due = false;
            return Some(Decoded::Space);
        }
        None
    }

    /// Oublie la saisie en cours (le rythme estimé et les relevés sont conservés).
    pub fn reset(&mut self) {
        self.pattern.clear();
        self.down = None;
        self.last_end = None;
        self.space_due = false;
    }
}

/// `.-` -> `· −`.
fn pretty(pattern: &str) -> String {
    pattern
        .chars()
        .map(|s| if s == '.' { "·" } else { "−" })
        .collect::<Vec<_>>()
        .join(" ")
}

// ───────────────────────────────── Écran ─────────────────────────────────

/// Pause avant la cible suivante (plus longue après une erreur, pour lire).
const NEXT_DELAY: Duration = Duration::from_millis(1200);
const NEXT_DELAY_ERR: Duration = Duration::from_millis(2500);
/// Au-delà, un appui est considéré comme bloqué (relâchement perdu).
const STUCK_AFTER: Duration = Duration::from_secs(2);
/// File audio maximale en mode deux touches (les appuis en trop sont ignorés).
const MAX_QUEUE: Duration = Duration::from_millis(1500);
const FREE_TEXT_MAX: usize = 600;
/// Nombre d'exercices proposés par session.
const COUNTS: [u32; 4] = [10, 20, 30, 50];
pub const SEND_WPM: (f32, f32) = (5.0, 35.0);
/// En dessous, pas assez de mots connus : on émet des groupes de lettres.
const MIN_WORDS: usize = 6;
/// Délai avant d'envoyer à l'adaptateur un réglage qu'on est en train de
/// changer : chaque envoi est écrit dans sa mémoire flash.
const SETUP_DEBOUNCE: Duration = Duration::from_millis(700);

/// Ce qui tient le manipulateur enfoncé (plusieurs sources à la fois).
const SRC_SPACE: u8 = 1;
const SRC_LCTRL: u8 = 2;
const SRC_RCTRL: u8 = 4;
const SRC_MIDI: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Setup,
    Run,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Kind,
    Count,
    Wpm,
    Keyer,
    Tolerance,
    Sidetone,
}

const ROWS: &[Row] = &[Row::Kind, Row::Count, Row::Wpm, Row::Keyer, Row::Tolerance, Row::Sidetone];

/// Sur mobile il n'y a pas d'adaptateur MIDI : ses deux réglages disparaissent.
const TOUCH_ROWS: &[Row] = &[Row::Kind, Row::Count, Row::Wpm, Row::Tolerance];

/// Lignes de l'écran de préparation.
fn rows() -> &'static [Row] {
    if ui::mobile() { TOUCH_ROWS } else { ROWS }
}

/// Type de manipulateur dont dépend la tolérance automatique. Au doigt, les
/// éléments sont formés à la main, comme sur un manipulateur droit.
fn keyer(ctx: &Ctx) -> Keyer {
    if ui::mobile() { Keyer::Straight } else { ctx.cfg.keyer }
}

/// Élément suivant (ou précédent) d'une liste, en boucle.
fn cycle<T: Copy + PartialEq>(all: &[T], cur: T, dir: i32) -> T {
    let i = all.iter().position(|x| *x == cur).unwrap_or(0) as i32;
    all[(i + dir).rem_euclid(all.len() as i32) as usize]
}

/// Nombre court, avec la virgule en français : `3`, `2,5`.
fn num(x: f32) -> String {
    let s = if x.fract().abs() < 0.05 { format!("{x:.0}") } else { format!("{x:.1}") };
    if crate::i18n::is_en() { s } else { s.replace('.', ",") }
}

fn send_wpm(ctx: &Ctx) -> f32 {
    ctx.cfg.send_wpm.clamp(SEND_WPM.0, SEND_WPM.1)
}

fn tolerance_name(tol: Tolerance) -> &'static str {
    match tol {
        Tolerance::Auto => "Auto",
        Tolerance::Relaxed => t("Souple", "Relaxed"),
        Tolerance::Standard => "Standard",
        Tolerance::Strict => t("Stricte", "Strict"),
    }
}

impl Row {
    fn label(self) -> &'static str {
        match self {
            Row::Kind => t("Exercice", "Exercise"),
            Row::Count => t("Nombre d'exercices", "Number of exercises"),
            Row::Wpm => t("Vitesse visée", "Target speed"),
            Row::Keyer => t("Manipulateur (adaptateur)", "Keyer (adapter)"),
            Row::Tolerance if ui::mobile() => t("Tolérance", "Tolerance"),
            Row::Tolerance => t("Tolérance du décodeur", "Decoder tolerance"),
            Row::Sidetone => t("Retour sonore (adaptateur)", "Sidetone (adapter)"),
        }
    }

    fn value(self, ctx: &Ctx) -> String {
        let c = &ctx.cfg;
        match self {
            Row::Kind => match c.send_kind {
                SendKind::Chars => t("Caractères", "Characters"),
                SendKind::Words => t("Mots", "Words"),
                SendKind::Free => t("Émission libre", "Free sending"),
            }
            .to_string(),
            Row::Count if c.send_kind == SendKind::Free => "—".to_string(),
            Row::Count => c.send_count.to_string(),
            Row::Wpm => crate::tr!("{:.0} mots/min", "{:.0} wpm", send_wpm(ctx)),
            Row::Keyer => c.keyer.label().to_string(),
            Row::Tolerance => match c.send_tolerance {
                Tolerance::Auto => {
                    format!("Auto ({})", tolerance_name(Tolerance::Auto.resolve(keyer(ctx))).to_lowercase())
                }
                other => tolerance_name(other).to_string(),
            },
            Row::Sidetone => match c.sidetone {
                Sidetone::Computer => t("Ordinateur", "Computer"),
                Sidetone::Adapter => t("Buzzer de l'adaptateur", "Adapter buzzer"),
            }
            .to_string(),
        }
    }

    fn help(self) -> &'static str {
        match self {
            Row::Kind => t(
                "Caractères : un caractère à la fois, parmi ceux que tu as débloqués. Mots : des mots \
                 courants faits de ces lettres (des groupes de lettres s'il y en a trop peu). \
                 Émission libre : manipule ce que tu veux, tout est décodé.",
                "Characters: one character at a time, among those you have unlocked. Words: common \
                 words made of these letters (groups of letters if there are too few). Free sending: \
                 key anything you like, it is all decoded.",
            ),
            Row::Count if ui::mobile() => t(
                "La session s'arrête après ce nombre d'exercices et affiche le bilan. ‹ l'arrête avant.",
                "The session stops after this many exercises and shows the summary. ‹ stops it earlier.",
            ),
            Row::Wpm if ui::mobile() => t(
                "Vitesse des points et des traits : celle des petites touches, et celle qu'attend \
                 le décodeur sur la grande. Commence lentement : émettre à 12 mots/min proprement \
                 vaut mieux qu'à 20 en bafouillant.",
                "Speed of the dots and dashes: what the small keys play, and what the decoder \
                 expects on the big one. Start slowly: sending cleanly at 12 wpm beats stumbling \
                 at 20.",
            ),
            Row::Tolerance if ui::mobile() => t(
                "Silence à laisser pour qu'un caractère soit décodé, puis pour un espace. Souple : 5 \
                 et 10 points. Standard : 3 et 7. Stricte : 2,5 et 6, au plus près du trafic réel. \
                 Auto : souple, car on manipule ici à la main.",
                "Silence to leave for a character to be decoded, then for a space. Relaxed: 5 and \
                 10 dots. Standard: 3 and 7. Strict: 2.5 and 6, closest to on-air timing. Auto: \
                 relaxed, as keying here is done by hand.",
            ),
            Row::Count => t(
                "La session s'arrête après ce nombre d'exercices et affiche le bilan. Échap l'arrête avant.",
                "The session stops after this many exercises and shows the summary. Esc stops it earlier.",
            ),
            Row::Wpm => t(
                "Vitesse des points et des traits. Elle est envoyée à l'adaptateur, qui cadence les \
                 éléments à ta place sauf en manipulateur droit. Commence lentement : émettre à 12 \
                 mots/min proprement vaut mieux qu'à 20 en bafouillant.",
                "Speed of the dots and dashes. It is sent to the adapter, which times the elements \
                 for you except with a straight key. Start slowly: sending cleanly at 12 wpm beats \
                 stumbling at 20.",
            ),
            Row::Keyer => t(
                "Ce que l'adaptateur fait de tes contacts. Manipulateur droit pour une pioche (clé \
                 simple) ; Iambique A ou B pour un manipulateur à deux palettes. Ce réglage et la \
                 vitesse sont enregistrés dans l'adaptateur : il les garde pour les autres logiciels.",
                "What the adapter does with your contacts. Straight key for a simple key; Iambic A \
                 or B for a dual paddle. This setting and the speed are saved in the adapter: it \
                 keeps them for other software.",
            ),
            Row::Tolerance => t(
                "Silence à laisser pour qu'un caractère soit décodé, puis pour un espace. Souple : 5 \
                 et 10 points, pour une manipulation à la main. Standard : 3 et 7. Stricte : 2,5 et \
                 6, au plus près du trafic réel. Auto choisit selon le manipulateur.",
                "Silence to leave for a character to be decoded, then for a space. Relaxed: 5 and \
                 10 dots, for keying by hand. Standard: 3 and 7. Strict: 2.5 and 6, closest to \
                 on-air timing. Auto picks according to the keyer.",
            ),
            Row::Sidetone => t(
                "Qui fait le son quand tu manipules sur l'adaptateur. Son buzzer répond sans \
                 aucun retard ; le son de l'ordinateur arrive un peu après le geste. L'autre \
                 est coupé pour éviter l'écho. Sur un Vail Lite, le buzzer est une pièce à \
                 câbler soi-même.",
                "What makes the sound when you key on the adapter. Its buzzer answers with no \
                 delay at all; the computer sound comes slightly after the gesture. The other \
                 one is muted to avoid an echo. On a Vail Lite the buzzer is a part you wire \
                 yourself.",
            ),
        }
    }

    fn adjust(self, dir: i32, ctx: &mut Ctx) {
        let dir = dir.signum();
        let c = &mut ctx.cfg;
        match self {
            Row::Kind => c.send_kind = cycle(&[SendKind::Chars, SendKind::Words, SendKind::Free], c.send_kind, dir),
            Row::Count => {
                // Valeur du fichier hors liste : repartir de la plus proche.
                let i = (0..COUNTS.len()).min_by_key(|i| COUNTS[*i].abs_diff(c.send_count)).unwrap_or(0) as i32;
                c.send_count = COUNTS[(i + dir).clamp(0, COUNTS.len() as i32 - 1) as usize];
            }
            Row::Wpm => c.send_wpm = (c.send_wpm.round() + dir as f32).clamp(SEND_WPM.0, SEND_WPM.1),
            Row::Keyer => c.keyer = cycle(&Keyer::ALL, c.keyer, dir),
            Row::Tolerance => {
                let all = [Tolerance::Auto, Tolerance::Relaxed, Tolerance::Standard, Tolerance::Strict];
                c.send_tolerance = cycle(&all, c.send_tolerance, dir);
            }
            Row::Sidetone => c.sidetone = cycle(&[Sidetone::Computer, Sidetone::Adapter], c.sidetone, dir),
        }
    }
}

struct Miss {
    expected: char,
    got: Option<char>,
    pattern: String,
}

pub struct SendMode {
    phase: Phase,
    /// Ligne choisie dans l'écran de préparation.
    sel: usize,
    /// Le terminal signale-t-il les relâchements ? `None` : pas encore testé.
    releases: Option<bool>,
    /// Vrai si nous avons activé le protocole clavier étendu (à désactiver).
    pushed: bool,
    midi: Option<Midi>,
    /// Nom de l'adaptateur reconnu, s'il y en a un.
    adapter: Option<String>,
    /// Adaptateur vu mais impossible à ouvrir.
    blocked: Option<String>,
    /// Réglages modifiés, à envoyer à l'adaptateur à cet instant.
    setup_due: Option<Instant>,
    /// Sources qui tiennent le manipulateur enfoncé (`SRC_*`).
    held: u8,
    /// Exercice en cours (copie du réglage au lancement).
    kind: SendKind,
    /// Durée du point à la vitesse visée, en secondes.
    dit: f32,
    dec: Decoder,
    words: Vec<&'static str>,
    target: Vec<char>,
    /// Caractères décodés pour la cible en cours : (reçu, juste ?).
    results: Vec<(char, bool)>,
    /// Exercices terminés.
    done: u32,
    next_at: Option<Instant>,
    last_miss: Option<Miss>,
    total: u32,
    correct: u32,
    misses: Vec<(char, u32)>,
    /// Texte décodé hors exercice : essai de l'écran de préparation, mode libre.
    free_text: String,
    started: Option<Instant>,
    /// Appui bloqué coupé d'office : ignorer Espace jusqu'au relâchement.
    muted: bool,
    last_space: Option<Instant>,
}

impl SendMode {
    pub fn new() -> Self {
        SendMode {
            phase: Phase::Setup,
            sel: 0,
            releases: None,
            pushed: false,
            midi: None,
            adapter: None,
            blocked: None,
            setup_due: None,
            held: 0,
            kind: SendKind::Chars,
            dit: 0.06,
            dec: Decoder::new(Duration::from_millis(60)),
            words: Vec::new(),
            target: Vec::new(),
            results: Vec::new(),
            done: 0,
            next_at: None,
            last_miss: None,
            total: 0,
            correct: 0,
            misses: Vec::new(),
            free_text: String::new(),
            started: None,
            muted: false,
            last_space: None,
        }
    }

    /// Pour les tests : force la prise en charge (ou non) des relâchements.
    #[cfg(test)]
    fn with_releases(releases: bool) -> Self {
        let mut s = SendMode::new();
        s.releases = Some(releases);
        s
    }

    fn straight(&self) -> bool {
        self.releases == Some(true)
    }

    fn free(&self) -> bool {
        self.phase == Phase::Setup || self.kind == SendKind::Free
    }

    fn adapter_setup(ctx: &Ctx) -> midi::Setup {
        midi::Setup {
            keyer: ctx.cfg.keyer,
            dit_ms: 1200.0 / send_wpm(ctx),
            buzzer: ctx.cfg.sidetone == Sidetone::Adapter,
            freq: ctx.cfg.freq,
        }
    }

    /// Nouveau décodeur à la vitesse et à la tolérance réglées.
    fn rebuild(&mut self, ctx: &Ctx) {
        self.dit = 1.2 / send_wpm(ctx);
        self.dec = Decoder::new(Duration::from_secs_f32(self.dit));
        let (char_gap, word_gap) = ctx.cfg.send_tolerance.gaps(keyer(ctx));
        self.dec.set_gaps(char_gap, word_gap);
    }

    /// Coupe tout son et oublie les appuis en cours.
    fn silence(&mut self, ctx: &Ctx) {
        self.held = 0;
        self.dec.cancel_key();
        ctx.audio.set_key(false);
        ctx.audio.stop();
    }

    fn start(&mut self, ctx: &mut Ctx) {
        self.silence(ctx);
        self.rebuild(ctx);
        if let Some(m) = &self.midi {
            m.configure(Self::adapter_setup(ctx));
        }
        self.setup_due = None;
        self.kind = ctx.cfg.send_kind;
        self.words = if self.kind == SendKind::Words {
            data::words(ctx.cfg.lang, &ctx.chars()).into_iter().filter(|w| (2..=7).contains(&w.len())).collect()
        } else {
            Vec::new()
        };
        self.phase = Phase::Run;
        self.free_text.clear();
        self.target.clear();
        self.last_miss = None;
        self.misses.clear();
        (self.done, self.total, self.correct) = (0, 0, 0);
        self.started = None;
        if self.kind != SendKind::Free {
            self.new_target(ctx);
        }
    }

    fn new_target(&mut self, ctx: &Ctx) {
        use rand::Rng;
        let chars = ctx.chars();
        let mut rng = rand::rng();
        self.results.clear();
        self.next_at = None;
        if chars.is_empty() {
            self.target.clear();
            return;
        }
        let previous = std::mem::take(&mut self.target);
        self.target = if self.kind != SendKind::Words {
            vec![picker::pick(&chars, &ctx.stats, previous.first().copied(), &mut rng)]
        } else if self.words.len() >= MIN_WORDS {
            let mut word = self.words[rng.random_range(0..self.words.len())];
            if word.chars().eq(previous.iter().copied()) {
                word = self.words[rng.random_range(0..self.words.len())];
            }
            word.chars().collect()
        } else {
            let len = rng.random_range(2..=4);
            picker::group(&chars, &ctx.stats, len, &mut rng).chars().collect()
        };
    }

    fn handle(&mut self, d: Decoded, ctx: &Ctx, now: Instant) {
        if self.free() {
            match d {
                Decoded::Char { ch, .. } => self.free_text.push(ch.unwrap_or('?')),
                Decoded::Space => {
                    if !self.free_text.is_empty() && !self.free_text.ends_with(' ') {
                        self.free_text.push(' ');
                    }
                }
            }
            let n = self.free_text.chars().count();
            if n > FREE_TEXT_MAX {
                self.free_text = self.free_text.chars().skip(n - FREE_TEXT_MAX).collect();
            }
            return;
        }
        let Decoded::Char { ch, pattern } = d else { return };
        let Some(&expected) = self.target.get(self.results.len()) else { return };
        let ok = ch == Some(expected);
        self.results.push((ch.unwrap_or('?'), ok));
        self.total += 1;
        if ok {
            self.correct += 1;
        } else {
            match self.misses.iter_mut().find(|(c, _)| *c == expected) {
                Some(m) => m.1 += 1,
                None => self.misses.push((expected, 1)),
            }
            self.last_miss = Some(Miss { expected, got: ch, pattern });
        }
        if self.results.len() >= self.target.len() {
            self.done += 1;
            let had_error = self.results.iter().any(|(_, ok)| !ok);
            let delay = if had_error && ctx.cfg.show_pattern_on_error { NEXT_DELAY_ERR } else { NEXT_DELAY };
            self.next_at = Some(now + delay);
        }
    }

    /// Point ou trait tout fait (deux touches, ou palettes brutes de l'adaptateur).
    fn element(&mut self, elem: Elem, ctx: &Ctx, now: Instant) {
        if ctx.audio.pending() > MAX_QUEUE {
            return;
        }
        let dit = self.dit;
        let secs = match elem {
            Elem::Dot => dit,
            Elem::Dash => 3.0 * dit,
        };
        let span = ctx
            .audio
            .play_segments(&[Seg { on: true, secs }, Seg { on: false, secs: dit }]);
        // Ne jamais dater la fin d'un élément avant l'appui lui-même.
        let end = (span.start + Duration::from_secs_f32(secs)).max(now);
        self.dec.push(elem, end);
        self.started.get_or_insert(now);
    }

    /// Manipulateur enfoncé par la source `src`, à l'instant `at`.
    fn key_down(&mut self, src: u8, ctx: &Ctx, at: Instant) {
        let was = self.held;
        self.held |= src;
        if was != 0 {
            return;
        }
        self.dec.key_down(at);
        // L'adaptateur a son propre buzzer : ne pas doubler le son.
        if src == SRC_SPACE || ctx.cfg.sidetone == Sidetone::Computer {
            ctx.audio.set_key(true);
        }
    }

    fn key_up(&mut self, src: u8, ctx: &Ctx, at: Instant) {
        self.held &= !src;
        if self.held != 0 {
            return;
        }
        ctx.audio.set_key(false);
        if self.dec.key_up(at).is_some() {
            self.started.get_or_insert(at);
        }
    }

    fn midi_event(&mut self, ev: midi::Event, ctx: &Ctx, now: Instant) {
        match ev {
            midi::Event::Up(name) => {
                self.adapter = Some(name);
                self.blocked = None;
            }
            midi::Event::Blocked(name) => self.blocked = Some(name),
            midi::Event::Down => {
                self.adapter = None;
                self.key_up(SRC_MIDI, ctx, now);
            }
            midi::Event::Key { note: 0, down: true, at } => self.key_down(SRC_MIDI, ctx, at),
            midi::Event::Key { note: 0, down: false, at } => self.key_up(SRC_MIDI, ctx, at),
            midi::Event::Key { note: 1, down: true, .. } => self.element(Elem::Dot, ctx, now),
            midi::Event::Key { note: 2, down: true, .. } => self.element(Elem::Dash, ctx, now),
            midi::Event::Key { .. } => {}
        }
    }

    fn finish(&mut self, ctx: &mut Ctx, now: Instant) -> Nav {
        self.silence(ctx);
        let mut notes = Vec::new();
        if let Some(r) = self.dec.rhythm().report() {
            let detail = match r.spacing {
                Some(s) => crate::tr!(
                    "éléments {:.0} %, silences {:.0} %",
                    "elements {:.0}%, gaps {:.0}%",
                    r.elements * 100.0,
                    s * 100.0
                ),
                None => crate::tr!("éléments {:.0} %", "elements {:.0}%", r.elements * 100.0),
            };
            notes.push(crate::tr!(
                "Rythme      {} ({:.0} %) : {detail}",
                "Rhythm      {} ({:.0}%): {detail}",
                r.grade(),
                r.score * 100.0
            ));
            let ratio = r.ratio.map(|x| crate::tr!(", trait/point {}", ", dash/dot {}", num(x))).unwrap_or_default();
            notes.push(crate::tr!(
                "Émission    ≈ {:.0} mots/min{ratio}",
                "Sending     ≈ {:.0} wpm{ratio}",
                r.wpm
            ));
        }
        let wpm = 1.2 / self.dit;
        ctx.finish(Summary {
            mode: t("Émission", "Sending").into(),
            elapsed: self.started.map(|s| now.saturating_duration_since(s)).unwrap_or_default(),
            total: self.total,
            correct: self.correct,
            timing: Timing::new(wpm, wpm),
            can_unlock: false,
            misses: std::mem::take(&mut self.misses),
            notes,
        })
    }

    fn key(&mut self, key: KeyEvent, ctx: &mut Ctx, now: Instant) -> Nav {
        // Manipulation et effacement : les mêmes touches dans les deux écrans.
        match key.code {
            KeyCode::Char(' ') if self.straight() => {
                let prev = self.last_space.replace(now);
                if self.muted {
                    // Les répétitions clavier arrivent comme des appuis : on ne
                    // réarme qu'après un vrai silence (ou un relâchement).
                    let quiet = prev.is_none_or(|p| now.saturating_duration_since(p) > Duration::from_secs(1));
                    if !quiet {
                        return Nav::Stay;
                    }
                    self.muted = false;
                }
                self.key_down(SRC_SPACE, ctx, now);
                return Nav::Stay;
            }
            // Ctrl : l'utilisateur, ou l'adaptateur resté en mode clavier.
            KeyCode::Modifier(ModifierKeyCode::LeftControl) if self.straight() => {
                self.key_down(SRC_LCTRL, ctx, now);
                return Nav::Stay;
            }
            KeyCode::Modifier(ModifierKeyCode::RightControl) if self.straight() => {
                self.key_down(SRC_RCTRL, ctx, now);
                return Nav::Stay;
            }
            KeyCode::Char('.') | KeyCode::Char('j') | KeyCode::Char('J') => {
                self.element(Elem::Dot, ctx, now);
                return Nav::Stay;
            }
            KeyCode::Char('-') | KeyCode::Char('k') | KeyCode::Char('K') => {
                self.element(Elem::Dash, ctx, now);
                return Nav::Stay;
            }
            KeyCode::Backspace | KeyCode::Delete => {
                self.silence(ctx);
                self.dec.reset();
                if self.free() {
                    self.free_text.clear();
                }
                return Nav::Stay;
            }
            _ => {}
        }
        match self.phase {
            Phase::Setup => self.setup_key(key, ctx, now),
            Phase::Run => self.run_key(key, ctx, now),
        }
    }

    fn setup_key(&mut self, key: KeyEvent, ctx: &mut Ctx, now: Instant) -> Nav {
        let n = rows().len();
        let dir = match key.code {
            KeyCode::Up => {
                self.sel = (self.sel + n - 1) % n;
                return Nav::Stay;
            }
            KeyCode::Down => {
                self.sel = (self.sel + 1) % n;
                return Nav::Stay;
            }
            KeyCode::Home => {
                self.sel = 0;
                return Nav::Stay;
            }
            KeyCode::End => {
                self.sel = n - 1;
                return Nav::Stay;
            }
            KeyCode::Enter => {
                self.start(ctx);
                return Nav::Stay;
            }
            KeyCode::Esc | KeyCode::Char('q') => return Nav::Back,
            KeyCode::Left => -1,
            KeyCode::Right => 1,
            _ => return Nav::Stay,
        };
        let row = rows()[self.sel.min(n - 1)];
        row.adjust(dir, ctx);
        if matches!(row, Row::Wpm | Row::Keyer | Row::Tolerance) {
            // L'essai en bas de l'écran suit tout de suite les nouveaux réglages.
            self.silence(ctx);
            self.rebuild(ctx);
        }
        if matches!(row, Row::Wpm | Row::Keyer | Row::Sidetone) {
            self.setup_due = Some(now + SETUP_DEBOUNCE);
        }
        Nav::Stay
    }

    fn run_key(&mut self, key: KeyEvent, ctx: &mut Ctx, now: Instant) -> Nav {
        match key.code {
            KeyCode::Esc => {
                if self.total > 0 {
                    return self.finish(ctx, now);
                }
                // Rien d'émis : retour à la préparation, sans bilan.
                self.silence(ctx);
                self.dec.reset();
                self.free_text.clear();
                self.phase = Phase::Setup;
            }
            KeyCode::Left => self.element(Elem::Dot, ctx, now),
            KeyCode::Right => self.element(Elem::Dash, ctx, now),
            KeyCode::Tab if self.kind != SendKind::Free && !self.target.is_empty() => {
                // Écouter la cible, à la vitesse visée.
                self.silence(ctx);
                self.dec.reset();
                let text: String = self.target.iter().collect();
                let wpm = 1.2 / self.dit;
                ctx.audio.play(&text, Timing::new(wpm, wpm));
            }
            KeyCode::Enter if self.kind != SendKind::Free => {
                self.silence(ctx);
                self.dec.reset();
                self.new_target(ctx);
            }
            _ => {}
        }
        Nav::Stay
    }

    fn release(&mut self, key: KeyEvent, ctx: &mut Ctx, now: Instant) {
        match key.code {
            KeyCode::Char(' ') => {
                // Relâchement après un appui coupé d'office : simple réarmement.
                self.muted = false;
                self.key_up(SRC_SPACE, ctx, now);
            }
            KeyCode::Modifier(ModifierKeyCode::LeftControl) => self.key_up(SRC_LCTRL, ctx, now),
            KeyCode::Modifier(ModifierKeyCode::RightControl) => self.key_up(SRC_RCTRL, ctx, now),
            _ => {}
        }
    }

    fn tick(&mut self, ctx: &mut Ctx, now: Instant) -> Nav {
        while let Some(ev) = self.midi.as_ref().and_then(|m| m.poll()) {
            self.midi_event(ev, ctx, now);
        }
        if self.setup_due.is_some_and(|due| now >= due) {
            self.setup_due = None;
            if let Some(m) = &self.midi {
                m.configure(Self::adapter_setup(ctx));
            }
        }
        if let Some(since) = self.dec.down_since() {
            if now.saturating_duration_since(since) > STUCK_AFTER {
                self.muted = self.held & SRC_SPACE != 0;
                self.held = 0;
                self.dec.cancel_key();
                ctx.audio.set_key(false);
                self.last_space = Some(now);
            }
        }
        while let Some(d) = self.dec.poll(now) {
            self.handle(d, ctx, now);
        }
        if self.phase == Phase::Run && self.next_at.is_some_and(|t| now >= t) {
            if self.done >= ctx.cfg.send_count.max(1) {
                return self.finish(ctx, now);
            }
            self.dec.reset();
            self.new_target(ctx);
        }
        Nav::Stay
    }

    /// État de l'adaptateur, sur une ligne.
    fn adapter_line(&self) -> Line<'static> {
        let label = Span::styled(t("Adaptateur ", "Adapter    "), dim());
        match &self.adapter {
            Some(name) => Line::from(vec![
                label,
                Span::styled(format!("● {name}"), bold(ui::OK)),
                Span::styled(t("  relié en MIDI", "  connected over MIDI"), dim()),
            ]),
            None => match &self.blocked {
                Some(name) => Line::from(vec![
                    label,
                    Span::styled(
                        crate::tr!(
                            "○ {name} : port MIDI occupé ou inaccessible (autre logiciel ouvert ?)",
                            "○ {name}: MIDI port busy or not accessible (other software open?)"
                        ),
                        bold(ui::WARN),
                    ),
                ]),
                None => Line::from(vec![
                    label,
                    Span::styled(
                        t(
                            "○ aucun adaptateur Vail détecté : manipulation au clavier",
                            "○ no Vail adapter detected: keying with the keyboard",
                        ),
                        dim(),
                    ),
                ]),
            },
        }
    }

    /// Ligne « Saisie » : motif en cours et témoin d'appui.
    fn input_line(&self) -> Line<'static> {
        let pat = self.dec.pattern();
        let mut input = vec![Span::styled(t("Saisie     ", "Input      "), dim())];
        if pat.is_empty() {
            input.push(Span::styled("—", dim()));
        } else {
            input.push(Span::styled(pretty(pat), bold(ui::ACCENT)));
        }
        if self.dec.down_since().is_some() {
            input.push(Span::styled("  ▮", bold(ui::WARN)));
        }
        Line::from(input)
    }

    /// Rappel des touches et des silences attendus, en bas d'écran.
    fn help_lines(&self, ctx: &Ctx, arrows: bool) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mobile = ui::mobile();
        if mobile {
            lines.push(Line::styled(
                t(
                    "Grande touche : appui court = point, long = trait. Petites touches : un point ou un trait à la fois.",
                    "Big key: short press = dot, long press = dash. Small keys: one dot or one dash at a time.",
                ),
                dim(),
            ));
        }
        lines.push(Line::styled(
            if mobile {
                ""
            } else if arrows {
                t(
                    "Clavier :  .  j  ←  = point     -  k  →  = trait",
                    "Keyboard:  .  j  ←  = dot     -  k  →  = dash",
                )
            } else {
                t("Clavier :  .  j  = point     -  k  = trait", "Keyboard:  .  j  = dot     -  k  = dash")
            },
            dim(),
        ));
        lines.push(Line::styled(
            if mobile {
                ""
            } else if self.straight() {
                t(
                    "Espace ou Ctrl maintenu = manipulateur droit : appui court = point, long = trait.",
                    "Space or Ctrl held = straight key: short press = dot, long press = dash.",
                )
            } else {
                t(
                    "Ton terminal ne signale pas le relâchement des touches : pas de manipulateur droit (Espace) ici.",
                    "Your terminal does not report key releases: no straight key (Space) here.",
                )
            },
            dim(),
        ));
        // Sur mobile, les deux rappels du clavier n'ont pas lieu d'être.
        lines.retain(|l| mobile.then(|| l.width() > 0).unwrap_or(true));
        let (char_gap, word_gap) = ctx.cfg.send_tolerance.gaps(keyer(ctx));
        lines.push(Line::styled(
            crate::tr!(
                "Un silence de {} points termine le caractère, {} points ajoutent un espace.",
                "A silence of {} dots ends the character, {} dots add a space.",
                num(char_gap),
                num(word_gap)
            ),
            dim(),
        ));
        if let Some(r) = self.dec.rhythm().report() {
            lines.push(Line::styled(
                crate::tr!(
                    "Ton rythme : {} ({:.0} %), environ {:.0} mots/min.",
                    "Your rhythm: {} ({:.0}%), about {:.0} wpm.",
                    r.grade(),
                    r.score * 100.0,
                    r.wpm
                ),
                dim(),
            ));
        }
        lines
    }

    /// Fin du texte décodé, pour tenir dans `room` caractères.
    fn free_tail(&self, room: usize) -> Span<'static> {
        let n = self.free_text.chars().count();
        let tail: String = self.free_text.chars().skip(n.saturating_sub(room.max(1))).collect();
        if tail.is_empty() {
            Span::styled("…", dim())
        } else {
            Span::styled(tail, bold(Color::White))
        }
    }

    /// Préparation sur mobile : une carte par réglage, puis de quoi essayer
    /// les touches de manipulation avant de commencer.
    fn draw_setup_touch(&self, f: &mut Frame, ctx: &Ctx) {
        let area = ui::frame(
            f,
            t("Émission — préparation", "Sending — setup"),
            &[
                ("←→", t("modifier", "change")),
                (t("Entrée", "Enter"), t("commencer", "start")),
                (t("Échap", "Esc"), t("retour", "back")),
            ],
        );
        let area = pads(f, area);
        let rows = rows();
        let current = rows[self.sel.min(rows.len() - 1)];
        for (i, row) in rows.iter().enumerate() {
            let y = area.y + 2 * i as u16;
            if y >= area.y + area.height {
                break;
            }
            let selected = *row == current;
            let rect = ui::card(f, area, y, 1, i, selected);
            let value = row.value(ctx);
            let (label, value) = if selected {
                (Span::styled(row.label(), bold(Color::White)), Span::styled(format!("◀ {value} ▶"), bold(ui::ACCENT)))
            } else {
                (Span::raw(row.label()), Span::styled(value, dim()))
            };
            f.render_widget(Paragraph::new(ui::split_line(label, value, rect.width)), rect);
        }
        let used = (2 * rows.len() as u16).min(area.height);
        let rest = Rect { y: area.y + used, height: area.height - used, ..area };
        let lines = vec![
            Line::styled(current.help(), dim()),
            Line::raw(""),
            Line::styled(
                t("Essai : manipule avant de commencer.", "Try it: key something before you start."),
                dim(),
            ),
            self.input_line(),
            Line::from(vec![
                Span::styled(t("Décodé     ", "Decoded    "), dim()),
                self.free_tail((area.width as usize).saturating_sub(12)),
            ]),
        ];
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), rest);
    }

    fn draw_setup(&self, f: &mut Frame, ctx: &Ctx) {
        if ui::mobile() {
            return self.draw_setup_touch(f, ctx);
        }
        let area = ui::frame(
            f,
            t("Émission — préparation", "Sending — setup"),
            &[
                ("↑↓", t("choisir", "select")),
                ("←→", t("modifier", "change")),
                (t("Entrée", "Enter"), t("commencer", "start")),
                (t("Échap", "Esc"), t("retour", "back")),
            ],
        );
        let current = ROWS[self.sel.min(ROWS.len() - 1)];
        let mut lines = vec![self.adapter_line(), Line::raw("")];
        for row in ROWS {
            let label = format!("{:<28}", row.label());
            let value = row.value(ctx);
            if *row == current {
                lines.push(Line::from(vec![
                    Span::styled(" ▶ ", bold(ui::ACCENT)),
                    Span::styled(label, bold(ui::ACCENT)),
                    Span::styled("◀ ", dim()),
                    Span::styled(value, bold(Color::White)),
                    Span::styled(" ▶", dim()),
                ]));
            } else {
                lines.push(Line::from(vec![Span::raw("   "), Span::raw(label), Span::raw("  "), Span::raw(value)]));
            }
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(current.help(), dim()));
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            t(
                "Essai : manipule pour vérifier le son et le décodage avant de commencer.",
                "Try it: key something to check the sound and the decoding before you start.",
            ),
            dim(),
        ));
        lines.push(self.input_line());
        lines.push(Line::from(vec![
            Span::styled(t("Décodé     ", "Decoded    "), dim()),
            self.free_tail((area.width as usize).saturating_sub(12)),
        ]));
        lines.push(Line::raw(""));
        lines.extend(self.help_lines(ctx, false));
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn draw_run(&self, f: &mut Frame, ctx: &Ctx) {
        let free = self.kind == SendKind::Free;
        let keys = if self.straight() { t("Espace . -", "Space . -") } else { ". -" };
        let mut hints = vec![(keys, t("manipuler", "key"))];
        if free {
            hints.push((t("Retour arr.", "Backspace"), t("effacer", "clear")));
            hints.push((t("Échap", "Esc"), t("retour", "back")));
        } else {
            hints.push(("Tab", t("écouter", "listen")));
            hints.push((t("Entrée", "Enter"), t("passer", "skip")));
            hints.push((t("Échap", "Esc"), t("terminer", "finish")));
        }
        let title = match self.kind {
            SendKind::Chars => t("Émission — caractères", "Sending — characters"),
            SendKind::Words => t("Émission — mots", "Sending — words"),
            SendKind::Free => t("Émission — libre", "Sending — free"),
        };
        let mut area = ui::frame(f, title, &hints);
        let mut lines: Vec<Line> = Vec::new();
        if ui::mobile() {
            area = pads(f, area);
        } else {
            lines.extend([self.adapter_line(), Line::raw("")]);
        }
        if free {
            lines.push(Line::styled(
                t("Manipule ce que tu veux : tout est décodé ici.", "Key anything you like: it is all decoded here."),
                dim(),
            ));
            lines.push(Line::raw(""));
            // Ne garder que la fin du texte si la place manque.
            lines.push(Line::from(self.free_tail(area.width as usize * 4)));
            lines.push(Line::raw(""));
            lines.push(self.input_line());
        } else {
            let count = ctx.cfg.send_count.max(1);
            let goal = Span::styled(t("Émets le texte affiché.", "Send the text shown."), dim());
            let step = crate::tr!("Exercice {} / {count}", "Exercise {} / {count}", (self.done + 1).min(count));
            if ui::mobile() {
                // Étroit : le compteur d'abord, sur sa propre ligne.
                lines.push(Line::styled(step, bold(Color::White)));
                lines.push(Line::from(goal));
            } else {
                lines.push(Line::from(vec![goal, Span::styled(format!("   {step}"), dim())]));
            }
            lines.push(Line::raw(""));
            let pos = self.results.len();
            let mut top = vec![Span::styled(t("À émettre  ", "To send    "), dim())];
            let mut bottom = vec![Span::styled(t("Décodé     ", "Decoded    "), dim())];
            for (i, c) in self.target.iter().enumerate() {
                let style = match self.results.get(i) {
                    Some((_, true)) => bold(ui::OK),
                    Some((_, false)) => bold(ui::ERR),
                    None if i == pos => bold(ui::ACCENT).add_modifier(Modifier::UNDERLINED),
                    None => bold(Color::White),
                };
                top.push(Span::styled(c.to_string(), style));
                top.push(Span::raw("  "));
                match self.results.get(i) {
                    Some((got, ok)) => {
                        let color = if *ok { ui::OK } else { ui::ERR };
                        bottom.push(Span::styled(got.to_string(), Style::default().fg(color)));
                    }
                    None => bottom.push(Span::styled("·", dim())),
                }
                bottom.push(Span::raw("  "));
            }
            lines.push(Line::from(top));
            lines.push(Line::from(bottom));
            lines.push(Line::raw(""));
            lines.push(self.input_line());
            match &self.last_miss {
                Some(m) => {
                    let mut spans = vec![Span::styled(t("Erreur     ", "Error      "), dim())];
                    let got = match m.got {
                        Some(c) => crate::tr!("reçu {c}  {}", "got {c}  {}", pretty(&m.pattern)),
                        None => crate::tr!(
                            "reçu ?  {} (motif inconnu)",
                            "got ?  {} (unknown pattern)",
                            pretty(&m.pattern)
                        ),
                    };
                    spans.push(Span::styled(got, Style::default().fg(ui::ERR)));
                    if ctx.cfg.show_pattern_on_error {
                        spans.push(Span::styled(
                            crate::tr!(
                                "   attendu {}  {}",
                                "   expected {}  {}",
                                m.expected,
                                morse::pretty(m.expected)
                            ),
                            bold(ui::OK),
                        ));
                    } else {
                        spans.push(Span::styled(
                            crate::tr!("   attendu {}", "   expected {}", m.expected),
                            bold(ui::OK),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                None => lines.push(Line::raw("")),
            }
            lines.push(Line::raw(""));
            let mut score = vec![Span::raw(crate::tr!("Justes  {} / {}", "Correct  {} / {}", self.correct, self.total))];
            if self.total > 0 {
                let acc = self.correct as f32 / self.total as f32;
                score.push(Span::styled(format!("   {:.0} %", acc * 100.0), bold(ui::acc_color(acc))));
            }
            lines.push(Line::from(score));
        }
        lines.push(Line::raw(""));
        lines.extend(self.help_lines(ctx, true));
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }
}

/// Le terminal signale-t-il les relâchements de touche ?
fn probe_releases() -> bool {
    if cfg!(test) || !io::stdout().is_terminal() {
        return false;
    }
    matches!(crossterm::terminal::supports_keyboard_enhancement(), Ok(true))
}

impl Screen for SendMode {
    fn on_enter(&mut self, ctx: &mut Ctx) {
        self.silence(ctx);
        ctx.apply_audio();
        self.rebuild(ctx);
        if self.releases.is_none() {
            // Au doigt, appui et relâchement sont toujours connus.
            self.releases = Some(ui::mobile() || probe_releases());
        }
        if self.straight() && !self.pushed && !cfg!(test) && !ui::mobile() {
            // Toutes les touches en séquences d'échappement : c'est ce qui fait
            // apparaître Ctrl seul, donc l'adaptateur en mode clavier. Les
            // touches alternatives gardent « . » lisible quand il demande Maj.
            let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
            if crossterm::execute!(io::stdout(), PushKeyboardEnhancementFlags(flags)).is_ok() {
                self.pushed = true;
            } else {
                self.releases = Some(false);
            }
        }
        if self.midi.is_none() && !cfg!(test) && !ui::mobile() {
            let m = Midi::start();
            m.configure(Self::adapter_setup(ctx));
            self.midi = Some(m);
        }
    }

    fn on_leave(&mut self, ctx: &mut Ctx) {
        self.silence(ctx);
        self.pop_flags();
        // Rend l'adaptateur comme au branchement (mode clavier, buzzer actif).
        self.midi = None;
        self.adapter = None;
        self.blocked = None;
        let _ = ctx.cfg.save();
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Nav {
        self.key(key, ctx, Instant::now())
    }

    fn on_key_release(&mut self, key: KeyEvent, ctx: &mut Ctx) {
        self.release(key, ctx, Instant::now());
    }

    fn on_tick(&mut self, ctx: &mut Ctx) -> Nav {
        self.tick(ctx, Instant::now())
    }

    fn on_item(&mut self, index: usize, _ctx: &mut Ctx) -> Nav {
        if self.phase == Phase::Setup && index < rows().len() {
            self.sel = index;
        }
        Nav::Stay
    }

    fn draw(&mut self, f: &mut Frame, ctx: &Ctx) {
        match self.phase {
            Phase::Setup => self.draw_setup(f, ctx),
            Phase::Run => self.draw_run(f, ctx),
        }
    }
}

/// Sur mobile : les manipulateurs tactiles, en bas de `area`. Deux petites
/// touches (point, trait) et, sous le pouce, le manipulateur droit. Renvoie
/// la place qui reste au-dessus.
fn pads(f: &mut Frame, area: Rect) -> Rect {
    const SMALL: u16 = 4;
    let big = (area.height / 4).clamp(4, 8);
    let h = SMALL + 1 + big;
    if area.height < h + 4 {
        return area;
    }
    let full = f.area();
    let top = area.y + area.height - h;
    let half = full.width.saturating_sub(3) / 2;
    let dot = Rect { x: full.x + 1, y: top, width: half, height: SMALL };
    let dash = Rect { x: full.x + 2 + half, ..dot };
    let key = Rect { x: full.x + 1, y: top + SMALL + 1, width: full.width.saturating_sub(2), height: big };
    ui::button(f, dot, t("·  point", "·  dot"), KeyCode::Char('.'), ui::Face::Solid);
    ui::button(f, dash, t("−  trait", "−  dash"), KeyCode::Char('-'), ui::Face::Solid);
    ui::button(f, key, t("MANIPULATEUR", "STRAIGHT KEY"), KeyCode::Char(' '), ui::Face::Accent);
    Rect { height: area.height - h - 1, ..area }
}

impl SendMode {
    /// Désactive le protocole clavier étendu, uniquement si nous l'avons activé.
    fn pop_flags(&mut self) {
        if self.pushed {
            self.pushed = false;
            let _ = crossterm::execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
    }
}

impl Drop for SendMode {
    fn drop(&mut self) {
        self.pop_flags();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::render_to_string;
    use crossterm::event::KeyModifiers;

    const DIT: Duration = Duration::from_millis(100);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Appuie `held` ms à partir de `*t`, puis avance `*t` de `gap` ms après le relâchement.
    fn tap(d: &mut Decoder, t: &mut Instant, held: u64, gap: u64) -> Option<Elem> {
        d.key_down(*t);
        *t += ms(held);
        let e = d.key_up(*t);
        *t += ms(gap);
        e
    }

    #[test]
    fn classifies_dots_and_dashes() {
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        assert_eq!(tap(&mut d, &mut t, 100, 100), Some(Elem::Dot));
        assert_eq!(tap(&mut d, &mut t, 300, 100), Some(Elem::Dash));
        assert_eq!(tap(&mut d, &mut t, 150, 100), Some(Elem::Dot));
        assert_eq!(tap(&mut d, &mut t, 260, 100), Some(Elem::Dash));
        assert_eq!(d.pattern(), ".-.-");
        // Relâchement sans appui : rien.
        assert_eq!(d.key_up(t), None);
    }

    #[test]
    fn gap_ends_char_then_adds_space() {
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        tap(&mut d, &mut t, 100, 100);
        assert_eq!(d.poll(t), None, "un silence d'un point ne termine rien");
        tap(&mut d, &mut t, 300, 0);
        assert_eq!(d.poll(t + ms(200)), None);
        assert_eq!(
            d.poll(t + ms(310)),
            Some(Decoded::Char { ch: Some('A'), pattern: ".-".into() })
        );
        assert_eq!(d.pattern(), "");
        assert_eq!(d.poll(t + ms(600)), None);
        assert_eq!(d.poll(t + ms(710)), Some(Decoded::Space));
        // Un seul espace, même après un long silence.
        assert_eq!(d.poll(t + ms(5000)), None);
    }

    #[test]
    fn no_space_before_first_char_and_unknown_pattern() {
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        assert_eq!(d.poll(t + ms(10_000)), None);
        for _ in 0..9 {
            tap(&mut d, &mut t, 100, 100);
        }
        assert_eq!(
            d.poll(t + ms(400)),
            Some(Decoded::Char { ch: None, pattern: ".........".into() })
        );
    }

    #[test]
    fn held_key_postpones_char_end() {
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        tap(&mut d, &mut t, 100, 100);
        d.key_down(t);
        // Répétition clavier pendant l'appui : ignorée.
        d.key_down(t + ms(50));
        assert_eq!(d.poll(t + ms(2000)), None);
        t += ms(300);
        assert_eq!(d.key_up(t), Some(Elem::Dash));
        assert_eq!(d.poll(t + ms(100)), None);
        assert!(matches!(d.poll(t + ms(400)), Some(Decoded::Char { ch: Some('A'), .. })));
    }

    #[test]
    fn two_words() {
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        let mut out = String::new();
        // « E T », un espace entre les deux, puis « E » collé.
        for (held, gap) in [(100u64, 800u64), (300, 350), (100, 350)] {
            tap(&mut d, &mut t, held, 0);
            let end = t + ms(gap);
            // Sonder toutes les 5 ms comme le fait l'interface.
            while t < end {
                t += ms(5);
                match d.poll(t) {
                    Some(Decoded::Char { ch, .. }) => out.push(ch.unwrap_or('?')),
                    Some(Decoded::Space) => out.push(' '),
                    None => {}
                }
            }
        }
        assert_eq!(out, "E TE");
    }

    #[test]
    fn adapts_slightly_and_stays_bounded() {
        // Opérateur plus lent que le réglage : points de 180 ms, traits de 540 ms.
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        for _ in 0..30 {
            assert_eq!(tap(&mut d, &mut t, 180, 180), Some(Elem::Dot));
            assert_eq!(tap(&mut d, &mut t, 540, 180), Some(Elem::Dash));
        }
        assert!(d.unit() > ms(150) && d.unit() < ms(200), "{:?}", d.unit());

        // Des appuis interminables ne font pas dériver l'estimation sans limite.
        for _ in 0..50 {
            tap(&mut d, &mut t, 5000, 100);
        }
        assert!(d.unit() <= ms(251), "{:?}", d.unit());
        // Ni des appuis minuscules vers zéro.
        for _ in 0..50 {
            tap(&mut d, &mut t, 1, 100);
        }
        assert!(d.unit() >= ms(49), "{:?}", d.unit());
    }

    #[test]
    fn pushed_elements_use_nominal_gaps() {
        let mut d = Decoder::new(DIT);
        let t = Instant::now();
        // Élément dont le son finit dans le futur : rien avant la fin + 3 points.
        d.push(Elem::Dash, t + ms(300));
        d.push(Elem::Dot, t + ms(500));
        assert_eq!(d.poll(t), None);
        assert_eq!(d.poll(t + ms(790)), None);
        assert_eq!(
            d.poll(t + ms(800)),
            Some(Decoded::Char { ch: Some('N'), pattern: "-.".into() })
        );
        assert_eq!(d.poll(t + ms(1200)), Some(Decoded::Space));
    }

    #[test]
    fn reset_and_cancel() {
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        tap(&mut d, &mut t, 100, 0);
        d.key_down(t);
        d.cancel_key();
        assert_eq!(d.key_up(t + ms(100)), None);
        d.reset();
        assert_eq!(d.pattern(), "");
        assert_eq!(d.poll(t + ms(10_000)), None);
    }

    #[test]
    fn tolerance_sets_the_silences() {
        use crate::config::Tolerance as T;
        assert_eq!(T::Auto.gaps(Keyer::Straight), (5.0, 10.0));
        assert_eq!(T::Auto.gaps(Keyer::Bug), (5.0, 10.0));
        assert_eq!(T::Auto.gaps(Keyer::IambicB), (3.0, 7.0));
        assert_eq!(T::Strict.gaps(Keyer::Straight), (2.5, 6.0));
        assert_eq!(T::Relaxed.gaps(Keyer::IambicA), (5.0, 10.0));

        // Souple : le caractère n'est rendu qu'après 5 points, l'espace après 10.
        let mut d = Decoder::new(DIT);
        d.set_gaps(5.0, 10.0);
        let mut t = Instant::now();
        tap(&mut d, &mut t, 100, 0);
        assert_eq!(d.poll(t + ms(450)), None);
        assert!(matches!(d.poll(t + ms(510)), Some(Decoded::Char { ch: Some('E'), .. })));
        assert_eq!(d.poll(t + ms(900)), None);
        assert_eq!(d.poll(t + ms(1010)), Some(Decoded::Space));
    }

    /// Émet `n` fois « A » avec les durées données (ms), chaque caractère rendu.
    fn send_a(d: &mut Decoder, t: &mut Instant, n: usize, dit: u64, dah: u64, gap: u64) {
        for _ in 0..n {
            tap(d, t, dit, gap);
            tap(d, t, dah, 3000);
            while d.poll(*t).is_some() {}
        }
    }

    #[test]
    fn rhythm_grades_regularity_not_speed() {
        // Plus lent que le réglage mais parfaitement proportionné : A.
        let mut d = Decoder::new(DIT);
        let mut t = Instant::now();
        send_a(&mut d, &mut t, 3, 150, 450, 150);
        assert_eq!(d.rhythm().report(), None, "6 éléments : trop peu pour juger");
        send_a(&mut d, &mut t, 1, 150, 450, 150);
        let r = d.rhythm().report().unwrap();
        assert_eq!(r.grade(), 'A');
        assert!(r.score > 0.99 && r.elements > 0.99 && r.spacing.unwrap() > 0.99, "{r:?}");
        assert!((r.wpm - 8.0).abs() < 0.1 && (r.ratio.unwrap() - 3.0).abs() < 0.01, "{r:?}");

        // Traits trop courts et éléments trop espacés : mauvaise note.
        let mut d = Decoder::new(DIT);
        send_a(&mut d, &mut t, 4, 100, 200, 250);
        let r = d.rhythm().report().unwrap();
        assert_eq!(r.grade(), 'F');
        assert!((r.ratio.unwrap() - 2.0).abs() < 0.01 && r.spacing.unwrap() < 0.1, "{r:?}");

        // Les éléments tout faits (deux touches) ne sont pas mesurés.
        let mut d = Decoder::new(DIT);
        for i in 0..20 {
            d.push(Elem::Dot, t + ms(200 * i));
        }
        d.key_down(t + ms(5000));
        d.key_up(t + ms(5100));
        assert_eq!(d.rhythm().report(), None);
        assert!(d.rhythm().gaps.is_empty());
    }

    /// Écran ouvert, préparation validée : l'exercice est en cours.
    fn running(ctx: &mut Ctx, releases: bool) -> SendMode {
        let mut s = SendMode::with_releases(releases);
        s.on_enter(ctx);
        assert_eq!(s.phase, Phase::Setup);
        s.key(k(KeyCode::Enter), ctx, Instant::now());
        assert_eq!(s.phase, Phase::Run);
        s
    }

    /// Émet `c` avec les deux touches.
    fn send_char(s: &mut SendMode, ctx: &mut Ctx, c: char, t: Instant) {
        ctx.audio.stop();
        for sym in morse::pattern(c).unwrap().chars() {
            s.key(k(KeyCode::Char(sym)), ctx, t);
        }
    }

    #[test]
    fn enter_and_leave_without_terminal() {
        let mut ctx = Ctx::test();
        let mut s = SendMode::new();
        s.on_enter(&mut ctx);
        assert!(!s.pushed && !s.straight() && s.midi.is_none());
        assert_eq!(s.phase, Phase::Setup);
        s.on_leave(&mut ctx);
        // Retour sur l'écran puis sortie : toujours aucun Push/Pop.
        s.on_enter(&mut ctx);
        s.on_leave(&mut ctx);
        assert!(!s.pushed);
        // Échap depuis la préparation : retour au menu.
        assert!(matches!(s.key(k(KeyCode::Esc), &mut ctx, Instant::now()), Nav::Back));
    }

    #[test]
    fn setup_rows_stay_in_bounds() {
        let mut ctx = Ctx::test();
        let mut s = SendMode::with_releases(false);
        s.on_enter(&mut ctx);
        let t = Instant::now();
        for i in 0..ROWS.len() {
            s.key(k(KeyCode::Home), &mut ctx, t);
            for _ in 0..i {
                s.key(k(KeyCode::Down), &mut ctx, t);
            }
            assert_eq!(s.sel, i);
            for key in [KeyCode::Right, KeyCode::Left, KeyCode::Right] {
                for _ in 0..60 {
                    assert!(matches!(s.key(k(key), &mut ctx, t), Nav::Stay));
                    let c = &ctx.cfg;
                    assert!((SEND_WPM.0..=SEND_WPM.1).contains(&c.send_wpm) && c.send_wpm.fract() == 0.0);
                    assert!(COUNTS.contains(&c.send_count));
                    render_to_string(&mut s, &ctx, 80, 30);
                }
            }
        }
        assert_eq!((ctx.cfg.send_wpm, ctx.cfg.send_count), (35.0, 50));
        s.key(k(KeyCode::End), &mut ctx, t);
        s.key(k(KeyCode::Down), &mut ctx, t);
        assert_eq!(s.sel, 0);
        s.key(k(KeyCode::Up), &mut ctx, t);
        assert_eq!(s.sel, ROWS.len() - 1);

        // Valeurs hors bornes venues du fichier : ramenées au premier réglage.
        ctx.cfg.send_wpm = 500.0;
        ctx.cfg.send_count = 7;
        assert_eq!(Row::Wpm.value(&ctx), "35 mots/min");
        Row::Wpm.adjust(-1, &mut ctx);
        Row::Count.adjust(1, &mut ctx);
        assert_eq!((ctx.cfg.send_wpm, ctx.cfg.send_count), (35.0, 20));
        s.rebuild(&ctx);
        assert!((s.dit - 1.2 / 35.0).abs() < 1e-6);

        // « Auto » annonce ce qu'il choisit pour le manipulateur réglé.
        ctx.cfg.send_tolerance = Tolerance::Auto;
        ctx.cfg.keyer = Keyer::Straight;
        assert_eq!(Row::Tolerance.value(&ctx), "Auto (souple)");
        ctx.cfg.keyer = Keyer::IambicA;
        assert_eq!(Row::Tolerance.value(&ctx), "Auto (standard)");
        ctx.cfg.send_kind = SendKind::Free;
        assert_eq!(Row::Count.value(&ctx), "—");
    }

    #[test]
    fn setup_tries_keying_and_delays_adapter_writes() {
        let mut ctx = Ctx::test();
        let mut s = SendMode::with_releases(false);
        s.on_enter(&mut ctx);
        let t = Instant::now();
        // Essai : ce qu'on manipule est décodé sous les réglages, sans score.
        s.key(k(KeyCode::Char('.')), &mut ctx, t);
        s.tick(&mut ctx, t + ms(5000));
        assert_eq!((s.free_text.trim_end(), s.total), ("E", 0));
        let out = render_to_string(&mut s, &ctx, 90, 34);
        assert!(out.contains("Décodé     E") && out.contains("aucun adaptateur Vail"), "{out}");
        s.key(k(KeyCode::Backspace), &mut ctx, t);
        assert!(s.free_text.is_empty());

        // Le type d'exercice ne concerne pas l'adaptateur.
        s.key(k(KeyCode::Right), &mut ctx, t);
        assert_eq!(ctx.cfg.send_kind, SendKind::Words);
        assert!(s.setup_due.is_none());
        // La vitesse si, mais seulement une fois le réglage stabilisé.
        s.sel = ROWS.iter().position(|r| *r == Row::Wpm).unwrap();
        s.key(k(KeyCode::Left), &mut ctx, t);
        s.key(k(KeyCode::Left), &mut ctx, t + ms(300));
        assert_eq!(ctx.cfg.send_wpm, 18.0);
        assert!((s.dit - 1.2 / 18.0).abs() < 1e-6, "l'essai suit le réglage tout de suite");
        s.tick(&mut ctx, t + ms(900));
        assert!(s.setup_due.is_some(), "700 ms après le dernier changement, pas le premier");
        s.tick(&mut ctx, t + ms(1001));
        assert!(s.setup_due.is_none());
        assert_eq!(
            SendMode::adapter_setup(&ctx),
            midi::Setup { keyer: Keyer::IambicB, dit_ms: 1200.0 / 18.0, buzzer: false, freq: ctx.cfg.freq }
        );
    }

    #[test]
    fn two_key_exercise_scores_and_finishes() {
        let mut ctx = Ctx::test();
        let mut s = running(&mut ctx, false);
        let t = Instant::now();
        assert_eq!(s.target.len(), 1);
        assert!(ctx.chars().contains(&s.target[0]));

        // Échap sans rien avoir émis : retour à la préparation, sans bilan.
        assert!(matches!(s.key(k(KeyCode::Esc), &mut ctx, t), Nav::Stay));
        assert_eq!(s.phase, Phase::Setup);
        s.key(k(KeyCode::Enter), &mut ctx, t);

        s.target = vec!['A', 'N'];
        s.key(k(KeyCode::Char('.')), &mut ctx, t);
        s.key(k(KeyCode::Right), &mut ctx, t);
        assert_eq!(s.dec.pattern(), ".-");
        // Espace et Ctrl ne sont pas des manipulateurs sans relâchements.
        s.key(k(KeyCode::Char(' ')), &mut ctx, t);
        s.key(k(KeyCode::Modifier(ModifierKeyCode::LeftControl)), &mut ctx, t);
        assert!(s.dec.down_since().is_none() && s.held == 0);
        s.tick(&mut ctx, t + ms(5000));
        assert_eq!(s.results, vec![('A', true)]);
        assert_eq!(s.done, 0);

        // Mauvais caractère : « E » au lieu de « N ».
        let t = t + ms(6000);
        s.key(k(KeyCode::Char('j')), &mut ctx, t);
        s.tick(&mut ctx, t + ms(5000));
        assert_eq!((s.total, s.correct, s.done), (2, 1, 1));
        assert_eq!(s.misses, vec![('N', 1)]);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("attendu N") && out.contains("reçu E"), "{out}");

        // La cible suivante arrive après la pause.
        assert!(matches!(s.tick(&mut ctx, t + ms(9000)), Nav::Stay));
        assert!(s.results.is_empty() && !s.target.is_empty());
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Exercice 2 / 20"), "{out}");

        let nav = s.key(k(KeyCode::Esc), &mut ctx, t + ms(10_000));
        assert!(matches!(nav, Nav::Replace(_)));
        let last = ctx.stats.sessions.last().unwrap();
        assert_eq!((last.mode.as_str(), last.total, last.correct), ("Émission", 2, 1));
        assert_eq!(last.char_wpm, 20.0);
        assert!(ctx.stats.chars.is_empty(), "l'émission ne touche pas aux stats de réception");
        assert_eq!(ctx.stats.unlocked(ctx.cfg.track), ctx.cfg.track.initial());
    }

    #[test]
    fn session_ends_after_the_chosen_number_of_exercises() {
        let mut ctx = Ctx::test();
        ctx.cfg.send_count = 10;
        let mut s = running(&mut ctx, false);
        let mut t = Instant::now();
        let mut nav = Nav::Stay;
        for i in 0..10 {
            assert!(matches!(nav, Nav::Stay), "fin prématurée à l'exercice {i}");
            let c = s.target[0];
            send_char(&mut s, &mut ctx, c, t);
            t += ms(5000);
            assert!(matches!(s.tick(&mut ctx, t), Nav::Stay));
            assert_eq!(s.done, i + 1);
            // Passer une cible ne compte pas comme un exercice.
            if i == 3 {
                s.key(k(KeyCode::Enter), &mut ctx, t);
                assert_eq!(s.done, 4);
                let c = s.target[0];
                send_char(&mut s, &mut ctx, c, t);
                t += ms(5000);
                s.tick(&mut ctx, t);
                assert_eq!(s.done, 5);
                s.done = 4;
                s.total -= 1;
                s.correct -= 1;
            }
            t += ms(5000);
            nav = s.tick(&mut ctx, t);
        }
        assert!(matches!(nav, Nav::Replace(_)));
        let last = ctx.stats.sessions.last().unwrap();
        assert_eq!((last.total, last.correct), (10, 10));
    }

    #[test]
    fn words_when_enough_letters_groups_otherwise() {
        let mut ctx = Ctx::test();
        ctx.cfg.send_kind = SendKind::Words;
        // Deux lettres connues : pas assez de mots, donc des groupes.
        let mut s = running(&mut ctx, false);
        assert!(s.words.len() < MIN_WORDS);
        for _ in 0..20 {
            assert!((2..=4).contains(&s.target.len()));
            assert!(s.target.iter().all(|c| ctx.chars().contains(c)));
            s.key(k(KeyCode::Enter), &mut ctx, Instant::now());
        }
        // Tout l'alphabet : de vrais mots de la liste.
        let track = ctx.cfg.track;
        ctx.stats.set_unlocked(track, track.order().len());
        let mut s = running(&mut ctx, false);
        assert!(s.words.len() > 100);
        for _ in 0..20 {
            let word: String = s.target.iter().collect();
            assert!(s.words.contains(&word.as_str()) && (2..=7).contains(&word.len()), "{word}");
            s.key(k(KeyCode::Enter), &mut ctx, Instant::now());
        }
        // Un mot entier se note caractère par caractère.
        s.target = "TE".chars().collect();
        let t = Instant::now();
        send_char(&mut s, &mut ctx, 'T', t);
        s.tick(&mut ctx, t + ms(5000));
        send_char(&mut s, &mut ctx, 'E', t + ms(5000));
        s.tick(&mut ctx, t + ms(10_000));
        assert_eq!((s.results.clone(), s.done), (vec![('T', true), ('E', true)], 1));
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Émission — mots"), "{out}");
        // Écouter la cible ne change rien à l'exercice.
        s.key(k(KeyCode::Tab), &mut ctx, t);
        assert!(!ctx.audio.is_idle());
        assert_eq!(s.target, vec!['T', 'E']);
    }

    #[test]
    fn straight_key_with_releases() {
        let mut ctx = Ctx::test();
        let mut s = running(&mut ctx, true);
        assert!(!s.pushed, "aucune séquence n'est écrite pendant les tests");
        s.target = vec!['N'];
        let dit = Duration::from_secs_f32(s.dit);
        let mut t = Instant::now();
        let space = k(KeyCode::Char(' '));

        s.key(space, &mut ctx, t);
        assert!(ctx.audio.key_is_down());
        // Répétition clavier reçue comme un appui : ignorée.
        s.key(space, &mut ctx, t + dit);
        t += dit * 3;
        s.release(space, &mut ctx, t);
        assert!(!ctx.audio.key_is_down());
        t += dit;
        s.key(space, &mut ctx, t);
        t += dit;
        s.release(space, &mut ctx, t);
        assert_eq!(s.dec.pattern(), "-.");
        s.tick(&mut ctx, t + dit * 4);
        assert_eq!(s.results, vec![('N', true)]);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Espace"));
    }

    #[test]
    fn ctrl_keys_work_as_a_straight_key() {
        // Ce qu'envoie l'adaptateur resté en mode clavier : Ctrl gauche cadencé.
        let mut ctx = Ctx::test();
        let mut s = running(&mut ctx, true);
        s.target = vec!['A'];
        let dit = Duration::from_secs_f32(s.dit);
        let t = Instant::now();
        let left = k(KeyCode::Modifier(ModifierKeyCode::LeftControl));
        let right = k(KeyCode::Modifier(ModifierKeyCode::RightControl));
        s.key(left, &mut ctx, t);
        s.release(left, &mut ctx, t + dit);
        // Les deux Ctrl se chevauchent : un seul appui, relâché avec le dernier.
        s.key(right, &mut ctx, t + dit * 2);
        s.key(left, &mut ctx, t + dit * 3);
        s.release(right, &mut ctx, t + dit * 4);
        assert!(s.dec.down_since().is_some() && ctx.audio.key_is_down());
        s.release(left, &mut ctx, t + dit * 5);
        assert!(!ctx.audio.key_is_down());
        assert_eq!(s.dec.pattern(), ".-");
        s.tick(&mut ctx, t + dit * 9);
        assert_eq!(s.results, vec![('A', true)]);

        // Retour sonore sur le buzzer de l'adaptateur : l'ordinateur se tait
        // pour Ctrl, mais pas pour Espace.
        ctx.cfg.sidetone = Sidetone::Adapter;
        s.key(left, &mut ctx, t + dit * 20);
        assert!(s.dec.down_since().is_some() && !ctx.audio.key_is_down());
        s.release(left, &mut ctx, t + dit * 21);
        s.key(k(KeyCode::Char(' ')), &mut ctx, t + dit * 30);
        assert!(ctx.audio.key_is_down());
        s.release(k(KeyCode::Char(' ')), &mut ctx, t + dit * 31);
    }

    #[test]
    fn adapter_keying_arrives_over_midi() {
        let mut ctx = Ctx::test();
        let mut s = running(&mut ctx, false);
        s.target = vec!['N'];
        let dit = Duration::from_secs_f32(s.dit);
        let t = Instant::now();
        let note0 = |down, at| midi::Event::Key { note: 0, down, at };

        s.midi_event(midi::Event::Up("TRRS Trinkey M0".into()), &ctx, t);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("● TRRS Trinkey M0") && out.contains("relié en MIDI"), "{out}");

        // « N » : les instants viennent de l'adaptateur, même si l'interface
        // ne traite les quatre événements qu'ensuite, d'un coup.
        let late = t + dit * 6;
        s.midi_event(note0(true, t), &ctx, late);
        assert!(ctx.audio.key_is_down());
        s.midi_event(note0(false, t + dit * 3), &ctx, late);
        s.midi_event(note0(true, t + dit * 4), &ctx, late);
        s.midi_event(note0(false, t + dit * 5), &ctx, late);
        assert_eq!(s.dec.pattern(), "-.");
        assert!(!ctx.audio.key_is_down());
        s.tick(&mut ctx, t + dit * 7);
        assert!(s.results.is_empty(), "2 points de silence : le caractère n'est pas fini");
        s.tick(&mut ctx, t + dit * 9);
        assert_eq!(s.results, vec![('N', true)]);

        // Palettes brutes (notes 1 et 2) : un élément par appui.
        s.dec.reset();
        ctx.audio.stop();
        s.midi_event(midi::Event::Key { note: 1, down: true, at: late }, &ctx, late);
        s.midi_event(midi::Event::Key { note: 1, down: false, at: late }, &ctx, late);
        s.midi_event(midi::Event::Key { note: 2, down: true, at: late }, &ctx, late);
        assert_eq!(s.dec.pattern(), ".-");

        // Buzzer de l'adaptateur : l'ordinateur ne double pas le son.
        ctx.cfg.sidetone = Sidetone::Adapter;
        s.dec.reset();
        s.midi_event(note0(true, late), &ctx, late);
        assert!(s.dec.down_since().is_some() && !ctx.audio.key_is_down());
        // Port pris par un autre logiciel : signalé, puis oublié dès qu'il s'ouvre.
        s.midi_event(midi::Event::Blocked("QT Py M0".into()), &ctx, late);
        assert!(s.adapter.is_some());
        // Débranché en plein appui : l'appui est abandonné, l'état affiché suit.
        s.midi_event(midi::Event::Down, &ctx, late + dit);
        assert!(s.held == 0 && s.adapter.is_none());
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("QT Py M0 : port MIDI occupé"), "{out}");
        s.midi_event(midi::Event::Up("QT Py M0".into()), &ctx, late);
        assert!(s.blocked.is_none());
        s.midi_event(midi::Event::Down, &ctx, late);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("aucun adaptateur Vail"), "{out}");
    }

    #[test]
    fn summary_reports_the_rhythm() {
        let mut ctx = Ctx::test();
        let mut s = running(&mut ctx, true);
        let dit = Duration::from_secs_f32(s.dit);
        let mut t = Instant::now();
        let space = k(KeyCode::Char(' '));
        // Quatre « A » manipulés à la main, parfaitement cadencés.
        for _ in 0..4 {
            s.target = vec!['A'];
            s.results.clear();
            for held in [1, 3] {
                s.key(space, &mut ctx, t);
                t += dit * held;
                s.release(space, &mut ctx, t);
                t += dit;
            }
            t += dit * 4;
            s.tick(&mut ctx, t);
        }
        assert_eq!((s.total, s.correct), (4, 4));
        let out = render_to_string(&mut s, &ctx, 100, 30);
        assert!(out.contains("Ton rythme : A"), "{out}");
        let Nav::Replace(mut results) = s.key(k(KeyCode::Esc), &mut ctx, t) else {
            panic!("bilan attendu");
        };
        let out = render_to_string(results.as_mut(), &ctx, 100, 30);
        assert!(out.contains("Rythme      A (100 %) : éléments 100 %, silences 100 %"), "{out}");
        assert!(out.contains("Émission    ≈ 20 mots/min, trait/point 3"), "{out}");
    }

    #[test]
    fn stuck_key_is_released() {
        let mut ctx = Ctx::test();
        let mut s = running(&mut ctx, true);
        let t = Instant::now();
        let space = k(KeyCode::Char(' '));
        s.key(space, &mut ctx, t);
        s.tick(&mut ctx, t + ms(2500));
        assert!(s.dec.down_since().is_none() && s.muted && !ctx.audio.key_is_down());
        assert_eq!(s.dec.pattern(), "");
        // Les répétitions qui suivent restent ignorées...
        s.key(space, &mut ctx, t + ms(2530));
        assert!(s.dec.down_since().is_none());
        // ... jusqu'au relâchement.
        s.release(space, &mut ctx, t + ms(2600));
        s.key(space, &mut ctx, t + ms(2700));
        assert!(s.dec.down_since().is_some());
        s.release(space, &mut ctx, t + ms(2760));

        // Un appui de l'adaptateur jamais relâché est coupé de la même façon,
        // sans rendre Espace muet.
        s.dec.reset();
        s.midi_event(midi::Event::Key { note: 0, down: true, at: t + ms(3000) }, &ctx, t + ms(3000));
        s.tick(&mut ctx, t + ms(5500));
        assert!(s.dec.down_since().is_none() && !s.muted && s.held == 0);
        assert_eq!(s.dec.pattern(), "");
    }

    #[test]
    fn free_mode_decodes_everything() {
        let mut ctx = Ctx::test();
        ctx.cfg.send_kind = SendKind::Free;
        let mut s = running(&mut ctx, false);
        assert!(s.target.is_empty());
        let mut t = Instant::now();
        // « T », espace, puis un motif inconnu.
        s.key(k(KeyCode::Char('-')), &mut ctx, t);
        t += ms(5000);
        s.tick(&mut ctx, t);
        t += ms(5000);
        s.tick(&mut ctx, t);
        for _ in 0..7 {
            s.key(k(KeyCode::Char('.')), &mut ctx, t);
            t += ms(1);
        }
        s.tick(&mut ctx, t + ms(20_000));
        assert_eq!(s.free_text.trim_end(), "T ?");
        assert_eq!(s.total, 0);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("T ?") && out.contains("Émission — libre"), "{out}");
        // Ni cible à passer ni à écouter.
        s.key(k(KeyCode::Enter), &mut ctx, t);
        s.key(k(KeyCode::Tab), &mut ctx, t);
        assert!(s.target.is_empty());
        s.key(k(KeyCode::Backspace), &mut ctx, t);
        assert!(s.free_text.is_empty());
        // Échap : retour à la préparation, puis au menu.
        assert!(matches!(s.key(k(KeyCode::Esc), &mut ctx, t), Nav::Stay));
        assert_eq!(s.phase, Phase::Setup);
        assert!(matches!(s.key(k(KeyCode::Esc), &mut ctx, t), Nav::Back));
    }

    #[test]
    fn renders_in_english() {
        use crate::config::Lang;
        let mut ctx = Ctx::test();
        crate::i18n::set(Lang::En);
        let french = [
            "Émission", "émettre", "Décodé", "Saisie", "Justes", "Échap", "Entrée", "Clavier", "terminer",
            "mots/min", "Adaptateur", "adaptateur", "Exercice", "Vitesse", "Tolérance", "choisir", "points",
            "Manipulateur", "Essai", "Rythme",
        ];
        let absent = |out: &str, more: &[&str]| {
            for fr in french.iter().chain(more) {
                assert!(!out.contains(fr), "{fr} présent :\n{out}");
            }
        };

        // Préparation : chaque ligne, avec son aide.
        let mut s = SendMode::with_releases(false);
        s.on_enter(&mut ctx);
        let t0 = Instant::now();
        for i in 0..ROWS.len() {
            s.sel = i;
            let out = render_to_string(&mut s, &ctx, 100, 36);
            for en in ["Sending — setup", "Exercise", "Target speed", "20 wpm", "Keyer (adapter)", "Iambic B",
                       "Decoder tolerance", "Auto (standard)", "Sidetone (adapter)", "Computer", "Try it",
                       "no Vail adapter detected", "start", "Keyboard:"] {
                assert!(out.contains(en), "{en} absent :\n{out}");
            }
            absent(&out, &[]);
        }
        for keyer in Keyer::ALL {
            ctx.cfg.keyer = keyer;
            absent(&Row::Keyer.value(&ctx), &["droit", "électronique", "Iambique", "unique"]);
        }
        ctx.cfg.keyer = Keyer::IambicB;

        // Exercice, deux touches, avec une erreur affichée.
        s.key(k(KeyCode::Enter), &mut ctx, t0);
        s.target = vec!['N'];
        s.key(k(KeyCode::Char('.')), &mut ctx, t0);
        s.tick(&mut ctx, t0 + ms(5000));
        s.midi_event(midi::Event::Up("QT Py M0".into()), &ctx, t0);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        for en in ["Sending — characters", "To send", "Decoded", "Input", "got E", "expected N", "Correct  0 / 1",
                   "Keyboard:", "Esc", "skip", "listen", "Exercise 2 / 20", "connected over MIDI",
                   "3 dots ends the character"] {
            assert!(out.contains(en), "{en} absent :\n{out}");
        }
        absent(&out, &[]);
        render_to_string(&mut s, &ctx, 20, 6);

        // Le nom du mode et les notes du bilan suivent la langue.
        let nav = s.key(k(KeyCode::Esc), &mut ctx, t0 + ms(6000));
        assert!(matches!(nav, Nav::Replace(_)));
        assert_eq!(ctx.stats.sessions.last().unwrap().mode, "Sending");

        // Mode libre, manipulateur droit, tolérance stricte.
        ctx.cfg.send_kind = SendKind::Free;
        ctx.cfg.send_tolerance = Tolerance::Strict;
        let mut s = running(&mut ctx, true);
        let dit = Duration::from_secs_f32(s.dit);
        let mut t = t0;
        for _ in 0..8 {
            s.key(k(KeyCode::Char(' ')), &mut ctx, t);
            s.release(k(KeyCode::Char(' ')), &mut ctx, t + dit);
            t += dit * 2;
        }
        let out = render_to_string(&mut s, &ctx, 80, 24);
        for en in ["Sending — free", "Space . -", "Backspace", "short press = dot", "Space or Ctrl held",
                   "2.5 dots ends the character", "Your rhythm: A (100%), about 20 wpm."] {
            assert!(out.contains(en), "{en} absent :\n{out}");
        }
        absent(&out, &["Espace", "libre"]);
        render_to_string(&mut s, &ctx, 20, 6);
        render_to_string(&mut s, &ctx, 1, 1);
        crate::i18n::set(Lang::Fr);
        // En français la virgule décimale.
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("silence de 2,5 points"), "{out}");
    }

    #[test]
    fn renders_at_any_size() {
        let mut ctx = Ctx::test();
        for releases in [false, true] {
            for kind in [SendKind::Chars, SendKind::Words, SendKind::Free] {
                ctx.cfg.send_kind = kind;
                let mut s = SendMode::with_releases(releases);
                // Avant on_enter, en préparation, puis en exercice.
                for step in 0..3 {
                    for (w, h) in [(80, 24), (20, 6), (1, 1), (200, 60)] {
                        render_to_string(&mut s, &ctx, w, h);
                    }
                    match step {
                        0 => s.on_enter(&mut ctx),
                        _ => drop(s.key(k(KeyCode::Enter), &mut ctx, Instant::now())),
                    }
                }
                s.on_leave(&mut ctx);
            }
        }
        ctx.cfg.send_kind = SendKind::Chars;
        let mut s = SendMode::with_releases(false);
        s.on_enter(&mut ctx);
        let out = render_to_string(&mut s, &ctx, 80, 30);
        assert!(out.contains("Émission — préparation") && out.contains("Vitesse visée"), "{out}");
        let mut s = running(&mut ctx, false);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Émission — caractères") && out.contains("À émettre"), "{out}");
    }
}
