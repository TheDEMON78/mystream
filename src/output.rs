//! Sorties : streaming (RTMP) et enregistrement, encodés par FFmpeg.
//!
//! La vidéo arrive déjà en NV12 (convertie par la carte graphique) : FFmpeg
//! la passe directement à l'encodeur matériel, sans conversion. Le son du
//! mixeur arrive par une connexion locale.

use crate::model::Settings;
use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Stream,
    Record,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Stream => "Le streaming",
            Kind::Record => "L'enregistrement",
        }
    }
}

/// Mesures envoyées par FFmpeg (-progress).
#[derive(Default, Clone)]
pub struct Stats {
    pub fps: f32,
    pub bitrate_kbps: f32,
    pub speed: f32,
    pub drops: u64,
    /// Périodes comblées en répétant l'image précédente.
    pub filled: u64,
    pub error: Option<String>,
    pub ended: bool,
}

pub struct Output {
    pub kind: Kind,
    pub encoder: String,
    pub file: Option<PathBuf>,
    pub started: Instant,
    pub stats: Arc<Mutex<Stats>>,
    /// Images et leur numéro de période (horloge de MyStream, pas celle de FFmpeg).
    video_tx: Option<Sender<(u64, Arc<Vec<u8>>)>>,
    clock: Instant,
    fps: u32,
    child: Arc<Mutex<Child>>,
    audio_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Multistream intégré : un relais par plateforme.
    pub relays: Option<Arc<crate::relay::Relays>>,
}

/// FFmpeg : à côté de l'application, sinon celui du système.
pub fn ffmpeg_path() -> PathBuf {
    if let Ok(p) = std::env::var("MYSTREAM_FFMPEG") {
        return p.into();
    }
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let local = dir.join(name);
        if local.exists() {
            return local;
        }
    }
    PathBuf::from(name)
}

#[cfg(test)]
pub fn ffmpeg_command() -> Command {
    command()
}

fn command() -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(ffmpeg_path());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW (pas de console) + ABOVE_NORMAL_PRIORITY_CLASS (garde la cadence en jeu).
        c.creation_flags(0x0800_0000 | crate::perf::child_flags());
    }
    c
}

/// Encodeurs matériels qui fonctionnent réellement sur ce PC (testés une fois), puis x264.
pub fn encoders() -> &'static [String] {
    static LIST: OnceLock<Vec<String>> = OnceLock::new();
    LIST.get_or_init(|| {
        let mut found: Vec<String> = ["h264_nvenc", "h264_qsv", "h264_amf", "h264_videotoolbox"]
            .iter()
            .filter(|enc| {
                command()
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        "color=black:s=256x144:r=30",
                        "-frames:v",
                        "5",
                        "-pix_fmt",
                        "nv12",
                        "-c:v",
                        enc,
                        "-f",
                        "null",
                        "-",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            })
            .map(|s| s.to_string())
            .collect();
        found.push("libx264".into());
        found
    })
}

pub fn encoder_label(enc: &str) -> &'static str {
    match enc {
        "auto" => "Automatique (le meilleur disponible)",
        "h264_nvenc" => "NVIDIA NVENC",
        "h264_qsv" => "Intel Quick Sync",
        "h264_amf" => "AMD AMF",
        "h264_videotoolbox" => "Apple VideoToolbox",
        _ => "Processeur (x264)",
    }
}

/// Arguments de l'encodeur vidéo, débit constant (réglages proches d'OBS « Qualité »).
/// Préréglages x264, du plus léger au plus soigné.
pub const PRESETS: [(&str, &str); 6] = [
    ("ultrafast", "ultrafast : le plus léger"),
    ("superfast", "superfast"),
    ("veryfast", "veryfast : recommandé"),
    ("faster", "faster"),
    ("fast", "fast"),
    ("medium", "medium : meilleure image, processeur très sollicité"),
];

