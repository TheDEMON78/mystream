//! Envoi RTMP fait par MyStream (comme OBS, qui n'utilise pas FFmpeg pour
//! envoyer) : chaque message part tout de suite (TCP_NODELAY), avec un grand
//! tampon d'envoi. Le FFmpeg qui relayait chaque plateforme envoyait en petits
//! morceaux, ce que Windows (accusés de réception retardés) bride fortement.
//!
//! Séquence de publication classique (celle d'OBS et des encodeurs FMLE) :
//! poignée de main, connect, releaseStream, FCPublish, createStream, publish,
//! puis @setDataFrame (métadonnées) et les messages audio et vidéo.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const OUT_CHUNK: usize = 4096;
/// Canaux (chunk streams) : contrôle, commandes, publication et métadonnées, son, image.
const CS_CONTROL: u8 = 2;
const CS_COMMAND: u8 = 3;
const CS_STREAM: u8 = 5;
const CS_AUDIO: u8 = 4;
const CS_VIDEO: u8 = 6;

/* AMF0 -------------------------------------------------------------------- */

#[derive(Clone, Debug, PartialEq)]
pub enum Amf {
    Num(f64),
    Bool(bool),
    Str(String),
    Obj(Vec<(String, Amf)>),
    Null,
    Undefined,
}

impl Amf {
    fn encode(&self, o: &mut Vec<u8>) {
        match self {
            Amf::Num(n) => {
                o.push(0);
                o.extend(n.to_be_bytes());
            }
            Amf::Bool(b) => o.extend([1, *b as u8]),
            Amf::Str(s) => {
                o.push(2);
                o.extend((s.len() as u16).to_be_bytes());
                o.extend(s.as_bytes());
            }
            Amf::Obj(props) => {
                o.push(3);
                for (k, v) in props {
                    o.extend((k.len() as u16).to_be_bytes());
                    o.extend(k.as_bytes());
                    v.encode(o);
                }
                o.extend([0, 0, 9]);
            }
            Amf::Null => o.push(5),
            Amf::Undefined => o.push(6),
        }
    }

