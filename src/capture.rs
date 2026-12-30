//! Sources : captures (écran, fenêtre, jeu), image, couleur, texte, média,
//! caméra et son d'une application.
//!
//! Chaque source tient sa dernière image dans un `Slot`, lu par le
//! compositeur à chaque image du stream, et envoie son son éventuel à sa
//! piste du mixeur. Sous Windows, les captures passent par Windows Graphics
//! Capture (comme OBS), limitées à la cadence du stream, et le son d'une
//! fenêtre, d'un jeu ou d'une application par la capture WASAPI par processus.

use crate::audio::Track;
use crate::model::SourceKind;
use parking_lot::Mutex;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Image RGBA 8 bits, sans marge entre les lignes.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Numéro croissant : le compositeur ne renvoie l'image à la carte graphique que si elle a changé.
    pub seq: u64,
    /// Image restée sur la carte graphique (capture Windows) : `data` est alors vide.
    pub gpu: Option<Arc<GpuTex>>,
}

impl Frame {
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self { width, height, data, seq: next_seq(), gpu: None }
    }
}

/// Texture partagée entre la capture de Windows et le compositeur, sans passer
/// par le processeur (comme OBS). Le handle reste ouvert tant qu'une image s'y réfère.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct GpuTex {
    /// Handle NT de la texture partagée (Direct3D 11 → Direct3D 12).
    pub handle: isize,
    /// Identifiant unique de la texture (le compositeur garde la sienne ouverte).
    pub id: u64,
    /// Format : true = BGRA, false = RGBA.
    pub bgra: bool,
}

#[cfg(windows)]
impl Drop for GpuTex {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(self.handle as *mut core::ffi::c_void)) };
    }
}

/// Partage des images sur la carte graphique : actif si le réglage est coché et que
/// MyStream dessine avec Direct3D 12. Coupé tout seul si le compositeur n'arrive
/// pas à ouvrir une image partagée (retour à l'ancienne méthode).
pub static GPU_SHARE: AtomicBool = AtomicBool::new(false);

/// Dernière image d'une source, partagée entre la capture et le compositeur.
#[derive(Clone, Default)]
pub struct Slot(Arc<Mutex<Option<Arc<Frame>>>>);

impl Slot {
    pub fn get(&self) -> Option<Arc<Frame>> {
        self.0.lock().clone()
    }
    pub fn set(&self, f: Frame) {
        *self.0.lock() = Some(Arc::new(f));
    }
    #[allow(dead_code)] // utilisée par la capture de jeu (Windows)
    pub fn clear(&self) {
        *self.0.lock() = None;
    }
}

static SEQ: AtomicU64 = AtomicU64::new(1);
fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// État partagé d'une source en cours : arrêt, erreur, information, cadence mesurée.
#[derive(Default)]
pub struct Status {
    pub stop: AtomicBool,
    pub error: Mutex<Option<String>>,
    /// Information affichée sous la source (ex. jeu capturé).
    pub info: Mutex<Option<String>>,
    /// Images reçues pendant la dernière seconde.
    pub fps: Mutex<f32>,
    counter: Mutex<(u32, Option<Instant>)>,
    /// Processus FFmpeg de la source (média, caméra), arrêtés avec elle.
    children: Mutex<Vec<Child>>,
    /// La vidéo est arrivée à la fin (média lu une seule fois).
    pub ended: AtomicBool,
    /// Images ignorées (capture de l'écran du jeu pendant un Alt+Tab : la dernière image reste).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub paused: AtomicBool,
    /// Images capturées en alpha prémultiplié (fenêtre transparente) : à convertir.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub premultiplied: AtomicBool,
}

