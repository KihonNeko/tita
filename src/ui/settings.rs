//! Réglages : liste modifiable au clavier, enregistrée à la sortie.
//!
//! La plupart se règlent avec ← →. L'indicatif et la clé d'API sont du
//! texte : Entrée ouvre la saisie, Entrée la valide, Échap l'abandonne.

use crate::app::{Ctx, Nav, Screen};
use crate::config::{self, Lang};
use crate::curriculum::Track;
use crate::i18n::t;
use crate::modes::live::is_call;
use crate::ui::{self, bold, dim};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    UiLang,
    Track,
    CharWpm,
    EffWpm,
    Freq,
    Volume,
    Session,
    Threshold,
    ShowPattern,
    Lang,
    Updates,
    Callsign,
    AiKey,
    Unlocked,
}

const ITEMS: &[Item] = &[
    Item::UiLang,
    Item::Track,
    Item::CharWpm,
    Item::EffWpm,
    Item::Freq,
    Item::Volume,
    Item::Session,
    Item::Threshold,
    Item::ShowPattern,
    Item::Lang,
    Item::Updates,
    Item::Callsign,
    Item::AiKey,
    Item::Unlocked,
];

/// Les réglages proposés. Sur mobile, pas de clé d'API : elle ne peut pas
/// s'y saisir, et le correspondant IA n'y est pas encore disponible.
fn items() -> Vec<Item> {
    ITEMS.iter().copied().filter(|i| !(ui::mobile() && *i == Item::AiKey)).collect()
}

pub const CHAR_WPM: (f32, f32) = (10.0, 40.0);
pub const EFF_WPM_MIN: f32 = 4.0;
pub const FREQ: (f32, f32) = (400.0, 1000.0);
pub const SESSION_MIN: (i32, i32) = (1, 30);
pub const THRESHOLD_PCT: (i32, i32) = (70, 100);
const CALLSIGN_MAX: usize = 10;
/// Bien au-delà de la longueur d'une clé : borne une saisie accidentelle.
const KEY_MAX: usize = 300;

/// Clé masquée pour l'affichage : son début reconnaissable et ses 4 derniers
/// caractères, jamais le reste.
fn masked(key: &str) -> String {
    let n = key.chars().count();
    if n <= 12 {
        return "•".repeat(n);
    }
    let head: String = key.chars().take(7).collect();
    let tail: String = key.chars().skip(n - 4).collect();
    format!("{head}…{tail}")
}