    fn get(&self, key: &str) -> Option<&Amf> {
        match self {
            Amf::Obj(p) => p.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn str(&self) -> Option<&str> {
        match self {
            Amf::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if b.len() < n {
        return None;
    }
    let (x, rest) = b.split_at(n);
    *b = rest;
    Some(x)
}

fn decode_props(b: &mut &[u8]) -> Option<Vec<(String, Amf)>> {
    let mut props = Vec::new();
    loop {
        let len = u16::from_be_bytes(take(b, 2)?.try_into().ok()?) as usize;
        if len == 0 {
            if take(b, 1)? == [9] {
                return Some(props);
            }
            return None;
        }
        let k = String::from_utf8_lossy(take(b, len)?).into_owned();
        props.push((k, decode(b)?));
    }
}

pub fn decode(b: &mut &[u8]) -> Option<Amf> {
    let marker = take(b, 1)?[0];
    Some(match marker {
        0 => Amf::Num(f64::from_be_bytes(take(b, 8)?.try_into().ok()?)),
        1 => Amf::Bool(take(b, 1)?[0] != 0),
        2 => {
            let len = u16::from_be_bytes(take(b, 2)?.try_into().ok()?) as usize;
            Amf::Str(String::from_utf8_lossy(take(b, len)?).into_owned())
        }
        3 => Amf::Obj(decode_props(b)?),
        5 => Amf::Null,
        6 => Amf::Undefined,
        8 => {
            take(b, 4)?;
            Amf::Obj(decode_props(b)?)
        }
        10 => {
            let n = u32::from_be_bytes(take(b, 4)?.try_into().ok()?);
            for _ in 0..n {
                decode(b)?;
            }
            Amf::Undefined
        }
        11 => {
            take(b, 10)?;
            Amf::Undefined
        }
        12 => {
            let len = u32::from_be_bytes(take(b, 4)?.try_into().ok()?) as usize;
            Amf::Str(String::from_utf8_lossy(take(b, len)?).into_owned())
        }
        _ => return None,
    })
}

fn command(name: &str, txn: f64, args: &[Amf]) -> Vec<u8> {
    let mut o = Vec::new();
    Amf::Str(name.into()).encode(&mut o);
    Amf::Num(txn).encode(&mut o);
    for a in args {
        a.encode(&mut o);
    }
    o
}

/* Messages ---------------------------------------------------------------- */

/// Découpe un message en morceaux (en-tête complet, puis en-têtes d'une octet).
fn chunks(out: &mut Vec<u8>, csid: u8, ts: u32, typ: u8, sid: u32, payload: &[u8]) {
    let ext = ts >= 0xFF_FFFF;
    let t = if ext { 0xFF_FFFF } else { ts };
    out.push(csid & 0x3f);
    out.extend(&t.to_be_bytes()[1..]);
    out.extend(&(payload.len() as u32).to_be_bytes()[1..]);
    out.push(typ);
    out.extend(sid.to_le_bytes());
    if ext {
        out.extend(ts.to_be_bytes());
    }
    for (i, part) in payload.chunks(OUT_CHUNK).enumerate() {
        if i > 0 {
            out.push(0xC0 | (csid & 0x3f));
            if ext {
                out.extend(ts.to_be_bytes());
            }
        }
        out.extend(part);
    }
}

/// Lecture des messages du serveur (réponses, contrôle).
struct Reader<R: Read> {
    r: R,
    chunk: usize,
    chans: HashMap<u32, Chan>,
    received: u64,
    window: u64,
    acked: u64,
}

#[derive(Default)]
struct Chan {
    ts: u32,
    delta: u32,
    len: usize,
    typ: u8,
    sid: u32,
    ext: bool,
    buf: Vec<u8>,
}

impl<R: Read> Reader<R> {
    fn new(r: R) -> Self {
        Self { r, chunk: 128, chans: HashMap::new(), received: 0, window: 2_500_000, acked: 0 }
    }

    fn bytes(&mut self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut v = vec![0; n];
        self.r.read_exact(&mut v)?;
        self.received += n as u64;
        Ok(v)
    }

    fn u24(b: &[u8]) -> u32 {
        u32::from_be_bytes([0, b[0], b[1], b[2]])
    }

    /// Message complet suivant : (type, contenu).
    fn message(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        loop {
            let b0 = self.bytes(1)?[0];
            let fmt = b0 >> 6;
            let csid = match b0 & 0x3f {
                0 => 64 + self.bytes(1)?[0] as u32,
                1 => {
                    let b = self.bytes(2)?;
                    64 + b[0] as u32 + b[1] as u32 * 256
                }
                c => c as u32,
            };
            let head = self.bytes([11, 7, 3, 0][fmt as usize])?;
            let mut ch = self.chans.remove(&csid).unwrap_or_default();
            let starting = ch.buf.is_empty();
            if fmt <= 2 {
                let t = Self::u24(&head[0..3]);
                ch.ext = t == 0xFF_FFFF;
                if fmt == 0 {
                    ch.ts = t;
                    ch.delta = 0;
                } else {
                    ch.delta = t;
                }
                if fmt <= 1 {
                    ch.len = Self::u24(&head[3..6]) as usize;
                    ch.typ = head[6];
                }
                if fmt == 0 {
                    ch.sid = u32::from_le_bytes([head[7], head[8], head[9], head[10]]);
                }
            }
            if ch.ext {
                let e = self.bytes(4)?;
                let v = u32::from_be_bytes([e[0], e[1], e[2], e[3]]);
                if fmt == 0 {
                    ch.ts = v;
                } else if fmt <= 2 {
                    ch.delta = v;
                }
            }
            if starting && fmt != 0 {
                ch.ts = ch.ts.wrapping_add(ch.delta);
            }
            let n = (ch.len - ch.buf.len()).min(self.chunk);
            let part = self.bytes(n)?;
            ch.buf.extend(part);
            if ch.buf.len() >= ch.len {
                let msg = std::mem::take(&mut ch.buf);
                let typ = ch.typ;
                self.chans.insert(csid, ch);
                if typ == 1 && msg.len() >= 4 {
                    self.chunk = (u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]) & 0x7fff_ffff).max(1) as usize;
                } else if typ == 5 && msg.len() >= 4 {
                    self.window = u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]).max(1) as u64;
                }
                return Ok((typ, msg));
            }
            self.chans.insert(csid, ch);
        }
    }