impl Status {
    fn frame(&self) {
        let mut c = self.counter.lock();
        let now = Instant::now();
        let start = *c.1.get_or_insert(now);
        c.0 += 1;
        let dt = now.duration_since(start).as_secs_f32();
        if dt >= 1.0 {
            *self.fps.lock() = c.0 as f32 / dt;
            *c = (0, Some(now));
        }
    }
    fn fail(&self, msg: String) {
        log::warn!("{msg}");
        *self.error.lock() = Some(msg);
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    fn adopt(&self, child: Child) {
        self.children.lock().push(child);
    }
}

/// Source en cours d'exécution.
pub struct Runtime {
    pub slot: Slot,
    pub status: Arc<Status>,
    kind: SourceKind,
}

impl Runtime {
    pub fn start(kind: &SourceKind, fps: u32, track: Option<Arc<Track>>, chat: &crate::chat::ChatHandle) -> Self {
        let slot = Slot::default();
        let status = Arc::new(Status::default());
        match kind {
            SourceKind::Color { rgba, width, height } => {
                let (w, h) = ((*width).max(1), (*height).max(1));
                let data = rgba.iter().copied().cycle().take((w * h * 4) as usize).collect();
                slot.set(Frame::new(w, h, data));
            }
            SourceKind::Image { path } if path.to_lowercase().ends_with(".gif") => start_gif(path.clone(), slot.clone(), status.clone()),
            SourceKind::Image { path } => match image::open(path) {
                Ok(img) => {
                    let img = img.to_rgba8();
                    slot.set(Frame::new(img.width(), img.height(), img.into_raw()));
                }
                Err(e) => status.fail(format!("Image illisible ({path}) : {e}")),
            },
            SourceKind::Text { text, size, rgba, background, mono, font, bold, italic, align, outline, outline_color, outline_size } => {
                slot.set(render_text(text, *size, *rgba, *background, *mono, font, *bold, *italic, align, outline.then_some((*outline_color, *outline_size))))
            }
            SourceKind::Media { path, looping } => start_media(path.clone(), *looping, slot.clone(), status.clone(), track),
            SourceKind::Camera { device, width, height, fps: cam_fps } => start_camera(device.clone(), *width, *height, *cam_fps, slot.clone(), status.clone()),
            SourceKind::Display { monitor, audio } => {
                platform::start_display(*monitor, fps, slot.clone(), status.clone());
                if *audio && let Some(t) = track {
                    platform::pc_audio(status.clone(), t);
                }
            }
            SourceKind::Window { title, class, exe, client_area, cursor, .. } => platform::start_window(
                WindowTarget { title: title.clone(), class: class.clone(), exe: exe.clone() },
                *client_area,
                *cursor,
                fps,
                slot.clone(),
                status.clone(),
                track,
            ),
            SourceKind::Game { method, .. } => platform::start_game(fps, method == "screen", slot.clone(), status.clone(), track),
            SourceKind::Chat(style) => crate::overlay::start(chat.clone(), style.clone(), slot.clone(), status.clone()),
            SourceKind::Browser { url, width, height, css, audio } => platform::start_browser(
                url.clone(),
                (*width).clamp(16, 3840),
                (*height).clamp(16, 2160),
                css.clone(),
                fps,
                slot.clone(),
                status.clone(),
                if *audio { track } else { None },
            ),
            SourceKind::AudioInput { device, noise_suppression } => {
                if let Some(t) = track {
                    let stop = Arc::new(AtomicBool::new(false));
                    crate::audio::start_input(device.clone(), *noise_suppression, t, stop.clone());
                    // Arrêtée avec la source.
                    let st = status.clone();
                    std::thread::spawn(move || {
                        while !st.stopped() {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        stop.store(true, Ordering::Relaxed);
                    });
                }
            }
            SourceKind::AppAudio { exe } => {
                if let Some(t) = track {
                    platform::start_app_audio(exe.clone(), status.clone(), t);
                }
            }
        }
        Self { slot, status, kind: kind.clone() }
    }

    pub fn kind(&self) -> &SourceKind {
        &self.kind
    }

    pub fn error(&self) -> Option<String> {
        self.status.error.lock().clone()
    }

    pub fn info(&self) -> Option<String> {
        self.status.info.lock().clone()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.status.stop.store(true, Ordering::Relaxed);
        for mut c in self.status.children.lock().drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/* GIF animé --------------------------------------------------------------- */

fn start_gif(path: String, slot: Slot, status: Arc<Status>) {
    use image::AnimationDecoder;
    std::thread::spawn(move || {
        let frames = std::fs::File::open(&path)
            .map_err(|e| e.to_string())
            .and_then(|f| image::codecs::gif::GifDecoder::new(std::io::BufReader::new(f)).map_err(|e| e.to_string()))
            .and_then(|d| d.into_frames().collect_frames().map_err(|e| e.to_string()));
        let frames = match frames {
            Ok(f) if !f.is_empty() => f,
            Ok(_) => return status.fail(format!("GIF vide : {path}")),
            Err(e) => return status.fail(format!("GIF illisible ({path}) : {e}")),
        };
        // Images décodées une fois, puis rejouées en boucle à leur propre rythme.
        let decoded: Vec<(Arc<Frame>, Duration)> = frames
            .into_iter()
            .map(|f| {
                let (n, d) = f.delay().numer_denom_ms();
                let ms = if d == 0 { 100 } else { (n / d).max(20) };
                let img = f.into_buffer();
                (Arc::new(Frame::new(img.width(), img.height(), img.into_raw())), Duration::from_millis(ms as u64))
            })
            .collect();
        loop {
            for (frame, delay) in &decoded {
                if status.stopped() {
                    return;
                }
                // Nouveau numéro à chaque passage : le compositeur renvoie l'image à la carte graphique.
                slot.set(Frame::new(frame.width, frame.height, frame.data.clone()));
                std::thread::sleep(*delay);
            }
            if decoded.len() == 1 {
                return;
            }
        }
    });
}

/* Texte ------------------------------------------------------------------ */

#[allow(clippy::too_many_arguments)]
fn render_text(
    text: &str,
    size: f32,
    rgba: [u8; 4],
    background: [u8; 4],
    mono: bool,
    font: &str,
    bold: bool,
    italic: bool,
    align: &str,
    outline: Option<([u8; 4], f32)>,
) -> Frame {
    use std::sync::OnceLock;
    static MONO: OnceLock<fontdue::Font> = OnceLock::new();
    let fonts = crate::overlay::fonts(font);
    let monospace =
        MONO.get_or_init(|| fontdue::Font::from_bytes(epaint_default_fonts::HACK_REGULAR, fontdue::FontSettings::default()).expect("police intégrée"));
    let font = if mono {
        monospace
    } else if bold {
        &fonts.bold
    } else {
        &fonts.regular
    };
    let size = size.clamp(4.0, 400.0);
    let lm = font.horizontal_line_metrics(size);
    let (ascent, line_h) = lm.map(|m| (m.ascent, m.new_line_size)).unwrap_or((size * 0.8, size * 1.2));
    let lines: Vec<&str> = if text.is_empty() { vec![" "] } else { text.lines().collect() };
    let stroke = outline.map(|o| o.1.clamp(1.0, 40.0)).unwrap_or(0.0);
    // Italique : les caractères sont penchés (décalage proportionnel à la hauteur).
    let slant = if italic { 0.2 } else { 0.0 };
    let pad = (size * 0.25 + stroke).ceil() as i32 + (size * slant).ceil() as i32;
    let widths: Vec<f32> = lines.iter().map(|l| l.chars().map(|c| font.metrics(c, size).advance_width).sum()).collect();
    let max_w = widths.iter().cloned().fold(1.0, f32::max);
    let w = (max_w.ceil() as i32 + pad * 2).max(2) as usize;
    let h = ((line_h * lines.len() as f32).ceil() as i32 + pad * 2).max(2) as usize;
    // Couverture du texte (0 à 1) sur toute l'image.
    let mut mask = vec![0f32; w * h];
    for (li, line) in lines.iter().enumerate() {
        let mut x = pad as f32
            + match align {
                "center" => (max_w - widths[li]) / 2.0,
                "right" => max_w - widths[li],
                _ => 0.0,
            };
        let baseline = pad as f32 + ascent + li as f32 * line_h;
        for c in line.chars() {
            let (m, bitmap) = font.rasterize(c, size);
            let gx = x.round() as i32 + m.xmin;
            let gy = baseline.round() as i32 - m.height as i32 - m.ymin;
            for row in 0..m.height {
                let py = gy + row as i32;
                let shift = ((baseline - py as f32) * slant).round() as i32;
                for col in 0..m.width {
                    let px = gx + col as i32 + shift;
                    if px < 0 || py < 0 || px >= w as i32 || py >= h as i32 {
                        continue;
                    }
                    let i = py as usize * w + px as usize;
                    mask[i] = mask[i].max(bitmap[row * m.width + col] as f32 / 255.0);
                }
            }
            x += m.advance_width;
        }
    }
    let mut data: Vec<u8> = background.iter().copied().cycle().take(w * h * 4).collect();
    let mut blend = |i: usize, rgb: &[u8], a: f32| {
        if a <= 0.0 {
            return;
        }
        let p = &mut data[i * 4..i * 4 + 4];
        let da = p[3] as f32 / 255.0;
        let oa = a + da * (1.0 - a);
        for k in 0..3 {
            p[k] = ((rgb[k] as f32 * a + p[k] as f32 * da * (1.0 - a)) / oa.max(1e-6)).round() as u8;
        }
        p[3] = (oa * 255.0).round() as u8;
    };
    // Contour : la couverture du texte élargie d'un disque du rayon voulu.
    if let Some((oc, _)) = outline {
        let r = stroke.ceil() as i32;
        let disk: Vec<(i32, i32, f32)> = (-r..=r)
            .flat_map(|dy| (-r..=r).map(move |dx| (dx, dy)))
            .filter_map(|(dx, dy)| {
                let d = ((dx * dx + dy * dy) as f32).sqrt();
                (d <= stroke + 0.5).then_some((dx, dy, (stroke + 0.5 - d).min(1.0)))
            })
            .collect();
        let mut grown = vec![0f32; w * h];
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                let m = mask[y as usize * w + x as usize];
                if m <= 0.0 {
                    continue;
                }
                for &(dx, dy, k) in &disk {
                    let (nx, ny) = (x + dx, y + dy);
                    if nx >= 0 && ny >= 0 && nx < w as i32 && ny < h as i32 {
                        let g = &mut grown[ny as usize * w + nx as usize];
                        *g = g.max(m * k);
                    }
                }
            }
        }
        for (i, g) in grown.iter().enumerate() {
            blend(i, &oc[..3], g * oc[3] as f32 / 255.0);
        }
    }
    for (i, m) in mask.iter().enumerate() {
        blend(i, &rgba[..3], m * rgba[3] as f32 / 255.0);
    }
    Frame::new(w as u32, h as u32, data)
}

#[cfg(windows)]
mod mfcam;

/* FFmpeg : média et caméra ------------------------------------------------ */

fn ffmpeg() -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(crate::output::ffmpeg_path());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Pas de fenêtre de console, priorité haute (la caméra et les vidéos restent fluides en jeu).
        c.creation_flags(0x0800_0000 | crate::perf::child_flags());
    }
    c.arg("-hide_banner");
    c
}