/// `kick` : réglages officiels de Kick (profil Main, sans images B, comme le réglage
/// « Ultra Low Latency » qu'il recommande pour NVENC).
fn video_args(enc: &str, kbps: u32, fps: u32, preset: &str, kick: bool) -> Vec<String> {
    let preset = if PRESETS.iter().any(|(p, _)| *p == preset) { preset } else { "veryfast" };
    let rate = format!("{kbps}k");
    // Tampon (VBV) égal au débit, comme OBS et la recommandation d'Amazon IVS (Kick) :
    // débit régulier, sans pointes que la connexion ou la plateforme absorberaient mal.
    let buf = format!("{kbps}k");
    let gop = (fps * 2).to_string();
    let mut a: Vec<&str> = match enc {
        // Image clé toutes les 2 s exactement (pas d'image clé en plus aux changements de scène).
        "h264_nvenc" => vec![
            "-c:v",
            enc,
            "-preset",
            "p5",
            "-tune",
            "hq",
            "-rc",
            "cbr",
            "-multipass",
            "qres",
            "-spatial-aq",
            "1",
            "-bf",
            "2",
            "-no-scenecut",
            "1",
            "-profile:v",
            "high",
        ],
        "h264_qsv" => vec!["-c:v", enc, "-preset", "medium", "-profile:v", "high"],
        "h264_amf" => vec!["-c:v", enc, "-usage", "transcoding", "-quality", "quality", "-rc", "cbr", "-profile:v", "high"],
        "h264_videotoolbox" => vec!["-c:v", enc, "-realtime", "1"],
        // WebM : VP9 en temps réel (processeur).
        "libvpx-vp9" => vec!["-c:v", enc, "-deadline", "realtime", "-cpu-used", "8", "-row-mt", "1"],
        _ => vec!["-c:v", "libx264", "-preset", preset, "-tune", "zerolatency", "-profile:v", "high", "-sc_threshold", "0", "-keyint_min", &gop],
    };
    a.extend(["-b:v", &rate, "-maxrate", &rate, "-bufsize", &buf, "-g", &gop]);
    let mut a: Vec<String> = a.into_iter().map(String::from).collect();
    if kick && enc != "libvpx-vp9" && enc != "h264_videotoolbox" {
        for i in 0..a.len() {
            if a[i] == "-profile:v" {
                a[i + 1] = "main".into();
            }
            if a[i] == "-bf" {
                a[i + 1] = "0".into();
            }
        }
        if !a.iter().any(|x| x == "-profile:v") {
            a.extend(["-profile:v".into(), "main".into()]);
        }
        if !a.iter().any(|x| x == "-bf") {
            a.extend(["-bf".into(), "0".into()]);
        }
    }
    a
}

