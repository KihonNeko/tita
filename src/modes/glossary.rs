//! Lexique : toutes les abréviations et codes Q, à parcourir, chercher et
//! écouter. Une référence, pas un exercice : rien n'est noté ni verrouillé.

use crate::app::{Ctx, Nav, Screen};
use crate::data::{self, AbbrGroup};
use crate::i18n::t;
use crate::ui::{self, bold, dim};
use crate::{morse, tr};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

const MAX_QUERY: usize = 16;
/// Saut de PageHaut / PageBas.
const PAGE: usize = 10;

fn group_label(g: AbbrGroup) -> &'static str {
    match g {
        AbbrGroup::Procedure => t("Procédure", "Procedure"),
        AbbrGroup::Common => t("Abréviations", "Abbreviations"),
        AbbrGroup::QCode => t("Codes Q", "Q codes"),
    }
}

/// Ce qu'il faut jouer pour faire entendre `code` : les signaux spéciaux sont
/// un seul caractère, pas deux lettres séparées.
fn sound(code: &str) -> String {
    morse::prosign(code).map(String::from).unwrap_or_else(|| code.to_string())
}

/// Motif lisible de `code`, lettres séparées par un espace large.
fn pattern(code: &str) -> String {
    sound(code).chars().map(morse::pretty).collect::<Vec<_>>().join("    ")
}

/// Majuscules, accents compris, pour comparer sans tenir compte de la casse.
fn upper(s: &str) -> String {
    s.chars().map(morse::up).collect()
}

/// Indices (dans `data::abbreviations()`) des entrées qui correspondent à
/// `query`. Sans recherche : toute la table, dans son ordre. Avec : le code
/// exact d'abord, puis les codes qui commencent par la recherche, ceux qui la
/// contiennent, et enfin ceux dont la signification la contient.
fn matches(query: &str) -> Vec<usize> {
    let all = data::abbreviations();
    if query.is_empty() {
        return (0..all.len()).collect();
    }
    let mut hits: Vec<(u8, usize)> = all
        .iter()
        .enumerate()
        .filter_map(|(i, (code, meaning))| {
            let rank = if *code == query {
                0
            } else if code.starts_with(query) {
                1
            } else if code.contains(query) {
                2
            } else if upper(meaning).contains(query) {
                3
            } else {
                return None;
            };
            Some((rank, i))
        })
        .collect();
    hits.sort();
    hits.into_iter().map(|(_, i)| i).collect()
}

/// Ligne de la liste : titre de famille ou entrée (indice dans `matches`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Header(AbbrGroup),
    Entry(usize),
}

pub struct Glossary {
    /// Recherche en cours, en majuscules.
    query: String,
    /// Entrée sélectionnée : position dans `matches(query)`.
    sel: usize,
    /// Première ligne visible de la liste.
    scroll: usize,
}

impl Glossary {
    pub fn new() -> Self {
        Glossary { query: String::new(), sel: 0, scroll: 0 }
    }

    /// Lignes à afficher : les familles ne servent de titres que sans
    /// recherche, quand la table est dans son ordre.
    fn rows(&self, hits: &[usize]) -> Vec<Row> {
        let all = data::abbreviations();
        let mut rows = Vec::new();
        let mut last = None;
        for (pos, &i) in hits.iter().enumerate() {
            let g = data::abbr_group(all[i].0);
            if self.query.is_empty() && last != Some(g) {
                rows.push(Row::Header(g));
                last = Some(g);
            }
            rows.push(Row::Entry(pos));
        }
        rows
    }

    fn selected(&self) -> Option<(&'static str, &'static str)> {
        matches(&self.query).get(self.sel).map(|&i| data::abbreviations()[i])
    }

    fn play(&self, ctx: &Ctx) {
        if let Some((code, _)) = self.selected() {
            ctx.audio.stop();
            ctx.audio.play(&sound(code), ctx.timing());
        }
    }

    fn search(&mut self, query: String) {
        self.query = query;
        self.sel = 0;
        self.scroll = 0;
    }