/// Taille de la vidéo et présence de son d'un fichier, lues dans la sortie de « ffmpeg -i ».
fn probe(path: &str) -> (Option<(u32, u32)>, bool, String, f64) {
    let out = ffmpeg().args(["-i", path]).stdout(Stdio::null()).stderr(Stdio::piped()).output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default();
    let size = text
        .lines()
        .filter(|l| l.contains("Video:") && !l.contains("attached pic"))
        .flat_map(|l| l.split([' ', ',']))
        .find_map(|t| {
            let (a, b) = t.split_once('x')?;
            Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))
        })
        .filter(|(w, h)| *w > 0 && *h > 0);
    // Codec vidéo : les WebM avec transparence doivent être lus par libvpx (le décodeur
    // intégré de FFmpeg ignore la couche alpha).
    let codec = text
        .lines()
        .find(|l| l.contains("Video:"))
        .and_then(|l| l.split("Video:").nth(1))
        .map(|c| c.trim().split([' ', ',']).next().unwrap_or("").to_string())
        .unwrap_or_default();
    let alpha = text.contains("alpha_mode") || text.contains("ALPHA_MODE");
    // Fréquence d'images (« 30 fps », « 29.97 fps », sinon « 30 tbr »).
    let rate = |unit: &str| {
        text.lines().filter(|l| l.contains("Video:")).find_map(|l| {
            let words: Vec<&str> = l.split([' ', ',']).filter(|w| !w.is_empty()).collect();
            words.windows(2).find(|w| w[1] == unit).and_then(|w| w[0].parse::<f64>().ok())
        })
    };
    let fps = rate("fps").or_else(|| rate("tbr")).filter(|f| *f > 1.0 && *f <= 240.0).unwrap_or(30.0);
    (size, text.contains("Audio:"), if alpha { codec } else { String::new() }, fps)
}

/// Lit des images RGBA de taille fixe sur la sortie d'un processus FFmpeg.
/// Avec `pace`, les images sont cadencées à cette fréquence (l'option -re de
/// FFmpeg envoie les premières images en rafale).
fn pump_video(mut child: Child, w: u32, h: u32, slot: Slot, status: Arc<Status>, pace: Option<f64>) {
    let mut out = child.stdout.take().unwrap();
    status.adopt(child);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let start = Instant::now();
        let mut n = 0u64;
        while !status.stopped() && out.read_exact(&mut buf).is_ok() {
            if let Some(fps) = pace {
                let due = start + Duration::from_secs_f64(n as f64 / fps);
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
                n += 1;
            }
            slot.set(Frame::new(w, h, buf.clone()));
            status.frame();
        }
        status.ended.store(true, Ordering::Relaxed);
    });
}