impl Output {
    /// Démarre une sortie. Pour le streaming via Restream, l'adresse est d'abord
    /// demandée à l'application Restream et le serveur RTMP vérifié (quelques secondes
    /// au plus : à appeler hors de l'interface).
    pub fn start(kind: Kind, s: &Settings, width: u32, height: u32, audio: Receiver<Arc<Vec<f32>>>) -> Result<Self> {
        let mut secret = s.stream.key.trim().to_string();
        let mut target = if kind == Kind::Stream && s.stream.service == "restream" {
            let (url, key) = crate::restream::ingest_url(&s.restream).map_err(|e| anyhow!(e))?;
            crate::restream::check_rtmp(&url).map_err(|e| anyhow!(e))?;
            secret = key;
            Some(url)
        } else {
            None
        };
        // Streaming : FFmpeg encode et envoie le flux à MyStream, qui l'envoie lui-même en
        // RTMP à chaque plateforme (une seule, ou plusieurs en multistream).
        let mut relays = None;
        let mut secrets: Vec<String> = Vec::new();
        let multi_target = if kind == Kind::Stream {
            let multi = s.stream.service == "multi";
            let mut dests = if multi {
                s.multistream.destinations.clone()
            } else if let Some(url) = target.take() {
                // Restream : adresse d'ingestion complète.
                let (server, key) = url.rsplit_once('/').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((url.clone(), String::new()));
                vec![crate::model::Destination { platform: "custom".into(), name: "Restream".into(), server, key, ..Default::default() }]
            } else {
                if s.stream.server.trim().is_empty() || s.stream.key.trim().is_empty() {
                    return Err(anyhow!("Serveur ou clé de stream manquant (Paramètres > Stream)."));
                }
                let mut d = crate::model::Destination::new(&s.stream.service);
                d.server = s.stream.server.trim().to_string();
                d.key = s.stream.key.trim().to_string();
                vec![d]
            };
            for d in dests.iter_mut().filter(|d| d.enabled && d.platform == "twitch" && d.key.trim().is_empty()) {
                if let Ok(k) = crate::accounts::twitch_stream_key() {
                    d.key = k; // clé lue sur le compte Twitch connecté
                }
            }
            // Kick change de serveur et de clé : avec le compte connecté, on prend toujours les actuels.
            if crate::accounts::account("kick").connected() {
                for d in dests.iter_mut().filter(|d| d.enabled && d.platform == "kick") {
                    match crate::accounts::kick_ingest() {
                        Ok((url, key)) => (d.server, d.key) = (url, key),
                        Err(e) => log::warn!("Kick : {e} (serveur et clé saisis utilisés)"),
                    }
                }
            }
            let ready: Vec<_> = dests.into_iter().filter(|d| d.ready()).collect();
            if ready.is_empty() && !multi {
                return Err(anyhow!("Serveur ou clé de stream manquant (Paramètres > Stream)."));
            }
            if ready.is_empty() {
                return Err(anyhow!("Aucune plateforme prête : activez au moins une destination avec son serveur et sa clé (Paramètres > Multistream)."));
            }
            secrets = ready.iter().map(|d| d.key.trim().to_string()).collect();
            // Un encodage par débit : les plateformes au même débit partagent le même flux.
            let mut groups: Vec<(u32, Vec<crate::model::Destination>)> = Vec::new();
            for d in ready {
                let kbps = d.bitrate(s.stream.video_bitrate);
                match groups.iter_mut().find(|(k, _)| *k == kbps) {
                    Some((_, g)) => g.push(d),
                    None => groups.push((kbps, vec![d])),
                }
            }
            let mut hubs = Vec::new();
            let mut targets = Vec::new();
            for (kbps, g) in groups {
                let names: Vec<String> = g.iter().map(|d| d.label()).collect();
                let listener = TcpListener::bind("127.0.0.1:0").context("port local pour le multistream")?;
                let port = listener.local_addr()?.port();
                // Encodage réservé à Kick : ses réglages officiels.
                let kick = g.iter().all(|d| d.platform == "kick");
                hubs.push(crate::relay::Hub::start(listener, g, kbps + s.stream.audio_bitrate));
                log::info!("Envoi à {kbps} kb/s vers : {}{}", names.join(", "), if kick { " (réglages Kick : profil Main, sans images B)" } else { "" });
                targets.push((kbps, format!("tcp://127.0.0.1:{port}"), kick));
            }
            relays = Some(Arc::new(crate::relay::Relays::new(hubs)));
            Some(targets)
        } else {
            None
        };
        let list = encoders();
        let wanted = &s.stream.encoder;
        let encoder = if wanted != "auto" && list.contains(wanted) { wanted.clone() } else { list[0].clone() };
        let fps = s.fps;

        // Son : FFmpeg se connecte à ce port local et reçoit le mixage en flottants 32 bits.
        let listener = TcpListener::bind("127.0.0.1:0").context("port local pour le son")?;
        let port = listener.local_addr()?.port();

        let mut args: Vec<String> =
            vec!["-hide_banner", "-nostdin", "-loglevel", "error", "-nostats", "-progress", "pipe:1"].into_iter().map(String::from).collect();
        let size = format!("{width}x{height}");
        // Vidéo : connexion locale à grand tampon (le tuyau standard de Windows ne passe
        // que 4 Ko à la fois, soit des dizaines de milliers d'allers-retours par seconde en 1080p).
        let video_listener = TcpListener::bind("127.0.0.1:0").context("port local pour la vidéo")?;
        let video_url = format!("tcp://127.0.0.1:{}?recv_buffer_size=16777216", video_listener.local_addr()?.port());
        let rate = fps.to_string();
        args.extend(["-f", "rawvideo", "-pix_fmt", "nv12", "-video_size", &size, "-framerate", &rate, "-i", &video_url].into_iter().map(String::from));
        let audio_url = format!("tcp://127.0.0.1:{port}");
        args.extend(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i", &audio_url].into_iter().map(String::from));
        args.extend(["-map", "0:v", "-map", "1:a"].into_iter().map(String::from));
        let mut extra: Vec<(u32, String, bool)> = Vec::new();
        let (target, file) = match kind {
            Kind::Stream => {
                let mut multi = multi_target.unwrap_or_default();
                let first = (!multi.is_empty()).then(|| multi.remove(0));
                extra = multi;
                args.extend(video_args(
                    &encoder,
                    first.as_ref().map(|f| f.0).unwrap_or(s.stream.video_bitrate),
                    fps,
                    &s.stream.preset,
                    first.as_ref().is_some_and(|f| f.2),
                ));
                match target.or(first.map(|f| f.1)) {
                    Some(url) => (url, None),
                    None => {
                        if s.stream.server.trim().is_empty() || s.stream.key.trim().is_empty() {
                            return Err(anyhow!("Serveur ou clé de stream manquant (Paramètres > Stream)."));
                        }
                        (format!("{}/{}", s.stream.server.trim_end_matches('/'), s.stream.key.trim()), None)
                    }
                }
            }
            Kind::Record => {
                let webm = s.record.format == "webm";
                args.extend(video_args(if webm { "libvpx-vp9" } else { &encoder }, s.record.video_bitrate, fps, &s.record.preset, false));
                let ext = match s.record.format.as_str() {
                    "mp4" => "mp4",
                    "webm" => "webm",
                    _ => "mkv",
                };
                let name = format!("{}.{ext}", chrono_like_now());
                let path = PathBuf::from(&s.record.folder).join(name);
                (path.to_string_lossy().into_owned(), Some(path))
            }
        };
        let ab = format!("{}k", if kind == Kind::Record { s.record.audio_bitrate } else { s.stream.audio_bitrate }.max(64));
        let webm = kind == Kind::Record && s.record.format == "webm";
        let common: Vec<String> = [
            "-pix_fmt",
            if webm { "yuv420p" } else { "nv12" },
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-c:a",
            if webm { "libopus" } else { "aac" },
            "-b:a",
            &ab,
            "-ar",
            "48000",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        args.extend(common.iter().cloned());
        match kind {
            Kind::Stream => args.extend(["-flvflags", "no_duration_filesize", "-f", "flv"].into_iter().map(String::from)),
            Kind::Record if file.as_ref().is_some_and(|f| f.extension().is_some_and(|e| e == "mp4")) => {
                args.extend(["-movflags", "+faststart"].into_iter().map(String::from))
            }
            Kind::Record if webm => args.extend(["-f", "webm"].into_iter().map(String::from)),
            Kind::Record => args.extend(["-f", "matroska"].into_iter().map(String::from)),
        }
        args.push(target);
        // Multistream : les autres débits, encodés à partir des mêmes images et du même son.
        for (kbps, url, kick) in &extra {
            args.extend(["-map", "0:v", "-map", "1:a"].into_iter().map(String::from));
            args.extend(video_args(&encoder, *kbps, fps, &s.stream.preset, *kick));
            args.extend(common.iter().cloned());
            args.extend(["-flvflags", "no_duration_filesize", "-f", "flv", url].into_iter().map(String::from));
        }

        let mut child = command().args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("FFmpeg introuvable")?;
        crate::perf::boost_child(&child);
        let stats = Arc::new(Mutex::new(Stats::default()));

        // Vidéo : tampon de 3 images. Chaque image porte son numéro de période, calculé
        // par MyStream au moment où elle est produite : une période sans image (PC en
        // retard, FFmpeg occupé) est comblée par l'image précédente. La vidéo garde
        // ainsi exactement le rythme du temps réel et du son, sans saccade.
        let clock = Instant::now();
        let (video_tx, video_rx) = bounded::<(u64, Arc<Vec<u8>>)>(6);
        let st = stats.clone();
        std::thread::spawn(move || {
            crate::perf::media_thread(crate::perf::Media::Capture);
            // FFmpeg se connecte en quelques instants ; s'il s'arrête avant, on abandonne.
            let _ = video_listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut stdin = loop {
                match video_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return,
                }
            };
            let _ = stdin.set_nonblocking(false);
            let _ = stdin.set_nodelay(true);
            let _ = socket2::SockRef::from(&stdin).set_send_buffer_size(16 << 20);
            let mut last: Option<(u64, Arc<Vec<u8>>)> = None;
            for (tick, frame) in video_rx {
                if let Some((m, prev)) = &last {
                    if tick <= *m {
                        continue;
                    }
                    let gap = tick - m - 1;
                    if gap > 0 {
                        st.lock().filled += gap;
                    }
                    for _ in 0..gap {
                        if stdin.write_all(prev).is_err() {
                            return;
                        }
                    }
                }
                if stdin.write_all(&frame).is_err() {
                    break;
                }
                last = Some((tick, frame));
            }
        });

        // Son.
        let audio_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = audio_stop.clone();
        std::thread::spawn(move || {
            crate::perf::media_thread(crate::perf::Media::ProAudio);
            let _ = listener.set_nonblocking(false);
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let _ = sock.set_nodelay(true);
            for block in audio {
                if stop2.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                if sock.write_all(bytemuck::cast_slice(&block)).is_err() {
                    break;
                }
            }
        });

        // Progression (stdout) et erreurs (stderr).
        let out = child.stdout.take().unwrap();
        let st = stats.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                let mut s = st.lock();
                match k {
                    "fps" => s.fps = v.trim().parse().unwrap_or(0.0),
                    "bitrate" => s.bitrate_kbps = v.trim().trim_end_matches("kbits/s").parse().unwrap_or(0.0),
                    "speed" => s.speed = v.trim().trim_end_matches('x').parse().unwrap_or(0.0),
                    "drop_frames" => s.drops = v.trim().parse().unwrap_or(0),
                    _ => {}
                }
            }
        });
        let mut err = child.stderr.take().unwrap();
        let st = stats.clone();
        let child = Arc::new(Mutex::new(child));
        let child2 = child.clone();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = err.read_to_string(&mut text);
            let status = child2.lock().wait().ok();
            let mut s = st.lock();
            s.ended = true;
            if !status.map(|s| s.success()).unwrap_or(false) {
                let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("FFmpeg s'est arrêté").to_string();
                s.error = Some(last);
            }
        });

        let mut line = args.join(" ");
        if !secret.is_empty() {
            line = line.replace(&secret, "***"); // jamais la clé de stream dans le journal
        }
        for k in secrets.iter().filter(|k| k.len() >= 6) {
            line = line.replace(k.as_str(), "***");
        }
        log::info!("{} démarré ({encoder}) : {line}", kind.label());
        Ok(Self { kind, encoder, file, started: Instant::now(), stats, video_tx: Some(video_tx), clock, fps: fps.max(1), child, audio_stop, relays })
    }

    /// Envoie une image NV12 ; renvoie false si FFmpeg est en retard (image perdue).
    pub fn push(&self, frame: Arc<Vec<u8>>) -> bool {
        let tick = (self.clock.elapsed().as_secs_f64() * self.fps as f64).round() as u64;
        self.video_tx.as_ref().map(|tx| tx.try_send((tick, frame)).is_ok()).unwrap_or(false)
    }

    pub fn ended(&self) -> bool {
        self.stats.lock().ended
    }

    /// Arrêt propre : FFmpeg termine le fichier (en-têtes, index) avant de quitter.
    pub fn stop(mut self) {
        self.video_tx.take();
        self.audio_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let child = self.child.clone();
        let relays = self.relays.take();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if let Ok(Some(_)) = child.lock().try_wait() {
                    break;
                }
                if Instant::now() > deadline {
                    let _ = child.lock().kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // Les relais finissent d'envoyer puis ferment ; au-delà de 6 s, arrêt forcé.
            if let Some(h) = relays {
                let end = Instant::now() + Duration::from_secs(6);
                while Instant::now() < end && h.statuses().iter().any(|s| s.state != crate::relay::State::Stopped) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                h.kill();
            }
        });
    }
}

