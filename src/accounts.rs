//! Comptes Twitch et Kick du multistream intégré (recodage des API de
//! l'application Restream) : connexion OAuth depuis le navigateur, titre,
//! catégorie, spectateurs, et clé de stream Twitch lue automatiquement.
//!
//! Chaque plateforme demande une petite application développeur (Client ID
//! et Client Secret). L'adresse de retour est locale : MyStream écoute sur
//! http://localhost:17563/callback le temps de la connexion.

use crate::restream::PlatformInfo;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const REDIRECT_PORT: u16 = 17563;
pub const REDIRECT: &str = "http://localhost:17563/callback";
pub const PLATFORMS: [&str; 2] = ["twitch", "kick"];

const TWITCH_SCOPE: &str = "channel:manage:broadcast channel:read:stream_key user:read:chat";
const KICK_SCOPE: &str = "user:read channel:read channel:write streamkey:read";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub client_id: String,
    pub client_secret: String,
    access_token: String,
    refresh_token: String,
    /// Expiration du jeton (secondes Unix).
    expires_at: u64,
    user_id: String,
    /// Nom de la chaîne (login Twitch, slug Kick).
    pub login: String,
}

impl Account {
    pub fn connected(&self) -> bool {
        !self.access_token.is_empty()
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Store {
    twitch: Account,
    kick: Account,
}

impl Store {
    fn get(&mut self, p: &str) -> &mut Account {
        if p == "kick" { &mut self.kick } else { &mut self.twitch }
    }
}

fn path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("MyStream-natif").join("comptes.json")
}

fn store() -> &'static Mutex<Store> {
    static S: OnceLock<Mutex<Store>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()))
}

fn save(s: &Store) {
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(s) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

pub fn account(p: &str) -> Account {
    store().lock().get(p).clone()
}

/// Enregistre le Client ID et le Client Secret ; une autre application déconnecte le compte.
pub fn set_app(p: &str, id: &str, secret: &str) {
    let mut s = store().lock();
    let a = s.get(p);
    let (id, secret) = (id.trim().to_string(), secret.trim().to_string());
    if a.client_id == id && a.client_secret == secret {
        return;
    }
    if a.client_id != id {
        *a = Account::default();
    }
    a.client_id = id;
    a.client_secret = secret;
    save(&s);
}

pub fn disconnect(p: &str) {
    let (id, tok) = {
        let mut s = store().lock();
        let a = s.get(p);
        let t = (a.client_id.clone(), a.access_token.clone());
        *a = Account { client_id: a.client_id.clone(), client_secret: a.client_secret.clone(), ..Default::default() };
        save(&s);
        t
    };
    if tok.is_empty() {
        return;
    }
    // Révocation au mieux : un échec n'empêche pas la déconnexion locale.
    let kick = p == "kick";
    std::thread::spawn(move || {
        let _ = if kick {
            agent().post("https://id.kick.com/oauth/revoke").send_form([("token", tok.as_str()), ("token_hint_type", "access_token")])
        } else {
            agent().post("https://id.twitch.tv/oauth2/revoke").send_form([("client_id", id.as_str()), ("token", tok.as_str())])
        };
    });
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(10))).http_status_as_error(false).build().into()
}

/// Réponse HTTP : (code, JSON).
fn read(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<(u16, Value), String> {
    let mut r = resp.map_err(|e| format!("Connexion impossible ({e})"))?;
    let code = r.status().as_u16();
    let text = r.body_mut().read_to_string().unwrap_or_default();
    Ok((code, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

fn api_error(name: &str, code: u16, v: &Value) -> String {
    let detail = v["message"].as_str().or(v["error_description"].as_str()).or(v["error"].as_str()).unwrap_or("");
    match code {
        401 => format!("{name} : connexion expirée, reconnectez le compte (Paramètres > Multistream)."),
        403 => format!("{name} : autorisation manquante, reconnectez le compte. {detail}"),
        _ => format!("{name} a répondu {code}. {detail}"),
    }
}

fn name(p: &str) -> &'static str {
    if p == "kick" { "Kick" } else { "Twitch" }
}

/* Connexion OAuth -------------------------------------------------------- */

fn random_bytes() -> [u8; 32] {
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 32];
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        h.write_usize(i);
        h.write_u32(std::process::id());
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    out
}

fn b64url(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| decode(v)))
}