fn start_media(path: String, looping: bool, slot: Slot, status: Arc<Status>, track: Option<Arc<Track>>) {
    std::thread::spawn(move || {
        let (size, has_audio, alpha_codec, fps) = probe(&path);
        let rate = format!("{fps}");
        let decoder: Vec<&str> = match alpha_codec.as_str() {
            "vp9" => vec!["-c:v", "libvpx-vp9"],
            "vp8" => vec!["-c:v", "libvpx"],
            _ => vec![],
        };
        if size.is_none() && !has_audio {
            return status.fail(format!("Fichier illisible : {path}"));
        }
        let lp: Vec<&str> = if looping { vec!["-stream_loop", "-1"] } else { vec![] };
        // -re : lecture à la vitesse normale.
        if let Some((w, h)) = size {
            let child = ffmpeg()
                .args(["-loglevel", "error", "-re"])
                .args(&lp)
                .args(&decoder)
                .args(["-i", &path, "-an", "-fps_mode", "cfr", "-r", &rate, "-pix_fmt", "rgba", "-f", "rawvideo", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            match child {
                Ok(c) => pump_video(c, w, h, slot, status.clone(), Some(fps)),
                Err(e) => return status.fail(format!("FFmpeg introuvable : {e}")),
            }
        }
        if has_audio && let Some(track) = track {
            let child = ffmpeg()
                .args(["-loglevel", "error", "-re"])
                .args(&lp)
                .args(["-i", &path, "-vn", "-f", "f32le", "-ar", "48000", "-ac", "2", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut c) = child {
                let mut out = c.stdout.take().unwrap();
                status.adopt(c);
                let mut buf = vec![0u8; 480 * 8];
                while !status.stopped() && out.read_exact(&mut buf).is_ok() {
                    track.push(bytemuck::cast_slice(&buf));
                }
            }
        }
    });
}

/// Caméras disponibles (DirectShow sous Windows, V4L2 sous Linux).
pub fn cameras() -> Vec<String> {
    // Windows : liste de Media Foundation (mêmes noms que DirectShow), FFmpeg en secours.
    #[cfg(windows)]
    {
        let list = mfcam::names();
        if !list.is_empty() {
            return list;
        }
    }
    if cfg!(windows) {
        let out = ffmpeg().args(["-list_devices", "true", "-f", "dshow", "-i", "dummy"]).stdout(Stdio::null()).stderr(Stdio::piped()).output();
        let text = out.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default();
        text.lines()
            .filter(|l| l.contains("(video)"))
            .filter_map(|l| {
                let a = l.find('"')?;
                let b = l[a + 1..].find('"')?;
                Some(l[a + 1..a + 1 + b].to_string())
            })
            .collect()
    } else {
        let mut list: Vec<String> = std::fs::read_dir("/dev")
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path().to_string_lossy().into_owned()).filter(|p| p.starts_with("/dev/video")).collect())
            .unwrap_or_default();
        list.sort();
        list
    }
}

fn start_camera(device: String, w: u32, h: u32, fps: u32, slot: Slot, status: Arc<Status>) {
    std::thread::spawn(move || {
        // Windows : caméra lue directement (Media Foundation), comme OBS. FFmpeg seulement
        // si Windows ne sait pas l'ouvrir.
        #[cfg(windows)]
        match mfcam::run(&device, w, h, fps, &slot, &status) {
            Ok(()) => return,
            Err((true, e)) => {
                return status.fail(format!("Caméra « {device} » : {e}. Fermez les autres logiciels qui l'utilisent, ou choisissez une autre résolution."));
            }
            Err((false, e)) => log::info!("Caméra « {device} » : Windows ne l'ouvre pas ({e}), passage par FFmpeg"),
        }
        // Réglage « Par défaut » (0) : le mode de la caméra, mis en 1920 × 1080 (bandes noires si besoin).
        let default = w == 0;
        let (w, h) = if default { (1920, 1080) } else { (w.max(2), h.max(2)) };
        let size = format!("{w}x{h}");
        let rate = fps.max(1).to_string();
        // L'image est mise à la taille demandée en sortie : la taille des images lues est connue.
        let scale = format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:-1:-1:color=black@0");
        // Toutes les caméras n'offrent pas la taille et la cadence demandées : on essaie
        // ensuite la taille seule, puis le réglage par défaut de la caméra.
        let rate_only = ["-framerate", rate.as_str()];
        let all: [&[&str]; 3] = [&["-video_size", &size, "-framerate", &rate], &["-video_size", &size], &[]];
        let modes: Vec<&[&str]> = match (default, fps) {
            (true, 0) => vec![&[]],
            (true, _) => vec![&rate_only, &[]],
            (false, 0) => vec![all[1], all[2]],
            _ => all.to_vec(),
        };
        let mut last_error = String::new();
        for mode in modes {
            if status.stopped() {
                return;
            }
            let mut cmd = ffmpeg();
            cmd.args(["-loglevel", "error"]);
            if cfg!(windows) {
                cmd.args(["-f", "dshow", "-rtbufsize", "256M"]).args(mode).args(["-i", &format!("video={device}")]);
            } else {
                cmd.args(["-f", "v4l2"]).args(mode).args(["-i", &device]);
            }
            let child =
                cmd.args(["-vf", &scale, "-pix_fmt", "rgba", "-f", "rawvideo", "-"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
            let mut c = match child {
                Ok(c) => c,
                Err(e) => return status.fail(format!("FFmpeg introuvable : {e}")),
            };
            let mut out = c.stdout.take().unwrap();
            let mut err = c.stderr.take().unwrap();
            status.adopt(c);
            let mut buf = vec![0u8; (w * h * 4) as usize];
            let mut frames = 0u64;
            while !status.stopped() && out.read_exact(&mut buf).is_ok() {
                if frames == 0 {
                    *status.error.lock() = None;
                    log::info!("Caméra « {device} » ouverte ({})", if mode.is_empty() { "réglage par défaut".to_string() } else { mode.join(" ") });
                }
                frames += 1;
                slot.set(Frame::new(w, h, buf.clone()));
                status.frame();
            }
            if status.stopped() {
                return;
            }
            let mut text = String::new();
            let _ = err.read_to_string(&mut text);
            last_error = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("la caméra ne répond pas").to_string();
            if frames > 0 {
                break; // la caméra a fonctionné puis s'est arrêtée (débranchée, prise par un autre logiciel)
            }
            log::info!("Caméra « {device} » refusée avec {:?} : {last_error}", mode);
        }
        status.fail(format!("Caméra « {device} » : {last_error}. Fermez les autres logiciels qui l'utilisent, ou choisissez une autre résolution."));
    });
}

/// Écran disponible pour la capture.
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
}

/// Fenêtre à capturer, retrouvée comme le fait OBS (« titre:classe:exe ») : même si
/// son titre change, la fenêtre du même programme (ou de la même classe) est retrouvée.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowTarget {
    pub title: String,
    pub class: String,
    pub exe: String,
}

impl WindowTarget {
    /// Libellé du choix : « [programme.exe] Titre ».
    pub fn label(&self) -> String {
        if self.exe.is_empty() { self.title.clone() } else { format!("[{}] {}", self.exe, self.title) }
    }

    /// Note d'une fenêtre candidate (plus petit = meilleur ; None = ne correspond pas).
    /// Même programme d'abord (titre le plus proche), puis même classe, puis même titre.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn rating(&self, title: &str, class: &str, exe: &str) -> Option<u32> {
        let title_gap = || -> u32 {
            if title == self.title {
                0
            } else if title.contains(self.title.as_str()) || self.title.contains(title) {
                1 + title.len().abs_diff(self.title.len()) as u32
            } else {
                100 + title.len().abs_diff(self.title.len()) as u32
            }
        };
        // Ancienne source (titre seul) : titre exact ou contenu.
        if self.exe.is_empty() && self.class.is_empty() {
            return (title == self.title || title.contains(self.title.as_str())).then(title_gap);
        }
        // Classes génériques (navigateurs, SDL) : elles ne désignent pas un programme.
        let generic = self.class.contains("Chrome") || self.class.contains("SDL_app") || self.class.contains("Mozilla");
        if !self.exe.is_empty() && exe.eq_ignore_ascii_case(&self.exe) {
            return Some(title_gap());
        }
        if !generic && !self.class.is_empty() && class == self.class {
            return Some(0x1000 + title_gap());
        }
        (title == self.title).then_some(0x2000)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    mod browser;
    pub use browser::{start_browser, web_page};
    use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsWindow, IsWindowVisible};
    use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
    use windows_capture::frame::Frame as WcFrame;
    use windows_capture::graphics_capture_api::InternalCaptureControl;
    use windows_capture::monitor::Monitor;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType, MinimumUpdateIntervalSettings,
        SecondaryWindowSettings, Settings,
    };
    use windows_capture::window::Window;

    /// Image, état, et fenêtre dont on ne garde que l'intérieur (zone client).
    type Flags = (Slot, Arc<Status>, Option<isize>);

    struct Handler {
        slot: Slot,
        status: Arc<Status>,
        scratch: Vec<u8>,
        /// Textures partagées avec le compositeur (l'image ne quitte pas la carte graphique).
        ring: Option<gpu::Ring>,
        /// Fil de capture déjà inscrit au planificateur multimédia de Windows.
        media: bool,
        client_of: Option<isize>,
        /// Intérieur de la fenêtre, recalculé deux fois par seconde (appel au gestionnaire de fenêtres).
        area: Option<(Instant, (u32, u32, u32, u32))>,
    }

    /// Intérieur de la fenêtre (sans bordure ni barre de titre) dans l'image capturée :
    /// (x, y, largeur, hauteur). L'image de Windows couvre le cadre visible de la fenêtre.
    fn client_box(hwnd: isize, fw: u32, fh: u32) -> Option<(u32, u32, u32, u32)> {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        let mut frame = RECT::default();
        unsafe {
            DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut core::ffi::c_void, std::mem::size_of::<RECT>() as u32)
        }
        .ok()?;
        let mut client = RECT::default();
        unsafe { GetClientRect(hwnd, &mut client) }.ok()?;
        let mut origin = POINT { x: 0, y: 0 };
        if !unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
            return None;
        }
        let x = (origin.x - frame.left).clamp(0, fw as i32) as u32;
        let y = (origin.y - frame.top).clamp(0, fh as i32) as u32;
        let w = (client.right.max(0) as u32).min(fw - x);
        let h = (client.bottom.max(0) as u32).min(fh - y);
        (w >= 16 && h >= 16).then_some((x, y, w, h))
    }

    impl Handler {
        /// Lit l'image exactement comme la 0.1.36 (tampon de travail réutilisé),
        /// recadrée sur la carte graphique seulement si l'option est cochée.
        fn read(&mut self, frame: &mut WcFrame, area: (u32, u32, u32, u32)) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
            let (x, y, w, h) = area;
            let full = x == 0 && y == 0 && w == frame.width() && h == frame.height();
            let buffer = if full { frame.buffer()? } else { frame.buffer_crop(x, y, x + w, y + h)? };
            Ok(buffer.as_nopadding_buffer(&mut self.scratch).to_vec())
        }
    }

    impl GraphicsCaptureApiHandler for Handler {
        type Flags = Flags;
        type Error = Box<dyn std::error::Error + Send + Sync>;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self { slot: ctx.flags.0, status: ctx.flags.1, scratch: Vec::new(), ring: None, media: false, client_of: ctx.flags.2, area: None })
        }

        fn on_frame_arrived(&mut self, frame: &mut WcFrame, control: InternalCaptureControl) -> Result<(), Self::Error> {
            if !self.media {
                // Fil créé par la capture de Windows : inscrit à sa première image.
                crate::perf::media_thread(crate::perf::Media::Capture);
                self.media = true;
            }
            if self.status.stopped() {
                control.stop();
                return Ok(());
            }
            if self.status.paused.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (fw, fh) = (frame.width(), frame.height());
            let area = match self.client_of {
                None => (0, 0, fw, fh),
                Some(h) => {
                    let fresh = self.area.filter(|(t, a)| t.elapsed() < Duration::from_millis(500) && a.0 + a.2 <= fw && a.1 + a.3 <= fh);
                    let a = fresh.map(|(_, a)| a).unwrap_or_else(|| client_box(h, fw, fh).unwrap_or((0, 0, fw, fh)));
                    if fresh.is_none() {
                        self.area = Some((Instant::now(), a));
                    }
                    a
                }
            };
            let (width, height) = (area.2, area.3);
            // Image laissée sur la carte graphique : copie de texture à texture, rien vers le processeur.
            // (Pas pour le navigateur : ses couleurs sont prémultipliées, corrigées par le processeur.)
            if super::GPU_SHARE.load(Ordering::Relaxed) && !self.status.premultiplied.load(Ordering::Relaxed) {
                match gpu::copy(&mut self.ring, frame, area) {
                    Ok(tex) => {
                        self.slot.set(Frame { width, height, data: Vec::new(), seq: next_seq(), gpu: Some(tex) });
                        self.status.frame();
                        return Ok(());
                    }
                    Err(e) => {
                        log::warn!("Capture sur la carte graphique impossible ({e}) : retour à la copie par le processeur");
                        self.ring = None;
                        super::GPU_SHARE.store(false, Ordering::Relaxed);
                    }
                }
            }
            let mut data = self.read(frame, area)?;
            if self.status.premultiplied.load(Ordering::Relaxed) {
                for p in data.chunks_exact_mut(4) {
                    let a = p[3] as u32;
                    if a > 0 && a < 255 {
                        for c in &mut p[..3] {
                            *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                        }
                    }
                }
            }
            self.slot.set(Frame::new(width, height, data));
            self.status.frame();
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// Copie de l'image capturée dans des textures partagées avec le compositeur.
    mod gpu {
        use super::super::GpuTex;
        use std::sync::Arc;
        use windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::IDXGIResource1;
        use windows::core::Interface;
        use windows_capture::frame::Frame as WcFrame;

        /// Nombre de textures : le compositeur lit l'une pendant que la capture écrit la suivante.
        const COUNT: usize = 4;

        pub struct Ring {
            size: (u32, u32),
            format: DXGI_FORMAT,
            textures: Vec<ID3D11Texture2D>,
            shared: Vec<Arc<GpuTex>>,
            query: ID3D11Query,
            next: usize,
        }

        static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

        fn create(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<Ring, String> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0) as u32,
            };
            let bgra = format == DXGI_FORMAT_B8G8R8A8_UNORM;
            let mut textures = Vec::new();
            let mut shared = Vec::new();
            for _ in 0..COUNT {
                let mut t: Option<ID3D11Texture2D> = None;
                unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }.map_err(|e| format!("texture partagée : {e}"))?;
                let t = t.ok_or("texture partagée")?;
                let res: IDXGIResource1 = t.cast().map_err(|e| e.to_string())?;
                let handle: HANDLE = unsafe { res.CreateSharedHandle(None, GENERIC_ALL.0, None) }.map_err(|e| format!("partage : {e}"))?;
                shared.push(Arc::new(GpuTex { handle: handle.0 as isize, id: IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed), bgra }));
                textures.push(t);
            }
            let qdesc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            let mut query: Option<ID3D11Query> = None;
            unsafe { device.CreateQuery(&qdesc, Some(&mut query)) }.map_err(|e| e.to_string())?;
            Ok(Ring { size: (w, h), format, textures, shared, query: query.ok_or("requête")?, next: 0 })
        }

        /// Copie la zone `area` de l'image dans la texture partagée suivante et attend la fin
        /// de la copie (quelques dixièmes de milliseconde) avant de la donner au compositeur.
        pub fn copy(ring: &mut Option<Ring>, frame: &mut WcFrame, area: (u32, u32, u32, u32)) -> Result<Arc<GpuTex>, String> {
            let (x, y, w, h) = area;
            let format = frame.desc().Format;
            if format != DXGI_FORMAT_B8G8R8A8_UNORM && format != DXGI_FORMAT_R8G8B8A8_UNORM {
                return Err(format!("format {format:?} non pris en charge"));
            }
            if ring.as_ref().is_none_or(|r| r.size != (w, h) || r.format != format) {
                *ring = None;
                *ring = Some(create(frame.device(), w, h, format)?);
            }
            let r = ring.as_mut().unwrap();
            let i = r.next;
            r.next = (r.next + 1) % COUNT;
            let ctx = frame.device_context();
            let bx = D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
            unsafe {
                ctx.CopySubresourceRegion(&r.textures[i], 0, 0, 0, 0, frame.as_raw_texture(), 0, Some(&bx));
                ctx.End(&r.query);
                ctx.Flush();
            }
            // Fin de la copie : le compositeur (autre moteur Direct3D) peut lire la texture.
            let start = std::time::Instant::now();
            loop {
                let mut done = windows::core::BOOL(0);
                let _ =
                    unsafe { ctx.GetData(&r.query, Some(&mut done as *mut _ as *mut core::ffi::c_void), std::mem::size_of::<windows::core::BOOL>() as u32, 0) };
                if done.as_bool() {
                    break;
                }
                if start.elapsed() > std::time::Duration::from_millis(50) {
                    break; // carte très chargée : l'image est donnée quand même
                }
                std::thread::yield_now();
            }
            Ok(r.shared[i].clone())
        }
    }

    fn settings<T: TryInto<GraphicsCaptureItemType>>(
        item: T,
        cursor: bool,
        fps: u32,
        slot: Slot,
        status: Arc<Status>,
        client_of: Option<isize>,
    ) -> Settings<Flags, T> {
        Settings::new(
            item,
            if cursor { CursorCaptureSettings::WithCursor } else { CursorCaptureSettings::WithoutCursor },
            // Pas de cadre jaune autour de la zone capturée (Windows 11).
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            // Au plus <fps> images par seconde, même si le jeu tourne à 120 i/s ou plus.
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps.max(1) as f64)),
            DirtyRegionSettings::Default,
            ColorFormat::Rgba8,
            (slot, status, client_of),
        )
    }

    pub fn start_display(index: usize, fps: u32, slot: Slot, status: Arc<Status>) {
        std::thread::spawn(move || {
            let monitor = match Monitor::from_index(index + 1).or_else(|_| Monitor::primary()) {
                Ok(m) => m,
                Err(e) => return status.fail(format!("Écran introuvable : {e}")),
            };
            if let Err(e) = Handler::start(settings(monitor, true, fps, slot, status.clone(), None)) {
                status.fail(format!("Capture d'écran impossible : {e}"));
            }
        });
    }

    /// Capture d'une fenêtre jusqu'à ce qu'elle disparaisse ou que `alive` devienne faux.
    pub(super) struct WindowOptions {
        pub client_area: bool,
        pub cursor: bool,
    }

    fn capture_window(
        window: Window,
        fps: u32,
        slot: &Slot,
        status: &Arc<Status>,
        premultiplied: bool,
        opts: WindowOptions,
        alive: impl Fn() -> bool,
    ) -> Result<(), String> {
        let sub = Arc::new(Status::default());
        sub.premultiplied.store(premultiplied, Ordering::Relaxed);
        let hwnd = HWND(window.as_raw_hwnd());
        let client = opts.client_area.then_some(hwnd.0 as isize);
        let control = Handler::start_free_threaded(settings(window, opts.cursor, fps, slot.clone(), sub.clone(), client)).map_err(|e| e.to_string())?;
        while !status.stopped() && alive() && unsafe { IsWindow(Some(hwnd)) }.as_bool() && !control.is_finished() {
            *status.fps.lock() = *sub.fps.lock();
            std::thread::sleep(Duration::from_millis(250));
        }
        sub.stop.store(true, Ordering::Relaxed);
        let _ = control.stop();
        Ok(())
    }

    fn class_of(hwnd: HWND) -> String {
        let mut class = [0u16; 256];
        let n = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
        String::from_utf16_lossy(&class[..n])
    }

    /// Fenêtres capturables, avec leur classe et leur programme.
    fn candidates() -> Vec<(Window, WindowTarget)> {
        let me = std::process::id();
        Window::enumerate()
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w.is_valid() && w.process_id().map(|p| p != me).unwrap_or(true))
            .filter_map(|w| {
                let title = w.title().ok().filter(|t| !t.trim().is_empty())?;
                let class = class_of(HWND(w.as_raw_hwnd()));
                let exe = w.process_name().unwrap_or_default();
                Some((w, WindowTarget { title, class, exe }))
            })
            .collect()
    }

    /// Meilleure fenêtre pour la cible (même programme et titre le plus proche, comme OBS).
    fn find_window(target: &WindowTarget) -> Option<Window> {
        candidates().into_iter().filter_map(|(w, t)| target.rating(&t.title, &t.class, &t.exe).map(|r| (r, w))).min_by_key(|(r, _)| *r).map(|(_, w)| w)
    }

    pub fn start_window(target: WindowTarget, client_area: bool, cursor: bool, fps: u32, slot: Slot, status: Arc<Status>, track: Option<Arc<Track>>) {
        std::thread::spawn(move || {
            // Comme OBS : la fenêtre (jeu pas encore lancé, titre changé) est recherchée chaque seconde.
            while !status.stopped() {
                match find_window(&target) {
                    Some(window) => {
                        *status.error.lock() = None;
                        let audio = track.as_ref().and_then(|t| window.process_id().ok().map(|pid| process_audio(pid, status.clone(), t.clone())));
                        if let Err(e) = capture_window(window, fps, &slot, &status, false, WindowOptions { client_area, cursor }, || true) {
                            status.fail(format!("Capture de « {} » impossible : {e}", target.label()));
                        }
                        if let Some(a) = audio {
                            a.store(true, Ordering::Relaxed);
                        }
                    }
                    None => *status.error.lock() = Some(format!("Fenêtre « {} » introuvable : nouvelle recherche chaque seconde", target.label())),
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }

    /// Fenêtre au premier plan qui occupe tout son écran (plein écran ou fenêtré sans bordure).
    fn fullscreen_foreground() -> Option<(HWND, u32)> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() {
                return None;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut class) as usize;
            let class = String::from_utf16_lossy(&class[..n]);
            // Bureau et barre des tâches : jamais un jeu.
            if ["Progman", "WorkerW", "Shell_TrayWnd", "Windows.UI.Core.CoreWindow"].contains(&class.as_str()) {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == std::process::id() {
                return None;
            }
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r).ok()?;
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return None;
            }
            let m = mi.rcMonitor;
            (r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom).then_some((hwnd, pid))
        }
    }

    /// Capture de jeu automatique : le jeu reste capturé pendant un alt-tab, jusqu'à
    /// ce qu'il se ferme ou qu'une autre application passe en plein écran.
    /// Capture de l'écran où tourne le jeu, tant que la fenêtre du jeu existe. Plus fluide
    /// que la capture de la fenêtre ; pendant un Alt+Tab, la dernière image du jeu reste.
    fn capture_game_screen(hwnd: HWND, fps: u32, slot: &Slot, status: &Arc<Status>) -> Result<(), String> {
        let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let monitor = Monitor::from_raw_hmonitor(mon.0);
        let sub = Arc::new(Status::default());
        let control = Handler::start_free_threaded(settings(monitor, false, fps, slot.clone(), sub.clone(), None)).map_err(|e| e.to_string())?;
        while !status.stopped() && unsafe { IsWindow(Some(hwnd)) }.as_bool() && !control.is_finished() {
            let front = fullscreen_foreground();
            // Une autre application passe en plein écran : on la capture à la place.
            if matches!(front, Some((h, _)) if h != hwnd) {
                break;
            }
            sub.paused.store(unsafe { GetForegroundWindow() } != hwnd, Ordering::Relaxed);
            *status.fps.lock() = *sub.fps.lock();
            std::thread::sleep(Duration::from_millis(100));
        }
        sub.stop.store(true, Ordering::Relaxed);
        let _ = control.stop();
        Ok(())
    }

    pub fn start_game(fps: u32, screen: bool, slot: Slot, status: Arc<Status>, track: Option<Arc<Track>>) {
        std::thread::spawn(move || {
            *status.info.lock() = Some("En attente d'un jeu en plein écran".into());
            while !status.stopped() {
                let Some((hwnd, pid)) = fullscreen_foreground() else {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                };
                let window = Window::from_raw_hwnd(hwnd.0);
                let title = window.title().unwrap_or_default();
                let exe = window.process_name().unwrap_or_default();
                *status.info.lock() = Some(if title.is_empty() { exe.clone() } else { title });
                *status.error.lock() = None;
                log::info!("Capture de jeu : {exe}");
                let audio = track.as_ref().map(|t| process_audio(pid, status.clone(), t.clone()));
                // Une autre application passe en plein écran : on la capture à la place.
                let other = move || !matches!(fullscreen_foreground(), Some((h, _)) if h != hwnd);
                let r = if screen {
                    capture_game_screen(hwnd, fps, &slot, &status)
                } else {
                    capture_window(window, fps, &slot, &status, false, WindowOptions { client_area: false, cursor: false }, other)
                };
                if let Err(e) = r {
                    status.fail(format!("Capture du jeu impossible : {e}"));
                    std::thread::sleep(Duration::from_secs(2));
                }
                if let Some(a) = audio {
                    a.store(true, Ordering::Relaxed);
                }
                slot.clear();
                *status.info.lock() = Some("En attente d'un jeu en plein écran".into());
            }
        });
    }

    /// Son du PC (hors MyStream) dans la piste d'une source « Capture d'écran ».
    pub fn pc_audio(status: Arc<Status>, track: Arc<Track>) {
        let stop = process_audio_mode(std::process::id(), false, status.clone(), track);
        std::thread::spawn(move || {
            while !status.stopped() {
                std::thread::sleep(Duration::from_millis(200));
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    /// Son de tout le PC sauf MyStream (et ses processus) : pas d'écho de l'écoute au casque.
    pub fn system_audio(track: Arc<Track>) -> bool {
        let status = Arc::new(Status::default());
        // Le drapeau d'arrêt n'est jamais levé : la capture dure tant que MyStream est ouvert.
        std::mem::forget(process_audio_mode(std::process::id(), false, status, track));
        true
    }

    /// Son d'un processus et de ses enfants (WASAPI). Renvoie le drapeau d'arrêt.
    fn process_audio(pid: u32, status: Arc<Status>, track: Arc<Track>) -> Arc<AtomicBool> {
        process_audio_mode(pid, true, status, track)
    }

    /// `include` faux : tout sauf ce processus et ses enfants.
    fn process_audio_mode(pid: u32, include: bool, status: Arc<Status>, track: Arc<Track>) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::spawn(move || {
            let run = || -> Result<(), String> {
                let _ = wasapi::initialize_mta();
                let format = wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, 48000, 2, None);
                let mut client = wasapi::AudioClient::new_application_loopback_client(pid, include).map_err(|e| e.to_string())?;
                let mode = wasapi::StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
                client.initialize_client(&format, wasapi::Direction::Capture, mode, None).map_err(|e| e.to_string())?;
                let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
                let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
                client.start_stream().map_err(|e| e.to_string())?;
                let mut queue = std::collections::VecDeque::<u8>::new();
                while !stop2.load(Ordering::Relaxed) && !status.stopped() {
                    if capture.get_next_packet_size().map_err(|e| e.to_string())?.unwrap_or(0) > 0 {
                        capture.read_from_device_to_deque(&mut queue).map_err(|e| e.to_string())?;
                        let n = queue.len() / 4 * 4;
                        let bytes: Vec<u8> = queue.drain(..n).collect();
                        let samples: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
                        track.push(&samples);
                    }
                    let _ = event.wait_for_event(200);
                }
                let _ = client.stop_stream();
                Ok(())
            };
            if let Err(e) = run() {
                track.fail(format!("Son du processus {pid} : {e}"));
            }
        });
        stop
    }

    fn processes() -> Vec<(u32, u32, String)> {
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return vec![];
            };
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut all = Vec::new();
            if Process32FirstW(snap, &mut e).is_ok() {
                loop {
                    let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                    all.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..len])));
                    if Process32NextW(snap, &mut e).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
            all
        }
    }

    /// Processus principal d'un programme (celui dont le parent ne porte pas le même nom).
    fn find_process(exe: &str) -> Option<u32> {
        let all = processes();
        let same: Vec<_> = all.iter().filter(|p| p.2.eq_ignore_ascii_case(exe)).collect();
        same.iter().find(|p| !same.iter().any(|q| q.0 == p.1)).or(same.first()).map(|p| p.0)
    }

    pub fn start_app_audio(exe: String, status: Arc<Status>, track: Arc<Track>) {
        std::thread::spawn(move || {
            // Le programme peut ne pas être lancé, ou redémarrer : on le suit.
            while !status.stopped() {
                match find_process(&exe) {
                    Some(pid) => {
                        *status.info.lock() = Some(format!("{exe} (processus {pid})"));
                        *status.error.lock() = None;
                        let stop = process_audio(pid, status.clone(), track.clone());
                        while !status.stopped() && find_process(&exe) == Some(pid) {
                            std::thread::sleep(Duration::from_secs(2));
                        }
                        stop.store(true, Ordering::Relaxed);
                    }
                    None => {
                        *status.error.lock() = Some(format!("{exe} n'est pas lancé : en attente"));
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
            }
        });
    }

    /// Programmes lancés, pour « Son d'une application ».
    pub fn programs() -> Vec<String> {
        let skip =
            ["svchost.exe", "system", "conhost.exe", "csrss.exe", "dllhost.exe", "runtimebroker.exe", "smss.exe", "wininit.exe", "services.exe", "lsass.exe"];
        let mut list: Vec<String> =
            processes().into_iter().map(|p| p.2).filter(|n| n.to_lowercase().ends_with(".exe") && !skip.contains(&n.to_lowercase().as_str())).collect();
        list.sort_by_key(|n| n.to_lowercase());
        list.dedup_by_key(|n| n.to_lowercase());
        list
    }

    pub fn monitors() -> Vec<MonitorInfo> {
        Monitor::enumerate()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(i, m)| MonitorInfo { index: i, name: format!("Écran {} ({}×{})", i + 1, m.width().unwrap_or(0), m.height().unwrap_or(0)) })
            .collect()
    }

    pub fn windows() -> Vec<WindowTarget> {
        let mut list: Vec<WindowTarget> = candidates().into_iter().map(|(_, t)| t).collect();
        list.sort_by(|a, b| a.exe.to_lowercase().cmp(&b.exe.to_lowercase()).then(a.title.cmp(&b.title)));
        list.dedup();
        list
    }
}