    /// Accusé de réception à envoyer au serveur, quand sa fenêtre est atteinte.
    fn ack(&mut self) -> Option<u32> {
        (self.received - self.acked >= self.window).then(|| {
            self.acked = self.received;
            self.received as u32
        })
    }
}

/* Publication ------------------------------------------------------------- */

pub struct Target {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub app: String,
    pub key: String,
    pub tc_url: String,
}

/// rtmp[s]://hôte[:port]/application/clé
pub fn parse(url: &str) -> Result<Target, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("rtmps://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("rtmp://") {
        (false, r)
    } else {
        return Err("L'adresse doit commencer par rtmp:// ou rtmps://".into());
    };
    let (hostport, path) = rest.split_once('/').ok_or("Adresse incomplète : il manque l'application et la clé.")?;
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (hostport.to_string(), if tls { 443 } else { 1935 }),
    };
    let (app, key) = path.rsplit_once('/').ok_or("Adresse incomplète : il manque la clé de stream.")?;
    let scheme = if tls { "rtmps" } else { "rtmp" };
    Ok(Target { tc_url: format!("{scheme}://{hostport}/{app}"), host, port, tls, app: app.into(), key: key.into() })
}

pub struct Publisher {
    w: Arc<Mutex<TcpStream>>,
    kbps: u32,
    adjusted: Mutex<Instant>,
    sid: u32,
    closed: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

fn io_error(e: &std::io::Error, host: &str) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionRefused => format!("Connexion refusée par le serveur {host}."),
        TimedOut | WouldBlock => format!("Le serveur {host} ne répond pas (délai dépassé)."),
        ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => {
            "Connexion coupée par la plateforme : la clé de stream est probablement invalide.".into()
        }
        _ => format!("Erreur réseau : {e}"),
    }
}

impl Publisher {
    /// Se connecte et commence la publication. `tls_error` reçoit l'erreur du tunnel rtmps.
    pub fn connect(url: &str, tls_error: Arc<Mutex<Option<String>>>, kbps: u32) -> Result<Self, String> {
        let t = parse(url)?;
        let addr = if t.tls {
            let port = crate::relay::tls_bridge(t.host.clone(), t.port, tls_error, kbps).map_err(|e| format!("Tunnel sécurisé impossible : {e}"))?;
            std::net::SocketAddr::from(([127, 0, 0, 1], port))
        } else {
            resolve(&t.host, t.port).ok_or_else(|| format!("Serveur introuvable : {} (vérifiez l'adresse).", t.host))?
        };
        let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| io_error(&e, &t.host))?;
        log::info!("RTMP : connexion à {} ({addr}{})", t.host, if t.tls { ", via le tunnel sécurisé" } else { "" });
        tune(&sock, kbps);
        sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
        sock.set_write_timeout(Some(Duration::from_secs(30))).ok();
        let mut w = sock.try_clone().map_err(|e| e.to_string())?;
        let mut r = Reader::new(BufReader::new(sock.try_clone().map_err(|e| e.to_string())?));
        let err = |e: std::io::Error| io_error(&e, &t.host);