    /// Fait défiler pour que la sélection reste visible dans `height` lignes ;
    /// en remontant, garde le titre de famille juste au-dessus à l'écran.
    fn follow(&mut self, rows: &[Row], height: usize) {
        let Some(at) = rows.iter().position(|r| *r == Row::Entry(self.sel)) else {
            self.scroll = 0;
            return;
        };
        let top = if at > 0 && matches!(rows[at - 1], Row::Header(_)) { at - 1 } else { at };
        if top < self.scroll {
            self.scroll = top;
        }
        if height > 0 && at >= self.scroll + height {
            self.scroll = at + 1 - height;
        }
        self.scroll = self.scroll.min(rows.len().saturating_sub(height));
    }

    fn detail(&self) -> Vec<Line<'static>> {
        let Some((code, meaning)) = self.selected() else {
            return vec![Line::styled(
                t("Aucun code ne correspond.", "No code matches."),
                bold(ui::WARN),
            )];
        };
        let note = if morse::prosign(code).is_some() {
            t(
                "Signal d'un seul tenant : les lettres se collent, sans silence entre elles.",
                "Sent as one character: the letters run together, with no gap between them.",
            )
        } else if data::abbr_group(code) == AbbrGroup::QCode {
            t(
                "Suivi de « ? », un code Q devient une question (QRS? : dois-je ralentir ?).",
                "Followed by \"?\", a Q code becomes a question (QRS?: shall I slow down?).",
            )
        } else {
            ""
        };
        vec![
            Line::from(vec![
                Span::styled(code.to_string(), bold(Color::White)),
                Span::raw("    "),
                Span::styled(pattern(code), bold(ui::ACCENT)),
            ]),
            Line::raw(meaning.to_string()),
            Line::styled(note, dim()),
        ]
    }
}

impl Screen for Glossary {
    fn on_enter(&mut self, ctx: &mut Ctx) {
        ctx.audio.stop();
    }

    fn on_leave(&mut self, ctx: &mut Ctx) {
        ctx.audio.stop();
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Nav {
        let last = matches(&self.query).len().saturating_sub(1);
        match key.code {
            KeyCode::Up => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down => self.sel = (self.sel + 1).min(last),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(PAGE),
            KeyCode::PageDown => self.sel = (self.sel + PAGE).min(last),
            KeyCode::Home => self.sel = 0,
            KeyCode::End => self.sel = last,
            KeyCode::Enter | KeyCode::Char(' ') => self.play(ctx),
            KeyCode::Backspace => {
                let mut q = self.query.clone();
                q.pop();
                self.search(q);
            }
            KeyCode::Esc => {
                if self.query.is_empty() {
                    return Nav::Back;
                }
                self.search(String::new());
            }
            KeyCode::Char(c)
                if c.is_alphanumeric()
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && self.query.chars().count() < MAX_QUERY =>
            {
                let mut q = self.query.clone();
                q.push(morse::up(c));
                self.search(q);
            }
            _ => {}
        }
        Nav::Stay
    }

    fn on_item(&mut self, index: usize, ctx: &mut Ctx) -> Nav {
        if index < matches(&self.query).len() {
            self.sel = index;
            self.play(ctx);
        }
        Nav::Stay
    }

    fn draw(&mut self, f: &mut Frame, _ctx: &Ctx) {
        let back = if self.query.is_empty() { t("retour", "back") } else { t("effacer", "clear") };
        let area = ui::frame(
            f,
            t("Radio – lexique", "Radio – glossary"),
            &[
                ("↑↓", t("parcourir", "browse")),
                (t("Entrée", "Enter"), t("écouter", "listen")),
                ("A-Z", t("chercher", "search")),
                (t("Échap", "Esc"), back),
            ],
        );
        // Sur mobile : de quoi taper la recherche, lettres et chiffres.
        let chars: Vec<char> = ('A'..='Z').chain('0'..='9').collect();
        let area = ui::keyboard(f, area, ui::Keys { chars: &chars, backspace: true, space: false });
        let [search, list, detail] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(4),
        ])
        .areas(area);

