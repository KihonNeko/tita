//! Installation d'une mise à jour : confirmation, téléchargement, résultat.

use crate::app::{Ctx, Nav, Screen};
use crate::i18n::t;
use crate::tr;
use crate::ui::{self, bold, dim};
use crate::update::{self, Error, Release};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Color;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

type Installer = fn(&Release) -> Result<(), Error>;

enum State {
    Confirm,
    Working(Receiver<Result<(), Error>>),
    Done,
    Failed(Error),
}

pub struct UpdateScreen {
    release: Release,
    state: State,
    install: Installer,
}

impl UpdateScreen {
    pub fn new(release: Release) -> Self {
        UpdateScreen { release, state: State::Confirm, install: update::install }
    }
}

impl Screen for UpdateScreen {
    fn on_key(&mut self, key: KeyEvent, _ctx: &mut Ctx) -> Nav {
        match (&self.state, key.code) {
            (State::Confirm, KeyCode::Enter) => {
                let (tx, rx) = mpsc::channel();
                let (install, release) = (self.install, self.release.clone());
                thread::spawn(move || {
                    let _ = tx.send(install(&release));
                });
                self.state = State::Working(rx);
                Nav::Stay
            }
            // Le téléchargement en cours va à son terme : on ne sort pas au milieu.
            (State::Working(_), _) => Nav::Stay,
            // Installé : l'ancien programme tourne encore, il faut relancer.
            (State::Done, KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q')) => Nav::Quit,
            (State::Confirm | State::Failed(_), KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter) => Nav::Back,
            _ => Nav::Stay,
        }
    }

    fn on_tick(&mut self, ctx: &mut Ctx) -> Nav {
        if let State::Working(rx) = &self.state {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    ctx.updates.available = None;
                    self.state = State::Done;
                }
                Ok(Err(e)) => self.state = State::Failed(e),
                Err(TryRecvError::Disconnected) => self.state = State::Failed(Error::Network),
                Err(TryRecvError::Empty) => {}
            }
        }
        Nav::Stay
    }

    fn draw(&mut self, f: &mut Frame, _ctx: &Ctx) {
        let hints: Vec<(&str, &str)> = match self.state {
            State::Confirm => vec![
                (t("Entrée", "Enter"), t("installer", "install")),
                (t("Échap", "Esc"), t("retour", "back")),
            ],
            State::Working(_) => vec![],
            State::Done => vec![(t("Entrée", "Enter"), t("quitter", "quit"))],
            State::Failed(_) => vec![(t("Entrée", "Enter"), t("retour", "back"))],
        };
        let area = ui::frame(f, t("Mise à jour", "Update"), &hints);
        let v = &self.release.version;
        let mut lines = vec![
            Line::styled(format!("tita {}  →  {v}", update::CURRENT), bold(Color::White)),
            Line::raw(""),
        ];
        match &self.state {
            State::Confirm => {
                lines.push(Line::raw(tr!(
                    "La version {v} est téléchargée depuis GitHub et remplace ce programme.",
                    "Version {v} is downloaded from GitHub and replaces this program."
                )));
                lines.push(Line::raw(t(
                    "Tes réglages et ta progression ne sont pas touchés.",
                    "Your settings and progress are not touched.",
                )));
                lines.push(Line::raw(""));
                lines.push(Line::styled(self.release.url.clone(), dim()));
            }
            State::Working(_) => {
                lines.push(Line::styled(t("Téléchargement…", "Downloading…"), bold(ui::ACCENT)));
            }
            State::Done => {
                lines.push(Line::styled(
                    tr!("tita {v} est installé.", "tita {v} is installed."),
                    bold(ui::OK),
                ));
                lines.push(Line::raw(t(
                    "Relance tita pour l'utiliser.",
                    "Start tita again to use it.",
                )));
            }
            State::Failed(e) => {
                lines.push(Line::styled(e.message(), bold(ui::ERR)));
                lines.push(Line::raw(""));
                lines.push(Line::raw(t(
                    "Rien n'a été modifié. Installation à la main :",
                    "Nothing was changed. To install by hand:",
                )));
                lines.push(Line::styled(update::PAGE, dim()));
            }
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::render_to_string;
    use crossterm::event::KeyModifiers;
    use std::time::{Duration, Instant};

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn screen(install: Installer) -> UpdateScreen {
        let release = Release { version: "9.9.9".into(), url: "https://github.com/x/tita.zip".into() };
        UpdateScreen { release, state: State::Confirm, install }
    }

    /// Laisse le thread d'installation finir.
    fn settle(s: &mut UpdateScreen, ctx: &mut Ctx) {
        let end = Instant::now() + Duration::from_secs(5);
        while matches!(s.state, State::Working(_)) && Instant::now() < end {
            s.on_tick(ctx);
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn installs_then_asks_to_restart() {
        let mut ctx = Ctx::test();
        ctx.updates.available = Some(Release { version: "9.9.9".into(), url: String::new() });
        let mut s = screen(|_| Ok(()));
        let out = render_to_string(&mut s, &ctx, 90, 20);
        assert!(out.contains("→  9.9.9") && out.contains("remplace ce programme"), "{out}");
        assert!(out.contains("https://github.com/x/tita.zip"), "{out}");
        assert!(matches!(s.on_key(k(KeyCode::Enter), &mut ctx), Nav::Stay));
        // Pendant le téléchargement, aucune touche ne fait sortir.
        if matches!(s.state, State::Working(_)) {
            assert!(matches!(s.on_key(k(KeyCode::Esc), &mut ctx), Nav::Stay));
        }
        settle(&mut s, &mut ctx);
        assert!(matches!(s.state, State::Done));
        assert!(ctx.updates.available.is_none(), "le menu ne la propose plus");
        let out = render_to_string(&mut s, &ctx, 90, 20);
        assert!(out.contains("tita 9.9.9 est installé") && out.contains("Relance tita"), "{out}");
        assert!(matches!(s.on_key(k(KeyCode::Enter), &mut ctx), Nav::Quit));
    }

    #[test]
    fn failure_changes_nothing_and_points_to_the_releases() {
        let mut ctx = Ctx::test();
        // Échap à la confirmation : retour sans rien lancer.
        let mut s = screen(|_| panic!("ne doit pas être appelé"));
        assert!(matches!(s.on_key(k(KeyCode::Esc), &mut ctx), Nav::Back));

        let mut s = screen(|_| Err(Error::Replace("/usr/bin/tita (refusé)".into())));
        s.on_key(k(KeyCode::Enter), &mut ctx);
        settle(&mut s, &mut ctx);
        let out = render_to_string(&mut s, &ctx, 90, 20);
        assert!(out.contains("/usr/bin/tita (refusé)") && out.contains(update::PAGE), "{out}");
        assert!(matches!(s.on_key(k(KeyCode::Enter), &mut ctx), Nav::Back));

        crate::i18n::set(crate::config::Lang::En);
        let out = render_to_string(&mut s, &ctx, 90, 20);
        assert!(out.contains("Could not replace the program") && out.contains("Nothing was changed"), "{out}");
        let mut s = screen(|_| Ok(()));
        for (w, h) in [(90, 20), (20, 6), (1, 1)] {
            let out = render_to_string(&mut s, &ctx, w, h);
            assert!(!out.contains("Mise à jour") && !out.contains("Entrée"), "{out}");
        }
        crate::i18n::set(crate::config::Lang::Fr);
    }
}