        // Poignée de main : C0 C1, puis S0 S1 S2, puis C2 (écho de S1).
        let mut c1 = vec![0u8; 1536];
        let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
        for b in c1.iter_mut().skip(8) {
            // xorshift : octets pseudo-aléatoires (le serveur ne les vérifie pas).
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let mut c0c1 = vec![3u8];
        c0c1.extend(&c1);
        w.write_all(&c0c1).map_err(err)?;
        let s0s1 = r.bytes(1 + 1536).map_err(err)?;
        if s0s1[0] != 3 {
            return Err(format!("Le serveur {} ne parle pas RTMP.", t.host));
        }
        w.write_all(&s0s1[1..]).map_err(err)?;
        r.bytes(1536).map_err(err)?; // S2
        r.received = 0;

        let mut out = Vec::new();
        chunks(&mut out, CS_CONTROL, 0, 1, 0, &(OUT_CHUNK as u32).to_be_bytes());
        let app = Amf::Obj(vec![
            ("app".into(), Amf::Str(t.app.clone())),
            ("type".into(), Amf::Str("nonprivate".into())),
            ("flashVer".into(), Amf::Str("FMLE/3.0 (compatible; FMSc/1.0)".into())),
            ("swfUrl".into(), Amf::Str(t.tc_url.clone())),
            ("tcUrl".into(), Amf::Str(t.tc_url.clone())),
        ]);
        chunks(&mut out, CS_COMMAND, 0, 20, 0, &command("connect", 1.0, &[app]));
        w.write_all(&out).map_err(err)?;

        // Réponses du serveur jusqu'au début de la publication.
        let mut sid = None;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if Instant::now() > deadline {
                return Err(format!("Le serveur {} n'a pas accepté la publication à temps.", t.host));
            }
            let (typ, msg) = r.message().map_err(err)?;
            if let Some(n) = r.ack() {
                let mut o = Vec::new();
                chunks(&mut o, CS_CONTROL, 0, 3, 0, &n.to_be_bytes());
                w.write_all(&o).map_err(err)?;
            }
            match typ {
                4 if msg.len() >= 6 && msg[0..2] == [0, 6] => {
                    // Ping du serveur : réponse avec la même valeur.
                    let mut o = Vec::new();
                    let mut p = vec![0, 7];
                    p.extend(&msg[2..6]);
                    chunks(&mut o, CS_CONTROL, 0, 4, 0, &p);
                    w.write_all(&o).map_err(err)?;
                }
                20 => {
                    let mut b = msg.as_slice();
                    let name = decode(&mut b).and_then(|a| a.str().map(String::from)).unwrap_or_default();
                    let txn = match decode(&mut b) {
                        Some(Amf::Num(n)) => n,
                        _ => 0.0,
                    };
                    let _cmd_obj = decode(&mut b);
                    let info = decode(&mut b);
                    let describe = |info: &Option<Amf>| {
                        info.as_ref()
                            .and_then(|i| i.get("description").and_then(Amf::str).or(i.get("code").and_then(Amf::str)))
                            .unwrap_or("refus sans explication")
                            .to_string()
                    };
                    match name.as_str() {
                        "_error" => return Err(format!("La plateforme a refusé : {}", describe(&info))),
                        "_result" if txn == 1.0 => {
                            let key = Amf::Str(t.key.clone());
                            let mut o = Vec::new();
                            chunks(&mut o, CS_COMMAND, 0, 20, 0, &command("releaseStream", 2.0, &[Amf::Null, key.clone()]));
                            chunks(&mut o, CS_COMMAND, 0, 20, 0, &command("FCPublish", 3.0, &[Amf::Null, key]));
                            chunks(&mut o, CS_COMMAND, 0, 20, 0, &command("createStream", 4.0, &[Amf::Null]));
                            w.write_all(&o).map_err(err)?;
                        }
                        "_result" if txn == 4.0 => {
                            let id = match info {
                                Some(Amf::Num(n)) => n as u32,
                                _ => 1,
                            };
                            sid = Some(id);
                            let mut o = Vec::new();
                            let args = [Amf::Null, Amf::Str(t.key.clone()), Amf::Str("live".into())];
                            chunks(&mut o, CS_STREAM, 0, 20, id, &command("publish", 5.0, &args));
                            w.write_all(&o).map_err(err)?;
                        }
                        "onStatus" => {
                            let code = info.as_ref().and_then(|i| i.get("code").and_then(Amf::str)).unwrap_or("").to_string();
                            if code == "NetStream.Publish.Start" {
                                break;
                            }
                            if code.contains("BadName") || code.contains("Rejected") || code.contains("Failed") || code.contains("Error") {
                                return Err(format!("La plateforme a refusé la publication ({}) : vérifiez la clé de stream.", describe(&info)));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        let sid = sid.unwrap_or(1);
        sock.set_read_timeout(None).ok();

        // Après la publication : on lit et on répond au serveur (pings, accusés).
        let w = Arc::new(Mutex::new(w));
        let closed = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (w2, closed2, error2, host) = (w.clone(), closed.clone(), error.clone(), t.host.clone());
        std::thread::spawn(move || {
            loop {
                let (typ, msg) = match r.message() {
                    Ok(m) => m,
                    Err(e) => {
                        if !closed2.swap(true, Ordering::Relaxed) {
                            *error2.lock() = Some(io_error(&e, &host));
                        }
                        return;
                    }
                };
                let mut o = Vec::new();
                if let Some(n) = r.ack() {
                    chunks(&mut o, CS_CONTROL, 0, 3, 0, &n.to_be_bytes());
                }
                if typ == 4 && msg.len() >= 6 && msg[0..2] == [0, 6] {
                    let mut p = vec![0, 7];
                    p.extend(&msg[2..6]);
                    chunks(&mut o, CS_CONTROL, 0, 4, 0, &p);
                }
                if typ == 20 {
                    let mut b = msg.as_slice();
                    let name = decode(&mut b).and_then(|a| a.str().map(String::from)).unwrap_or_default();
                    let _ = (decode(&mut b), decode(&mut b));
                    let info = decode(&mut b);
                    let code = info.as_ref().and_then(|i| i.get("code").and_then(Amf::str)).unwrap_or("").to_string();
                    if name == "onStatus" && (code.contains("Failed") || code.contains("Rejected") || code.contains("Unpublish")) {
                        *error2.lock() = Some(format!("La plateforme a arrêté la publication ({code})."));
                        closed2.store(true, Ordering::Relaxed);
                    }
                }
                if !o.is_empty() && w2.lock().write_all(&o).is_err() {
                    closed2.store(true, Ordering::Relaxed);
                    return;
                }
            }
        });
        Ok(Self { w, kbps, adjusted: Mutex::new(Instant::now()), sid, closed, error })
    }

    /// Envoie une balise FLV (8 son, 9 image, 18 métadonnées) comme message RTMP.
    pub fn send(&self, kind: u8, ts: u32, data: &[u8]) -> Result<(), String> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(self.error.lock().clone().unwrap_or_else(|| "La plateforme a coupé la connexion.".into()));
        }
        let mut o = Vec::with_capacity(data.len() + 64);
        match kind {
            8 => chunks(&mut o, CS_AUDIO, ts, 8, self.sid, data),
            9 => chunks(&mut o, CS_VIDEO, ts, 9, self.sid, data),
            _ => {
                // Métadonnées : « @setDataFrame » devant « onMetaData ».
                let mut p = Vec::new();
                Amf::Str("@setDataFrame".into()).encode(&mut p);
                p.extend(data);
                chunks(&mut o, CS_STREAM, ts, 18, self.sid, &p);
            }
        }
        let mut w = self.w.lock();
        {
            let mut last = self.adjusted.lock();
            if last.elapsed() >= Duration::from_secs(1) {
                *last = Instant::now();
                adjust(&w, self.kbps);
            }
        }
        w.write_all(&o).map_err(|e| {
            self.closed.store(true, Ordering::Relaxed);
            io_error(&e, "")
        })
    }

    /// Tampon d'envoi actuel (octets), pour le journal.
    pub fn send_buffer(&self) -> usize {
        socket2::SockRef::from(&*self.w.lock()).send_buffer_size().unwrap_or(0)
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Fin du live : on prévient la plateforme puis on ferme.
    pub fn finish(self) {
        let mut o = Vec::new();
        chunks(&mut o, CS_COMMAND, 0, 20, 0, &command("FCUnpublish", 6.0, &[Amf::Null]));
        chunks(&mut o, CS_STREAM, 0, 20, self.sid, &command("deleteStream", 7.0, &[Amf::Null, Amf::Num(self.sid as f64)]));
        let w = self.w.lock();
        let _ = (&*w).write_all(&o);
        let _ = w.shutdown(std::net::Shutdown::Both);
    }
}

/// Adresse du serveur, IPv4 en priorité (comme OBS) : la route IPv6 de certains
/// fournisseurs vers les serveurs d'ingestion est bien plus lente.
pub fn resolve(host: &str, port: u16) -> Option<std::net::SocketAddr> {
    let all: Vec<_> = (host, port).to_socket_addrs().ok()?.collect();
    all.iter().find(|a| a.is_ipv4()).or(all.first()).copied()
}

/// Envoi immédiat (pas d'attente de Nagle) et tampon d'envoi adapté.
pub fn tune(sock: &TcpStream, kbps: u32) {
    let _ = sock.set_nodelay(true);
    adjust(sock, kbps);
}

/// Tampon d'envoi comme OBS : environ une seconde de flux (débit × 128 octets, au moins
/// 128 Ko) et, sous Windows, au moins la taille idéale que Windows calcule pour cette
/// connexion (« ideal send backlog »), réévaluée en cours de live.
pub fn adjust(sock: &TcpStream, kbps: u32) {
    let r = socket2::SockRef::from(sock);
    #[allow(unused_mut)]
    let mut want = (kbps as usize * 128).max(128 << 10);
    #[cfg(windows)]
    if let Some(isb) = ideal_send_backlog(sock) {
        want = want.max(isb);
    }
    if r.send_buffer_size().map(|c| c < want).unwrap_or(true) {
        let _ = r.set_send_buffer_size(want);
    }
}

#[cfg(windows)]
fn ideal_send_backlog(sock: &TcpStream) -> Option<usize> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{SOCKET, WSAIoctl};
    const SIO_IDEAL_SEND_BACKLOG_QUERY: u32 = 0x4004_747B;
    let (mut isb, mut ret) = (0u32, 0u32);
    let r = unsafe {
        WSAIoctl(
            SOCKET(sock.as_raw_socket() as usize),
            SIO_IDEAL_SEND_BACKLOG_QUERY,
            None,
            0,
            Some(&mut isb as *mut u32 as *mut core::ffi::c_void),
            4,
            &mut ret,
            None,
            None,
        )
    };
    (r == 0 && isb > 0).then_some(isb as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adresses() {
        let t = parse("rtmp://live.twitch.tv/app/live_123_abc").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.app.as_str(), t.key.as_str()), ("live.twitch.tv", 1935, "app", "live_123_abc"));
        assert_eq!(t.tc_url, "rtmp://live.twitch.tv/app");
        let k = parse("rtmps://x.global-contribute.live-video.net:443/app/sk_eu_1").unwrap();
        assert!(k.tls && k.port == 443 && k.app == "app" && k.key == "sk_eu_1");
        assert_eq!(parse("rtmps://live-api-s.facebook.com:443/rtmp/FB-1?s=2").unwrap().key, "FB-1?s=2");
    }

    #[test]
    fn amf_aller_retour() {
        let v = Amf::Obj(vec![("code".into(), Amf::Str("NetStream.Publish.Start".into())), ("n".into(), Amf::Num(3.0))]);
        let mut o = Vec::new();
        v.encode(&mut o);
        assert_eq!(decode(&mut o.as_slice()), Some(v));
    }

    #[test]
    fn decoupage() {
        let payload = vec![7u8; 5000];
        let mut o = Vec::new();
        chunks(&mut o, CS_VIDEO, 1000, 9, 1, &payload);
        // 12 octets d'en-tête, 4096 octets, 1 octet d'en-tête, 904 octets.
        assert_eq!(o.len(), 12 + 4096 + 1 + 904);
        let mut r = Reader::new(o.as_slice());
        r.chunk = OUT_CHUNK;
        let (typ, msg) = r.message().unwrap();
        assert_eq!((typ, msg.len()), (9, 5000));
    }
}