        let hits = matches(&self.query);
        let n = hits.len();
        let head = if self.query.is_empty() {
            Line::from(vec![
                Span::styled(tr!("{n} codes", "{n} codes"), bold(Color::White)),
                Span::styled(
                    if ui::mobile() {
                        t("  ·  tape pour chercher", "  ·  type to search")
                    } else {
                        t(
                            "  ·  tape un code ou un mot pour chercher",
                            "  ·  type a code or a word to search",
                        )
                    },
                    dim(),
                ),
            ])
        } else {
            Line::from(vec![
                Span::styled(t("Recherche : ", "Search: "), dim()),
                Span::styled(format!("{}▏", self.query), bold(ui::ACCENT)),
                Span::styled(tr!("  {n} trouvé(s)", "  {n} found"), dim()),
            ])
        };
        f.render_widget(Paragraph::new(head), search);

        let rows = self.rows(&hits);
        let height = list.height as usize;
        self.follow(&rows, height);
        let all = data::abbreviations();
        let full = f.area();
        let lines: Vec<Line> = rows
            .iter()
            .skip(self.scroll)
            .take(height)
            .enumerate()
            .map(|(i, row)| match *row {
                Row::Header(g) => Line::styled(format!("── {} ──", group_label(g)), dim()),
                Row::Entry(pos) => {
                    // Toucher une ligne la choisit et la fait entendre.
                    ui::touch::item(Rect { x: full.x, y: list.y + i as u16, width: full.width, height: 1 }, pos);
                    let (code, meaning) = all[hits[pos]];
                    if pos == self.sel {
                        Line::from(vec![
                            Span::styled(format!(" ▶ {code:<6} "), bold(ui::ACCENT)),
                            Span::styled(meaning, bold(Color::White)),
                        ])
                    } else {
                        Line::from(vec![
                            Span::styled(format!("   {code:<6} "), bold(Color::White)),
                            Span::raw(meaning),
                        ])
                    }
                }
            })
            .collect();
        f.render_widget(Paragraph::new(lines), list);

