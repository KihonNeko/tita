//! Contact en direct : un échange complet où l'utilisateur manipule sa moitié
//! et où un correspondant lui répond en Morse.
//!
//! Le correspondant est une IA (API Claude, voir `crate::ai`) si une clé est
//! réglée, sinon un scénario fixe qui suit le déroulement classique. Dans les
//! deux cas il ne « voit » que du texte : ce que le décodeur a tiré de la
//! manipulation, erreurs comprises. Ses réponses sont nettoyées ici avant
//! d'être jouées : ce qui part en Morse ne dépend pas de la bonne volonté
//! du modèle.

use crate::ai::{self, Job, Request, Turn};
use crate::app::{Ctx, Nav, Screen};
use crate::data::{self, Station};
use crate::i18n::t;
use crate::modes::keying::{pads, Keying};
use crate::modes::send::Decoded;
use crate::morse::{self, Timing};
use crate::stats::{self, Session};
use crate::ui::{self, bold, dim};
use crate::tr;
use crossterm::event::{KeyCode, KeyEvent};
use rand::Rng;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use std::time::{Duration, Instant};

/// Silence après un K, KN ou SK final avant de passer la main d'office.
const OVER_PAUSE: Duration = Duration::from_millis(2000);
/// Délai minimal avant la réponse : personne ne répond dans la milliseconde.
const THINK_MIN: Duration = Duration::from_millis(900);
/// Silence avant le premier son du correspondant.
const LEAD_IN: Duration = Duration::from_millis(350);
/// Longueur maximale d'une transmission (la sienne, la nôtre).
const REPLY_MAX: usize = 240;
const HEARD_MAX: usize = 400;
/// QRS / QRQ : variation de la vitesse effective du correspondant.
const SPEED_STEP: f32 = 2.0;
const SPEED_MIN: f32 = 4.0;
const REPORTS: &[&str] = &["599", "589", "579", "569", "559"];

// ─────────────────────────────── Texte (pur) ───────────────────────────────

/// Ce qu'un caractère décodé donne en clair : les signaux spéciaux par leur
/// nom, un motif inconnu par « ? ».
fn spoken(ch: Option<char>) -> String {
    match ch {
        Some('+') => " AR ".into(),
        Some('(') => " KN ".into(),
        Some('>') => " SK ".into(),
        Some('&') => " AS ".into(),
        Some('<') => " KA ".into(),
        Some('#') => " HH ".into(),
        Some('*') => " SOS ".into(),
        Some(c) => c.to_string(),
        None => "?".into(),
    }
}

/// Ajoute `piece` à `text` sans espace en tête ni espaces doublés.
fn push_clean(text: &mut String, piece: &str) {
    for c in piece.chars() {
        if c == ' ' && (text.is_empty() || text.ends_with(' ')) {
            continue;
        }
        text.push(c);
    }
}

/// Réduit une réponse du correspondant à ce qui se manipule : majuscules,
/// chiffres, `/ ? =`, espaces simples, longueur bornée à un mot entier.
pub fn sanitize(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars().map(morse::up) {
        let c = match c {
            'A'..='Z' | '0'..='9' | '/' | '?' | '=' => c,
            'À' | 'Â' | 'Ä' => 'A',
            'É' | 'È' | 'Ê' | 'Ë' => 'E',
            'Î' | 'Ï' => 'I',
            'Ô' | 'Ö' => 'O',
            'Ù' | 'Û' | 'Ü' => 'U',
            'Ç' => 'C',
            _ => ' ',
        };
        push_clean(&mut out, &c.to_string());
    }
    let mut out = out.trim_end().to_string();
    if out.len() > REPLY_MAX {
        let cut = out[..REPLY_MAX].rfind(' ').unwrap_or(REPLY_MAX);
        out.truncate(cut);
    }
    out
}