/// Attend le retour du navigateur sur l'adresse locale et renvoie la requête reçue.
fn wait_callback(state: &str, cancel: &std::sync::atomic::AtomicBool) -> Result<String, String> {
    let listeners: Vec<TcpListener> = ["127.0.0.1", "[::1]"].iter().filter_map(|h| TcpListener::bind(format!("{h}:{REDIRECT_PORT}")).ok()).collect();
    if listeners.is_empty() {
        return Err(format!("Le port {REDIRECT_PORT} est déjà utilisé : fermez l'autre connexion en cours."));
    }
    for l in &listeners {
        let _ = l.set_nonblocking(true);
    }
    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Connexion annulée.".into());
        }
        let Some(mut sock) = listeners.iter().find_map(|l| l.accept().ok().map(|(s, _)| s)) else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let _ = sock.set_nonblocking(false);
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = vec![0u8; 8192];
        let mut len = 0;
        while len < buf.len() {
            match sock.read(&mut buf[len..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    len += n;
                    if buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let req = String::from_utf8_lossy(&buf[..len]).to_string();
        let target = req.split_whitespace().nth(1).unwrap_or("").to_string();
        let Some(query) = target.strip_prefix("/callback?") else {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            continue;
        };
        let (ok, text) = if query_param(query, "state").as_deref() != Some(state) {
            (false, "Réponse inattendue : relancez la connexion depuis MyStream.".to_string())
        } else if let Some(e) = query_param(query, "error") {
            (false, format!("Connexion refusée ({}).", query_param(query, "error_description").unwrap_or(e)))
        } else {
            (true, "Compte connecté à MyStream. Vous pouvez fermer cet onglet.".to_string())
        };
        let page = format!(
            "<!doctype html><meta charset=utf-8><title>MyStream</title><body style=\"font-family:Segoe UI,sans-serif;background:#16161c;color:#eee;display:grid;place-items:center;height:90vh\"><h2>{text}</h2></body>"
        );
        let _ = sock.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len())
                .as_bytes(),
        );
        return if ok { query_param(query, "code").ok_or_else(|| "Code d'autorisation absent.".into()) } else { Err(text) };
    }
    Err("Délai dépassé : la connexion n'a pas été validée dans le navigateur.".into())
}

/// Connecte un compte : ouvre le navigateur, attend l'autorisation, enregistre les jetons.
/// Bloquant (jusqu'à 5 minutes) : à appeler dans un fil. Renvoie le nom de la chaîne.
pub fn connect(p: &str, open: impl Fn(&str), cancel: &std::sync::atomic::AtomicBool) -> Result<String, String> {
    let a = account(p);
    if a.client_id.is_empty() || a.client_secret.is_empty() {
        return Err(format!("Renseignez d'abord le Client ID et le Client Secret de votre application {}.", name(p)));
    }
    let state = b64url(&random_bytes()[..16]);
    let verifier = b64url(&random_bytes());
    let url = if p == "kick" {
        use sha2::Digest as _;
        let challenge = b64url(&sha2::Sha256::digest(verifier.as_bytes()));
        format!(
            "https://id.kick.com/oauth/authorize?client_id={}&response_type=code&redirect_uri={}&state={state}&scope={}&code_challenge={challenge}&code_challenge_method=S256",
            encode(&a.client_id),
            encode(REDIRECT),
            encode(KICK_SCOPE)
        )
    } else {
        format!(
            "https://id.twitch.tv/oauth2/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={state}&force_verify=true",
            encode(&a.client_id),
            encode(REDIRECT),
            encode(TWITCH_SCOPE)
        )
    };
    // L'écoute démarre avant d'ouvrir le navigateur.
    let (tx, rx) = crossbeam_channel::bounded(1);
    let st = state.clone();
    std::thread::scope(|sc| {
        sc.spawn(|| {
            let _ = tx.send(wait_callback(&st, cancel));
        });
        std::thread::sleep(Duration::from_millis(150));
        open(&url);
        let code = rx.recv().map_err(|_| "Connexion interrompue.".to_string())??;
        let mut form = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code),
            ("client_id", a.client_id.clone()),
            ("client_secret", a.client_secret.clone()),
            ("redirect_uri", REDIRECT.to_string()),
        ];
        if p == "kick" {
            form.push(("code_verifier", verifier.clone()));
        }
        let token_url = if p == "kick" { "https://id.kick.com/oauth/token" } else { "https://id.twitch.tv/oauth2/token" };
        let (code, v) = read(agent().post(token_url).send_form(form.iter().map(|(k, v)| (*k, v.as_str()))))?;
        if code >= 400 || v["access_token"].as_str().is_none() {
            return Err(format!("{} a refusé la connexion : {}", name(p), api_error(name(p), code, &v)));
        }
        {
            let mut s = store().lock();
            let acc = s.get(p);
            apply_token(acc, &v);
            save(&s);
        }
        let login = fetch_identity(p)?;
        Ok(login)
    })
}