        f.render_widget(
            Paragraph::new(self.detail())
                .block(Block::default().borders(Borders::TOP).border_style(dim())),
            detail,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::render_to_string;
    use crate::config::Lang;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(g: &mut Glossary, ctx: &mut Ctx, text: &str) {
        for c in text.chars() {
            g.on_key(key(KeyCode::Char(c)), ctx);
        }
    }

    #[test]
    fn lists_every_code_under_its_family() {
        let mut ctx = Ctx::test();
        let mut g = Glossary::new();
        g.on_enter(&mut ctx);
        let total = data::abbreviations().len();
        let s = render_to_string(&mut g, &ctx, 90, 30);
        assert!(s.contains("Radio – lexique") && s.contains(&format!("{total} codes")), "{s}");
        assert!(s.contains("── Procédure ──") && s.contains("▶ CQ"), "{s}");
        assert!(s.contains("appel général à toutes les stations"), "{s}");
        // Tout en bas : les codes Q, avec leur titre.
        g.on_key(key(KeyCode::End), &mut ctx);
        assert_eq!(g.sel, total - 1);
        let s = render_to_string(&mut g, &ctx, 90, 30);
        assert!(s.contains("▶ QSK") && s.contains("devient une question"), "{s}");
        g.on_key(key(KeyCode::Down), &mut ctx);
        assert_eq!(g.sel, total - 1);
        // Chaque famille a son titre quelque part dans la liste.
        let rows = g.rows(&matches(""));
        assert_eq!(rows.iter().filter(|r| matches!(r, Row::Header(_))).count(), 3);
        assert_eq!(rows.len(), total + 3);
    }

    #[test]
    fn selection_stays_visible_while_scrolling() {
        let mut ctx = Ctx::test();
        let mut g = Glossary::new();
        let all = data::abbreviations();
        for (code, _) in all {
            let s = render_to_string(&mut g, &ctx, 90, 16);
            assert!(s.contains(&format!("▶ {code:<6} ")), "{code}\n{s}");
            g.on_key(key(KeyCode::Down), &mut ctx);
        }
        // En remontant, le titre de la première famille revient à l'écran.
        g.on_key(key(KeyCode::Home), &mut ctx);
        let s = render_to_string(&mut g, &ctx, 90, 16);
        assert!(s.contains("── Procédure ──") && s.contains("▶ CQ"), "{s}");
        g.on_key(key(KeyCode::PageDown), &mut ctx);
        assert_eq!(g.sel, PAGE);
        g.on_key(key(KeyCode::PageUp), &mut ctx);
        assert_eq!(g.sel, 0);
        // Terminal minuscule : pas de panique.
        render_to_string(&mut g, &ctx, 20, 5);
    }

    #[test]
    fn search_ranks_codes_before_meanings() {
        let mut ctx = Ctx::test();
        let mut g = Glossary::new();
        type_text(&mut g, &mut ctx, "qr");
        assert_eq!(g.query, "QR");
        let hits = matches(&g.query);
        assert!(hits.len() >= 10);
        assert!(hits.iter().all(|&i| data::abbreviations()[i].0.starts_with("QR")));
        let s = render_to_string(&mut g, &ctx, 90, 30);
        assert!(s.contains("Recherche : QR") && !s.contains("── Codes Q ──"), "{s}");
        // Le code exact passe devant ceux qui ne font que le contenir.
        g.on_key(key(KeyCode::Esc), &mut ctx);
        assert!(g.query.is_empty());
        type_text(&mut g, &mut ctx, "k");
        assert_eq!(g.selected().unwrap().0, "K");
        assert_eq!(data::abbreviations()[matches("K")[1]].0, "KN");
        // Recherche par le sens, accents compris.
        g.search(String::new());
        type_text(&mut g, &mut ctx, "météo");
        assert_eq!(g.selected().unwrap().0, "WX");
        g.on_key(key(KeyCode::Backspace), &mut ctx);
        assert_eq!(g.query, "MÉTÉ");
        // Rien trouvé : message, et les touches ne font rien de grave.
        g.search(String::new());
        type_text(&mut g, &mut ctx, "zzzz");
        assert!(g.selected().is_none());
        assert!(render_to_string(&mut g, &ctx, 90, 30).contains("Aucun code ne correspond."));
        for code in [KeyCode::Down, KeyCode::End, KeyCode::PageDown, KeyCode::Enter] {
            assert!(matches!(g.on_key(key(code), &mut ctx), Nav::Stay));
        }
        // Échap efface d'abord la recherche, puis quitte.
        assert!(matches!(g.on_key(key(KeyCode::Esc), &mut ctx), Nav::Stay));
        assert!(matches!(g.on_key(key(KeyCode::Esc), &mut ctx), Nav::Back));
    }

    #[test]
    fn special_signals_sound_as_one_character() {
        assert_eq!(sound("SK"), ">");
        assert_eq!(sound("QRS"), "QRS");
        assert_eq!(pattern("AR"), "· − · − ·");
        assert_eq!(pattern("TU"), "−    · · −");
        let mut ctx = Ctx::test();
        let mut g = Glossary::new();
        type_text(&mut g, &mut ctx, "sk");
        let s = render_to_string(&mut g, &ctx, 100, 24);
        assert!(s.contains("· · · − · −") && s.contains("d'un seul tenant"), "{s}");
        // Écouter ne change ni la sélection ni l'écran.
        assert!(matches!(g.on_key(key(KeyCode::Enter), &mut ctx), Nav::Stay));
        assert!(matches!(g.on_key(key(KeyCode::Char(' ')), &mut ctx), Nav::Stay));
        assert_eq!(g.selected().unwrap().0, "SK");
        // Chaque code du lexique est jouable.
        for (code, _) in data::abbreviations() {
            assert!(sound(code).chars().all(|c| morse::pattern(c).is_some()), "{code}");
        }
    }

    #[test]
    fn follows_the_interface_language() {
        let ctx = Ctx::test();
        let mut g = Glossary::new();
        crate::i18n::set(Lang::En);
        let s = render_to_string(&mut g, &ctx, 90, 30);
        crate::i18n::set(Lang::Fr);
        assert!(s.contains("Radio – glossary") && s.contains("── Procedure ──"), "{s}");
        assert!(s.contains("general call to all stations"), "{s}");
    }
}
