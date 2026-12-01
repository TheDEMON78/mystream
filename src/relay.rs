//! Multistream intégré : le recodage en Rust de l'application Restream.
//!
//! Le live n'est encodé qu'une fois. FFmpeg envoie le flux (FLV) à MyStream,
//! qui le recopie vers chaque plateforme (Twitch, Kick, YouTube…) par un petit
//! FFmpeg « -c copy » par destination : aucun réencodage, et une plateforme
//! qui tombe ne coupe pas les autres. Chaque relais se reconnecte tout seul
//! (attente croissante, comme Restream), et reprend sur une image clé.
//!
//! Les adresses rtmps:// (Kick, Facebook) passent par un tunnel TLS local
//! (rustls) : FFmpeg parle en clair au tunnel, qui chiffre vers la plateforme.

use crate::model::Destination;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BASE_DELAY: Duration = Duration::from_secs(3);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// Un relais resté en direct plus longtemps repart de zéro sur le compteur d'échecs.
const STABLE: Duration = Duration::from_secs(30);
/// Au-delà, on arrête les tentatives automatiques (clé ou adresse sans doute fausse).
const MAX_FAILURES: u32 = 6;
/// Environ 5 secondes de flux d'avance par relais avant de le resynchroniser.
const QUEUE: usize = 1500;
/// Retard au-delà duquel une plateforme saute des images (comme le seuil d'OBS).
const LATE: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Connecting,
    Live,
    Retrying,
    GaveUp,
    Stopped,
}

#[derive(Clone, Debug)]
pub struct DestStatus {
    pub label: String,
    pub state: State,
    pub reason: Option<String>,
    pub kbps: f32,
    pub live_since: Option<Instant>,
    pub reconnects: u32,
    pub retry_at: Option<Instant>,
    /// Débit de l'encodage envoyé à cette plateforme (kb/s).
    pub source_kbps: f32,
    /// Reprises sur image clé après des images perdues (envoi trop lent vers la plateforme).
    pub resyncs: u32,
}

impl DestStatus {
    pub fn text(&self) -> String {
        match self.state {
            State::Connecting => "Connexion…".into(),
            State::Live => {
                let sent = if self.source_kbps > 0.0 { format!("{:.0} / {:.0} kb/s envoyés", self.kbps, self.source_kbps) } else { format!("{:.0} kb/s envoyés", self.kbps) };
                if self.resyncs > 0 { format!("En direct · {sent} · {} saut(s) d'images", self.resyncs) } else { format!("En direct · {sent}") }
            }
            State::Retrying => {
                let s = self.retry_at.map(|t| t.saturating_duration_since(Instant::now()).as_secs()).unwrap_or(0);
                format!("Nouvelle tentative dans {s} s")
            }
            State::GaveUp => "Arrêté après plusieurs échecs".into(),
            State::Stopped => "Arrêté".into(),
        }
    }
}

/// Une balise FLV (audio, vidéo ou métadonnées).
#[derive(Clone)]
struct Tag {
    kind: u8,
    ts: u32,
    data: Arc<[u8]>,
    /// Image clé vidéo (point de départ possible d'un relais).
    key: bool,
    /// Arrivée de l'encodeur : sert à mesurer le retard d'une plateforme.
    at: Instant,
}

/// Ce qu'un relais doit recevoir avant les images : métadonnées et configurations des codecs.
#[derive(Default)]
struct Cache {
    meta: Option<Tag>,
    video_cfg: Option<Tag>,
    audio_cfg: Option<Tag>,
}

struct Slot {
    status: Arc<Mutex<DestStatus>>,
    retry: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

/// Répartiteur : reçoit le flux encodé et le recopie vers chaque destination.
pub struct Hub {
    slots: Vec<Slot>,
    stop: Arc<AtomicBool>,
    /// Débit produit par l'encodeur (kb/s), à envoyer à chaque plateforme.
    source_kbps: Arc<Mutex<f32>>,
}

impl Hub {
    /// `listener` : port local sur lequel FFmpeg (l'encodeur) envoie son flux FLV.
    pub fn start(listener: TcpListener, dests: Vec<Destination>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cache = Arc::new(Mutex::new(Cache::default()));
        let mut slots = Vec::new();
        let mut senders = Vec::new();
        for d in dests {
            let (tx, rx) = bounded::<Tag>(QUEUE);
            let lost = Arc::new(AtomicBool::new(false));
            let status = Arc::new(Mutex::new(DestStatus {
                label: d.label(),
                state: State::Connecting,
                reason: None,
                kbps: 0.0,
                live_since: None,
                reconnects: 0,
                retry_at: None,
                source_kbps: 0.0,
                resyncs: 0,
            }));
            let slot = Slot { status: status.clone(), retry: Arc::new(AtomicBool::new(false)), child: Arc::new(Mutex::new(None)) };
            let relay = Relay { dest: d, rx, cache: cache.clone(), lost: lost.clone(), status, retry: slot.retry.clone(), child: slot.child.clone(), stop: stop.clone(), tls_error: Default::default() };
            std::thread::spawn(move || relay.run());
            senders.push((tx, lost));
            slots.push(slot);
        }
        let stop2 = stop.clone();
        let source_kbps = Arc::new(Mutex::new(0.0f32));
        let src2 = source_kbps.clone();
        std::thread::spawn(move || {
            if let Err(e) = read_flv(listener, &cache, &senders, &stop2, &src2) {
                log::warn!("Multistream : flux interrompu ({e})");
            }
            // Fin du flux : les relais terminent proprement (les canaux se ferment).
        });
        Self { slots, stop, source_kbps }
    }