fn apply_token(a: &mut Account, v: &Value) {
    a.access_token = v["access_token"].as_str().unwrap_or("").to_string();
    if let Some(r) = v["refresh_token"].as_str() {
        a.refresh_token = r.to_string();
    }
    a.expires_at = now() + v["expires_in"].as_u64().unwrap_or(3600);
}

/// Jeton valide (rafraîchi si besoin). Un seul rafraîchissement à la fois :
/// Kick invalide l'ancien jeton de rafraîchissement dès qu'il sert.
fn token(p: &str) -> Result<Account, String> {
    static REFRESH: Mutex<()> = Mutex::new(());
    let _guard = REFRESH.lock();
    let a = account(p);
    if !a.connected() {
        return Err(format!("{} n'est pas connecté.", name(p)));
    }
    if a.expires_at > now() + 60 {
        return Ok(a);
    }
    if a.refresh_token.is_empty() {
        return Err(format!("{} : connexion expirée, reconnectez le compte.", name(p)));
    }
    let url = if p == "kick" { "https://id.kick.com/oauth/token" } else { "https://id.twitch.tv/oauth2/token" };
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", a.refresh_token.as_str()),
        ("client_id", a.client_id.as_str()),
        ("client_secret", a.client_secret.as_str()),
    ];
    let (code, v) = read(agent().post(url).send_form(form))?;
    if code >= 400 || v["access_token"].as_str().is_none() {
        return Err(format!("{} : connexion expirée, reconnectez le compte (Paramètres > Multistream).", name(p)));
    }
    let mut s = store().lock();
    let acc = s.get(p);
    apply_token(acc, &v);
    let out = acc.clone();
    save(&s);
    Ok(out)
}

fn get(p: &str, url: &str) -> Result<Value, String> {
    let a = token(p)?;
    let mut r = agent().get(url).header("Authorization", format!("Bearer {}", a.access_token));
    if p == "twitch" {
        r = r.header("Client-Id", &a.client_id);
    }
    let (code, v) = read(r.call())?;
    if code >= 400 {
        return Err(api_error(name(p), code, &v));
    }
    Ok(v)
}

fn patch(p: &str, url: &str, body: Value) -> Result<(), String> {
    let a = token(p)?;
    let mut r = agent().patch(url).header("Authorization", format!("Bearer {}", a.access_token)).header("Content-Type", "application/json");
    if p == "twitch" {
        r = r.header("Client-Id", &a.client_id);
    }
    let (code, v) = read(r.send(body.to_string()))?;
    if code >= 400 {
        return Err(api_error(name(p), code, &v));
    }
    Ok(())
}

/// Kick renvoie un objet ou un tableau selon les appels.
fn first(v: &Value) -> &Value {
    if v["data"].is_array() { &v["data"][0] } else { &v["data"] }
}

