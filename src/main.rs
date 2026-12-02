//! tita — apprendre le Morse à l'oreille, dans le terminal.

mod ai;
mod app;
mod audio;
mod config;
mod curriculum;
mod data;
mod i18n;
mod midi;
mod modes;
mod morse;
mod picker;
mod stats;
mod ui;
mod update;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "tita", version, about = "Learn Morse code by ear, in your terminal")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Play some text in Morse, then exit
    Play {
        text: Vec<String>,
        /// Character speed (words per minute)
        #[arg(long)]
        wpm: Option<f32>,
        /// Effective speed (Farnsworth spacing)
        #[arg(long)]
        eff: Option<f32>,
        /// Tone frequency (Hz)
        #[arg(long)]
        freq: Option<f32>,
    },
    /// Print the Morse pattern of some text
    Show { text: Vec<String> },
    /// Install the latest version from GitHub, if there is a newer one
    Update,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = config::Config::load();
    i18n::set(cfg.ui_lang);
    update::cleanup_old();
    match cli.cmd {
        Some(Cmd::Update) => match update::check() {
            Ok(None) => {
                println!("{}", tr!("tita {} est à jour.", "tita {} is up to date.", update::CURRENT));
                Ok(())
            }
            Ok(Some(release)) => {
                let v = &release.version;
                println!("tita {} → {v}", update::CURRENT);
                update::install(&release).map_err(|e| anyhow::anyhow!("{}\n{}", e.message(), update::PAGE))?;
                println!("{}", tr!("tita {v} est installé.", "tita {v} is installed."));
                Ok(())
            }
            Err(e) => anyhow::bail!(e.message()),
        },
        Some(Cmd::Show { text }) => {
            for c in text.join(" ").chars() {
                match morse::pattern(c) {
                    Some(p) => println!("{}  {}", crate::morse::up(c), p),
                    None => println!(),
                }
            }
            Ok(())
        }
        Some(Cmd::Play { text, wpm, eff, freq }) => {
            let wpm = wpm.unwrap_or(cfg.char_wpm);
            let t = morse::Timing::new(wpm, eff.unwrap_or(wpm));
            let audio = audio::Audio::new(&cfg.backend, freq.unwrap_or(cfg.freq), cfg.volume);
            if !audio.available {
                anyhow::bail!(if cfg!(target_os = "linux") {
                    i18n::t(
                        "pas de sortie audio : installe pipewire (pw-cat) ou alsa-utils (aplay)",
                        "no audio output: install pipewire (pw-cat) or alsa-utils (aplay)",
                    )
                } else {
                    i18n::t(
                        "pas de sortie audio : aucun périphérique de sortie utilisable",
                        "no audio output: no usable output device",
                    )
                });
            }
            audio.play(&text.join(" "), t);
            audio.wait_idle();
            Ok(())
        }
        None => {
            let audio = audio::Audio::new(&cfg.backend, cfg.freq, cfg.volume);
            let updates = update::Updates::start(cfg.check_updates);
            let ctx = app::Ctx { cfg, stats: stats::Stats::load(), audio, updates };
            app::run(ctx, Box::new(ui::menu::Menu::new()))
        }
    }
}
