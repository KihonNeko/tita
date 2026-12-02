//! Correspondant IA : appels à l'API Claude (Messages).
//!
//! Comme pour les mises à jour, aucune dépendance de compilation : c'est le
//! `curl` du système qui parle au réseau. La clé ne passe jamais par la ligne
//! de commande (visible des autres programmes) : `curl` lit toute sa
//! configuration, clé et corps compris, sur son entrée standard.

use serde_json::{json, Value};
use std::io::Write;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

/// Modèle rapide et bon marché : un contact entier coûte une fraction de centime.
pub const MODEL: &str = "claude-haiku-5-5";
const HOST: &str = "https://api.anthropic.com";
/// Comme les SDK officiels : une autre adresse de base (passerelle, test).
const HOST_ENV: &str = "ANTHROPIC_BASE_URL";
const VERSION: &str = "2026-10-21";
/// Attente maximale d'une réponse, en secondes.
const TIMEOUT: &str = "40";
/// Pause avant l'unique nouvel essai quand le service est saturé.
const RETRY_AFTER: Duration = Duration::from_millis(1500);

/// Les messages sont produits à l'affichage : la langue est propre au thread
/// de l'interface, pas à celui qui attend le réseau.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Pas de réseau, pas de `curl`, ou réponse illisible.
    Network,
    /// Clé absente, refusée ou sans droit sur ce modèle.
    Key,
    /// Plus de crédit sur le compte.
    Credit,
    /// Trop de demandes, ou service saturé.
    Busy,
    /// Le modèle a décliné la demande.
    Refused,
    /// Autre erreur renvoyée par l'API.
    Api(String),
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Error::Network => crate::tr!(
                "Impossible de joindre l'API Claude (pas de réseau, ou « curl » absent).",
                "Could not reach the Claude API (no network, or \"curl\" missing)."
            ),
            Error::Key => crate::tr!(
                "Clé d'API refusée : vérifie-la dans les Réglages.",
                "API key rejected: check it in Settings."
            ),
            Error::Credit => crate::tr!(
                "Plus de crédit sur ce compte d'API : recharge-le dans la console Anthropic.",
                "No credit left on this API account: top it up in the Anthropic console."
            ),
            Error::Busy => crate::tr!(
                "L'API est saturée ou la limite de demandes est atteinte : réessaie dans un instant.",
                "The API is overloaded or the request limit was hit: try again in a moment."
            ),
            Error::Refused => crate::tr!(
                "Le modèle a décliné cette demande.",
                "The model declined this request."
            ),
            Error::Api(detail) => crate::tr!("Erreur de l'API : {detail}", "API error: {detail}"),
        }
    }
}

/// Un tour de la conversation envoyée au modèle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Vrai : ce que le modèle « entend ». Faux : ce qu'il a déjà répondu.
    pub user: bool,
    pub text: String,
}

/// Une demande complète.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub system: String,
    pub turns: Vec<Turn>,
    pub max_tokens: u32,
    /// Laisser le modèle réfléchir avant de répondre : plus lent, à réserver
    /// aux demandes qui en valent la peine (le bilan, pas les répliques).
    pub thinking: bool,
}

/// Corps JSON de la demande.
fn body(req: &Request) -> Value {
    let messages: Vec<Value> = req
        .turns
        .iter()
        .map(|t| json!({ "role": if t.user { "user" } else { "assistant" }, "content": t.text }))
        .collect();
    let mut body = json!({
        "model": MODEL,
        "max_tokens": req.max_tokens,
        "system": req.system,
        "output_config": { "effort": "low" },
        "messages": messages,
    });
    if !req.thinking {
        body["thinking"] = json!({ "type": "disabled" });
    }
    body
}

/// Lit la réponse de l'API (code HTTP + corps) : le texte, ou l'erreur.
fn parse(status: u16, text: &str) -> Result<String, Error> {
    let v: Value = serde_json::from_str(text).map_err(|_| match status {
        429 | 500..=599 => Error::Busy,
        _ => Error::Network,
    })?;
    if status != 200 {
        let kind = v["error"]["type"].as_str().unwrap_or("");
        let detail = v["error"]["message"].as_str().unwrap_or("").to_string();
        return Err(match (status, kind) {
            (401 | 403, _) | (_, "authentication_error" | "permission_error") => Error::Key,
            (402, _) | (_, "billing_error") => Error::Credit,
            _ if detail.to_lowercase().contains("credit balance") => Error::Credit,
            (429 | 500..=599, _) | (_, "rate_limit_error" | "overloaded_error" | "api_error") => Error::Busy,
            _ => Error::Api(shorten(&detail, status)),
        });
    }
    if v["stop_reason"] == "refusal" {
        return Err(Error::Refused);
    }
    // La réponse peut commencer par des blocs de réflexion : on ne lit que le texte.
    let reply: String = v["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if reply.trim().is_empty() {
        return Err(Error::Api(shorten("", status)));
    }
    Ok(reply)
}