    pub fn source_kbps(&self) -> f32 {
        *self.source_kbps.lock()
    }

    pub fn statuses(&self) -> Vec<DestStatus> {
        let src = self.source_kbps();
        self.slots
            .iter()
            .map(|s| {
                let mut st = s.status.lock().clone();
                st.source_kbps = src;
                st
            })
            .collect()
    }

    /// Relance tout de suite une destination en attente ou abandonnée.
    pub fn retry(&self, index: usize) {
        if let Some(s) = self.slots.get(index) {
            s.retry.store(true, Ordering::Relaxed);
        }
    }

    /// Arrêt forcé (l'arrêt normal passe par la fin du flux).
    pub fn kill(&self) {
        self.stop.store(true, Ordering::Relaxed);
        for s in &self.slots {
            if let Some(c) = s.child.lock().as_mut() {
                let _ = c.kill();
            }
        }
    }
}

/// Les relais de tous les encodages (un par débit différent).
pub struct Relays {
    hubs: Vec<Hub>,
}

impl Relays {
    pub fn new(hubs: Vec<Hub>) -> Self {
        Self { hubs }
    }

    pub fn statuses(&self) -> Vec<DestStatus> {
        self.hubs.iter().flat_map(|h| h.statuses()).collect()
    }

    pub fn retry(&self, mut index: usize) {
        for h in &self.hubs {
            let n = h.slots.len();
            if index < n {
                return h.retry(index);
            }
            index -= n;
        }
    }