/// Identifiant et nom de la chaîne du compte connecté.
fn fetch_identity(p: &str) -> Result<String, String> {
    let (id, login) = if p == "kick" {
        let v = get(p, "https://api.kick.com/public/v1/channels")?;
        let c = first(&v);
        (c["broadcaster_user_id"].as_u64().map(|n| n.to_string()).unwrap_or_default(), c["slug"].as_str().unwrap_or("").to_string())
    } else {
        let v = get(p, "https://api.twitch.tv/helix/users")?;
        let u = &v["data"][0];
        (u["id"].as_str().unwrap_or("").to_string(), u["login"].as_str().unwrap_or("").to_string())
    };
    let mut s = store().lock();
    let a = s.get(p);
    a.user_id = id;
    a.login = login.clone();
    save(&s);
    Ok(login)
}

fn twitch_id() -> Result<String, String> {
    let a = account("twitch");
    if a.user_id.is_empty() { fetch_identity("twitch").and_then(|_| Ok(account("twitch").user_id)) } else { Ok(a.user_id) }
}

/// Clé de stream du compte Twitch connecté.
pub fn twitch_stream_key() -> Result<String, String> {
    let id = twitch_id()?;
    let v = get("twitch", &format!("https://api.twitch.tv/helix/streams/key?broadcaster_id={id}"))?;
    v["data"][0]["stream_key"]
        .as_str()
        .filter(|k| !k.is_empty())
        .map(String::from)
        .ok_or_else(|| "Twitch n'a pas fourni la clé : reconnectez le compte.".into())
}

/// Serveur et clé de stream du compte Kick connecté (Kick les change souvent).
pub fn kick_ingest() -> Result<(String, String), String> {
    let v = get("kick", "https://api.kick.com/public/v1/channels")?;
    let st = &first(&v)["stream"];
    match (st["url"].as_str().filter(|u| !u.is_empty()), st["key"].as_str().filter(|k| !k.is_empty())) {
        (Some(u), Some(k)) => Ok((u.to_string(), k.to_string())),
        _ => Err("Kick n'a pas fourni le serveur et la clé : reconnectez le compte Kick.".into()),
    }
}

/* Titre, catégorie, spectateurs ------------------------------------------ */

fn info(p: &str) -> Result<PlatformInfo, String> {
    if p == "kick" {
        let v = get(p, "https://api.kick.com/public/v1/channels")?;
        let c = first(&v);
        let live = c["stream"]["is_live"].as_bool().unwrap_or(false);
        Ok(PlatformInfo {
            connected: true,
            title: c["stream_title"].as_str().unwrap_or("").into(),
            category: c["category"]["name"].as_str().unwrap_or("").into(),
            viewers: if live { c["stream"]["viewer_count"].as_u64() } else { None },
            error: None,
        })
    } else {
        let id = twitch_id()?;
        let v = get(p, &format!("https://api.twitch.tv/helix/channels?broadcaster_id={id}"))?;
        let c = &v["data"][0];
        let viewers = get(p, &format!("https://api.twitch.tv/helix/streams?user_id={id}")).ok().and_then(|s| s["data"][0]["viewer_count"].as_u64());
        Ok(PlatformInfo {
            connected: true,
            title: c["title"].as_str().unwrap_or("").into(),
            category: c["game_name"].as_str().unwrap_or("").into(),
            viewers,
            error: None,
        })
    }
}

/// État de chaque plateforme (non connectée = `connected: false`).
pub fn live_info() -> Vec<(String, PlatformInfo)> {
    PLATFORMS
        .iter()
        .map(|p| {
            let i = if !account(p).connected() {
                PlatformInfo::default()
            } else {
                info(p).unwrap_or_else(|e| PlatformInfo { connected: true, error: Some(e), ..Default::default() })
            };
            (p.to_string(), i)
        })
        .collect()
}

