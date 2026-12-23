//! Manipulation : tout ce qui transforme des appuis (clavier, adaptateur Vail)
//! en points et traits pour le décodeur, avec le retour sonore.
//!
//! Partagé par les écrans où l'on émet (`send.rs`, `live.rs`). Trois sources,
//! utilisables en même temps :
//! - un adaptateur Vail ou Vail Lite en USB MIDI (voir `crate::midi`) ;
//! - manipulateur droit (Espace ou Ctrl maintenu), seulement si le terminal
//!   signale le relâchement des touches (protocole clavier étendu « kitty ») ;
//! - deux touches (`.`/`j` pour le point, `-`/`k` pour le trait), partout.

use crate::app::Ctx;
use crate::config::Sidetone;
use crate::i18n::t;
use crate::midi::{self, Keyer, Midi};
use crate::modes::send::{pretty, send_wpm, Decoder, Elem};
use crate::morse::Seg;
use crate::ui::{self, bold, dim};
use crossterm::event::{
    KeyCode, KeyEvent, KeyboardEnhancementFlags, ModifierKeyCode, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::Frame;
use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};

/// Au-delà, un appui est considéré comme bloqué (relâchement perdu).
pub const STUCK_AFTER: Duration = Duration::from_secs(2);
/// File audio maximale en mode deux touches (les appuis en trop sont ignorés).
pub const MAX_QUEUE: Duration = Duration::from_millis(1500);
/// Délai avant d'envoyer à l'adaptateur un réglage qu'on est en train de
/// changer : chaque envoi est écrit dans sa mémoire flash.
pub const SETUP_DEBOUNCE: Duration = Duration::from_millis(700);

/// Ce qui tient le manipulateur enfoncé (plusieurs sources à la fois).
pub const SRC_SPACE: u8 = 1;
pub const SRC_LCTRL: u8 = 2;
pub const SRC_RCTRL: u8 = 4;
pub const SRC_MIDI: u8 = 8;

pub struct Keying {
    /// Le terminal signale-t-il les relâchements ? `None` : pas encore testé.
    pub releases: Option<bool>,
    /// Vrai si nous avons activé le protocole clavier étendu (à désactiver).
    pub pushed: bool,
    pub midi: Option<Midi>,
    /// Nom de l'adaptateur reconnu, s'il y en a un.
    pub adapter: Option<String>,
    /// Adaptateur vu mais impossible à ouvrir.
    pub blocked: Option<String>,
    /// Réglages modifiés, à envoyer à l'adaptateur à cet instant.
    pub setup_due: Option<Instant>,
    /// Sources qui tiennent le manipulateur enfoncé (`SRC_*`).
    pub held: u8,
    /// Durée du point à la vitesse visée, en secondes.
    pub dit: f32,
    pub dec: Decoder,
    /// Instant du premier élément émis depuis la dernière remise à zéro.
    pub started: Option<Instant>,
    /// Appui bloqué coupé d'office : ignorer Espace jusqu'au relâchement.
    pub muted: bool,
    pub last_space: Option<Instant>,
}

impl Keying {
    pub fn new() -> Self {
        Keying {
            releases: None,
            pushed: false,
            midi: None,
            adapter: None,
            blocked: None,
            setup_due: None,
            held: 0,
            dit: 0.06,
            dec: Decoder::new(Duration::from_millis(60)),
            started: None,
            muted: false,
            last_space: None,
        }
    }

    /// Manipulateur droit disponible (le terminal signale les relâchements).
    pub fn straight(&self) -> bool {
        self.releases == Some(true)
    }

    pub fn adapter_setup(ctx: &Ctx) -> midi::Setup {
        midi::Setup {
            keyer: ctx.cfg.keyer,
            dit_ms: 1200.0 / send_wpm(ctx),
            buzzer: ctx.cfg.sidetone == Sidetone::Adapter,
            freq: ctx.cfg.freq,
        }
    }

    /// Nouveau décodeur à la vitesse et à la tolérance réglées.
    pub fn rebuild(&mut self, ctx: &Ctx) {
        self.dit = 1.2 / send_wpm(ctx);
        self.dec = Decoder::new(Duration::from_secs_f32(self.dit));
        self.apply_gaps(ctx);
    }