fn shorten(detail: &str, status: u16) -> String {
    let detail: String = detail.chars().take(120).collect();
    if detail.is_empty() { format!("HTTP {status}") } else { detail }
}

/// Adresse de l'API Messages.
fn endpoint() -> String {
    let host = std::env::var(HOST_ENV).ok().filter(|h| h.starts_with("http")).unwrap_or_else(|| HOST.to_string());
    format!("{}/v1/messages", host.trim_end_matches('/'))
}

/// Valeur entre guillemets pour un fichier de configuration `curl`.
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Configuration `curl` de la demande : adresse, en-têtes (dont la clé),
/// corps, et le code HTTP ajouté sur une dernière ligne de la sortie.
fn curl_config(url: &str, key: &str, body: &str) -> String {
    [
        format!("url = {}", quoted(url)),
        format!("max-time = {TIMEOUT}"),
        "silent".to_string(),
        // Une adresse locale (passerelle, test) se joint sans mandataire.
        "noproxy = \"127.0.0.1,localhost\"".to_string(),
        format!("header = {}", quoted("content-type: application/json")),
        format!("header = {}", quoted(&format!("anthropic-version: {VERSION}"))),
        format!("header = {}", quoted(&format!("x-api-key: {key}"))),
        format!("data-binary = {}", quoted(body)),
        "write-out = \"\\n%{http_code}\"".to_string(),
        String::new(),
    ]
    .join("\n")
}

/// Envoie `body` à `url` et renvoie (code HTTP, corps de la réponse).
fn post(url: &str, key: &str, body: &str) -> Result<(u16, String), Error> {
    let mut child = crate::update::tool("curl")
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| Error::Network)?;
    let config = curl_config(url, &crate::config::clean_key(key), body);
    // `curl` lit toute sa configuration avant d'écrire : pas d'interblocage.
    let sent = child.stdin.take().map(|mut stdin| stdin.write_all(config.as_bytes()));
    let out = child.wait_with_output().map_err(|_| Error::Network)?;
    if !matches!(sent, Some(Ok(()))) || !out.status.success() {
        return Err(Error::Network);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (reply, status) = text.rsplit_once('\n').ok_or(Error::Network)?;
    let status = status.trim().parse().map_err(|_| Error::Network)?;
    Ok((status, reply.to_string()))
}

/// Demande bloquante, avec un nouvel essai si le service est saturé.
fn complete_at(url: &str, key: &str, req: &Request) -> Result<String, Error> {
    let body = body(req).to_string();
    let once = || post(url, key, &body).and_then(|(status, text)| parse(status, &text));
    match once() {
        Err(Error::Busy) => {
            thread::sleep(RETRY_AFTER);
            once()
        }
        other => other,
    }
}

/// Demande en cours dans un autre thread : l'interface ne se fige pas.
pub struct Job {
    rx: Receiver<Result<String, Error>>,
}