    pub fn kill(&self) {
        for h in &self.hubs {
            h.kill();
        }
    }
}

fn read_exact_or_end(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    match r.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// Lit le FLV de l'encodeur balise par balise et le distribue.
fn read_flv(listener: TcpListener, cache: &Mutex<Cache>, senders: &[(Sender<Tag>, Arc<AtomicBool>)], stop: &AtomicBool, kbps: &Mutex<f32>) -> std::io::Result<()> {
    let mut window = (Instant::now(), 0usize);
    let (sock, _) = listener.accept()?;
    let mut r = BufReader::with_capacity(1 << 20, sock);
    let mut head = [0u8; 9];
    if !read_exact_or_end(&mut r, &mut head)? {
        return Ok(());
    }
    if &head[..3] != b"FLV" {
        return Err(std::io::Error::other("ce n'est pas du FLV"));
    }
    let offset = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) as usize;
    let mut skip = vec![0u8; offset.saturating_sub(9) + 4]; // reste de l'en-tête + taille de balise précédente
    if !read_exact_or_end(&mut r, &mut skip)? {
        return Ok(());
    }
    let mut th = [0u8; 11];
    let mut prev = [0u8; 4];
    while !stop.load(Ordering::Relaxed) {
        if !read_exact_or_end(&mut r, &mut th)? {
            return Ok(());
        }
        let kind = th[0] & 0x1f;
        let size = u32::from_be_bytes([0, th[1], th[2], th[3]]) as usize;
        let ts = u32::from_be_bytes([th[7], th[4], th[5], th[6]]);
        let mut data = vec![0u8; size];
        if !read_exact_or_end(&mut r, &mut data)? || !read_exact_or_end(&mut r, &mut prev)? {
            return Ok(());
        }
        let video_cfg = kind == 9 && size >= 2 && data[0] & 0x0f == 7 && data[1] == 0;
        let audio_cfg = kind == 8 && size >= 2 && data[0] >> 4 == 10 && data[1] == 0;
        let key = kind == 9 && size >= 1 && data[0] >> 4 == 1 && !video_cfg;
        window.1 += size + 15;
        let el = window.0.elapsed();
        if el >= Duration::from_secs(2) {
            *kbps.lock() = window.1 as f32 * 8.0 / 1000.0 / el.as_secs_f32();
            window = (Instant::now(), 0);
        }
        let tag = Tag { kind, ts, data: data.into(), key, at: Instant::now() };
        {
            let mut c = cache.lock();
            if kind == 18 {
                c.meta = Some(Tag { ts: 0, ..tag.clone() });
            } else if video_cfg {
                c.video_cfg = Some(Tag { ts: 0, ..tag.clone() });
            } else if audio_cfg {
                c.audio_cfg = Some(Tag { ts: 0, ..tag.clone() });
            }
        }
        for (tx, lost) in senders {
            if tx.try_send(tag.clone()).is_err() {
                lost.store(true, Ordering::Relaxed); // relais en retard : il reprendra sur une image clé
            }
        }
    }
    Ok(())
}

fn write_tag(w: &mut impl Write, t: &Tag, ts: u32) -> std::io::Result<()> {
    let n = t.data.len() as u32;
    let s = n.to_be_bytes();
    let tsb = ts.to_be_bytes();
    w.write_all(&[t.kind, s[1], s[2], s[3], tsb[1], tsb[2], tsb[3], tsb[0], 0, 0, 0])?;
    w.write_all(&t.data)?;
    w.write_all(&(n + 11).to_be_bytes())
}

struct Relay {
    dest: Destination,
    rx: Receiver<Tag>,
    cache: Arc<Mutex<Cache>>,
    lost: Arc<AtomicBool>,
    status: Arc<Mutex<DestStatus>>,
    retry: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    tls_error: Arc<Mutex<Option<String>>>,
}

enum End {
    /// Le flux de l'encodeur est terminé : arrêt normal.
    Finished,
    Failed(String),
}

impl Relay {
    fn run(self) {
        let mut failures = 0u32;
        let mut first = true;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            {
                let mut s = self.status.lock();
                s.state = State::Connecting;
                s.retry_at = None;
                if !first {
                    s.reconnects += 1;
                }
            }
            first = false;
            let started = Instant::now();
            let log = Arc::new(Mutex::new(VecDeque::new()));
            let end = self.session(&log);
            let was_live = self.status.lock().live_since.take().is_some();
            self.status.lock().kbps = 0.0;
            if let Some(mut c) = self.child.lock().take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            let reason = match end {
                End::Finished => {
                    self.status.lock().state = State::Stopped;
                    return;
                }
                End::Failed(r) => r,
            };
            let lines: Vec<String> = log.lock().iter().cloned().collect();
            let reason = match self.tls_error.lock().take() {
                Some(e) => format!("Connexion sécurisée (rtmps) refusée : {e}"),
                None => classify(&lines).map(String::from).unwrap_or(reason),
            };
            log::warn!("Multistream {} : {reason} — {}", self.dest.label(), lines.last().map(String::as_str).unwrap_or(""));
            if was_live && started.elapsed() > STABLE {
                failures = 0;
            }
            failures += 1;
            let wait = if failures >= MAX_FAILURES { None } else { Some((BASE_DELAY * 2u32.pow(failures - 1)).min(MAX_DELAY)) };
            {
                let mut s = self.status.lock();
                s.reason = Some(reason);
                s.state = if wait.is_some() { State::Retrying } else { State::GaveUp };
                s.retry_at = wait.map(|w| Instant::now() + w);
            }
            // Attente : on vide la file pour ne pas retenir le flux, et on écoute « Réessayer ».
            let until = wait.map(|w| Instant::now() + w);
            loop {
                if self.retry.swap(false, Ordering::Relaxed) {
                    failures = 0;
                    break;
                }
                if until.is_some_and(|t| Instant::now() >= t) {
                    break;
                }
                match self.rx.recv_timeout(Duration::from_millis(200)) {
                    Err(RecvTimeoutError::Disconnected) => {
                        self.status.lock().state = State::Stopped;
                        return;
                    }
                    _ => continue,
                }
            }
        }
        self.status.lock().state = State::Stopped;
    }