    fn apply_gaps(&mut self, ctx: &Ctx) {
        let (char_gap, word_gap) = ctx.cfg.send_tolerance.gaps(self.keyer(ctx));
        self.dec.set_gaps(char_gap, word_gap);
    }

    /// Manipule-t-on avec les touches de l'écran ? Sur mobile, tant qu'aucun
    /// adaptateur n'est relié ; jamais dans le terminal.
    pub fn touch(&self) -> bool {
        ui::mobile() && self.adapter.is_none()
    }

    /// Type de manipulateur dont dépend la tolérance automatique. Au doigt,
    /// les éléments sont formés à la main, comme sur un manipulateur droit.
    pub fn keyer(&self, ctx: &Ctx) -> Keyer {
        if self.touch() { Keyer::Straight } else { ctx.cfg.keyer }
    }

    /// Coupe tout son et oublie les appuis en cours.
    pub fn silence(&mut self, ctx: &Ctx) {
        self.held = 0;
        self.dec.cancel_key();
        ctx.audio.set_key(false);
        ctx.audio.stop();
    }

    /// Envoie les réglages courants à l'adaptateur, s'il y en a un.
    pub fn configure(&mut self, ctx: &Ctx) {
        if let Some(m) = &self.midi {
            m.configure(Self::adapter_setup(ctx));
        }
        self.setup_due = None;
    }

    /// À l'ouverture de l'écran : décodeur neuf, protocole clavier étendu si
    /// le terminal le permet, adaptateur MIDI.
    pub fn enter(&mut self, ctx: &mut Ctx) {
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
        self.connect(ctx);
    }

    /// Lance la recherche de l'adaptateur, si ce n'est pas déjà fait.
    fn connect(&mut self, ctx: &Ctx) {
        if self.midi.is_none() && !cfg!(test) {
            let m = Midi::start();
            m.configure(Self::adapter_setup(ctx));
            self.midi = Some(m);
        }
    }

    /// Rend l'adaptateur comme au branchement (mode clavier, buzzer actif).
    fn disconnect(&mut self) {
        self.midi = None;
        self.adapter = None;
        self.blocked = None;
    }

    /// L'application passe en arrière-plan : une autre peut vouloir l'adaptateur.
    pub fn pause(&mut self, ctx: &Ctx) {
        self.silence(ctx);
        self.disconnect();
        self.apply_gaps(ctx);
    }

    pub fn resume(&mut self, ctx: &Ctx) {
        self.connect(ctx);
    }

    /// À la fermeture : silence, clavier normal, adaptateur rendu comme au
    /// branchement (mode clavier, buzzer actif).
    pub fn leave(&mut self, ctx: &mut Ctx) {
        self.silence(ctx);
        self.pop_flags();
        self.disconnect();
    }