impl Item {
    fn label(self) -> &'static str {
        match self {
            Item::UiLang => t("Langue de l'interface", "Interface language"),
            Item::Track => t("Parcours", "Track"),
            Item::CharWpm => t("Vitesse des caractères", "Character speed"),
            Item::EffWpm => t("Vitesse effective", "Effective speed"),
            Item::Freq => t("Tonalité", "Tone"),
            Item::Volume => "Volume",
            Item::Session => t("Durée de session", "Session length"),
            Item::Threshold => t("Seuil de déblocage", "Unlock threshold"),
            Item::ShowPattern => t("Motif après une erreur", "Pattern after an error"),
            Item::Lang => t("Langue des mots", "Word list language"),
            Item::Updates => t("Chercher les mises à jour", "Check for updates"),
            Item::Callsign => t("Indicatif d'entraînement", "Practice callsign"),
            Item::AiKey => t("Clé d'API Claude", "Claude API key"),
            Item::Unlocked => t("Caractères débloqués", "Unlocked characters"),
        }
    }

    fn help(self) -> &'static str {
        match self {
            Item::UiLang => t(
                "Langue des menus, des écrans et de l'aide. Le changement est immédiat. \
                 Les listes de mots ont leur propre réglage : « Langue des mots ».",
                "Language of the menus, screens and help. The change applies at once. \
                 Word lists have their own setting: \"Word list language\".",
            ),
            Item::Track => t(
                "Ordre d'apprentissage. Leçons : par petits groupes de lettres (E T, puis I M S O...). \
                 Koch : un caractère à la fois, dans l'ordre classique K M U R E S... \
                 Chaque parcours garde sa propre progression.",
                "Learning order. Lessons: small groups of letters (E T, then I M S O...). \
                 Koch: one character at a time, in the classic order K M U R E S... \
                 Each track keeps its own progress.",
            ),
            Item::CharWpm => t(
                "Vitesse à laquelle chaque caractère est joué (durée des points et des traits). \
                 Garde-la élevée, 18 à 20 mots/min : tu apprends le son global du caractère \
                 au lieu de compter les points.",
                "Speed at which each character is played (length of dots and dashes). \
                 Keep it high, 18 to 20 wpm: you learn the overall sound of the character \
                 instead of counting dots.",
            ),
            Item::EffWpm => t(
                "Vitesse d'ensemble, silences compris. Plus basse que la vitesse des caractères, \
                 elle allonge seulement les pauses entre caractères et entre mots (méthode \
                 Farnsworth) : les caractères sonnent pareil, tu as plus de temps pour répondre. \
                 Remonte-la peu à peu.",
                "Overall speed, silences included. Lower than the character speed, it only \
                 lengthens the pauses between characters and between words (Farnsworth \
                 method): characters sound the same, you get more time to answer. \
                 Raise it little by little.",
            ),
            Item::Freq => t(
                "Hauteur du son, en hertz. Choisis une note confortable ; 600 à 700 Hz est courant.",
                "Pitch of the sound, in hertz. Pick a comfortable note; 600 to 700 Hz is common.",
            ),
            Item::Volume => t(
                "Volume du son. Appuie sur Espace pour écouter le résultat.",
                "Sound volume. Press Space to hear the result.",
            ),
            Item::Session => t(
                "Durée des sessions chronométrées. Mieux vaut court et tous les jours que long et rare.",
                "Length of timed sessions. Short and daily beats long and rare.",
            ),
            Item::Threshold => t(
                "Précision à atteindre en fin de session pour débloquer de nouveaux caractères. \
                 90 % est la règle habituelle.",
                "Accuracy to reach at the end of a session to unlock new characters. \
                 90 % is the usual rule.",
            ),
            Item::ShowPattern => t(
                "Afficher le motif (· −) du caractère après une erreur. Désactive-le pour ne travailler qu'à l'oreille.",
                "Show the character's pattern (· −) after an error. Turn it off to work by ear only.",
            ),
            Item::Lang => t(
                "Langue des listes de mots utilisées dans les modes Mots et Copie de tête.",
                "Language of the word lists used in the Words and Head copy modes.",
            ),
            Item::Updates if ui::mobile() => t(
                "Au lancement, au plus une fois par jour, tita demande à GitHub s'il existe une version \
                 plus récente et l'annonce dans le menu. Rien n'est installé sans ton accord.",
                "At startup, at most once a day, tita asks GitHub whether a newer version exists and \
                 announces it in the menu. Nothing is installed without your consent.",
            ),
            Item::Updates => t(
                "Au lancement, au plus une fois par jour, tita demande à GitHub s'il existe une version \
                 plus récente et l'annonce dans le menu. Rien n'est installé sans ton accord. \
                 La commande « tita update » fait la même chose à la demande.",
                "At startup, at most once a day, tita asks GitHub whether a newer version exists and \
                 announces it in the menu. Nothing is installed without your consent. \
                 The \"tita update\" command does the same on demand.",
            ),
            Item::Callsign if ui::mobile() => t(
                "L'indicatif que tu manipules dans le contact en direct (menu Radio). Sans licence, \
                 c'est un indicatif fictif qui ne sert qu'ici.",
                "The callsign you key in the live contact (Radio menu). Without a licence it is a \
                 made-up callsign used only here.",
            ),
            Item::Callsign => t(
                "L'indicatif que tu manipules dans le contact en direct (menu Radio). Sans licence, \
                 c'est un indicatif fictif qui ne sert qu'ici. Entrée pour le modifier.",
                "The callsign you key in the live contact (Radio menu). Without a licence it is a \
                 made-up callsign used only here. Enter to change it.",
            ),
            Item::AiKey => t(
                "Avec une clé, le correspondant du contact en direct est une IA (Claude Haiku, une \
                 fraction de centime par contact) qui s'adapte à ce que tu émets et commente ton trafic. \
                 Sans clé, il suit un scénario. Clé à créer sur platform.claude.com (un abonnement Claude \
                 n'en donne pas). Seul le texte décodé part chez Anthropic. Elle est gardée en clair dans \
                 le fichier de réglages. Entrée pour la coller, vide pour l'effacer.",
                "With a key, the live contact partner is an AI (Claude Haiku, a fraction of a cent per \
                 contact) that adapts to what you send and reviews your procedure. Without one it follows \
                 a script. Create the key on platform.claude.com (a Claude subscription does not include \
                 one). Only the decoded text goes to Anthropic. It is stored in plain text in the \
                 settings file. Enter to paste it, empty to remove it.",
            ),
            Item::Unlocked => t(
                "Nombre de caractères du parcours actif déjà débloqués. ← en retire un, → en ajoute un : \
                 utile si tu connais déjà une partie de l'alphabet.",
                "Number of characters of the active track already unlocked. ← removes one, → adds one: \
                 useful if you already know part of the alphabet.",
            ),
        }
    }
}

pub struct Settings {
    sel: usize,
    /// Saisie de texte en cours (indicatif, clé) : ce qui a été tapé.
    edit: Option<String>,
    /// La dernière saisie validée n'était pas acceptable.
    rejected: bool,
}

impl Settings {
    pub fn new() -> Self {
        Settings { sel: 0, edit: None, rejected: false }
    }

    /// Réglage saisi comme du texte, pas avec ← →.
    fn is_text(item: Item) -> bool {
        matches!(item, Item::Callsign | Item::AiKey)
    }