/// Texte à jouer : les signaux spéciaux écrits en lettres (AR, SK, KN...)
/// redeviennent un seul caractère, manipulé d'un seul tenant.
fn playable(text: &str) -> String {
    text.split_whitespace()
        .map(|w| morse::prosign(w).map(String::from).unwrap_or_else(|| w.to_string()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn has_word(text: &str, words: &[&str]) -> bool {
    text.split_whitespace().any(|w| words.contains(&w))
}

/// La transmission se termine-t-elle par un signal de fin (K, KN, SK...) ?
fn ends_over(text: &str) -> bool {
    text.split_whitespace().last().is_some_and(|w| ["K", "KN", "SK", "BK", "AR"].contains(&w))
}

/// Demande de répétition : AGN, RPT, QRS, ou un « ? » seul.
fn asks_again(text: &str) -> bool {
    has_word(text, &["AGN", "RPT", "QRS", "?", "QRZ?", "AGN?"])
}

/// Un mot a-t-il la forme d'un indicatif (F4ABC, DL1XY/P) ?
pub fn is_call(word: &str) -> bool {
    let body = word.split('/').next().unwrap_or("");
    (3..=7).contains(&body.len())
        && word.len() <= 10
        && word.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '/')
        && body.chars().any(|c| c.is_ascii_digit())
        && body.chars().any(|c| c.is_ascii_uppercase())
        // 5NN, 599 : un report, pas un indicatif.
        && !body.chars().all(|c| c.is_ascii_digit() || c == 'N')
}

/// Indicatif de l'autre station dans `text` : le mot qui suit DE, sinon le
/// premier mot en forme d'indicatif qui n'est pas `mine`.
fn find_call(text: &str, mine: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let ok = |w: &&str| is_call(w) && *w != mine;
    let after_de = words.windows(2).filter(|p| p[0] == "DE").map(|p| p[1]).find(|w| ok(w));
    after_de.or_else(|| words.iter().copied().find(|w| ok(w))).map(str::to_string)
}

/// Le mot qui suit `key` (NAME PIERRE -> PIERRE), s'il ressemble à un mot.
fn word_after(text: &str, key: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    words
        .windows(2)
        .find(|p| p[0] == key && p[1].len() >= 2 && p[1].chars().all(|c| c.is_ascii_uppercase()))
        .map(|p| p[1].to_string())
}

/// Coupe `text` en lignes d'au plus `width` caractères, aux espaces.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().unwrap();
        let len = line.chars().count();
        if len > 0 && len + 1 + word.chars().count() > width {
            lines.push(word.to_string());
        } else {
            if len > 0 {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    lines
}

// ───────────────────────────── Correspondants ─────────────────────────────

/// Une transmission du journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Vrai : émise par l'utilisateur. Faux : par le correspondant.
    pub mine: bool,
    pub text: String,
}

/// Celui qui répond. Les réponses arrivent par `poll`, jamais tout de suite :
/// l'IA passe par le réseau.
pub trait Partner {
    fn station(&self) -> &Station;
    /// Vrai pour l'IA, faux pour le scénario.
    fn ai(&self) -> bool;
    /// Il lance appel : renvoie son CQ.
    fn open(&mut self) -> String;
    /// Il vient d'entendre `heard` ; sa réponse viendra par `poll`.
    fn hear(&mut self, heard: &str);
    /// Redemande la dernière réponse, après une erreur.
    fn retry(&mut self);
    /// Réponse, bilan ou erreur, quand il y en a.
    fn poll(&mut self) -> Option<Result<String, ai::Error>>;
    /// Demande un bilan du contact. Faux : ce correspondant n'en fait pas.
    fn debrief(&mut self, log: &[Entry], my_call: &str) -> bool;
}

fn cq(call: &str) -> String {
    format!("CQ CQ CQ DE {call} {call} K")
}

/// Où en est le scénario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Rien d'émis : c'est peut-être l'utilisateur qui lance appel.
    Start,
    /// A lancé appel, attend une réponse.
    Called,
    /// A répondu à l'appel de l'utilisateur, attend son report.
    Answered,
    /// A donné son report, attend le report ou les adieux.
    Reported,
    /// A dit au revoir.
    Done,
}

/// Correspondant sans réseau : le déroulement classique, pas à pas.
pub struct Script {
    me: Station,
    rst: &'static str,
    step: Step,
    /// Indicatif de l'utilisateur, une fois copié.
    them: Option<String>,
    last: String,
    reply: Option<String>,
}

impl Script {
    pub fn new(rng: &mut impl Rng) -> Self {
        Script {
            me: data::station(rng),
            rst: one(rng, REPORTS),
            step: Step::Start,
            them: None,
            last: String::new(),
            reply: None,
        }
    }

    fn report(&self, them: &str, opening: &str) -> String {
        let (me, rst, name, qth) = (&self.me.call, self.rst, self.me.name, self.me.qth);
        format!(
            "{them} DE {me} = {opening} = UR RST {rst} {rst} = NAME {name} {name} = QTH {qth} {qth} = HW? {them} DE {me} KN"
        )
    }

    fn answer(&mut self, heard: &str) -> String {
        let me = self.me.call.clone();
        if self.step != Step::Start && self.step != Step::Done && asks_again(heard) {
            return self.last.clone();
        }
        if let Some(call) = find_call(heard, &me) {
            self.them = Some(call);
        }
        let Some(them) = self.them.clone() else {
            // Pas d'indicatif lisible : on ne devine pas, on redemande.
            return format!("QRZ? DE {me} K");
        };
        match self.step {
            Step::Start => {
                self.step = Step::Answered;
                format!("{them} DE {me} {me} K")
            }
            Step::Called => {
                self.step = Step::Reported;
                self.report(&them, "GM OM TNX FER CALL")
            }
            Step::Answered => {
                self.step = Step::Reported;
                self.report(&them, "R TNX FER RPRT")
            }
            Step::Reported => {
                self.step = Step::Done;
                let name = word_after(heard, "NAME").or_else(|| word_after(heard, "OP")).unwrap_or_else(|| "OM".into());
                format!("{them} DE {me} = R FB {name} TNX FER QSO = 73 ES CUL = {them} DE {me} SK")
            }
            Step::Done => "TU 73 E E".into(),
        }
    }
}

impl Partner for Script {
    fn station(&self) -> &Station {
        &self.me
    }

    fn ai(&self) -> bool {
        false
    }

    fn open(&mut self) -> String {
        self.step = Step::Called;
        self.last = sanitize(&cq(&self.me.call));
        self.last.clone()
    }

    fn hear(&mut self, heard: &str) {
        // Même filtre que pour l'IA : rien d'injouable ne sort d'ici.
        let reply = sanitize(&self.answer(heard));
        self.last = reply.clone();
        self.reply = Some(reply);
    }

    fn retry(&mut self) {
        self.reply = Some(self.last.clone());
    }

    fn poll(&mut self) -> Option<Result<String, ai::Error>> {
        self.reply.take().map(Ok)
    }

    fn debrief(&mut self, _log: &[Entry], _my_call: &str) -> bool {
        false
    }
}

const RIGS: &[&str] = &["IC 7300", "FT 891", "K3", "QCX", "TS 590", "FT 817"];
const ANTENNAS: &[&str] = &["DIPOLE", "VERTICAL", "END FED WIRE", "LOOP", "3 EL YAGI"];
const POWERS: &[&str] = &["5", "10", "50", "100"];
const WEATHER: &[&str] = &["SUNNY 22C", "RAIN 12C", "CLOUDY 15C", "SNOW 0C", "WINDY 9C", "FOG 6C"];

fn one(rng: &mut impl Rng, list: &[&'static str]) -> &'static str {
    list[rng.random_range(0..list.len())]
}

/// Consigne donnée au modèle : son personnage et les règles du trafic.
fn persona(me: &Station, rst: &str, rng: &mut impl Rng) -> String {
    let (call, name, qth) = (&me.call, me.name, me.qth);
    let (rig, ant, pwr, wx) = (one(rng, RIGS), one(rng, ANTENNAS), one(rng, POWERS), one(rng, WEATHER));
    format!(
        "You are a licensed amateur radio operator in a Morse code (CW) contact. The other station is a \
beginner practising with a key. You only \"hear\" what a decoder made of their keying, so expect errors.

Your station: callsign {call}, operator name {name}, QTH {qth}. Rig {rig}, {pwr} watts, antenna {ant}. \
Weather {wx}. Their signal report from you is RST {rst}.

Reply with exactly what you key and nothing else:
- Uppercase letters, digits and spaces, plus only these signs: / ? =
- Use = as the separator between topics.
- Use standard CW abbreviations and Q codes. Write prosigns as letters: AR KN SK BK AS.
- One over at a time, 25 words at most. Send key facts (their report, your name, your QTH) twice.
- Start and end a full over with their callsign DE {call}, and finish with K or KN (SK when closing).

How to run the contact:
- If they call CQ, answer with: their callsign DE {call} {call} K
- Follow the usual order: call, then RST, name and QTH, optionally a short chat (rig, antenna, weather), \
then 73 and SK. Answer what they ask. Be brief and friendly, like a patient old-timer.
- A \"?\" inside their text is a character the decoder could not read. If you cannot make out their \
callsign or a key fact, do not guess. Ask, for example: QRZ? DE {call} K, or UR CALL? AGN K, or NAME? AGN KN
- HH means they made a keying error and are correcting it: ignore the word before it.
- If they send AGN, RPT or a lone ?, repeat your last over. If they send QRS, send R QRS and repeat \
your last over.
- Never coach or correct them on the air, never explain, never break character.
- When they say goodbye (73 or SK), close with a short final over ending in SK. If they transmit again \
after your SK, answer only: E E"
    )
}

/// Consigne du bilan, écrit dans la langue de l'interface.
fn coach(my_call: &str) -> String {
    let language = t(
        "French, addressing the learner as \"tu\"",
        "English, addressing the learner as \"you\"",
    );
    format!(
        "You are a patient Morse code (CW) instructor. A beginner, practice callsign {my_call}, just had a \
contact with a simulated station. In the log, THEM lines are what the simulated station sent. LEARNER lines \
are what a decoder made of the learner's own keying: \"?\" is an unreadable character, and odd letters \
usually come from a timing slip (a missing gap merges two letters, a long dot becomes a dash).

Write a short debrief in {language}. Plain text only, no markdown, no headings. At most 6 lines, each \
starting with \"- \" and under 100 characters. Cover, in this order and only where relevant: what went \
well; procedure slips (missing callsigns or DE, no K, KN or SK at the end of an over, missing RST, name \
or QTH, a question left unanswered); words that look like keying slips, quoting what was decoded and what \
was probably meant; one concrete thing to practise next. Be specific and encouraging. Do not invent problems."
    )
}

/// Correspondant joué par le modèle.
pub struct AiPartner {
    key: String,
    me: Station,
    system: String,
    turns: Vec<Turn>,
    job: Option<Job>,
    /// La demande en cours est le bilan, pas une réplique.
    debriefing: bool,
}

impl AiPartner {
    pub fn new(key: String, rng: &mut impl Rng) -> Self {
        let me = data::station(rng);
        let rst = one(rng, REPORTS);
        let system = persona(&me, rst, rng);
        AiPartner { key, me, system, turns: Vec::new(), job: None, debriefing: false }
    }

    fn ask(&mut self) {
        self.debriefing = false;
        self.job = Some(Job::start(
            self.key.clone(),
            Request { system: self.system.clone(), turns: self.turns.clone(), max_tokens: 400, thinking: false },
        ));
    }
}

impl Partner for AiPartner {
    fn station(&self) -> &Station {
        &self.me
    }

    fn ai(&self) -> bool {
        true
    }

    fn open(&mut self) -> String {
        // Le CQ est fixe : inutile de le demander au réseau. Le modèle le
        // retrouve dans l'historique comme sa propre transmission.
        let text = cq(&self.me.call);
        self.turns.push(Turn { user: true, text: "(The band is quiet. Call CQ.)".into() });
        self.turns.push(Turn { user: false, text: text.clone() });
        text
    }

    fn hear(&mut self, heard: &str) {
        self.turns.push(Turn { user: true, text: heard.to_string() });
        self.ask();
    }

    fn retry(&mut self) {
        self.ask();
    }

    fn poll(&mut self) -> Option<Result<String, ai::Error>> {
        let result = self.job.as_ref()?.poll()?;
        self.job = None;
        if self.debriefing {
            return Some(result);
        }
        Some(result.and_then(|raw| {
            let text = sanitize(&raw);
            if text.is_empty() {
                return Err(ai::Error::Api("—".into()));
            }
            self.turns.push(Turn { user: false, text: text.clone() });
            Ok(text)
        }))
    }

    fn debrief(&mut self, log: &[Entry], my_call: &str) -> bool {
        let transcript: String = log
            .iter()
            .map(|e| format!("{}: {}\n", if e.mine { "LEARNER" } else { "THEM" }, e.text))
            .collect();
        self.debriefing = true;
        self.job = Some(Job::start(
            self.key.clone(),
            Request {
                system: coach(my_call),
                turns: vec![Turn { user: true, text: transcript }],
                max_tokens: 1500,
                thinking: true,
            },
        ));
        true
    }
}

// ───────────────────────────────── Écran ─────────────────────────────────

enum Phase {
    /// À l'utilisateur de manipuler.
    Yours,
    /// Transmission passée au correspondant ; `reply` : sa réponse, si elle
    /// est déjà là (on la retient le temps d'une pause naturelle).
    Wait { since: Instant, reply: Option<Result<String, ai::Error>> },
    /// Le correspondant émet, jusqu'à `until`.
    Theirs { until: Instant },
    /// La réponse n'est pas arrivée.
    Failed(ai::Error),
    Debrief(Feedback),
}

/// Bilan rédigé par le correspondant IA.
enum Feedback {
    /// Ce correspondant n'en fait pas, ou rien n'a été émis.
    None,
    Pending,
    Ready(Vec<String>),
    Failed(ai::Error),
}

pub struct Live {
    keys: Keying,
    partner: Box<dyn Partner>,
    my_call: String,
    phase: Phase,
    log: Vec<Entry>,
    /// Transmission en cours de manipulation, déjà décodée.
    heard: String,
    /// Dernier signe de vie du manipulateur pendant cette transmission.
    last_input: Option<Instant>,
    /// Afficher ce que le correspondant a émis, et l'aide-mémoire.
    reveal: bool,
    /// Vitesse effective du correspondant (QRS et QRQ la changent).
    eff: f32,
    /// L'utilisateur a dit au revoir (73 ou SK).
    me_closed: bool,
    /// Le correspondant a émis SK : encore une transmission, puis c'est fini.
    last_round: bool,
    started: Option<Instant>,
    /// Caractères manipulés / lisibles, pour les statistiques.
    keyed: u32,
    readable: u32,
}

/// Indicatif d'entraînement tiré au hasard, dans le style du pays de la langue.
fn practice_call(rng: &mut impl Rng) -> String {
    if crate::i18n::is_en() {
        return data::callsign(rng);
    }
    let letters: String = (0..3).map(|_| rng.random_range(b'A'..=b'Z') as char).collect();
    format!("F4{letters}")
}

impl Live {
    /// Correspondant IA si une clé est réglée, scénario sinon. Le premier
    /// lancement tire un indicatif d'entraînement et le garde : on apprend à
    /// manipuler le sien.
    pub fn new(ctx: &mut Ctx) -> Self {
        let mut rng = rand::rng();
        if !is_call(&ctx.cfg.callsign) {
            ctx.cfg.callsign = practice_call(&mut rng);
            let _ = ctx.cfg.save();
        }
        // Sur mobile, pas encore de correspondant IA : ni saisie de la clé,
        // ni `curl` pour joindre l'API.
        let partner: Box<dyn Partner> = match ctx.cfg.api_key().filter(|_| !ui::mobile()) {
            Some(key) => Box::new(AiPartner::new(key, &mut rng)),
            None => Box::new(Script::new(&mut rng)),
        };
        Live::with(partner, ctx.cfg.callsign.clone())
    }

    pub fn with(partner: Box<dyn Partner>, my_call: String) -> Self {
        Live {
            keys: Keying::new(),
            partner,
            my_call,
            phase: Phase::Yours,
            log: Vec::new(),
            heard: String::new(),
            last_input: None,
            reveal: false,
            eff: SPEED_MIN,
            me_closed: false,
            last_round: false,
            started: None,
            keyed: 0,
            readable: 0,
        }
    }

    /// Oublie la transmission en cours et coupe le son.
    fn clear_input(&mut self, ctx: &Ctx) {
        self.keys.silence(ctx);
        self.keys.dec.reset();
        self.heard.clear();
        self.last_input = None;
    }

    fn timing(&self, ctx: &Ctx) -> Timing {
        Timing::new(ctx.cfg.char_wpm, self.eff)
    }

    /// Le correspondant émet `text`.
    fn transmit(&mut self, text: String, ctx: &Ctx, now: Instant) {
        self.clear_input(ctx);
        ctx.audio.silence(LEAD_IN);
        let span = ctx.audio.play(&playable(&text), self.timing(ctx));
        self.log.push(Entry { mine: false, text });
        self.started.get_or_insert(now);
        self.phase = Phase::Theirs { until: span.end.max(now) };
    }

    /// Passe la main : la transmission en cours part chez le correspondant.
    fn over(&mut self, ctx: &Ctx, now: Instant) {
        let text = self.heard.trim().to_string();
        if text.is_empty() {
            return;
        }
        if has_word(&text, &["QRS"]) {
            self.eff = (self.eff - SPEED_STEP).max(SPEED_MIN);
        } else if has_word(&text, &["QRQ"]) {
            self.eff = (self.eff + SPEED_STEP).min(ctx.cfg.char_wpm);
        }
        self.me_closed |= has_word(&text, &["73", "SK"]);
        self.partner.hear(&text);
        self.log.push(Entry { mine: true, text });
        self.clear_input(ctx);
        self.phase = Phase::Wait { since: now, reply: None };
    }

    /// Sa transmission est finie : à nous, ou fin du contact.
    fn after_theirs(&mut self, ctx: &mut Ctx, now: Instant) {
        let text = self.log.last().map(|e| e.text.clone()).unwrap_or_default();
        let closing = has_word(&text, &["SK"]);
        let dit_dit = text.split_whitespace().all(|w| ["E", "EE", "TU", "73", "GL"].contains(&w));
        if self.last_round || dit_dit || (closing && self.me_closed) {
            self.finish(ctx, now);
            return;
        }
        self.last_round = closing;
        self.clear_input(ctx);
        self.phase = Phase::Yours;
    }

    /// Fin du contact : statistiques, puis bilan.
    fn finish(&mut self, ctx: &mut Ctx, now: Instant) {
        self.clear_input(ctx);
        self.reveal = true;
        let sent = self.log.iter().any(|e| e.mine);
        if self.keyed > 0 {
            let timing = self.timing(ctx);
            ctx.stats.sessions.push(Session {
                date: stats::today(),
                mode: t("Radio – contact en direct", "Radio – live contact").into(),
                secs: self.started.map(|s| now.saturating_duration_since(s).as_secs() as u32).unwrap_or(0),
                total: self.keyed,
                correct: self.readable,
                char_wpm: timing.char_wpm,
                eff_wpm: timing.eff_wpm,
            });
            let _ = ctx.stats.save();
        }
        let feedback = if sent && self.partner.debrief(&self.log, &self.my_call) {
            Feedback::Pending
        } else {
            Feedback::None
        };
        self.phase = Phase::Debrief(feedback);
    }

    fn decoded(&mut self, d: Decoded, now: Instant) {
        match d {
            Decoded::Char { ch, .. } => {
                self.keyed += 1;
                self.readable += u32::from(ch.is_some());
                push_clean(&mut self.heard, &spoken(ch));
            }
            Decoded::Space => push_clean(&mut self.heard, " "),
        }
        let n = self.heard.chars().count();
        if n > HEARD_MAX {
            self.heard = self.heard.chars().skip(n - HEARD_MAX).collect();
        }
        self.last_input = Some(now);
    }

    fn key(&mut self, key: KeyEvent, ctx: &mut Ctx, now: Instant) -> Nav {
        if key.code == KeyCode::Tab && !matches!(self.phase, Phase::Debrief(_)) {
            self.reveal = !self.reveal;
            return Nav::Stay;
        }
        match self.phase {
            Phase::Yours => {
                if self.keys.key(key, ctx, now) {
                    self.started.get_or_insert(now);
                    self.last_input = Some(now);
                    return Nav::Stay;
                }
                match key.code {
                    KeyCode::Enter if self.heard.trim().is_empty() && self.log.is_empty() => {
                        let text = self.partner.open();
                        self.transmit(text, ctx, now);
                    }
                    // Dernier tour : rien à ajouter, le contact s'arrête là.
                    KeyCode::Enter if self.heard.trim().is_empty() && self.last_round => self.finish(ctx, now),
                    KeyCode::Enter => self.over(ctx, now),
                    KeyCode::Backspace | KeyCode::Delete => self.clear_input(ctx),
                    KeyCode::Esc if self.log.is_empty() => return Nav::Back,
                    KeyCode::Esc => self.finish(ctx, now),
                    _ => {}
                }
            }
            Phase::Wait { .. } => {
                if key.code == KeyCode::Esc {
                    self.finish(ctx, now);
                }
            }
            Phase::Theirs { .. } => match key.code {
                // Entrée coupe sa transmission : utile pour qui l'a déjà lue.
                KeyCode::Enter => self.after_theirs(ctx, now),
                KeyCode::Esc => self.finish(ctx, now),
                _ => {}
            },
            Phase::Failed(_) => match key.code {
                KeyCode::Enter => {
                    self.partner.retry();
                    self.phase = Phase::Wait { since: now, reply: None };
                }
                KeyCode::Esc => self.finish(ctx, now),
                _ => {}
            },
            Phase::Debrief(_) => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                    return Nav::Back;
                }
            }
        }
        Nav::Stay
    }

    fn tick(&mut self, ctx: &mut Ctx, now: Instant) -> Nav {
        self.keys.tick(ctx, now);
        if !matches!(self.phase, Phase::Yours) {
            // Hors de notre tour, ce qui est manipulé (adaptateur) est perdu.
            self.keys.dec.reset();
        }
        match &mut self.phase {
            Phase::Yours => {
                while let Some(d) = self.keys.dec.poll(now) {
                    self.decoded(d, now);
                }
                let busy = self.keys.dec.down_since().is_some() || !self.keys.dec.pattern().is_empty();
                if busy {
                    self.last_input = Some(now);
                } else if ends_over(&self.heard)
                    && self.last_input.is_some_and(|at| now.saturating_duration_since(at) >= OVER_PAUSE)
                {
                    self.over(ctx, now);
                }
            }
            Phase::Wait { since, reply } => {
                if reply.is_none() {
                    *reply = self.partner.poll();
                }
                if reply.is_some() && now.saturating_duration_since(*since) >= THINK_MIN {
                    match reply.take().unwrap() {
                        Ok(text) => self.transmit(text, ctx, now),
                        Err(e) => self.phase = Phase::Failed(e),
                    }
                }
            }
            Phase::Theirs { until } => {
                if now >= *until {
                    self.after_theirs(ctx, now);
                }
            }
            Phase::Debrief(feedback) => {
                if matches!(feedback, Feedback::Pending) {
                    match self.partner.poll() {
                        Some(Ok(text)) => *feedback = Feedback::Ready(tidy(&text)),
                        Some(Err(e)) => *feedback = Feedback::Failed(e),
                        None => {}
                    }
                }
            }
            Phase::Failed(_) => {}
        }
        Nav::Stay
    }

    /// Lignes du journal, coupées à `width`. Ce que le correspondant a émis
    /// reste masqué tant que l'aide n'est pas affichée : on copie à l'oreille.
    fn log_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mut push = |mine: bool, text: &str, cursor: bool| {
            let (mark, style) = if mine { ("▶ ", bold(Color::White)) } else { ("◀ ", bold(ui::ACCENT)) };
            let parts = wrap(text, width.saturating_sub(3));
            let last = parts.len() - 1;
            for (i, mut part) in parts.into_iter().enumerate() {
                if cursor && i == last {
                    part.push('▏');
                }
                let lead = if i == 0 { mark } else { "  " };
                lines.push(Line::from(vec![Span::styled(lead, style), Span::styled(part, style)]));
            }
        };
        for e in &self.log {
            if e.mine || self.reveal {
                push(e.mine, &e.text, false);
            } else {
                let words = e.text.split_whitespace().count();
                let hidden = tr!("· · ·  ({words} mots, Tab pour lire)", "· · ·  ({words} words, Tab to read)");
                push(false, &hidden, false);
            }
        }
        if matches!(self.phase, Phase::Yours) {
            push(true, &self.heard, true);
        }
        lines
    }

    /// Aide-mémoire : quoi émettre, avec l'indicatif de l'utilisateur.
    fn crib(&self) -> Vec<Line<'static>> {
        let me = &self.my_call;
        let row = |label: &str, text: String| {
            Line::from(vec![Span::styled(format!("{label:<12}"), dim()), Span::styled(text, bold(Color::White))])
        };
        vec![
            row(t("Répondre", "Answer"), tr!("SON-INDICATIF DE {me} {me} K", "HIS-CALL DE {me} {me} K")),
            row(
                t("Ton report", "Your report"),
                tr!("UR RST 579 579 = NAME … = QTH … = HW? KN", "UR RST 579 579 = NAME … = QTH … = HW? KN"),
            ),
            row(t("Finir", "Closing"), tr!("TNX FER QSO = 73 = … DE {me} SK", "TNX FER QSO = 73 = … DE {me} SK")),
            row(t("Pas compris", "Lost"), tr!("AGN (répète)   QRS (plus lentement)", "AGN (repeat)   QRS (slower)")),
            row(t("Ou appeler", "Or call"), format!("CQ CQ CQ DE {me} {me} K")),
        ]
    }

    fn status(&self, ctx: &Ctx) -> Line<'static> {
        match &self.phase {
            // Sur mobile, les boutons du bas portent déjà le nom de l'action.
            Phase::Yours if self.log.is_empty() && self.heard.is_empty() => Line::styled(
                if ui::mobile() {
                    t(
                        "Fais appeler une station et réponds-lui, ou lance ton propre CQ.",
                        "Get a station to call CQ and answer it, or key your own CQ.",
                    )
                } else {
                    t(
                        "Entrée : une station lance appel, à toi de lui répondre. Ou lance ton propre CQ.",
                        "Enter: a station calls CQ and you answer it. Or key your own CQ.",
                    )
                },
                bold(ui::ACCENT),
            ),
            Phase::Yours if self.last_round => Line::styled(
                if ui::mobile() {
                    t("Il a terminé (SK). Envoie ton 73 puis SK.", "He signed off (SK). Send your 73 then SK.")
                } else {
                    t(
                        "Il a terminé (SK). Envoie ton 73 puis SK, ou Entrée pour finir.",
                        "He signed off (SK). Send your 73 then SK, or Enter to finish.",
                    )
                },
                bold(ui::OK),
            ),
            Phase::Yours => Line::styled(
                if ui::mobile() {
                    t("À toi. Termine par K, KN ou SK.", "Your turn. End with K, KN or SK.")
                } else {
                    t(
                        "À toi. Termine par K, KN ou SK ; Entrée passe la main tout de suite.",
                        "Your turn. End with K, KN or SK; Enter hands over at once.",
                    )
                },
                bold(ui::OK),
            ),
            Phase::Wait { .. } => Line::styled(t("… il copie ton message", "… he is copying your message"), dim()),
            Phase::Theirs { .. } => Line::styled(
                tr!(
                    "♪ il émet à {:.0} mots/min (caractères à {:.0}) : copie !",
                    "♪ he is sending at {:.0} wpm (characters at {:.0}): copy!",
                    self.eff,
                    ctx.cfg.char_wpm
                ),
                bold(ui::WARN),
            ),
            Phase::Failed(e) => Line::styled(e.message(), bold(ui::ERR)),
            Phase::Debrief(_) => Line::raw(""),
        }
    }

    fn debrief_lines(&self, feedback: &Feedback) -> Vec<Line<'static>> {
        let mut lines = vec![Line::styled(t("Bilan", "Debrief"), bold(ui::ACCENT))];
        // De quoi vérifier sa copie.
        let them = self.partner.station();
        lines.push(Line::raw(tr!(
            "C'était {}, opérateur {}, à {}.",
            "That was {}, operator {}, in {}.",
            them.call,
            them.name,
            them.qth
        )));
        let overs = self.log.iter().filter(|e| e.mine).count();
        if self.keyed > 0 {
            lines.push(Line::raw(tr!(
                "{overs} transmission(s), {} caractères manipulés, {} illisible(s).",
                "{overs} over(s), {} characters keyed, {} unreadable.",
                self.keyed,
                self.keyed - self.readable
            )));
        } else {
            lines.push(Line::styled(t("Rien n'a été émis.", "Nothing was sent."), dim()));
        }
        if let Some(r) = self.keys.dec.rhythm().report() {
            lines.push(Line::raw(tr!(
                "Rythme {} ({:.0} %), environ {:.0} mots/min.",
                "Rhythm {} ({:.0}%), about {:.0} wpm.",
                r.grade(),
                r.score * 100.0,
                r.wpm
            )));
        }
        lines.push(Line::raw(""));
        match feedback {
            Feedback::Pending => {
                lines.push(Line::styled(t("… le bilan arrive", "… the debrief is coming"), dim()));
            }
            Feedback::Ready(text) => lines.extend(text.iter().map(|l| Line::raw(l.clone()))),
            Feedback::Failed(e) => lines.push(Line::styled(e.message(), bold(ui::ERR))),
            Feedback::None if !self.partner.ai() => lines.push(Line::styled(
                t(
                    "Correspondant scénarisé. Avec une clé d'API (Réglages), il s'adapte à ce que tu émets et commente ton trafic.",
                    "Scripted partner. With an API key (Settings), it adapts to what you send and reviews your procedure.",
                ),
                dim(),
            )),
            Feedback::None => {}
        }
        lines
    }
}