impl Job {
    pub fn start(key: String, req: Request) -> Job {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(complete_at(&endpoint(), &key, &req));
        });
        Job { rx }
    }

    /// `None` tant que la réponse n'est pas arrivée.
    pub fn poll(&self) -> Option<Result<String, Error>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(Error::Network)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    fn request() -> Request {
        Request {
            system: "You are \"F4ABC\".\nReply in CW only: back\\slash, é, 100%.".into(),
            turns: vec![
                Turn { user: true, text: "CQ CQ DE F4XYZ K".into() },
                Turn { user: false, text: "F4XYZ DE F4ABC K".into() },
                Turn { user: true, text: "UR RST 579 = HW? KN".into() },
            ],
            max_tokens: 300,
            thinking: false,
        }
    }

    #[test]
    fn body_follows_the_messages_api() {
        let b = body(&request());
        assert_eq!(b["model"], "claude-haiku-5-5");
        assert_eq!(b["max_tokens"], 300);
        assert_eq!(b["thinking"]["type"], "disabled");
        assert_eq!(b["output_config"]["effort"], "low");
        let roles: Vec<&str> = b["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert_eq!(b["messages"][2]["content"], "UR RST 579 = HW? KN");
        // Aucun paramètre d'échantillonnage : ce modèle les refuse.
        assert!(b.get("temperature").is_none() && b.get("top_p").is_none());
        // Avec réflexion : le champ est omis (réglage par défaut du modèle).
        let b = body(&Request { thinking: true, ..request() });
        assert!(b.get("thinking").is_none());
    }

    #[test]
    fn replies_and_errors_are_told_apart() {
        let ok = r#"{"content":[{"type":"thinking","thinking":"","signature":"x"},{"type":"text","text":"F4XYZ DE F4ABC K"}],"stop_reason":"end_turn"}"#;
        assert_eq!(parse(200, ok).unwrap(), "F4XYZ DE F4ABC K");
        let err = |status, kind: &str, msg: &str| {
            parse(status, &json!({"type":"error","error":{"type":kind,"message":msg}}).to_string()).unwrap_err()
        };
        assert_eq!(err(401, "authentication_error", "invalid x-api-key"), Error::Key);
        assert_eq!(err(403, "permission_error", "no access"), Error::Key);
        assert_eq!(err(402, "billing_error", "pay"), Error::Credit);
        assert_eq!(err(400, "invalid_request_error", "Your credit balance is too low"), Error::Credit);
        assert_eq!(err(429, "rate_limit_error", "slow down"), Error::Busy);
        assert_eq!(err(529, "overloaded_error", "busy"), Error::Busy);
        assert_eq!(err(400, "invalid_request_error", "bad field"), Error::Api("bad field".into()));
        assert_eq!(parse(200, r#"{"content":[],"stop_reason":"refusal"}"#), Err(Error::Refused));
        assert_eq!(parse(200, r#"{"content":[],"stop_reason":"end_turn"}"#), Err(Error::Api("HTTP 200".into())));
        assert_eq!(parse(200, "<html>"), Err(Error::Network));
        assert_eq!(parse(503, "<html>"), Err(Error::Busy));
        // Chaque erreur a un message dans les deux langues.
        for e in [Error::Network, Error::Key, Error::Credit, Error::Busy, Error::Refused, Error::Api("x".into())] {
            assert!(!e.message().is_empty());
            crate::i18n::set(crate::config::Lang::En);
            assert!(!e.message().is_empty());
            crate::i18n::set(crate::config::Lang::Fr);
        }
    }

    #[test]
    fn key_and_body_travel_in_the_curl_config_only() {
        let config = curl_config("https://example.com/v1", "sk-ant-secret", r#"{"a":"b\"c\\d"}"#);
        assert!(config.contains("header = \"x-api-key: sk-ant-secret\""), "{config}");
        assert!(config.contains(r#"data-binary = "{\"a\":\"b\\\"c\\\\d\"}""#), "{config}");
        assert!(config.contains("header = \"anthropic-version: 2026-10-21\""), "{config}");
        assert!(config.ends_with("write-out = \"\\n%{http_code}\"\n"), "{config}");
        if std::env::var(HOST_ENV).is_err() {
            assert_eq!(endpoint(), "https://api.anthropic.com/v1/messages");
        }
    }

    /// Serveur d'un seul échange : renvoie `status` et `reply`, et rapporte la
    /// demande reçue (en-têtes en minuscules, puis le corps).
    fn serve_once(status: u16, reply: &'static str) -> (String, mpsc::Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let (mut head, mut len) = (String::new(), 0usize);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                let line = line.to_lowercase();
                if let Some(n) = line.strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let mut stream = reader.into_inner();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = tx.send((head, String::from_utf8(body).unwrap()));
        });
        (url, rx)
    }

    fn has_curl() -> bool {
        crate::update::tool("curl").arg("--version").stdout(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    #[test]
    fn real_curl_delivers_the_request_intact() {
        if !has_curl() {
            return;
        }
        let (url, seen) = serve_once(
            200,
            r#"{"content":[{"type":"text","text":"F4XYZ DE F4ABC = GM OM = KN"}],"stop_reason":"end_turn"}"#,
        );
        let req = request();
        assert_eq!(complete_at(&url, " sk-ant-test-123 ", &req).unwrap(), "F4XYZ DE F4ABC = GM OM = KN");
        let (head, sent) = seen.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(head.starts_with("post /v1/messages"), "{head}");
        assert!(head.contains("x-api-key: sk-ant-test-123\r\n"), "{head}");
        assert!(head.contains("anthropic-version: 2026-10-21\r\n"), "{head}");
        assert!(head.contains("content-type: application/json\r\n"), "{head}");
        // Guillemets, barres obliques inverses, accents et retours à la ligne
        // traversent la configuration de curl sans être altérés.
        assert_eq!(serde_json::from_str::<Value>(&sent).unwrap(), body(&req));

        let (url, _seen) = serve_once(401, r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#);
        assert_eq!(complete_at(&url, "bad", &req), Err(Error::Key));
        // Personne à l'écoute : erreur de réseau, pas de panique.
        assert_eq!(complete_at("http://127.0.0.1:9/v1/messages", "k", &req), Err(Error::Network));
    }
}