    /// Une connexion : lance FFmpeg vers la plateforme et lui passe le flux jusqu'à la fin ou l'erreur.
    fn session(&self, log: &Arc<Mutex<VecDeque<String>>>) -> End {
        let mut stdin = match self.spawn(log) {
            Ok(x) => x,
            Err(e) => return End::Failed(e),
        };
        let exited = || self.child.lock().as_mut().is_none_or(|c| matches!(c.try_wait(), Ok(Some(_))));
        let mut base: Option<u32> = None;
        let mut need_key = true;
        let mut checked = Instant::now();
        let mut window = (Instant::now(), 0usize);
        loop {
            let el = window.0.elapsed();
            if el >= Duration::from_secs(2) {
                self.status.lock().kbps = window.1 as f32 * 8.0 / 1000.0 / el.as_secs_f32();
                window = (Instant::now(), 0);
            }
            if checked.elapsed() > Duration::from_millis(500) {
                checked = Instant::now();
                if exited() {
                    return End::Failed("La plateforme a coupé la connexion.".into());
                }
            }
            let tag = match self.rx.recv_timeout(Duration::from_millis(500)) {
                Ok(t) => t,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    // Fin du live : FFmpeg termine proprement la connexion.
                    drop(stdin);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        if exited() {
                            return End::Finished;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    return End::Finished; // FFmpeg est arrêté de force par l'appelant
                }
            };
            // Comme OBS : une plateforme en retard de plus de 0,7 s (connexion qui ne suit
            // pas) saute des images jusqu'à la prochaine image clé ; le son continue.
            let late = tag.kind == 9 && base.is_some() && !need_key && tag.at.elapsed() > LATE;
            if self.lost.swap(false, Ordering::Relaxed) || late {
                need_key = true;
                let n = {
                    let mut s = self.status.lock();
                    s.resyncs += 1;
                    s.resyncs
                };
                if n <= 3 || n % 20 == 0 {
                    log::warn!("Multistream {} : envoi trop lent, images sautées (saut n° {n})", self.dest.label());
                }
            }
            if need_key && !tag.key {
                // Au démarrage on attend la première image clé ; ensuite, seul l'image attend.
                if base.is_none() || tag.kind == 9 {
                    continue;
                }
            } else if need_key {
                need_key = false;
                if base.is_none() {
                    base = Some(tag.ts);
                    // En-tête FLV, puis métadonnées et configuration des codecs.
                    let c = self.cache.lock();
                    let init: Vec<Tag> = [&c.meta, &c.video_cfg, &c.audio_cfg].into_iter().flatten().cloned().collect();
                    drop(c);
                    let mut buf = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
                    for t in &init {
                        let _ = write_tag(&mut buf, t, 0);
                    }
                    if stdin.write_all(&buf).is_err() {
                        return End::Failed("La plateforme a refusé la connexion.".into());
                    }
                }
            }
            let b = base.unwrap_or(0);
            if tag.ts < b {
                continue; // son légèrement antérieur à l'image clé de départ
            }
            if write_tag(&mut stdin, &tag, tag.ts - b).is_err() {
                return End::Failed("La plateforme a coupé la connexion.".into());
            }
            window.1 += tag.data.len() + 15;
        }
    }

    fn spawn(&self, log: &Arc<Mutex<VecDeque<String>>>) -> Result<ChildStdin, String> {
        let url = self.dest.url();
        let mut args: Vec<String> = ["-hide_banner", "-v", "info", "-stats_period", "2", "-f", "flv", "-i", "pipe:0", "-c", "copy", "-f", "flv"]
            .into_iter()
            .map(String::from)
            .collect();
        let target = if let Some(rest) = url.strip_prefix("rtmps://") {
            let (hostport, path) = rest.split_once('/').unwrap_or((rest, ""));
            let (host, port) = match hostport.rsplit_once(':') {
                Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse::<u16>().unwrap()),
                _ => (hostport.to_string(), 443),
            };
            let local = tls_bridge(host.clone(), port, self.tls_error.clone()).map_err(|e| format!("Tunnel sécurisé impossible : {e}"))?;
            let app = path.split('/').next().unwrap_or("");
            args.extend(["-rtmp_tcurl".to_string(), format!("rtmps://{host}:{port}/{app}")]);
            format!("rtmp://127.0.0.1:{local}/{path}")
        } else {
            url.clone()
        };
        args.push(target);
        let mut child = crate::output::ffmpeg_command()
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("FFmpeg introuvable ({e})"))?;
        crate::perf::boost_child(&child);
        let stdin = child.stdin.take().ok_or("FFmpeg sans entrée")?;
        let err = child.stderr.take().ok_or("FFmpeg sans sortie")?;
        let (status, log) = (self.status.clone(), log.clone());
        let secret = Some(self.dest.key.trim().to_string()).filter(|k| k.len() >= 6).unwrap_or_default();
        std::thread::spawn(move || {
            let mut r = BufReader::new(err);
            let mut buf = Vec::new();
            // FFmpeg sépare ses lignes de progression par \r.
            while r.read_until(b'\r', &mut buf).map(|n| n > 0).unwrap_or(false) {
                for line in String::from_utf8_lossy(&buf).split(['\r', '\n']).filter(|l| !l.trim().is_empty()) {
                    let line = if secret.is_empty() { line.to_string() } else { line.replace(&secret, "***") };
                    let mut s = status.lock();
                    if s.state == State::Connecting && line.contains("Stream mapping") {
                        s.state = State::Live;
                        s.reason = None;
                        s.live_since = Some(Instant::now());
                    }
                    drop(s);
                    let mut l = log.lock();
                    l.push_back(line);
                    if l.len() > 40 {
                        l.pop_front();
                    }
                }
                buf.clear();
            }
        });
        log::info!("Multistream {} : relais lancé vers {}", self.dest.label(), url.replace(self.dest.key.trim(), "***"));
        *self.child.lock() = Some(child); // gardé pour l'arrêt forcé
        Ok(stdin)
    }
}