/// Horodatage local pour le nom des enregistrements (AAAA-MM-JJ HH-MM-SS).
fn chrono_like_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    local_date(secs)
}

/// Date locale « AAAA-MM-JJ HH-MM-SS » d'un horodatage Unix.
pub fn local_date(secs: i64) -> String {
    let offset = local_offset_secs();
    let t = secs + offset;
    let days = t.div_euclid(86400);
    let rem = t.rem_euclid(86400);
    // Conversion jours -> date civile (algorithme de Howard Hinnant).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}-{:02}-{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(windows)]
fn local_offset_secs() -> i64 {
    #[repr(C)]
    struct Tzi {
        bias: i32,
        _rest: [u8; 168],
    }
    unsafe extern "system" {
        fn GetTimeZoneInformation(tzi: *mut Tzi) -> u32;
    }
    let mut tzi = Tzi { bias: 0, _rest: [0; 168] };
    let r = unsafe { GetTimeZoneInformation(&mut tzi) };
    // Biais en minutes (UTC = local + biais) ; l'heure d'été ajoute -60 min quand elle est active.
    let mut bias = tzi.bias as i64;
    if r == 2 {
        bias -= 60;
    }
    -bias * 60
}

#[cfg(not(windows))]
fn local_offset_secs() -> i64 {
    0
}
