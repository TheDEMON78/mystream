//! Caméra lue directement par Windows (Media Foundation), comme OBS : pas de
//! FFmpeg à côté, l'image arrive dans MyStream sans passer par un tuyau.
//! La conversion en RGB (et le changement de taille) est faite par Windows,
//! sur la carte graphique quand le pilote le permet.

use super::{Frame, Slot, Status};
use std::sync::Arc;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface, PWSTR};

/// Media Foundation prêt pour ce fil (à appeler une fois par fil).
fn init() -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL)
    }
}

/// Caméras de Windows : (nom, objet d'activation).
fn devices() -> windows::core::Result<Vec<(String, IMFActivate)>> {
    init()?;
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attrs, &mut list, &mut count)?;
        let mut out = Vec::new();
        for i in 0..count as usize {
            let Some(act) = (*list.add(i)).take() else { continue };
            let mut name = PWSTR::null();
            let mut len = 0u32;
            if act.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut name, &mut len).is_ok() {
                let text = name.to_string().unwrap_or_default();
                CoTaskMemFree(Some(name.0 as *const _));
                out.push((text, act));
            }
        }
        CoTaskMemFree(Some(list as *const _));
        Ok(out)
    }
}

/// Noms des caméras (les mêmes que ceux de DirectShow / FFmpeg).
pub fn names() -> Vec<String> {
    devices().map(|d| d.into_iter().map(|(n, _)| n).collect()).unwrap_or_default()
}

fn size_of(t: &IMFMediaType) -> (u32, u32) {
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    ((v >> 32) as u32, v as u32)
}

fn rate_of(t: &IMFMediaType) -> f32 {
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(0);
    let (n, d) = ((v >> 32) as u32, v as u32);
    if d == 0 { 0.0 } else { n as f32 / d as f32 }
}

fn subtype_of(t: &IMFMediaType) -> GUID {
    unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default()
}

/// Choix du mode de la caméra, comme le ferait OBS : la taille et la cadence
/// demandées si possible ; sinon la plus proche. Taille 0 = 1080p si elle sait,
/// sinon son plus grand mode. À qualité égale, un format non compressé (moins de
/// travail de décodage) passe avant le MJPEG.
fn pick(reader: &IMFSourceReader, want_w: u32, want_h: u32, want_fps: u32) -> Option<IMFMediaType> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let (tw, th) = if want_w == 0 { (1920, 1080) } else { (want_w, want_h) };
    let tf = if want_fps == 0 { 30.0 } else { want_fps as f32 };
    let mut best: Option<(i64, IMFMediaType)> = None;
    for i in 0.. {
        let Ok(t) = (unsafe { reader.GetNativeMediaType(stream, i) }) else { break };
        let (w, h) = size_of(&t);
        if w == 0 || h == 0 {
            continue;
        }
        let fps = rate_of(&t);
        let area = (w as i64) * (h as i64);
        let target = (tw as i64) * (th as i64);
        // Pénalités : taille différente (plus petite = pire), cadence différente, compression.
        let mut cost = if w == tw && h == th {
            0
        } else if area < target {
            (target - area) / 64 + 100_000
        } else {
            (area - target) / 256 + 50_000
        };
        cost += ((fps - tf).abs() * 2000.0) as i64;
        if fps + 0.5 < tf {
            cost += 200_000;
        }
        if subtype_of(&t) == MFVideoFormat_MJPG {
            cost += 500;
        }
        if best.as_ref().is_none_or(|(c, _)| cost < *c) {
            best = Some((cost, t));
        }
    }
    best.map(|(_, t)| t)
}

/// Ouvre la caméra ; renvoie le lecteur prêt à donner des images RGB32 et leur taille.
fn open(device: &str, want_w: u32, want_h: u32, want_fps: u32) -> Result<(IMFSourceReader, u32, u32, String), String> {
    let list = devices().map_err(|e| e.to_string())?;
    let act = list.into_iter().find(|(n, _)| n == device).map(|(_, a)| a).ok_or_else(|| "caméra introuvable".to_string())?;
    unsafe {
        let source: IMFMediaSource = act.ActivateObject().map_err(|e| format!("caméra occupée ({e})"))?;
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).map_err(|e| e.to_string())?;
        let attrs = attrs.ok_or("attributs")?;
        // Conversion de couleur et mise à la taille faites par Windows.
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1).map_err(|e| e.to_string())?;
        let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs).map_err(|e| e.to_string())?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let native = pick(&reader, want_w, want_h, want_fps).ok_or("aucun mode vidéo")?;
        let (nw, nh) = size_of(&native);
        let mode = format!("{nw}×{nh} à {:.0} i/s", rate_of(&native));
        reader.SetCurrentMediaType(stream, None, &native).map_err(|e| format!("mode {mode} refusé ({e})"))?;
        let out = MFCreateMediaType().map_err(|e| e.to_string())?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(|e| e.to_string())?;
        reader.SetCurrentMediaType(stream, None, &out).map_err(|e| format!("conversion en RGB impossible ({e})"))?;
        let cur = reader.GetCurrentMediaType(stream).map_err(|e| e.to_string())?;
        let (w, h) = size_of(&cur);
        if w == 0 || h == 0 {
            return Err("taille d'image inconnue".into());
        }
        Ok((reader, w, h, mode))
    }
}