    /// Touche pendant une saisie de texte.
    fn edit_key(&mut self, key: KeyEvent, ctx: &mut Ctx) {
        let item = self.item();
        let Some(buf) = self.edit.as_mut() else { return };
        match key.code {
            KeyCode::Esc => self.edit = None,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Enter => {
                let text = std::mem::take(buf);
                match item {
                    // Vide : un nouvel indicatif sera tiré au prochain contact.
                    Item::Callsign if text.is_empty() || is_call(&text) => ctx.cfg.callsign = text,
                    Item::Callsign => {
                        self.rejected = true;
                        *buf = text;
                        return;
                    }
                    _ => ctx.cfg.ai_key = config::clean_key(&text),
                }
                self.edit = None;
                let _ = ctx.cfg.save();
            }
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                let n = buf.chars().count();
                match item {
                    Item::Callsign if (c.is_ascii_alphanumeric() || c == '/') && n < CALLSIGN_MAX => {
                        buf.push(c.to_ascii_uppercase())
                    }
                    // Mêmes caractères que ceux gardés à l'enregistrement.
                    Item::AiKey if !config::clean_key(c.encode_utf8(&mut [0; 4])).is_empty() && n < KEY_MAX => {
                        buf.push(c)
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Valeur affichée pendant la saisie : la clé reste masquée même là.
    fn editing_value(item: Item, buf: &str) -> String {
        if item != Item::AiKey {
            return format!("{buf}▏");
        }
        let n = buf.chars().count();
        let tail: String = buf.chars().skip(n.saturating_sub(4)).collect();
        format!("{}{tail}▏  ({n})", "•".repeat(n.saturating_sub(4).min(12)))
    }

    fn item(&self) -> Item {
        let all = items();
        all[self.sel.min(all.len() - 1)]
    }

    fn value(item: Item, ctx: &Ctx) -> String {
        let c = &ctx.cfg;
        // Chaque langue est nommée dans sa propre langue.
        let lang_name = |l: Lang| match l {
            Lang::Fr => "Français".to_string(),
            Lang::En => "English".to_string(),
        };
        match item {
            Item::UiLang => lang_name(c.ui_lang),
            Item::Track => c.track.label().to_string(),
            Item::CharWpm => crate::tr!("{:.0} mots/min", "{:.0} wpm", c.char_wpm),
            Item::EffWpm => crate::tr!("{:.0} mots/min", "{:.0} wpm", c.eff_wpm),
            Item::Freq => format!("{:.0} Hz", c.freq),
            Item::Volume => format!("{:.0} %", c.volume * 100.0),
            Item::Session => format!("{} min", minutes(c.session_secs)),
            Item::Threshold => format!("{:.0} %", c.unlock_threshold * 100.0),
            Item::ShowPattern => {
                if c.show_pattern_on_error { t("oui", "yes") } else { t("non", "no") }.to_string()
            }
            Item::Lang => lang_name(c.lang),
            Item::Updates => if c.check_updates { t("oui", "yes") } else { t("non", "no") }.to_string(),
            Item::Callsign if c.callsign.is_empty() => {
                t("tiré au premier contact", "drawn at the first contact").to_string()
            }
            Item::Callsign => c.callsign.clone(),
            Item::AiKey if !config::clean_key(&c.ai_key).is_empty() => masked(&config::clean_key(&c.ai_key)),
            Item::AiKey if c.key_from_env() => {
                crate::tr!("variable {}", "{} variable", config::KEY_ENV)
            }
            Item::AiKey => t("aucune : correspondant scénarisé", "none: scripted partner").to_string(),
            Item::Unlocked => {
                format!("{} / {}", ctx.stats.unlocked(c.track), c.track.order().len())
            }
        }
    }

    /// Modifie le réglage `item` d'un cran (`dir` = -1 ou +1).
    fn adjust(item: Item, dir: i32, ctx: &mut Ctx) {
        let dir = dir.signum();
        let c = &mut ctx.cfg;
        match item {
            Item::UiLang => {
                c.ui_lang = match c.ui_lang {
                    Lang::Fr => Lang::En,
                    Lang::En => Lang::Fr,
                };
                // Effet immédiat : tout l'écran change de langue au prochain dessin.
                crate::i18n::set(c.ui_lang);
            }
            Item::Track => {
                c.track = match c.track {
                    Track::Lessons => Track::Koch,
                    Track::Koch => Track::Lessons,
                }
            }
            Item::CharWpm => {
                c.char_wpm = (c.char_wpm.round() + dir as f32).clamp(CHAR_WPM.0, CHAR_WPM.1);
                c.eff_wpm = c.eff_wpm.round().clamp(EFF_WPM_MIN, c.char_wpm);
            }
            Item::EffWpm => {
                // Si la vitesse des caractères vient d'un fichier hors bornes.
                let max = c.char_wpm.max(EFF_WPM_MIN);
                c.eff_wpm = (c.eff_wpm.round() + dir as f32).clamp(EFF_WPM_MIN, max);
            }
            Item::Freq => {
                let steps = (c.freq / 10.0).round() as i32 + dir;
                c.freq = (steps as f32 * 10.0).clamp(FREQ.0, FREQ.1);
                ctx.apply_audio();
            }
            Item::Volume => {
                let pct = ((c.volume * 100.0).round() as i32 + 5 * dir).clamp(0, 100);
                c.volume = pct as f32 / 100.0;
                ctx.apply_audio();
            }
            Item::Session => {
                let m = (minutes(c.session_secs) as i32 + dir).clamp(SESSION_MIN.0, SESSION_MIN.1);
                c.session_secs = m as u32 * 60;
            }
            Item::Threshold => {
                let pct = ((c.unlock_threshold * 100.0).round() as i32 + 5 * dir)
                    .clamp(THRESHOLD_PCT.0, THRESHOLD_PCT.1);
                c.unlock_threshold = pct as f32 / 100.0;
            }
            Item::ShowPattern => c.show_pattern_on_error = !c.show_pattern_on_error,
            Item::Lang => {
                c.lang = match c.lang {
                    Lang::Fr => Lang::En,
                    Lang::En => Lang::Fr,
                }
            }
            Item::Updates => c.check_updates = !c.check_updates,
            // Du texte : rien à faire d'un cran de plus ou de moins.
            Item::Callsign | Item::AiKey => {}
            Item::Unlocked => {
                let track = c.track;
                let n = ctx.stats.unlocked(track) as i64 + dir as i64;
                // `set_unlocked` borne entre le minimum du parcours et son total.
                ctx.stats.set_unlocked(track, n.max(0) as usize);
            }
        }
    }

    fn test_sound(ctx: &Ctx) {
        ctx.audio.stop();
        ctx.apply_audio();
        ctx.audio.play("VVV", ctx.timing());
    }
}

fn minutes(secs: u32) -> u32 {
    ((secs + 30) / 60).max(1)
}

impl Screen for Settings {
    fn on_enter(&mut self, ctx: &mut Ctx) {
        ctx.apply_audio();
    }

    fn on_leave(&mut self, ctx: &mut Ctx) {
        ctx.audio.stop();
        ctx.apply_audio();
        let _ = ctx.cfg.save();
        let _ = ctx.stats.save();
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Nav {
        if self.edit.is_some() {
            self.rejected = false;
            self.edit_key(key, ctx);
            return Nav::Stay;
        }
        let n = items().len();
        match key.code {
            KeyCode::Enter if Self::is_text(self.item()) => {
                // La clé ne se retouche pas : on la recolle en entier.
                let start = if self.item() == Item::Callsign { ctx.cfg.callsign.clone() } else { String::new() };
                self.edit = Some(start);
                self.rejected = false;
            }
            KeyCode::Up | KeyCode::Char('k') => self.sel = (self.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1) % n,
            KeyCode::Home => self.sel = 0,
            KeyCode::End => self.sel = n - 1,
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('-') => Self::adjust(self.item(), -1, ctx),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('+') | KeyCode::Enter => {
                Self::adjust(self.item(), 1, ctx)
            }
            KeyCode::Char(' ') | KeyCode::Char('t') => Self::test_sound(ctx),
            // L'enregistrement se fait dans `on_leave`, quelle que soit la sortie.
            KeyCode::Esc | KeyCode::Char('q') => return Nav::Back,
            _ => {}
        }
        Nav::Stay
    }

    fn on_item(&mut self, index: usize, _ctx: &mut Ctx) -> Nav {
        // Pendant une saisie, la liste ne bouge pas sous le doigt.
        if index < items().len() && self.edit.is_none() {
            self.sel = index;
        }
        Nav::Stay
    }

    fn draw(&mut self, f: &mut Frame, ctx: &Ctx) {
        let current = self.item();
        let mobile = ui::mobile();
        let hints: Vec<(&str, &str)> = if self.edit.is_some() {
            vec![(t("Entrée", "Enter"), t("valider", "confirm")), (t("Échap", "Esc"), t("annuler", "cancel"))]
        } else {
            let mut hints = vec![
                if Self::is_text(current) {
                    (t("Entrée", "Enter"), t("saisir", "type it"))
                } else {
                    ("←→", t("modifier", "change"))
                },
                (t("Espace", "Space"), t("tester le son", "test the sound")),
                (t("Échap", "Esc"), t("enregistrer et revenir", "save and go back")),
            ];
            if !mobile {
                // Sur mobile on choisit un réglage en le touchant.
                hints.insert(0, ("↑↓", t("choisir", "select")));
            }
            hints
        };
        let mut area = ui::frame(f, t("Réglages", "Settings"), &hints);
        if self.edit.is_some() {
            // Saisie au doigt : l'indicatif n'a besoin que de lettres, de
            // chiffres et de la barre oblique.
            let chars: Vec<char> = ('A'..='Z').chain('0'..='9').chain(['/']).collect();
            area = ui::keyboard(f, area, ui::Keys { chars: &chars, backspace: true, space: false });
        }
        let all = items();
        // Sur mobile, une fenêtre de cartes qui suit la sélection : la liste
        // est plus longue qu'un petit écran, et l'aide garde sa place.
        let window = ((area.height.saturating_sub(7) / 2).max(1) as usize).min(all.len());
        let first = if mobile { (self.sel + 1).saturating_sub(window).min(all.len() - window) } else { 0 };
        let mut lines: Vec<Line> = Vec::new();
        for (i, item) in all.iter().enumerate() {
            let selected = *item == current;
            let value = match &self.edit {
                Some(buf) if selected => Self::editing_value(*item, buf),
                _ => Self::value(*item, ctx),
            };
            if mobile {
                // Une carte par réglage : nom à gauche, valeur à droite.
                if i < first || i >= first + window {
                    continue;
                }
                let row = ui::card(f, area, area.y + 2 * (i - first) as u16, 1, i, selected);
                let (label, value) = if !selected {
                    (Span::raw(item.label()), Span::styled(value, dim()))
                } else if Self::is_text(*item) {
                    // Du texte : pas de flèches, elles annoncent ← →.
                    (Span::styled(item.label(), bold(Color::White)), Span::styled(value, bold(ui::ACCENT)))
                } else {
                    (Span::styled(item.label(), bold(Color::White)), Span::styled(format!("◀ {value} ▶"), bold(ui::ACCENT)))
                };
                f.render_widget(Paragraph::new(ui::split_line(label, value, row.width)), row);
                continue;
            }
            let label = format!("{:<26}", item.label());
            if selected {
                lines.push(Line::from(vec![
                    Span::styled(" ▶ ", bold(ui::ACCENT)),
                    Span::styled(label, bold(ui::ACCENT)),
                    // Les flèches annoncent ← → : pas sur un réglage en texte.
                    Span::styled(if Self::is_text(*item) { "  " } else { "◀ " }, dim()),
                    Span::styled(value, bold(Color::White)),
                    Span::styled(if Self::is_text(*item) { "" } else { " ▶" }, dim()),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::raw("   "),
                    Span::raw(label),
                    Span::raw("  "),
                    Span::raw(value),
                ]));
            }
        }
        if mobile && window < all.len() {
            // Ce qui dépasse de la fenêtre, pour savoir qu'il y a une suite.
            let (above, below) = (first, all.len() - first - window);
            let mut more = Vec::new();
            if above > 0 {
                more.push(format!("↑ {above}"));
            }
            if below > 0 {
                more.push(format!("↓ {below}"));
            }
            lines.push(Line::styled(more.join("   "), dim()));
        }

        // Liste du parcours actif : débloqués en clair, le reste en gris.
        // Seulement là où elle renseigne : la place sert sinon à l'aide.
        let track = ctx.cfg.track;
        let unlocked = ctx.stats.unlocked(track);
        let show_list = if mobile { current == Item::Unlocked } else { matches!(current, Item::Track | Item::Unlocked) };
        let order = if show_list { track.order() } else { Vec::new() };
        let per_line = ((area.width as usize).saturating_sub(5) / 2).max(1);
        for (row, chunk) in order.chunks(per_line).enumerate() {
            let mut spans = vec![Span::raw("     ")];
            for (j, c) in chunk.iter().enumerate() {
                let i = row * per_line + j;
                let style = if i < unlocked { bold(ui::OK) } else { dim() };
                spans.push(Span::styled(c.to_string(), style));
                if i + 1 == unlocked {
                    spans.push(Span::styled("│", bold(ui::ACCENT)));
                } else {
                    spans.push(Span::raw(" "));
                }
            }
            lines.push(Line::from(spans));
        }
        if !mobile || show_list {
            lines.push(Line::raw(""));
        }
        if self.rejected {
            lines.push(Line::styled(
                t(
                    "Un indicatif mêle lettres et chiffres, par exemple F4ABC.",
                    "A callsign mixes letters and digits, for example K1ABC.",
                ),
                bold(ui::WARN),
            ));
        }
        lines.push(Line::styled(current.help(), dim()));
        if !ctx.audio.available {
            lines.push(Line::styled(
                t("Pas de sortie audio : le test du son est muet.", "No audio output: the sound test is silent."),
                bold(ui::ERR),
            ));
        }
        // Sur mobile, les cartes des réglages occupent le haut de la zone.
        let used = if mobile { (2 * window as u16).min(area.height) } else { 0 };
        let rest = Rect { y: area.y + used, height: area.height - used, ..area };
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), rest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::render_to_string;
    use crossterm::event::KeyModifiers;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn assert_in_bounds(ctx: &Ctx) {
        let c = &ctx.cfg;
        assert!((CHAR_WPM.0..=CHAR_WPM.1).contains(&c.char_wpm), "char {}", c.char_wpm);
        assert!(c.eff_wpm >= EFF_WPM_MIN && c.eff_wpm <= c.char_wpm, "eff {} / {}", c.eff_wpm, c.char_wpm);
        assert!((FREQ.0..=FREQ.1).contains(&c.freq), "freq {}", c.freq);
        assert!((0.0..=1.0).contains(&c.volume), "volume {}", c.volume);
        assert!((60..=1800).contains(&c.session_secs) && c.session_secs % 60 == 0);
        assert!((0.70..=1.0).contains(&c.unlock_threshold), "seuil {}", c.unlock_threshold);
        let n = ctx.stats.unlocked(c.track);
        assert!(n >= c.track.initial() && n <= c.track.order().len());
    }

    #[test]
    fn every_setting_stays_in_bounds() {
        let mut ctx = Ctx::test();
        let mut s = Settings::new();
        s.on_enter(&mut ctx);
        for i in 0..ITEMS.len() {
            s.sel = i;
            for key in [KeyCode::Right, KeyCode::Left, KeyCode::Right] {
                for _ in 0..150 {
                    assert!(matches!(s.on_key(k(key), &mut ctx), Nav::Stay));
                    assert_in_bounds(&ctx);
                }
            }
        }
        // Le réglage de langue a été basculé un nombre pair de fois.
        assert_eq!(ctx.cfg.ui_lang, Lang::Fr);
        crate::i18n::set(Lang::Fr);
    }

    #[test]
    fn reaches_exact_limits_with_exact_steps() {
        let mut ctx = Ctx::test();
        let step = |item, dir, n, ctx: &mut Ctx| {
            for _ in 0..n {
                Settings::adjust(item, dir, ctx);
            }
        };
        step(Item::CharWpm, 1, 100, &mut ctx);
        assert_eq!(ctx.cfg.char_wpm, 40.0);
        step(Item::EffWpm, 1, 100, &mut ctx);
        assert_eq!(ctx.cfg.eff_wpm, 40.0);
        step(Item::EffWpm, -1, 100, &mut ctx);
        assert_eq!(ctx.cfg.eff_wpm, 4.0);
        step(Item::CharWpm, -1, 100, &mut ctx);
        assert_eq!(ctx.cfg.char_wpm, 10.0);

        ctx.cfg.freq = 650.0;
        step(Item::Freq, 1, 1, &mut ctx);
        assert_eq!(ctx.cfg.freq, 660.0);
        step(Item::Freq, 1, 100, &mut ctx);
        assert_eq!(ctx.cfg.freq, 1000.0);
        step(Item::Freq, -1, 100, &mut ctx);
        assert_eq!(ctx.cfg.freq, 400.0);

        ctx.cfg.volume = 0.6;
        step(Item::Volume, 1, 1, &mut ctx);
        assert!((ctx.cfg.volume - 0.65).abs() < 1e-6);
        step(Item::Volume, 1, 100, &mut ctx);
        assert_eq!(ctx.cfg.volume, 1.0);
        step(Item::Volume, -1, 100, &mut ctx);
        assert_eq!(ctx.cfg.volume, 0.0);

        step(Item::Session, 1, 1, &mut ctx);
        assert_eq!(ctx.cfg.session_secs, 360);
        step(Item::Session, 1, 100, &mut ctx);
        assert_eq!(ctx.cfg.session_secs, 1800);
        step(Item::Session, -1, 100, &mut ctx);
        assert_eq!(ctx.cfg.session_secs, 60);

        step(Item::Threshold, -1, 1, &mut ctx);
        assert!((ctx.cfg.unlock_threshold - 0.85).abs() < 1e-6);
        step(Item::Threshold, -1, 100, &mut ctx);
        assert!((ctx.cfg.unlock_threshold - 0.70).abs() < 1e-6);
        step(Item::Threshold, 1, 100, &mut ctx);
        assert_eq!(ctx.cfg.unlock_threshold, 1.0);
    }

    #[test]
    fn effective_speed_follows_char_speed_down() {
        let mut ctx = Ctx::test();
        ctx.cfg.char_wpm = 20.0;
        ctx.cfg.eff_wpm = 20.0;
        for expected in [19.0, 18.0, 17.0] {
            Settings::adjust(Item::CharWpm, -1, &mut ctx);
            assert_eq!((ctx.cfg.char_wpm, ctx.cfg.eff_wpm), (expected, expected));
        }
        // Remonter la vitesse des caractères ne touche pas à la vitesse effective.
        Settings::adjust(Item::CharWpm, 1, &mut ctx);
        assert_eq!((ctx.cfg.char_wpm, ctx.cfg.eff_wpm), (18.0, 17.0));
        // La vitesse effective ne dépasse pas celle des caractères.
        for _ in 0..5 {
            Settings::adjust(Item::EffWpm, 1, &mut ctx);
        }
        assert_eq!(ctx.cfg.eff_wpm, 18.0);
    }

    #[test]
    fn out_of_range_config_is_brought_back() {
        let mut ctx = Ctx::test();
        ctx.cfg.char_wpm = 5.0;
        ctx.cfg.eff_wpm = 3.0;
        Settings::adjust(Item::EffWpm, 1, &mut ctx);
        assert!(ctx.cfg.eff_wpm >= EFF_WPM_MIN);
        Settings::adjust(Item::CharWpm, 1, &mut ctx);
        ctx.cfg.session_secs = 10;
        Settings::adjust(Item::Session, -1, &mut ctx);
        ctx.cfg.session_secs = 99_999;
        Settings::adjust(Item::Session, 1, &mut ctx);
        ctx.cfg.freq = 5000.0;
        Settings::adjust(Item::Freq, -1, &mut ctx);
        ctx.cfg.volume = 3.0;
        Settings::adjust(Item::Volume, 1, &mut ctx);
        ctx.cfg.unlock_threshold = 0.2;
        Settings::adjust(Item::Threshold, 1, &mut ctx);
        assert_in_bounds(&ctx);
    }

    #[test]
    fn toggles_and_manual_unlock() {
        let mut ctx = Ctx::test();
        Settings::adjust(Item::Track, 1, &mut ctx);
        assert_eq!(ctx.cfg.track, Track::Koch);
        Settings::adjust(Item::Lang, -1, &mut ctx);
        assert_eq!(ctx.cfg.lang, Lang::En);
        Settings::adjust(Item::ShowPattern, 1, &mut ctx);
        assert!(!ctx.cfg.show_pattern_on_error);

        // Le déblocage manuel ne concerne que le parcours actif.
        for _ in 0..3 {
            Settings::adjust(Item::Unlocked, 1, &mut ctx);
        }
        assert_eq!(ctx.stats.unlocked(Track::Koch), 5);
        assert_eq!(ctx.stats.unlocked(Track::Lessons), 2);
        assert_eq!(ctx.chars(), vec!['K', 'M', 'U', 'R', 'E']);
        for _ in 0..100 {
            Settings::adjust(Item::Unlocked, -1, &mut ctx);
        }
        assert_eq!(ctx.stats.unlocked(Track::Koch), 2);
        for _ in 0..100 {
            Settings::adjust(Item::Unlocked, 1, &mut ctx);
        }
        assert_eq!(ctx.stats.unlocked(Track::Koch), Track::Koch.order().len());
    }

    #[test]
    fn navigation_test_sound_and_exit() {
        let mut ctx = Ctx::test();
        let mut s = Settings::new();
        s.on_enter(&mut ctx);
        s.on_key(k(KeyCode::Up), &mut ctx);
        assert_eq!(s.item(), Item::Unlocked);
        s.on_key(k(KeyCode::Down), &mut ctx);
        assert_eq!(s.item(), Item::UiLang);
        s.on_key(k(KeyCode::Down), &mut ctx);
        assert_eq!(s.item(), Item::Track);

        assert!(ctx.audio.is_idle());
        s.on_key(k(KeyCode::Char(' ')), &mut ctx);
        assert!(!ctx.audio.is_idle(), "le test « VVV » est mis en file");
        // Espace ne modifie aucun réglage.
        assert_eq!(ctx.cfg.track, Track::Lessons);
        assert_eq!(ctx.cfg.ui_lang, Lang::Fr);

        assert!(matches!(s.on_key(k(KeyCode::Esc), &mut ctx), Nav::Back));
        s.on_leave(&mut ctx);
        assert!(ctx.audio.is_idle());
    }

    #[test]
    fn renders_every_item_at_any_size() {
        let mut ctx = Ctx::test();
        let mut s = Settings::new();
        let out = render_to_string(&mut s, &ctx, 80, 24);
        for item in ITEMS {
            assert!(out.contains(item.label()), "{} absent :\n{out}", item.label());
        }
        assert!(out.contains("20 mots/min") && out.contains("650 Hz") && out.contains("2 / 62"), "{out}");
        for i in 0..ITEMS.len() {
            s.sel = i;
            for (w, h) in [(80, 24), (20, 6), (1, 1), (200, 60)] {
                render_to_string(&mut s, &ctx, w, h);
            }
        }
        // L'aide de la vitesse effective explique la différence.
        s.sel = ITEMS.iter().position(|i| *i == Item::EffWpm).unwrap();
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Farnsworth"), "{out}");
        ctx.stats.set_unlocked(ctx.cfg.track, 41);
        render_to_string(&mut s, &ctx, 80, 24);
    }

    #[test]
    fn api_key_is_typed_masked_and_removable() {
        let mut ctx = Ctx::test();
        let mut s = Settings::new();
        s.sel = ITEMS.iter().position(|i| *i == Item::AiKey).unwrap();
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Clé d'API Claude") && out.contains("platform.claude.com"), "{out}");
        assert!(out.contains("saisir") && out.contains("gardée en clair"), "{out}");
        // ← → ne font rien sur du texte ; Entrée ouvre la saisie.
        s.on_key(k(KeyCode::Right), &mut ctx);
        assert!(s.edit.is_none() && ctx.cfg.ai_key.is_empty());
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert_eq!(s.edit.as_deref(), Some(""));
        // Les touches du menu (q, j, espace) sont du texte pendant la saisie.
        let key = "sk-ant-api03-qjhl-ABCDEFGH_1234";
        for c in key.chars().chain([' ', '"']) {
            assert!(matches!(s.on_key(k(KeyCode::Char(c)), &mut ctx), Nav::Stay));
        }
        s.on_key(k(KeyCode::Char('x')), &mut ctx);
        s.on_key(k(KeyCode::Backspace), &mut ctx);
        // Ctrl+lettre n'est pas un caractère de la clé.
        s.on_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL), &mut ctx);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("••••••••••••1234▏  (31)") && !out.contains("ABCDEFGH"), "{out}");
        assert!(out.contains("valider") && out.contains("annuler"), "{out}");
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert!(s.edit.is_none());
        assert_eq!(ctx.cfg.ai_key, key);
        assert_eq!(ctx.cfg.api_key().as_deref(), Some(key));
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("sk-ant-…1234") && !out.contains("ABCDEFGH"), "{out}");
        // Échap abandonne la saisie sans toucher à la clé, ni quitter l'écran.
        s.on_key(k(KeyCode::Enter), &mut ctx);
        s.on_key(k(KeyCode::Char('z')), &mut ctx);
        assert!(matches!(s.on_key(k(KeyCode::Esc), &mut ctx), Nav::Stay));
        assert_eq!(ctx.cfg.ai_key, key);
        // Saisie vide validée : la clé est effacée.
        s.on_key(k(KeyCode::Enter), &mut ctx);
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert!(ctx.cfg.ai_key.is_empty());
        assert!(render_to_string(&mut s, &ctx, 80, 24).contains("correspondant scénarisé"));
        assert_eq!(masked("short"), "•••••");
        assert!(matches!(s.on_key(k(KeyCode::Esc), &mut ctx), Nav::Back));
    }

    #[test]
    fn callsign_is_typed_and_checked() {
        let mut ctx = Ctx::test();
        let mut s = Settings::new();
        s.sel = ITEMS.iter().position(|i| *i == Item::Callsign).unwrap();
        assert!(render_to_string(&mut s, &ctx, 80, 24).contains("tiré au premier contact"));
        s.on_key(k(KeyCode::Enter), &mut ctx);
        for c in "f4 x-yz".chars() {
            s.on_key(k(KeyCode::Char(c)), &mut ctx);
        }
        assert!(render_to_string(&mut s, &ctx, 80, 24).contains("F4XYZ▏"));
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert_eq!(ctx.cfg.callsign, "F4XYZ");
        // La saisie repart de l'indicatif en place ; une forme impossible est refusée.
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert_eq!(s.edit.as_deref(), Some("F4XYZ"));
        for _ in 0..4 {
            s.on_key(k(KeyCode::Backspace), &mut ctx);
        }
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert!(s.edit.is_some() && ctx.cfg.callsign == "F4XYZ");
        assert!(render_to_string(&mut s, &ctx, 80, 24).contains("mêle lettres et chiffres"));
        // Vide : accepté, un indicatif sera tiré au prochain contact.
        s.on_key(k(KeyCode::Backspace), &mut ctx);
        s.on_key(k(KeyCode::Enter), &mut ctx);
        assert!(s.edit.is_none() && ctx.cfg.callsign.is_empty());
    }

    /// Mots présents uniquement dans la version française de l'écran.
    const FRENCH_ONLY: &[&str] = &[
        "Réglages", "Langue", "Parcours", "Vitesse", "Tonalité", "Durée", "Seuil", "Motif", "Caractères",
        "mots/min", "oui", "choisir", "modifier", "Espace", "Échap", "enregistrer",
    ];

    #[test]
    fn interface_language_is_first_and_switches_at_once() {
        let mut ctx = Ctx::test();
        let mut s = Settings::new();
        s.on_enter(&mut ctx);
        assert_eq!(ITEMS[0], Item::UiLang);
        assert_eq!(s.item(), Item::UiLang);
        assert_eq!(ctx.cfg.ui_lang, Lang::Fr);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Réglages") && out.contains("Langue de l'interface"), "{out}");
        assert!(out.contains("Langue des mots") && out.contains("Le changement est immédiat"), "{out}");
        assert!(!out.contains("Interface language") && !out.contains("Settings"), "{out}");

        // → : l'écran entier passe à l'anglais, sans autre action.
        s.on_key(k(KeyCode::Right), &mut ctx);
        assert_eq!(ctx.cfg.ui_lang, Lang::En);
        assert!(crate::i18n::is_en());
        // La langue des listes de mots est un réglage distinct, inchangé.
        assert_eq!(ctx.cfg.lang, Lang::Fr);
        let out = render_to_string(&mut s, &ctx, 80, 24);
        for en in ["Settings", "Interface language", "English", "Word list language", "The change applies at once", "20 wpm", "yes", "save and go back"] {
            assert!(out.contains(en), "{en} absent :\n{out}");
        }
        for fr in FRENCH_ONLY {
            assert!(!out.contains(fr), "{fr} présent :\n{out}");
        }

        // ← : retour au français, tout aussi immédiat.
        s.on_key(k(KeyCode::Left), &mut ctx);
        assert_eq!(ctx.cfg.ui_lang, Lang::Fr);
        assert!(!crate::i18n::is_en());
        let out = render_to_string(&mut s, &ctx, 80, 24);
        assert!(out.contains("Réglages") && out.contains("Langue de l'interface"), "{out}");
        assert!(!out.contains("Interface language"), "{out}");
        crate::i18n::set(Lang::Fr);
    }

    #[test]
    fn renders_in_english() {
        let ctx = Ctx::test();
        crate::i18n::set(Lang::En);
        let mut s = Settings::new();
        for i in 0..ITEMS.len() {
            s.sel = i;
            let out = render_to_string(&mut s, &ctx, 80, 24);
            for item in ITEMS {
                assert!(out.contains(item.label()), "{} absent :\n{out}", item.label());
            }
            for fr in FRENCH_ONLY {
                assert!(!out.contains(fr), "{fr} présent (réglage {i}) :\n{out}");
            }
            // L'aide (dernier paragraphe) n'est pas coupée par le bas de l'écran.
            let help = s.item().help();
            let last = help.split_whitespace().last().unwrap();
            assert!(out.contains(last), "aide tronquée (réglage {i}) :\n{out}");
            for (w, h) in [(20, 6), (1, 1), (200, 60)] {
                render_to_string(&mut s, &ctx, w, h);
            }
        }
        assert!(render_to_string(&mut s, &ctx, 80, 24).contains("Unlocked characters"));
        crate::i18n::set(Lang::Fr);
    }
}