/// Bilan du modèle réduit à quelques lignes simples, sans mise en forme.
fn tidy(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.replace(['*', '#', '`'], "").trim().to_string())
        .filter(|l| !l.is_empty())
        .take(8)
        .collect()
}

impl Screen for Live {
    fn on_enter(&mut self, ctx: &mut Ctx) {
        self.keys.enter(ctx);
        if self.log.is_empty() {
            self.eff = ctx.cfg.eff_wpm.clamp(SPEED_MIN, ctx.cfg.char_wpm.max(SPEED_MIN));
        }
    }

    fn on_pause(&mut self, ctx: &mut Ctx) {
        self.keys.pause(ctx);
    }

    fn on_resume(&mut self, ctx: &mut Ctx) {
        self.keys.resume(ctx);
    }

    fn on_leave(&mut self, ctx: &mut Ctx) {
        self.keys.leave(ctx);
    }

    fn on_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Nav {
        self.key(key, ctx, Instant::now())
    }

    fn on_key_release(&mut self, key: KeyEvent, ctx: &mut Ctx) {
        self.keys.release(key, ctx, Instant::now());
    }

    fn on_tick(&mut self, ctx: &mut Ctx) -> Nav {
        self.tick(ctx, Instant::now())
    }

    fn draw(&mut self, f: &mut Frame, ctx: &Ctx) {
        let esc = t("Échap", "Esc");
        let enter = t("Entrée", "Enter");
        let help = if self.reveal { t("masquer l'aide", "hide help") } else { t("aide et texte", "help and text") };
        let hints: Vec<(&str, &str)> = match &self.phase {
            // Au doigt, pas de touche d'effacement hors de l'écran : la proposer
            // dès qu'un essai a laissé du texte.
            Phase::Yours if self.log.is_empty() && ui::mobile() && !self.heard.is_empty() => vec![
                (enter, t("passer la main", "hand over")),
                ("⌫", t("effacer", "erase")),
                (esc, t("retour", "back")),
            ],
            Phase::Yours if self.log.is_empty() => {
                vec![(enter, t("faire appeler", "get a CQ")), ("Tab", help), (esc, t("retour", "back"))]
            }
            Phase::Yours => vec![
                (enter, t("passer la main", "hand over")),
                ("⌫", t("effacer", "erase")),
                ("Tab", help),
                (esc, t("terminer", "end")),
            ],
            Phase::Theirs { .. } => vec![(enter, t("couper", "skip")), ("Tab", help), (esc, t("terminer", "end"))],
            Phase::Failed(_) => vec![(enter, t("réessayer", "retry")), (esc, t("terminer", "end"))],
            Phase::Wait { .. } => vec![("Tab", help), (esc, t("terminer", "end"))],
            Phase::Debrief(_) => vec![(esc, t("retour", "back"))],
        };
        let mut area = ui::frame(f, t("Radio – contact en direct", "Radio – live contact"), &hints);
        let mobile = ui::mobile();
        if !matches!(self.phase, Phase::Debrief(_)) {
            // Sur mobile : les touches de manipulation, sous le pouce.
            area = pads(f, area, &self.keys);
        }
        let width = area.width as usize;

        let who = if self.partner.ai() {
            t("IA (Claude Haiku)", "AI (Claude Haiku)")
        } else if mobile {
            t("scénario", "scripted")
        } else {
            t("scénario, sans clé d'API", "scripted, no API key")
        };
        let mut head = vec![Line::from(vec![
            Span::styled(t("Toi ", "You "), dim()),
            Span::styled(self.my_call.clone(), bold(Color::White)),
            Span::styled(if mobile { t("  Corresp. ", "  Partner ") } else { t("    Correspondant ", "    Partner ") }, dim()),
            Span::styled(who, bold(Color::White)),
        ])];
        head.push(Line::raw(""));

        let mut foot: Vec<Line> = Vec::new();
        if let Phase::Debrief(feedback) = &self.phase {
            foot.push(Line::raw(""));
            foot.extend(self.debrief_lines(feedback));
        } else {
            foot.push(Line::raw(""));
            foot.push(self.status(ctx));
            foot.push(self.keys.input_line());
            // Sur mobile sans adaptateur, la place revient au journal.
            if !self.keys.touch() || self.keys.blocked.is_some() {
                foot.push(self.keys.adapter_line());
            }
            if !mobile {
                foot.push(Line::styled(
                    if self.keys.straight() {
                        t(
                            "Clavier :  .  j  = point     -  k  = trait     Espace ou Ctrl maintenu = manipulateur droit",
                            "Keyboard:  .  j  = dot     -  k  = dash     Space or Ctrl held = straight key",
                        )
                    } else {
                        t("Clavier :  .  j  = point     -  k  = trait", "Keyboard:  .  j  = dot     -  k  = dash")
                    },
                    dim(),
                ));
            }
            if self.reveal || (self.log.is_empty() && self.heard.is_empty()) {
                foot.push(Line::raw(""));
                foot.extend(self.crib());
            }
        }

        // Le pied ne mange jamais tout l'écran : le journal garde une ligne.
        let room = area.height as usize;
        let foot = Paragraph::new(foot).wrap(Wrap { trim: false });
        // Sur un écran étroit le pied se replie : compter les lignes repliées.
        let foot_lines = if mobile { foot.line_count(area.width) } else { foot.line_count(u16::MAX) };
        let foot_h = foot_lines.min(room.saturating_sub(head.len() + 1));
        let [top, middle, bottom] = Layout::vertical([
            Constraint::Length(head.len() as u16),
            Constraint::Min(1),
            Constraint::Length(foot_h as u16),
        ])
        .areas(area);
        f.render_widget(Paragraph::new(head), top);
        let log = self.log_lines(width);
        let skip = log.len().saturating_sub(middle.height as usize);
        f.render_widget(Paragraph::new(log.into_iter().skip(skip).collect::<Vec<_>>()), middle);
        f.render_widget(foot, bottom);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::render_to_string;
    use crate::config::Lang;
    use crossterm::event::KeyModifiers;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn station() -> Station {
        Station { call: "DL1ABC".into(), name: "HANS", qth: "BERLIN" }
    }

    fn script() -> Script {
        Script { me: station(), rst: "579", step: Step::Start, them: None, last: String::new(), reply: None }
    }

    /// Correspondant aux réponses écrites d'avance, qui note ce qu'il entend.
    struct Canned {
        me: Station,
        replies: VecDeque<Result<String, ai::Error>>,
        ready: Option<Result<String, ai::Error>>,
        heard: Rc<RefCell<Vec<String>>>,
        debrief: Option<Result<String, ai::Error>>,
    }

    impl Partner for Canned {
        fn station(&self) -> &Station {
            &self.me
        }
        fn ai(&self) -> bool {
            true
        }
        fn open(&mut self) -> String {
            cq(&self.me.call)
        }
        fn hear(&mut self, heard: &str) {
            self.heard.borrow_mut().push(heard.to_string());
            self.ready = self.replies.pop_front();
        }
        fn retry(&mut self) {
            self.heard.borrow_mut().push("(retry)".into());
            self.ready = self.replies.pop_front();
        }
        fn poll(&mut self) -> Option<Result<String, ai::Error>> {
            self.ready.take()
        }
        fn debrief(&mut self, log: &[Entry], my_call: &str) -> bool {
            self.heard.borrow_mut().push(format!("(debrief {my_call} {})", log.len()));
            self.ready = self.debrief.take();
            true
        }
    }

    fn canned(replies: &[Result<&str, ai::Error>]) -> (Live, Rc<RefCell<Vec<String>>>) {
        let heard = Rc::new(RefCell::new(Vec::new()));
        let partner = Canned {
            me: station(),
            replies: replies.iter().cloned().map(|r| r.map(str::to_string)).collect(),
            ready: None,
            heard: heard.clone(),
            debrief: Some(Ok("- Bon appel.\n\n**- Pense au KN.**".into())),
        };
        (Live::with(Box::new(partner), "F4XYZ".into()), heard)
    }

    /// Manipule `text` avec les deux touches, puis laisse le silence le décoder.
    fn send(live: &mut Live, ctx: &mut Ctx, text: &str, t: &mut Instant) {
        // Loin devant l'horloge réelle : la fin d'un élément est alors `t`.
        *t += secs(60);
        for word in text.split(' ') {
            for c in word.chars() {
                ctx.audio.stop();
                for sym in morse::pattern(c).unwrap().chars() {
                    live.key(k(KeyCode::Char(sym)), ctx, *t);
                }
                // Assez pour finir le caractère, pas assez pour un espace.
                *t += Duration::from_millis(250);
                live.tick(ctx, *t);
            }
            *t += Duration::from_millis(500);
            live.tick(ctx, *t);
        }
    }

    #[test]
    fn replies_are_reduced_to_what_can_be_keyed() {
        assert_eq!(sanitize("f4xyz de dl1abc = gm om\n\nur rst 579."), "F4XYZ DE DL1ABC = GM OM UR RST 579");
        assert_eq!(sanitize("  *Sure!* Here: «CQ»  "), "SURE HERE CQ");
        assert_eq!(sanitize("NAME RENÉ = QTH ÇA/P ?"), "NAME RENE = QTH CA/P ?");
        assert_eq!(sanitize("…"), "");
        let long = sanitize(&"TEST ".repeat(200));
        assert!(long.len() <= REPLY_MAX && long.ends_with("TEST"), "{}", long.len());
        // Les signaux spéciaux sont joués d'un seul tenant, le reste tel quel.
        assert_eq!(playable("F4XYZ DE DL1ABC = 73 AR SK"), "F4XYZ DE DL1ABC = 73 + >");
        assert_eq!(playable("ASK KN"), "ASK (");
        assert!(playable(&sanitize("ÉTÉ / ? = SK")).chars().all(|c| c == ' ' || morse::pattern(c).is_some()));
    }

    #[test]
    fn decoded_keying_reads_as_text() {
        let mut heard = String::new();
        for ch in [Some('7'), Some('3'), Some('>')] {
            push_clean(&mut heard, &spoken(ch));
        }
        assert_eq!(heard, "73 SK ");
        push_clean(&mut heard, " ");
        push_clean(&mut heard, &spoken(None));
        push_clean(&mut heard, &spoken(Some('(')));
        assert_eq!(heard, "73 SK ? KN ");
        assert!(ends_over("F4XYZ DE DL1ABC KN ") && ends_over("73 SK") && ends_over("K"));
        assert!(!ends_over("TNX OK?") && !ends_over("") && !ends_over("DE F4XYZ"));
        assert!(asks_again("PSE AGN K") && asks_again("QRS") && asks_again("NAME ?") && !asks_again("HW? KN"));
    }

    #[test]
    fn callsigns_are_told_from_reports() {
        for call in ["F4XYZ", "DL1AB", "HB9A", "K1AB", "F4XYZ/P", "2E0ABC"] {
            assert!(is_call(call), "{call}");
        }
        for word in ["599", "5NN", "73", "B4", "NAME", "F4?YZ", "RST", "ABCDEFGH1"] {
            assert!(!is_call(word), "{word}");
        }
        assert_eq!(find_call("DL1ABC DE F4XYZ F4XYZ K", "DL1ABC").as_deref(), Some("F4XYZ"));
        assert_eq!(find_call("CQ CQ DE F4XYZ K", "DL1ABC").as_deref(), Some("F4XYZ"));
        assert_eq!(find_call("F4XYZ UR RST 5NN", "DL1ABC").as_deref(), Some("F4XYZ"));
        assert_eq!(find_call("DL1ABC DE F4?YZ K", "DL1ABC"), None);
        assert_eq!(word_after("UR RST 579 = NAME LEA = QTH LYON", "NAME").as_deref(), Some("LEA"));
        assert_eq!(word_after("NAME ? K", "NAME"), None);
        assert_eq!(wrap("CQ CQ CQ DE F4XYZ K", 9), ["CQ CQ CQ", "DE F4XYZ", "K"]);
        assert_eq!(wrap("", 20), [""]);
    }

    #[test]
    fn script_answers_a_call_to_its_cq() {
        let mut s = script();
        assert_eq!(s.open(), "CQ CQ CQ DE DL1ABC DL1ABC K");
        // Indicatif illisible : il redemande au lieu de deviner.
        s.hear("DL1ABC DE F4?YZ K");
        assert_eq!(s.poll().unwrap().unwrap(), "QRZ? DE DL1ABC K");
        s.hear("DL1ABC DE F4XYZ F4XYZ K");
        let report = s.poll().unwrap().unwrap();
        assert!(report.starts_with("F4XYZ DE DL1ABC = GM OM TNX FER CALL = UR RST 579 579"), "{report}");
        assert!(report.contains("NAME HANS HANS = QTH BERLIN BERLIN") && report.ends_with("KN"), "{report}");
        // AGN et QRS font répéter, sans avancer.
        s.hear("AGN PSE K");
        assert_eq!(s.poll().unwrap().unwrap(), report);
        s.hear("DL1ABC DE F4XYZ = R TNX = UR RST 559 = NAME LEA = QTH LYON = 73 SK");
        let bye = s.poll().unwrap().unwrap();
        assert_eq!(bye, "F4XYZ DE DL1ABC = R FB LEA TNX FER QSO = 73 ES CUL = F4XYZ DE DL1ABC SK");
        s.hear("73 E E");
        assert_eq!(s.poll().unwrap().unwrap(), "TU 73 E E");
        assert!(s.poll().is_none() && !s.ai() && !s.debrief(&[], "F4XYZ"));
        // Tout ce qu'il émet se manipule.
        for text in [report, bye] {
            assert_eq!(sanitize(&text), text);
        }
    }

    #[test]
    fn script_answers_the_users_own_cq() {
        let mut s = script();
        s.hear("CQ CQ CQ DE F4XYZ F4XYZ K");
        assert_eq!(s.poll().unwrap().unwrap(), "F4XYZ DE DL1ABC DL1ABC K");
        s.hear("DL1ABC DE F4XYZ = GM UR RST 599 = NAME LEA = HW? KN");
        let report = s.poll().unwrap().unwrap();
        assert!(report.starts_with("F4XYZ DE DL1ABC = R TNX FER RPRT = UR RST 579"), "{report}");
        s.hear("TNX FER QSO 73 SK");
        assert!(s.poll().unwrap().unwrap().contains("R FB OM TNX FER QSO = 73"));
        // Sans indicatif du tout, il ne peut que demander qui appelle.
        let mut s = script();
        s.hear("CQ CQ K");
        assert_eq!(s.poll().unwrap().unwrap(), "QRZ? DE DL1ABC K");
    }

    #[test]
    fn random_partners_are_playable() {
        let mut rng = rand::rng();
        for _ in 0..50 {
            let mut s = Script::new(&mut rng);
            let call = s.station().call.clone();
            assert!(is_call(&call) || call.contains('/'), "{call}");
            let opening = s.open();
            s.hear(&format!("{call} DE F4XYZ F4XYZ K"));
            let report = s.poll().unwrap().unwrap();
            for text in [&opening, &report] {
                assert!(playable(text).chars().all(|c| c == ' ' || morse::pattern(c).is_some()), "{text}");
                assert!(text.len() <= REPLY_MAX && text.contains(&call), "{text}");
            }
            assert!(REPORTS.iter().any(|r| report.contains(r)));
            let persona = persona(s.station(), "579", &mut rng);
            assert!(persona.contains(&call) && persona.contains("RST 579") && persona.contains("E E"), "{persona}");
        }
        assert!(is_call(&practice_call(&mut rng)) && practice_call(&mut rng).starts_with("F4"));
        crate::i18n::set(Lang::En);
        let (call, brief) = (practice_call(&mut rng), coach("F4XYZ"));
        crate::i18n::set(Lang::Fr);
        assert!(call.chars().any(|c| c.is_ascii_digit()) && brief.contains("in English"), "{call}");
        assert!(coach("F4XYZ").contains("in French") && coach("F4XYZ").contains("F4XYZ"));
    }

    #[test]
    fn a_whole_contact_with_the_scripted_partner() {
        let mut ctx = Ctx::test();
        ctx.cfg.eff_wpm = 10.0;
        let mut live = Live::with(Box::new(script()), "F4XYZ".into());
        live.on_enter(&mut ctx);
        let mut t = Instant::now();
        let s = render_to_string(&mut live, &ctx, 100, 30);
        assert!(s.contains("Toi F4XYZ") && s.contains("scénario, sans clé d'API"), "{s}");
        assert!(s.contains("une station lance appel") && s.contains("SON-INDICATIF DE F4XYZ F4XYZ K"), "{s}");

        // Entrée : il lance appel. Son texte reste masqué, on copie à l'oreille.
        live.key(k(KeyCode::Enter), &mut ctx, t);
        assert!(matches!(live.phase, Phase::Theirs { .. }));
        let s = render_to_string(&mut live, &ctx, 100, 30);
        assert!(s.contains("il émet à 10 mots/min") && s.contains("7 mots, Tab pour lire"), "{s}");
        assert!(!s.contains("DL1ABC"), "{s}");
        // Manipuler pendant qu'il émet ne compte pas.
        live.key(k(KeyCode::Char('.')), &mut ctx, t);
        t += secs(3600);
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Yours) && live.heard.is_empty());
        live.key(k(KeyCode::Tab), &mut ctx, t);
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("◀ CQ CQ CQ DE DL1ABC DL1ABC K"));
        live.key(k(KeyCode::Tab), &mut ctx, t);

        // Réponse manipulée ; le K final suivi d'un silence passe la main.
        send(&mut live, &mut ctx, "DL1ABC DE F4XYZ K", &mut t);
        assert_eq!(live.heard, "DL1ABC DE F4XYZ K ");
        assert!(matches!(live.phase, Phase::Yours));
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("▶ DL1ABC DE F4XYZ K"));
        t += OVER_PAUSE;
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Wait { .. }));
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("il copie ton message"));
        // Il ne répond pas dans la milliseconde.
        live.tick(&mut ctx, t + Duration::from_millis(100));
        assert!(matches!(live.phase, Phase::Wait { .. }));
        t += THINK_MIN;
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Theirs { .. }));
        assert!(live.log[2].text.starts_with("F4XYZ DE DL1ABC = GM OM TNX FER CALL"));

        // Entrée coupe sa transmission ; QRS le ralentit et le fait répéter.
        live.key(k(KeyCode::Enter), &mut ctx, t);
        assert!(matches!(live.phase, Phase::Yours));
        send(&mut live, &mut ctx, "QRS", &mut t);
        live.key(k(KeyCode::Enter), &mut ctx, t);
        t += THINK_MIN;
        live.tick(&mut ctx, t);
        assert_eq!(live.eff, 8.0);
        assert_eq!(live.log[4].text, live.log[2].text);
        live.key(k(KeyCode::Enter), &mut ctx, t);

        // Effacer une transmission ratée, puis le report et les adieux.
        send(&mut live, &mut ctx, "EEE", &mut t);
        live.key(k(KeyCode::Backspace), &mut ctx, t);
        assert!(live.heard.is_empty());
        // « > » : le signal SK, manipulé d'un seul tenant.
        send(&mut live, &mut ctx, "UR RST 559 = NAME LEA = 73 >", &mut t);
        assert_eq!(live.heard, "UR RST 559 = NAME LEA = 73 SK ");
        t += OVER_PAUSE;
        live.tick(&mut ctx, t);
        t += THINK_MIN;
        live.tick(&mut ctx, t);
        assert!(live.log.last().unwrap().text.ends_with("73 ES CUL = F4XYZ DE DL1ABC SK"));
        // Nous avons dit 73, il a dit SK : fin du contact après sa transmission.
        t += secs(3600);
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Debrief(Feedback::None)));
        let s = render_to_string(&mut live, &ctx, 110, 40);
        assert!(s.contains("Bilan") && s.contains("3 transmission(s)") && s.contains("Correspondant scénarisé"), "{s}");
        // Au bilan, tout le journal est lisible.
        assert!(s.contains("◀ CQ CQ CQ DE DL1ABC DL1ABC K") && s.contains("▶ QRS"), "{s}");
        let session = ctx.stats.sessions.last().unwrap();
        assert_eq!(session.mode, "Radio – contact en direct");
        assert!(session.total > 30 && session.correct == session.total && session.eff_wpm == 8.0);
        assert!(matches!(live.key(k(KeyCode::Esc), &mut ctx, t), Nav::Back));
        live.on_leave(&mut ctx);
    }

    #[test]
    fn ai_partner_errors_can_be_retried_and_the_debrief_shown() {
        let mut ctx = Ctx::test();
        let (mut live, heard) = canned(&[Err(ai::Error::Busy), Ok("F4XYZ DE DL1ABC DL1ABC K"), Ok("73 SK")]);
        live.on_enter(&mut ctx);
        let mut t = Instant::now();
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("IA (Claude Haiku)"));
        // L'utilisateur lance lui-même appel, sans demander de CQ.
        send(&mut live, &mut ctx, "CQ DE F4XYZ", &mut t);
        // Pas de K : le silence seul ne passe pas la main.
        t += OVER_PAUSE * 3;
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Yours));
        live.key(k(KeyCode::Enter), &mut ctx, t);
        t += THINK_MIN;
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Failed(ai::Error::Busy)));
        let s = render_to_string(&mut live, &ctx, 100, 30);
        assert!(s.contains("saturée") && s.contains("réessayer"), "{s}");
        // Manipuler pendant l'erreur ne fait rien ; Entrée redemande.
        live.key(k(KeyCode::Char('-')), &mut ctx, t);
        live.key(k(KeyCode::Enter), &mut ctx, t);
        t += THINK_MIN;
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Theirs { .. }));
        assert_eq!(*heard.borrow(), ["CQ DE F4XYZ", "(retry)"]);
        t += secs(3600);
        live.tick(&mut ctx, t);

        // Il dit SK avant nous : il nous reste une transmission.
        send(&mut live, &mut ctx, "TNX", &mut t);
        live.key(k(KeyCode::Enter), &mut ctx, t);
        t += THINK_MIN;
        live.tick(&mut ctx, t);
        t += secs(3600);
        live.tick(&mut ctx, t);
        assert!(matches!(live.phase, Phase::Yours) && live.last_round);
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("Il a terminé (SK)"));
        // Entrée sans rien émettre : fin, et le bilan est demandé.
        live.key(k(KeyCode::Enter), &mut ctx, t);
        assert!(matches!(live.phase, Phase::Debrief(Feedback::Pending)));
        assert_eq!(heard.borrow().last().unwrap(), "(debrief F4XYZ 4)");
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("le bilan arrive"));
        live.tick(&mut ctx, t);
        let s = render_to_string(&mut live, &ctx, 100, 30);
        assert!(s.contains("- Bon appel.") && s.contains("- Pense au KN.") && !s.contains("**"), "{s}");
        assert!(matches!(live.key(k(KeyCode::Enter), &mut ctx, t), Nav::Back));
    }

    #[test]
    fn leaving_early_and_small_screens() {
        let mut ctx = Ctx::test();
        // Rien d'engagé : Échap revient au menu, sans bilan ni statistiques.
        let (mut live, _) = canned(&[]);
        live.on_enter(&mut ctx);
        let t = Instant::now();
        assert!(matches!(live.key(k(KeyCode::Esc), &mut ctx, t), Nav::Back));
        assert!(ctx.stats.sessions.is_empty());
        // Contact entamé mais rien d'émis : bilan sans demande au réseau.
        let (mut live, heard) = canned(&[]);
        live.on_enter(&mut ctx);
        live.key(k(KeyCode::Enter), &mut ctx, t);
        assert!(matches!(live.key(k(KeyCode::Esc), &mut ctx, t), Nav::Stay));
        assert!(matches!(live.phase, Phase::Debrief(Feedback::None)));
        assert!(heard.borrow().is_empty() && ctx.stats.sessions.is_empty());
        assert!(render_to_string(&mut live, &ctx, 100, 30).contains("Rien n'a été émis."));
        // Aucune taille d'écran ne fait paniquer, dans aucune phase.
        for (w, h) in [(20, 4), (40, 8), (60, 12), (200, 60)] {
            render_to_string(&mut live, &ctx, w, h);
            let (mut fresh, _) = canned(&[Err(ai::Error::Key)]);
            fresh.on_enter(&mut ctx);
            render_to_string(&mut fresh, &ctx, w, h);
            fresh.heard = "CQ K".into();
            fresh.key(k(KeyCode::Enter), &mut ctx, t);
            render_to_string(&mut fresh, &ctx, w, h);
            fresh.tick(&mut ctx, t + THINK_MIN);
            assert!(matches!(fresh.phase, Phase::Failed(ai::Error::Key)));
            render_to_string(&mut fresh, &ctx, w, h);
        }
    }

    #[test]
    fn english_interface() {
        let mut ctx = Ctx::test();
        crate::i18n::set(Lang::En);
        let mut live = Live::with(Box::new(script()), "K1ABC".into());
        live.on_enter(&mut ctx);
        let s = render_to_string(&mut live, &ctx, 100, 30);
        let t = Instant::now();
        live.key(k(KeyCode::Enter), &mut ctx, t);
        let playing = render_to_string(&mut live, &ctx, 100, 30);
        live.key(k(KeyCode::Esc), &mut ctx, t);
        let done = render_to_string(&mut live, &ctx, 100, 30);
        crate::i18n::set(Lang::Fr);
        assert!(s.contains("Radio – live contact") && s.contains("You K1ABC") && s.contains("scripted, no API key"), "{s}");
        assert!(s.contains("HIS-CALL DE K1ABC K1ABC K") && s.contains("Or key your own CQ"), "{s}");
        assert!(playing.contains("he is sending at") && playing.contains("words, Tab to read"), "{playing}");
        assert!(done.contains("Debrief") && done.contains("Nothing was sent."), "{done}");
        for fr in ["Toi ", "Correspondant", "Entrée", "Échap", "Clavier"] {
            assert!(!s.contains(fr) && !done.contains(fr), "{fr}");
        }
    }
}