#[cfg(not(windows))]
mod platform {
    //! Hors Windows (développement et tests) : capture d'écran simple via xcap.
    use super::*;

    pub fn start_display(index: usize, fps: u32, slot: Slot, status: Arc<Status>) {
        std::thread::spawn(move || {
            let monitors = match xcap::Monitor::all() {
                Ok(m) => m,
                Err(e) => return status.fail(format!("Écrans introuvables : {e}")),
            };
            let Some(monitor) = monitors.into_iter().nth(index) else {
                return status.fail("Écran introuvable".into());
            };
            let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
            while !status.stopped() {
                let t = Instant::now();
                match monitor.capture_image() {
                    Ok(img) => {
                        slot.set(Frame::new(img.width(), img.height(), img.into_raw()));
                        status.frame();
                    }
                    Err(e) => {
                        status.fail(format!("Capture d'écran impossible : {e}"));
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
                if let Some(rest) = period.checked_sub(t.elapsed()) {
                    std::thread::sleep(rest);
                }
            }
        });
    }

    pub fn start_window(
        target: super::WindowTarget,
        _client_area: bool,
        _cursor: bool,
        _fps: u32,
        _slot: Slot,
        status: Arc<Status>,
        _track: Option<Arc<Track>>,
    ) {
        let title = target.title;
        status.fail(format!("Capture de fenêtre (« {title} ») disponible sous Windows uniquement"));
    }

    pub fn pc_audio(_status: Arc<Status>, track: Arc<Track>) {
        track.fail("Le son du PC n'est capturé que sous Windows.");
    }

    pub fn start_game(_fps: u32, _screen: bool, _slot: Slot, status: Arc<Status>, _track: Option<Arc<Track>>) {
        status.fail("Capture de jeu disponible sous Windows uniquement".into());
    }

    pub fn start_browser(_url: String, _w: u32, _h: u32, _css: String, _fps: u32, _slot: Slot, status: Arc<Status>, _track: Option<Arc<Track>>) {
        status.fail("Les sources navigateur nécessitent Windows (WebView2).".into());
    }

    pub fn web_page(_url: &str, _script: &str, _folder: &str, _on_message: Box<dyn Fn(String) + Send>, _stop: Arc<AtomicBool>) -> Result<(), String> {
        Err("Le chat Kick en direct nécessite Windows (WebView2) ; utilisez Restream.".into())
    }

    pub fn start_app_audio(exe: String, status: Arc<Status>, _track: Arc<Track>) {
        status.fail(format!("Son d'une application ({exe}) disponible sous Windows uniquement"));
    }

    pub fn system_audio(_track: Arc<Track>) -> bool {
        false
    }

    pub fn programs() -> Vec<String> {
        Vec::new()
    }

    pub fn monitors() -> Vec<MonitorInfo> {
        xcap::Monitor::all()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(i, m)| MonitorInfo { index: i, name: format!("Écran {} ({}×{})", i + 1, m.width().unwrap_or(0), m.height().unwrap_or(0)) })
            .collect()
    }

    pub fn windows() -> Vec<super::WindowTarget> {
        Vec::new()
    }
}

pub use platform::{monitors, programs, system_audio, web_page, windows};

#[cfg(test)]
mod essai_fenetres {
    use super::WindowTarget;