    /// Point ou trait tout fait (deux touches, ou palettes brutes de l'adaptateur).
    pub fn element(&mut self, elem: Elem, ctx: &Ctx, now: Instant) {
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
    pub fn key_down(&mut self, src: u8, ctx: &Ctx, at: Instant) {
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

    pub fn key_up(&mut self, src: u8, ctx: &Ctx, at: Instant) {
        self.held &= !src;
        if self.held != 0 {
            return;
        }
        ctx.audio.set_key(false);
        if self.dec.key_up(at).is_some() {
            self.started.get_or_insert(at);
        }
    }

    pub fn midi_event(&mut self, ev: midi::Event, ctx: &Ctx, now: Instant) {
        match ev {
            midi::Event::Up(name) => {
                self.adapter = Some(name);
                self.blocked = None;
                self.apply_gaps(ctx);
            }
            midi::Event::Blocked(name) => self.blocked = Some(name),
            midi::Event::Down => {
                self.adapter = None;
                self.key_up(SRC_MIDI, ctx, now);
                self.apply_gaps(ctx);
            }
            midi::Event::Key { note: 0, down: true, at } => self.key_down(SRC_MIDI, ctx, at),
            midi::Event::Key { note: 0, down: false, at } => self.key_up(SRC_MIDI, ctx, at),
            midi::Event::Key { note: 1, down: true, .. } => self.element(Elem::Dot, ctx, now),
            midi::Event::Key { note: 2, down: true, .. } => self.element(Elem::Dash, ctx, now),
            midi::Event::Key { .. } => {}
        }
    }

    /// Touches de manipulation. Renvoie vrai si la touche en était une.
    pub fn key(&mut self, key: KeyEvent, ctx: &Ctx, now: Instant) -> bool {
        match key.code {
            KeyCode::Char(' ') if self.straight() => {
                let prev = self.last_space.replace(now);
                if self.muted {
                    // Les répétitions clavier arrivent comme des appuis : on ne
                    // réarme qu'après un vrai silence (ou un relâchement).
                    let quiet = prev.is_none_or(|p| now.saturating_duration_since(p) > Duration::from_secs(1));
                    if !quiet {
                        return true;
                    }
                    self.muted = false;
                }
                self.key_down(SRC_SPACE, ctx, now);
            }
            // Ctrl : l'utilisateur, ou l'adaptateur resté en mode clavier.
            KeyCode::Modifier(ModifierKeyCode::LeftControl) if self.straight() => {
                self.key_down(SRC_LCTRL, ctx, now);
            }
            KeyCode::Modifier(ModifierKeyCode::RightControl) if self.straight() => {
                self.key_down(SRC_RCTRL, ctx, now);
            }
            KeyCode::Char('.') | KeyCode::Char('j') | KeyCode::Char('J') => self.element(Elem::Dot, ctx, now),
            KeyCode::Char('-') | KeyCode::Char('k') | KeyCode::Char('K') => self.element(Elem::Dash, ctx, now),
            _ => return false,
        }
        true
    }

    pub fn release(&mut self, key: KeyEvent, ctx: &Ctx, now: Instant) {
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

    /// À appeler à chaque tick, avant de vider le décodeur : événements de
    /// l'adaptateur, réglages différés, appui bloqué.
    pub fn tick(&mut self, ctx: &Ctx, now: Instant) {
        while let Some(ev) = self.midi.as_ref().and_then(|m| m.poll()) {
            self.midi_event(ev, ctx, now);
        }
        if self.setup_due.is_some_and(|due| now >= due) {
            self.configure(ctx);
        }
        let stuck = self.dec.down_since().is_some_and(|since| now.saturating_duration_since(since) > STUCK_AFTER);
        if stuck {
            self.muted = self.held & SRC_SPACE != 0;
            self.held = 0;
            self.dec.cancel_key();
            ctx.audio.set_key(false);
            self.last_space = Some(now);
        }
    }

    /// État de l'adaptateur, sur une ligne.
    pub fn adapter_line(&self) -> Line<'static> {
        let label = Span::styled(t("Adaptateur ", "Adapter    "), dim());
        match &self.adapter {
            Some(name) => Line::from(vec![
                label,
                Span::styled(format!("● {name}"), bold(ui::OK)),
                // Sur l'écran étroit du mobile, le nom suffit.
                Span::styled(if ui::mobile() { "" } else { t("  relié en MIDI", "  connected over MIDI") }, dim()),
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
                        if ui::mobile() {
                            t("○ Vail : non branché", "○ Vail: not plugged in")
                        } else {
                            t(
                                "○ aucun adaptateur Vail détecté : manipulation au clavier",
                                "○ no Vail adapter detected: keying with the keyboard",
                            )
                        },
                        dim(),
                    ),
                ]),
            },
        }
    }

    /// Ligne « Saisie » : motif en cours et témoin d'appui.
    pub fn input_line(&self) -> Line<'static> {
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

    /// Désactive le protocole clavier étendu, uniquement si nous l'avons activé.
    pub fn pop_flags(&mut self) {
        if self.pushed {
            self.pushed = false;
            let _ = crossterm::execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
    }
}

impl Drop for Keying {
    fn drop(&mut self) {
        self.pop_flags();
    }
}

/// Sur mobile : les manipulateurs tactiles, en bas de `area`. Deux petites
/// touches (point, trait) et, sous le pouce, le manipulateur droit. Renvoie
/// la place qui reste au-dessus. Dans le terminal, ou avec un adaptateur
/// relié (on manipule dessus), renvoie `area`.
pub fn pads(f: &mut Frame, area: Rect, keys: &Keying) -> Rect {
    const SMALL: u16 = 4;
    if !keys.touch() {
        return area;
    }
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

/// Le terminal signale-t-il les relâchements de touche ?
fn probe_releases() -> bool {
    if cfg!(test) || !io::stdout().is_terminal() {
        return false;
    }
    matches!(crossterm::terminal::supports_keyboard_enhancement(), Ok(true))
}