/// (identifiant, nom) des catégories d'une plateforme.
fn search(p: &str, query: &str) -> Result<Vec<(String, String)>, String> {
    let list = if p == "kick" {
        get(p, &format!("https://api.kick.com/public/v2/categories?name={}", encode(query)))?
    } else {
        get(p, &format!("https://api.twitch.tv/helix/search/categories?query={}&first=20", encode(query)))?
    };
    Ok(list["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    let id = c["id"].as_str().map(String::from).or_else(|| c["id"].as_u64().map(|n| n.to_string()))?;
                    Some((id, c["name"].as_str()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default())
}

fn connected() -> Vec<&'static str> {
    PLATFORMS.into_iter().filter(|p| account(p).connected()).collect()
}

/// Catégories proposées : avec deux comptes, seulement celles qui existent des deux côtés (mode unifié).
pub fn categories(query: &str) -> Result<Vec<String>, String> {
    let mut lists = Vec::new();
    for p in connected() {
        lists.push(search(p, query)?.into_iter().map(|(_, n)| n).collect::<Vec<_>>());
    }
    let Some(first) = lists.first().cloned() else {
        return Ok(Vec::new());
    };
    Ok(first.into_iter().filter(|n| lists.iter().all(|l| l.iter().any(|m| m.eq_ignore_ascii_case(n)))).collect())
}

/// Met à jour le titre et la catégorie sur chaque compte connecté.
pub fn update_info(title: &str, category: &str) -> Result<(), String> {
    let list = connected();
    if list.is_empty() {
        return Err("Connectez au moins un compte Twitch ou Kick (Paramètres > Multistream).".into());
    }
    let mut errors = Vec::new();
    for p in list {
        let cat = if category.trim().is_empty() {
            None
        } else {
            match search(p, category.trim()) {
                Ok(l) => match l.into_iter().find(|(_, n)| n.eq_ignore_ascii_case(category.trim())) {
                    Some((id, _)) => Some(id),
                    None => {
                        errors.push(format!("{} : catégorie « {} » introuvable", name(p), category.trim()));
                        continue;
                    }
                },
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            }
        };
        let r = if p == "kick" {
            let mut body = serde_json::json!({});
            if !title.trim().is_empty() {
                body["stream_title"] = title.trim().into();
            }
            if let Some(id) = cat {
                body["category_id"] = id.parse::<u64>().map(Value::from).unwrap_or(Value::from(id));
            }
            patch(p, "https://api.kick.com/public/v1/channels", body)
        } else {
            twitch_id().and_then(|id| {
                let mut body = serde_json::json!({});
                if !title.trim().is_empty() {
                    body["title"] = title.trim().into();
                }
                if let Some(c) = cat {
                    body["game_id"] = c.into();
                }
                patch(p, &format!("https://api.twitch.tv/helix/channels?broadcaster_id={id}"), body)
            })
        };
        if let Err(e) = r {
            errors.push(e);
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join(" · ")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adresses() {
        assert_eq!(encode("a b/é"), "a%20b%2F%C3%A9");
        assert_eq!(decode("a%20b+c%2F"), "a b c/");
        assert_eq!(query_param("code=x%2Dy&state=abc", "code").as_deref(), Some("x-y"));
        assert_eq!(query_param("code=x&state=abc", "state").as_deref(), Some("abc"));
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
    }

    /// Retour du navigateur simulé sur l'adresse locale.
    #[test]
    fn retour_du_navigateur() {
        use std::io::{Read, Write};
        let cancel = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            let h = sc.spawn(|| wait_callback("etat42", &cancel));
            std::thread::sleep(Duration::from_millis(300));
            let get = |path: &str| {
                let mut s = std::net::TcpStream::connect(("127.0.0.1", REDIRECT_PORT)).unwrap();
                s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes()).unwrap();
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
                out
            };
            assert!(get("/favicon.ico").starts_with("HTTP/1.1 404"));
            assert!(get("/callback?code=abc%2D1&state=etat42").contains("Compte connect"));
            assert_eq!(h.join().unwrap().unwrap(), "abc-1");
        });
    }
}