    #[test]
    fn retrouve_la_fenetre_comme_obs() {
        let t =
            WindowTarget { title: "Rocket League (64-bit, DX11, Cooked)".into(), class: "LaunchUnrealUWindowsClient".into(), exe: "RocketLeague.exe".into() };
        // Titre changé : même programme, retrouvé.
        assert!(t.rating("Rocket League", "LaunchUnrealUWindowsClient", "RocketLeague.exe").is_some());
        // Titre exact et même programme : le meilleur.
        assert_eq!(t.rating("Rocket League (64-bit, DX11, Cooked)", "LaunchUnrealUWindowsClient", "RocketLeague.exe"), Some(0));
        // Autre programme, autre classe, autre titre : non.
        assert!(t.rating("Discord", "Chrome_WidgetWin_1", "Discord.exe").is_none());
        // Navigateur : la classe générique ne suffit pas.
        let c = WindowTarget { title: "YouTube - Google Chrome".into(), class: "Chrome_WidgetWin_1".into(), exe: "chrome.exe".into() };
        assert!(c.rating("Discord", "Chrome_WidgetWin_1", "Discord.exe").is_none());
        // Ancienne source (titre seul) : titre contenu.
        let old = WindowTarget { title: "Notepad".into(), ..Default::default() };
        assert!(old.rating("Sans titre - Notepad", "Notepad", "notepad.exe").is_some());
    }
}