/// Messages d'erreur FFmpeg reconnus (vérifiés par Restream sur de vrais cas).
fn classify(lines: &[String]) -> Option<&'static str> {
    let text = lines.iter().rev().take(30).map(String::as_str).collect::<Vec<_>>().join("\n").to_lowercase();
    const PATTERNS: [(&[&str], &str); 5] = [
        (&["failed to resolve hostname", "name or service not known", "nodename nor servname", "no such host"], "Serveur introuvable : vérifiez l'adresse du serveur."),
        (&["connection refused"], "Connexion refusée par le serveur."),
        (&["timed out", "network is unreachable"], "Délai de connexion dépassé (problème réseau)."),
        (&["tunnel sécurisé"], "La connexion sécurisée (rtmps) a échoué."),
        (&["handshake", "broken pipe", "connection reset", "end of file", "error number -10053", "error number -10054", "i/o error", "input/output error"], "Connexion coupée par le serveur : la clé de stream est probablement invalide."),
    ];
    PATTERNS.iter().find(|(keys, _)| keys.iter().any(|k| text.contains(k))).map(|(_, r)| *r)
}

/* Tunnel TLS ------------------------------------------------------------ */

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        #[allow(unused_mut)]
        let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // Essais seulement : autorité de certification supplémentaire (réseau filtré).
        #[cfg(test)]
        if let Ok(f) = std::env::var("MYSTREAM_TEST_CA") {
            use rustls::pki_types::pem::PemObject as _;
            for c in rustls::pki_types::CertificateDer::pem_file_iter(f).into_iter().flatten().flatten() {
                let _ = roots.add(c);
            }
        }
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocoles TLS")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

/// Ouvre un port local : la première connexion reçue est chiffrée vers `host:port`.
pub fn tls_bridge(host: String, port: u16, error: Arc<Mutex<Option<String>>>) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let local = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let plain = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => return,
            }
        };
        if let Err(e) = pump_tls(plain, &host, port) {
            log::info!("Tunnel TLS vers {host}:{port} fermé ({e})");
            *error.lock() = Some(e.to_string());
        }
    });
    Ok(local)
}