/// Lit la caméra jusqu'à l'arrêt de la source. Les images sont mises à la taille
/// demandée (bandes transparentes si les proportions diffèrent), comme avec FFmpeg.
/// Erreur `Err((false, …))` : la caméra n'a pas pu être ouverte par Windows (FFmpeg
/// prend alors le relais) ; `Err((true, …))` : elle s'est arrêtée en cours de route.
pub fn run(device: &str, want_w: u32, want_h: u32, want_fps: u32, slot: &Slot, status: &Arc<Status>) -> Result<(), (bool, String)> {
    let (reader, sw, sh, mode) = open(device, want_w, want_h, want_fps).map_err(|e| (false, e))?;
    crate::perf::media_thread(crate::perf::Media::Capture);
    let default = want_w == 0;
    let (ow, oh) = if default { (1920, 1080) } else { (want_w.max(2), want_h.max(2)) };
    // Taille de l'image dans le cadre demandé (proportions conservées) : redimensionnée par la carte graphique.
    let scale = (ow as f32 / sw as f32).min(oh as f32 / sh as f32);
    let (fw, fh) = (((sw as f32 * scale) as u32).max(2) & !1, ((sh as f32 * scale) as u32).max(2) & !1);
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    if (fw, fh) != (sw, sh) {
        unsafe {
            if let Ok(t) = reader.GetCurrentMediaType(stream) {
                let _ = t.SetUINT64(&MF_MT_FRAME_SIZE, ((fw as u64) << 32) | fh as u64);
                let _ = reader.SetCurrentMediaType(stream, None, &t);
            }
        }
    }
    let (iw, ih) = unsafe { reader.GetCurrentMediaType(stream) }.map(|t| size_of(&t)).unwrap_or((sw, sh));
    let (x0, y0) = ((ow.saturating_sub(iw)) / 2, (oh.saturating_sub(ih)) / 2);
    let (cw, ch) = (iw.min(ow), ih.min(oh));
    log::info!("Caméra « {device} » ouverte par Windows ({mode}, image {iw}×{ih})");
    *status.error.lock() = None;
    let mut frames = 0u64;
    while !status.stopped() {
        let mut flags = 0u32;
        let mut sample: Option<IMFSample> = None;
        let r = unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)) };
        if let Err(e) = r {
            return Err((frames > 0, format!("caméra arrêtée ({e})")));
        }
        if flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            return Err((frames > 0, "la caméra s'est arrêtée (débranchée ou prise par un autre logiciel)".into()));
        }
        let Some(sample) = sample else { continue };
        if status.paused.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        let Ok(buffer) = (unsafe { sample.ConvertToContiguousBuffer() }) else { continue };
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        let ok = unsafe { copy_rgb32(&buffer, iw, ih, &mut out, ow, x0, y0, cw, ch) };
        if !ok {
            continue;
        }
        frames += 1;
        slot.set(Frame::new(ow, oh, out));
        status.frame();
    }
    Ok(())
}

/// Copie une image RGB32 (B, G, R, X) de Windows en RGBA opaque dans le cadre de sortie.
#[allow(clippy::too_many_arguments)]
unsafe fn copy_rgb32(buffer: &IMFMediaBuffer, iw: u32, ih: u32, out: &mut [u8], ow: u32, x0: u32, y0: u32, cw: u32, ch: u32) -> bool {
    // Tampon 2D : premier rang et pas (négatif si l'image est rangée du bas vers le haut).
    let (scan0, pitch, two_d) = match buffer.cast::<IMF2DBuffer>() {
        Ok(b2) => {
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut pitch = 0i32;
            if unsafe { b2.Lock2D(&mut p, &mut pitch) }.is_err() {
                return false;
            }
            (p, pitch as isize, Some(b2))
        }
        Err(_) => {
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            if unsafe { buffer.Lock(&mut p, None, Some(&mut len)) }.is_err() {
                return false;
            }
            if (len as usize) < (iw * ih * 4) as usize {
                let _ = unsafe { buffer.Unlock() };
                return false;
            }
            (p, (iw * 4) as isize, None)
        }
    };
    for y in 0..ch as usize {
        let src = unsafe { std::slice::from_raw_parts(scan0.offset(y as isize * pitch), cw as usize * 4) };
        let start = ((y0 as usize + y) * ow as usize + x0 as usize) * 4;
        let dst = &mut out[start..start + cw as usize * 4];
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
    match two_d {
        Some(b2) => {
            let _ = unsafe { b2.Unlock2D() };
        }
        None => {
            let _ = unsafe { buffer.Unlock() };
        }
    }
    true
}