fn pump_tls(plain: TcpStream, host: &str, port: u16) -> std::io::Result<()> {
    plain.set_nonblocking(false)?;
    let _ = plain.set_nodelay(true);
    let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("adresse introuvable"))?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
    let _ = tcp.set_nodelay(true);
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(std::io::Error::other)?;
    let mut conn = rustls::ClientConnection::new(tls_config(), name).map_err(std::io::Error::other)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    let conn = Arc::new(Mutex::new(conn));
    let closed = Arc::new(AtomicBool::new(false));

    // Plateforme -> FFmpeg.
    let (mut tcp_r, mut tcp_w, mut plain_w) = (tcp.try_clone()?, tcp.try_clone()?, plain.try_clone()?);
    let (c2, closed2) = (conn.clone(), closed.clone());
    let down = std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        let mut out = vec![0u8; 64 * 1024];
        loop {
            let n = match tcp_r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let mut data = &buf[..n];
            // Déchiffrement sous verrou, écriture vers FFmpeg après : l'envoi n'attend jamais FFmpeg.
            let mut plain_out = Vec::new();
            {
                let mut c = c2.lock();
                while !data.is_empty() {
                    if c.read_tls(&mut data).is_err() || c.process_new_packets().is_err() {
                        closed2.store(true, Ordering::Relaxed);
                        break;
                    }
                    loop {
                        match c.reader().read(&mut out) {
                            Ok(0) => break,
                            Ok(m) => plain_out.extend_from_slice(&out[..m]),
                            Err(_) => break, // WouldBlock : plus rien à lire pour l'instant
                        }
                    }
                }
                while c.wants_write() {
                    if c.write_tls(&mut tcp_w).is_err() {
                        break;
                    }
                }
            }
            if !plain_out.is_empty() && plain_w.write_all(&plain_out).is_err() {
                closed2.store(true, Ordering::Relaxed);
            }
            if closed2.load(Ordering::Relaxed) {
                break;
            }
        }
        closed2.store(true, Ordering::Relaxed);
        let _ = plain_w.shutdown(std::net::Shutdown::Both);
    });

    // FFmpeg -> plateforme.
    let mut plain_r = plain;
    let mut buf = vec![0u8; 64 * 1024];
    while !closed.load(Ordering::Relaxed) {
        let n = match plain_r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut c = conn.lock();
        if c.writer().write_all(&buf[..n]).is_err() {
            break;
        }
        while c.wants_write() {
            if c.write_tls(&mut tcp).is_err() {
                closed.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    conn.lock().send_close_notify();
    let _ = conn.lock().write_tls(&mut tcp);
    let _ = tcp.shutdown(std::net::Shutdown::Both);
    let _ = down.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnait_les_erreurs() {
        let l = vec!["[tcp @ 0x1] Failed to resolve hostname foo.invalid: Name or service not known".to_string()];
        assert_eq!(classify(&l), Some("Serveur introuvable : vérifiez l'adresse du serveur."));
        assert!(classify(&["Connection refused".to_string()]).unwrap().contains("refusée"));
        assert!(classify(&["tout va bien".to_string()]).is_none());
    }

    #[test]
    fn balise_flv() {
        let t = Tag { kind: 9, ts: 0x0102_0304, data: Arc::from(vec![0x17u8, 1, 0, 0, 0]), key: true, at: Instant::now() };
        let mut v = Vec::new();
        write_tag(&mut v, &t, t.ts).unwrap();
        assert_eq!(&v[..11], &[9, 0, 0, 5, 0x02, 0x03, 0x04, 0x01, 0, 0, 0]);
        assert_eq!(&v[v.len() - 4..], &16u32.to_be_bytes());
    }
}

#[cfg(test)]
mod essai {
    use super::*;

    /// Essai réel avec FFmpeg : deux serveurs RTMP locaux et une destination injoignable.
    #[test]
    #[ignore]
    fn relaie_vers_plusieurs_serveurs() {
        let dir = std::env::temp_dir().join("mystream-relais");
        let _ = std::fs::create_dir_all(&dir);
        let mut servers = Vec::new();
        let mut dests = Vec::new();
        for (i, port) in [19351u16, 19352].into_iter().enumerate() {
            let out = dir.join(format!("sortie{i}.flv"));
            let _ = std::fs::remove_file(&out);
            servers.push(
                crate::output::ffmpeg_command()
                    .args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/app/cle{i}"), "-c", "copy", "-y"])
                    .arg(&out)
                    .spawn()
                    .unwrap(),
            );
            dests.push(Destination { platform: "custom".into(), name: format!("Local {i}"), server: format!("rtmp://127.0.0.1:{port}/app"), key: format!("cle{i}"), enabled: true, video_bitrate: 0 });
        }
        dests.push(Destination { platform: "custom".into(), name: "Mort".into(), server: "rtmp://127.0.0.1:19359/app".into(), key: "x".into(), enabled: true, video_bitrate: 0 });
        std::thread::sleep(Duration::from_millis(800));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hub = Hub::start(listener, dests);
        let mut enc = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30", "-f", "lavfi", "-i", "sine=f=440:r=48000"])
            .args(["-t", "8", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-c:a", "aac", "-flvflags", "no_duration_filesize", "-f", "flv"])
            .arg(format!("tcp://127.0.0.1:{port}"))
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(5));
        let st = hub.statuses();
        for s in &st {
            eprintln!("{} : {:?} {} {:?}", s.label, s.state, s.text(), s.reason);
        }
        assert_eq!(st[0].state, State::Live);
        assert_eq!(st[1].state, State::Live);
        assert!(matches!(st[2].state, State::Retrying | State::Connecting));
        enc.wait().unwrap();
        std::thread::sleep(Duration::from_secs(4));
        for s in hub.statuses() {
            eprintln!("fin {} : {:?}", s.label, s.state);
        }
        for mut s in servers {
            let _ = s.wait();
        }
        for i in 0..2 {
            let probe = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-show_entries", "format=duration:stream=codec_name", "-of", "csv=p=0"])
                .arg(dir.join(format!("sortie{i}.flv")))
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&probe.stdout).to_string();
            eprintln!("sortie{i} : {text}");
            assert!(text.contains("h264") && text.contains("aac"));
            let dur: f32 = text.lines().last().unwrap_or("0").trim().parse().unwrap_or(0.0);
            assert!(dur > 6.0, "durée {dur}");
        }
    }
}

#[cfg(test)]
mod essai_tls {
    #[test]
    #[ignore]
    fn tunnel_tls() {
        use std::io::{Read, Write};
        let port = super::tls_bridge("example.com".into(), 443, Default::default()).unwrap();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        eprintln!("{}", &out[..out.len().min(200)]);
        assert!(out.starts_with("HTTP/1.1"));
    }
}

#[cfg(test)]
mod essai_rtmps {
    use super::*;

    #[test]
    #[ignore]
    fn relaie_en_rtmps() {
        let dir = std::env::var("MYSTREAM_TEST_DIR").unwrap();
        let out = format!("{dir}/rtmps.flv");
        let _ = std::fs::remove_file(&out);
        let mut server = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i", "rtmp://127.0.0.1:19353/app/secret", "-c", "copy", "-y", &out])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        // Terminaison TLS devant le serveur RTMP (FFmpeg ne sait pas recevoir en rtmps).
        let _tls = std::process::Command::new("python3").arg(format!("{dir}/tlsterm.py")).arg(format!("{dir}/c.pem")).arg(format!("{dir}/k.pem")).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(800));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = Destination { platform: "kick".into(), name: String::new(), server: "rtmps://localhost:19443".into(), key: "secret".into(), enabled: true, video_bitrate: 0 };
        assert_eq!(d.url(), "rtmps://localhost:19443/app/secret");
        let hub = Hub::start(listener, vec![d]);
        let mut enc = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30", "-f", "lavfi", "-i", "sine=f=440:r=48000"])
            .args(["-t", "6", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-c:a", "aac", "-f", "flv"])
            .arg(format!("tcp://127.0.0.1:{port}"))
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(4));
        let st = hub.statuses();
        eprintln!("{:?} {:?}", st[0].state, st[0].reason);
        assert_eq!(st[0].state, State::Live);
        enc.wait().unwrap();
        let _ = server.wait();
        let probe = std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", &out]).output().unwrap();
        let dur: f32 = String::from_utf8_lossy(&probe.stdout).trim().parse().unwrap_or(0.0);
        eprintln!("durée reçue : {dur}");
        assert!(dur > 5.0);
    }
}

#[cfg(test)]
mod essai_reconnexion {
    use super::*;

    #[test]
    #[ignore]
    fn se_reconnecte() {
        let dir = std::env::temp_dir().join("mystream-relais");
        let _ = std::fs::create_dir_all(&dir);
        let serveur = |n: u32| {
            let out = dir.join(format!("reco{n}.flv"));
            let _ = std::fs::remove_file(&out);
            let c = crate::output::ffmpeg_command()
                .args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i", "rtmp://127.0.0.1:19361/app/k", "-c", "copy", "-y"])
                .arg(&out)
                .spawn()
                .unwrap();
            (c, out)
        };
        let (mut s1, _) = serveur(1);
        std::thread::sleep(Duration::from_millis(600));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = Destination { platform: "custom".into(), name: "Local".into(), server: "rtmp://127.0.0.1:19361/app".into(), key: "k".into(), enabled: true, video_bitrate: 0 };
        let hub = Hub::start(listener, vec![d]);
        let mut enc = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30", "-f", "lavfi", "-i", "sine=f=440:r=48000"])
            .args(["-t", "16", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-c:a", "aac", "-f", "flv"])
            .arg(format!("tcp://127.0.0.1:{port}"))
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(hub.statuses()[0].state, State::Live);
        s1.kill().unwrap(); // la plateforme tombe
        let _ = s1.wait();
        std::thread::sleep(Duration::from_millis(1500));
        let st = hub.statuses()[0].clone();
        eprintln!("après coupure : {:?} {:?}", st.state, st.reason);
        assert_eq!(st.state, State::Retrying);
        let (mut s2, out2) = serveur(2); // elle revient
        std::thread::sleep(Duration::from_secs(5));
        let st = hub.statuses()[0].clone();
        eprintln!("après retour : {:?} reconnexions {}", st.state, st.reconnects);
        assert_eq!(st.state, State::Live);
        assert_eq!(st.reconnects, 1);
        enc.wait().unwrap();
        let _ = s2.wait();
        let probe = std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"]).arg(&out2).output().unwrap();
        let dur: f32 = String::from_utf8_lossy(&probe.stdout).trim().parse().unwrap_or(0.0);
        eprintln!("reçu après reconnexion : {dur} s");
        assert!(dur > 6.0);
    }
}

#[cfg(test)]
mod essai_qualite {
    use super::*;

    /// 1080p60 avec images B, 20 s : la sortie doit garder toutes les images, sans saut d'horodatage.
    #[test]
    #[ignore]
    fn flux_intact() {
        let dir = std::env::temp_dir().join("mystream-relais");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("qualite.flv");
        let src = dir.join("source.flv");
        let _ = std::fs::remove_file(&out);
        let mut server = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "warning", "-listen", "1", "-i", "rtmp://127.0.0.1:19371/app/k", "-c", "copy", "-y"])
            .arg(&out)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = Destination { platform: "custom".into(), name: "Local".into(), server: "rtmp://127.0.0.1:19371/app".into(), key: "k".into(), enabled: true, video_bitrate: 0 };
        let hub = Hub::start(listener, vec![d]);
        // Même flux envoyé au relais et gardé en fichier pour comparer.
        let mut enc = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi", "-i", "testsrc2=s=1920x1080:r=60", "-f", "lavfi", "-i", "sine=f=440:r=48000"])
            .args(["-t", "20", "-c:v", "libx264", "-preset", "ultrafast", "-bf", "2", "-g", "120", "-b:v", "6000k", "-c:a", "aac", "-b:a", "160k"])
            .args(["-flvflags", "no_duration_filesize", "-f", "tee", "-map", "0:v", "-map", "1:a"])
            .arg(format!("[f=flv:flvflags=no_duration_filesize]tcp://127.0.0.1:{port}|[f=flv]{}", src.display()))
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(12));
        eprintln!("source {:.0} kb/s, envoyé {:.0} kb/s", hub.source_kbps(), hub.statuses()[0].kbps);
        assert!((hub.statuses()[0].kbps - hub.source_kbps()).abs() < hub.source_kbps() * 0.2);
        enc.wait().unwrap();
        let _ = server.wait();
        eprintln!("{:?}", hub.statuses()[0]);
        let count = |f: &std::path::Path, stream: &str| {
            let o = std::process::Command::new("ffprobe").args(["-v", "error", "-select_streams", stream, "-show_entries", "packet=dts_time,flags", "-of", "csv=p=0"]).arg(f).output().unwrap();
            String::from_utf8_lossy(&o.stdout).lines().map(|l| l.split(',').next().unwrap_or("0").parse::<f64>().unwrap_or(-1.0)).collect::<Vec<_>>()
        };
        for s in ["v", "a"] {
            let a = count(&src, s);
            let b = count(&out, s);
            let max_gap = b.windows(2).map(|w| w[1] - w[0]).fold(0.0f64, f64::max);
            let back = b.windows(2).filter(|w| w[1] < w[0]).count();
            eprintln!("{s} : source {} paquets, relayé {} ; plus grand écart {max_gap:.3} s ; retours en arrière {back}", a.len(), b.len());
            assert!(b.len() + if s == "v" { 0 } else { 3 } >= a.len().saturating_sub(5));
            assert!(max_gap < 0.1);
            assert_eq!(back, 0);
        }
    }
}

#[cfg(test)]
mod essai_lent {
    use super::*;

    /// Connexion limitée à 3 Mb/s pour un flux de 6 Mb/s : la vidéo saute, le son passe en entier.
    #[test]
    #[ignore]
    fn connexion_lente() {
        let dir = std::env::var("MYSTREAM_TEST_DIR").unwrap();
        let out = format!("{dir}/lent.flv");
        let _ = std::fs::remove_file(&out);
        let mut server = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-listen", "1", "-i", "rtmp://127.0.0.1:19392/app/k", "-c", "copy", "-y", &out])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let _proxy = std::process::Command::new("python3").arg(format!("{dir}/throttle.py")).arg("375000").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = Destination { platform: "custom".into(), name: "Lent".into(), server: "rtmp://127.0.0.1:19391/app".into(), key: "k".into(), enabled: true, video_bitrate: 0 };
        let hub = Hub::start(listener, vec![d]);
        let mut enc = crate::output::ffmpeg_command()
            .args(["-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30", "-f", "lavfi", "-i", "sine=f=440:r=48000"])
            .args(["-t", "20", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-b:v", "6000k", "-maxrate", "6000k", "-bufsize", "6000k", "-c:a", "aac", "-f", "flv"])
            .arg(format!("tcp://127.0.0.1:{port}"))
            .spawn()
            .unwrap();
        enc.wait().unwrap();
        let st = hub.statuses()[0].clone();
        eprintln!("état : {:?}, {:.0} kb/s envoyés, {} sauts", st.state, st.kbps, st.resyncs);
        hub.kill();
        let _ = server.wait();
        let count = |s: &str| {
            let o = std::process::Command::new("ffprobe").args(["-v", "error", "-select_streams", s, "-show_entries", "packet=dts_time", "-of", "csv=p=0", &out]).output().unwrap();
            let v: Vec<f64> = String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect();
            v
        };
        let (v, a) = (count("v"), count("a"));
        let gap = a.windows(2).map(|w| w[1] - w[0]).fold(0.0f64, f64::max);
        eprintln!("reçu : {} images, {} paquets de son (plus grand trou de son {gap:.2} s)", v.len(), a.len());
        assert!(st.resyncs > 0);
        assert!(gap < 0.5, "le son doit rester continu");
    }
}
