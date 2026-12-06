//! Fenêtre « Paramètres », comme celle de la version Electron : onglets à
//! gauche (Général, Stream, Restream, Chat, Vidéo, Enregistrement, Stream
//! Deck, Raccourcis), contenu à droite, et en bas « Valeurs par défaut »,
//! « Annuler » et « OK ».

use super::{App, RESOLUTIONS};
use crate::model::{HOTKEY_ACTIONS, Settings};
use crate::output;
use crate::restream;
use crate::theme;
use egui::{Color32, RichText, vec2};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    General,
    Stream,
    Multistream,
    Restream,
    Chat,
    Video,
    Record,
    Audio,
    StreamDeck,
    Hotkeys,
}

impl Tab {
    const ALL: [Tab; 10] =
        [Tab::General, Tab::Stream, Tab::Multistream, Tab::Restream, Tab::Chat, Tab::Video, Tab::Record, Tab::Audio, Tab::StreamDeck, Tab::Hotkeys];

    pub fn from_index(n: usize) -> Self {
        Self::ALL[n.min(Self::ALL.len() - 1)]
    }

    fn label(self) -> &'static str {
        match self {
            Tab::General => "Général",
            Tab::Stream => "Stream",
            Tab::Multistream => "Multistream",
            Tab::Restream => "Restream",
            Tab::Chat => "Chat",
            Tab::Video => "Vidéo",
            Tab::Record => "Enregistrement",
            Tab::Audio => "Audio",
            Tab::StreamDeck => "Stream Deck",
            Tab::Hotkeys => "Raccourcis",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Tab::General => "⚙",
            Tab::Stream => "📡",
            Tab::Multistream => "🔀",
            Tab::Restream => "🔁",
            Tab::Chat => "💬",
            Tab::Video => "🖥",
            Tab::Record => "⏺",
            Tab::Audio => "🎤",
            Tab::StreamDeck => "🎮",
            Tab::Hotkeys => "⌨",
        }
    }
}

const NAMES: [&str; 2] = ["Twitch", "Kick"];

/// Applications Twitch et Kick (Client ID et Secret) et connexion en cours.
#[derive(Default)]
pub struct AccountsForm {
    loaded: bool,
    ids: [String; 2],
    secrets: [String; 2],
    busy: Option<(usize, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    result: std::sync::Arc<parking_lot::Mutex<Option<(usize, Result<String, String>)>>>,
    message: Option<(String, bool)>,
}

impl AccountsForm {
    fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        for (i, p) in crate::accounts::PLATFORMS.iter().enumerate() {
            let a = crate::accounts::account(p);
            (self.ids[i], self.secrets[i]) = (a.client_id, a.client_secret);
        }
    }

    /// Enregistre les applications saisies (bouton OK).
    pub fn save(&mut self) {
        if self.loaded && self.busy.is_none() {
            for (i, p) in crate::accounts::PLATFORMS.iter().enumerate() {
                crate::accounts::set_app(p, &self.ids[i], &self.secrets[i]);
            }
            self.loaded = false; // relu à la prochaine ouverture
        }
    }
}

/// Texte d'aide sous un champ.
fn hint(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.5).color(theme::MUTED));
}

/// Titre de section dans un onglet.
fn section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text).family(theme::bold()).size(13.5).color(theme::TEXT));
    ui.add_space(2.0);
}

/// Grille « libellé : champ » alignée.
fn grid(ui: &mut egui::Ui, id: &str, content: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id).num_columns(2).spacing(vec2(14.0, 8.0)).min_col_width(170.0).show(ui, content);
}

/// L'encodage se fait par le processeur (x264) : choisi, ou automatique sans carte compatible.
fn x264(encoder: &str) -> bool {
    encoder == "libx264" || (encoder == "auto" && output::encoders().first().is_some_and(|e| e == "libx264"))
}

/// Préréglage x264 (utilisé quand l'encodeur est le processeur).
fn preset_combo(ui: &mut egui::Ui, id: &str, preset: &mut String) {
    let label = |p: &str| output::PRESETS.iter().find(|(k, _)| *k == p).map(|(_, l)| *l).unwrap_or("veryfast : recommandé");
    egui::ComboBox::from_id_salt(id).width(300.0).selected_text(label(preset)).show_ui(ui, |ui| {
        for (k, l) in output::PRESETS {
            ui.selectable_value(preset, k.to_string(), l);
        }
    });
}

/// Combinaison enregistrée (« ctrl+shift+KeyS ») en texte lisible (« Ctrl + Maj + S »).
pub fn pretty_hotkey(text: &str) -> String {
    text.split('+')
        .filter(|p| !p.is_empty())
        .map(|p| match p.to_lowercase().as_str() {
            "ctrl" | "control" => "Ctrl".to_string(),
            "shift" => "Maj".to_string(),
            "alt" => "Alt".to_string(),
            "super" | "meta" | "cmd" => "Win".to_string(),
            _ => p.strip_prefix("Key").or_else(|| p.strip_prefix("Digit")).unwrap_or(p).to_string(),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Touche egui -> nom compris par les raccourcis globaux.
fn key_code(k: egui::Key) -> Option<String> {
    let name = k.name();
    if name.len() == 1 {
        let c = name.chars().next()?;
        if c.is_ascii_alphabetic() {
            return Some(format!("Key{}", c.to_ascii_uppercase()));
        }
        if c.is_ascii_digit() {
            return Some(format!("Digit{c}"));
        }
        return None;
    }
    let ok = name.starts_with('F') && name[1..].parse::<u8>().is_ok()
        || matches!(
            name,
            "Space"
                | "Enter"
                | "Tab"
                | "Backspace"
                | "Insert"
                | "Delete"
                | "Home"
                | "End"
                | "PageUp"
                | "PageDown"
                | "ArrowUp"
                | "ArrowDown"
                | "ArrowLeft"
                | "ArrowRight"
        );
    ok.then(|| name.to_string())
}

impl App {
    pub(super) fn open_settings_tab(&mut self, tab: Tab) {
        self.draft = self.project.settings.clone();
        self.settings_tab = tab;
        self.settings_open = true;
        self.capturing_hotkey = None;
    }

    /// Remet l'onglet affiché à ses valeurs par défaut (sans toucher aux autres).
    fn reset_tab(&mut self) {
        let def = Settings::default();
        let d = &mut self.draft;
        match self.settings_tab {
            Tab::General => {
                d.auto_update = def.auto_update;
                d.confirm_stop_stream = def.confirm_stop_stream;
                d.minimize_to_tray = def.minimize_to_tray;
                d.auto_hide_preview = def.auto_hide_preview;
                d.preview_fps = def.preview_fps;
                d.priority = def.priority;
                d.gpu_priority = def.gpu_priority;
                d.gpu_capture = def.gpu_capture;
            }
            Tab::Audio => {
                d.audio.mic_device = def.audio.mic_device;
                d.audio.desktop_audio = def.audio.desktop_audio;
            }
            Tab::Stream => {
                let (server, key) = (d.stream.server.clone(), d.stream.key.clone());
                d.stream = def.stream;
                (d.stream.server, d.stream.key) = (server, key);
            }
            Tab::Multistream => {
                // Les plateformes d'origine, en gardant les adresses et clés déjà saisies.
                let old = std::mem::take(&mut d.multistream.destinations);
                d.multistream = def.multistream;
                for n in d.multistream.destinations.iter_mut() {
                    if let Some(o) = old.iter().find(|o| o.platform == n.platform) {
                        (n.server, n.key) = (o.server.clone(), o.key.clone());
                    }
                }
            }
            Tab::Restream => d.restream = def.restream,
            Tab::Chat => d.chat = def.chat,
            Tab::Video => (d.width, d.height, d.fps) = (def.width, def.height, def.fps),
            Tab::Record => d.record = def.record,
            Tab::StreamDeck => {
                let password = d.remote.password.clone();
                d.remote = def.remote;
                d.remote.password = password;
                d.remote.electron_checked = true;
            }
            Tab::Hotkeys => d.hotkeys = def.hotkeys,
        }
    }

    pub(super) fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let mut open = true;
        let (mut ok, mut cancel, mut reset) = (false, false, false);
        let size = vec2(800.0f32.min(ctx.content_rect().width() - 40.0), 540.0f32.min(ctx.content_rect().height() - 80.0));
        egui::Window::new(RichText::new("Paramètres").family(theme::bold()))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                // Taille posée par le contenu (avec « fixed_size », la barre de titre
                // s'arrêtait avant le bord droit de la fenêtre).
                ui.set_width(size.x);
                let body_h = size.y - 48.0;
                let tabs_w = 170.0;
                ui.allocate_ui_with_layout(vec2(size.x, body_h), egui::Layout::left_to_right(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    // Onglets.
                    ui.allocate_ui_with_layout(vec2(tabs_w, body_h), egui::Layout::top_down(egui::Align::Min), |ui| {
                        egui::Frame::new().fill(theme::BG).corner_radius(6).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                            ui.set_min_size(vec2(tabs_w - 16.0, body_h - 16.0));
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for tab in Tab::ALL {
                                let active = self.settings_tab == tab;
                                let text = RichText::new(format!("{}  {}", tab.icon(), tab.label())).color(if active { Color32::WHITE } else { theme::TEXT });
                                let b = egui::Button::new(text)
                                    .fill(if active { theme::ACCENT2 } else { Color32::TRANSPARENT })
                                    .stroke(egui::Stroke::NONE)
                                    .corner_radius(5)
                                    .min_size(vec2(tabs_w - 16.0, 30.0));
                                if ui.add(b).clicked() {
                                    self.settings_tab = tab;
                                    self.capturing_hotkey = None;
                                }
                            }
                        });
                    });
                    ui.add_space(16.0);
                    // Contenu de l'onglet.
                    let content_w = size.x - tabs_w - 16.0;
                    ui.allocate_ui_with_layout(vec2(content_w, body_h), egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.set_max_width(content_w);
                        ui.label(RichText::new(self.settings_tab.label()).family(theme::bold()).size(16.0));
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical().id_salt(("parametres", self.settings_tab as u8)).auto_shrink(false).max_height(body_h - 30.0).show(
                            ui,
                            |ui| {
                                ui.set_max_width(content_w - 12.0);
                                // Espacement normal entre éléments côte à côte (la colonne des onglets
                                // le met à zéro, ce qui collait les boutons et libellés du contenu).
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.spacing_mut().item_spacing.y = 6.0;
                                match self.settings_tab {
                                    Tab::General => self.tab_general(ui),
                                    Tab::Stream => self.tab_stream(ui),
                                    Tab::Multistream => self.tab_multistream(ui),
                                    Tab::Restream => self.tab_restream(ui),
                                    Tab::Chat => self.tab_chat(ui),
                                    Tab::Video => self.tab_video(ui),
                                    Tab::Record => self.tab_record(ui),
                                    Tab::Audio => self.tab_audio(ui),
                                    Tab::StreamDeck => self.tab_streamdeck(ui),
                                    Tab::Hotkeys => self.tab_hotkeys(ui),
                                }
                            },
                        );
                    });
                });
                ui.add_space(6.0);
                theme::line(ui);
                ui.add_space(4.0);
                // Boutons du bas.
                ui.horizontal(|ui| {
                    if ui.button("Valeurs par défaut").on_hover_text("Remet cet onglet à ses réglages d'origine").clicked() {
                        reset = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let okb = egui::Button::new(RichText::new("OK").color(Color32::WHITE).strong()).fill(theme::ACCENT).min_size(vec2(84.0, 28.0));
                        if ui.add(okb).clicked() {
                            ok = true;
                        }
                        if ui.add(egui::Button::new("Annuler").min_size(vec2(84.0, 28.0))).clicked() {
                            cancel = true;
                        }
                    });
                });
            });
        if reset {
            self.reset_tab();
        }
        self.capture_hotkey(ctx);
        if ok {
            self.apply_settings(ctx);
        }
        if !open || ok || cancel {
            self.settings_open = false;
            self.capturing_hotkey = None;
        }
    }

    fn apply_settings(&mut self, ctx: &egui::Context) {
        let s = &self.project.settings;
        let video = (self.draft.width, self.draft.height, self.draft.fps) != (s.width, s.height, s.fps);
        // Le mixeur, la transition et le mode studio ont pu changer pendant que la fenêtre était ouverte.
        let (audio, transition, studio) = (s.audio.clone(), s.transition.clone(), s.studio);
        let remote_changed = {
            let (a, b) = (&self.draft.remote, &s.remote);
            (a.enabled, a.port, &a.password, a.lan) != (b.enabled, b.port, &b.password, b.lan)
        };
        let hotkeys_changed = self.draft.hotkeys != s.hotkeys;
        self.draft.restream_only_if_chosen();
        let chat_changed = self.draft.chat != s.chat || self.draft.restream != s.restream || self.draft.stream.service != s.stream.service;
        self.acc_form.save();
        if (&self.draft.priority, self.draft.gpu_priority) != (&self.project.settings.priority, self.project.settings.gpu_priority) {
            crate::perf::apply(&self.draft.priority, self.draft.gpu_priority);
        }
        let gpu_capture_changed = self.draft.gpu_capture != s.gpu_capture;
        self.project.settings = self.draft.clone();
        if gpu_capture_changed && !self.apply_gpu_capture() {
            self.notify("Capture sur la carte graphique : redémarrez MyStream pour l'activer.", false);
        }
        // Volumes et filtres : ceux du mixeur ; micro et son du bureau : ceux de l'onglet Audio.
        let (mic_device, desktop_audio) = (self.draft.audio.mic_device.clone(), self.draft.audio.desktop_audio);
        self.project.settings.audio = audio;
        self.project.settings.audio.mic_device = mic_device;
        self.project.settings.audio.desktop_audio = desktop_audio;
        self.project.settings.transition = transition;
        self.project.settings.studio = studio;
        if video {
            self.runtimes.clear(); // les captures repartent à la nouvelle cadence
            self.shared.sizes.lock().clear();
            self.start_engine(ctx);
        }
        self.touch();
        self.notify("Paramètres enregistrés.", false);
        if remote_changed {
            self.apply_remote();
        }
        if chat_changed {
            self.chat.restart(&self.project.settings.chat, &self.project.settings.restream);
            self.live = Default::default();
        }
        if hotkeys_changed {
            let errors = self.apply_hotkeys();
            if !errors.is_empty() {
                self.notify(format!("Raccourcis refusés : {}", errors.join(", ")), true);
            }
        }
    }

    /* Onglets ------------------------------------------------------------- */

    fn tab_general(&mut self, ui: &mut egui::Ui) {
        section(ui, "Live");
        ui.checkbox(&mut self.draft.confirm_stop_stream, "Demander confirmation avant d'arrêter le streaming");
        ui.checkbox(
            &mut self.draft.auto_hide_preview,
            "Pendant un live, mettre l'aperçu en pause quand MyStream n'est pas au premier plan (allège la carte graphique en jeu)",
        );
        grid(ui, "apercu", |ui| {
            ui.label("Images par seconde de l'aperçu");
            let label = |f: u32| match f {
                0 => "Automatique : 30 pendant le live (recommandé)".to_string(),
                1 => "Toujours comme le live".to_string(),
                30 => "30 (plus léger)".to_string(),
                f => format!("{f} (le plus léger)"),
            };
            egui::ComboBox::from_id_salt("apercu-ips").selected_text(label(self.draft.preview_fps)).show_ui(ui, |ui| {
                for f in [0, 1, 30, 15] {
                    ui.selectable_value(&mut self.draft.preview_fps, f, label(f));
                }
            });
            ui.end_row();
        });
        hint(
            ui,
            "Seulement l'aperçu dans MyStream : le live et l'enregistrement gardent leur cadence. Moins d'images dans l'aperçu = plus de carte graphique pour le live, donc un live plus fluide pour les spectateurs.",
        );
        ui.checkbox(&mut self.draft.minimize_to_tray, "Réduire dans la zone de notification (près de l'horloge)");
        section(ui, "Priorité");
        grid(ui, "priorite", |ui| {
            ui.label("Priorité de MyStream");
            let p = &mut self.draft.priority;
            let label = crate::perf::LEVELS.iter().find(|(k, _)| k == p).map(|(_, l)| *l).unwrap_or(crate::perf::LEVELS[1].1);
            egui::ComboBox::from_id_salt("priorite").width(360.0).selected_text(label).show_ui(ui, |ui| {
                for (k, l) in crate::perf::LEVELS {
                    ui.selectable_value(p, k.to_string(), l);
                }
            });
            ui.end_row();
        });
        hint(ui, "S'applique aussi à l'encodage (FFmpeg), sans dépasser « supérieure à la normale ».");
        ui.checkbox(&mut self.draft.gpu_priority, "Priorité haute sur la carte graphique (live fluide quand le jeu sature la carte)");
        hint(ui, "Le jeu peut perdre quelques images par seconde. Windows ne l'accorde que si MyStream est lancé en administrateur, comme OBS.");
        ui.checkbox(&mut self.draft.gpu_capture, "Captures d'écran, de fenêtre et de jeu sur la carte graphique (comme OBS)");
        hint(
            ui,
            "L'image capturée ne fait plus d'aller-retour par le processeur : moins de processeur et de mémoire utilisés, live plus fluide en jeu. Décochez en cas de souci d'affichage (activation au prochain lancement).",
        );
        section(ui, "Mises à jour");
        ui.checkbox(&mut self.draft.auto_update, "Installer automatiquement les mises à jour");
        hint(
            ui,
            "MyStream vérifie au démarrage puis toutes les 30 minutes. La mise à jour se télécharge en arrière-plan, jamais pendant un live ou un enregistrement, et s'applique au prochain lancement.",
        );
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("Version installée : {}", super::version_label())).color(theme::MUTED));
            if ui.button("Rechercher maintenant").clicked() {
                self.check_updates(true);
            }
        });
        if let Some(text) = self.update_message() {
            hint(ui, &text);
        }
        section(ui, "Version Electron");
        hint(ui, "Reprend le chat (Twitch et Kick en direct, ou Restream) et les réglages Restream de MyStream (version Electron). Validez ensuite avec OK.");
        if ui.button("Reprendre les réglages de la version Electron").clicked() {
            match crate::model::electron_config() {
                Some(e) => {
                    crate::model::import_electron(&mut self.draft, &e["settings"]);
                    self.notify(format!("Réglages repris : chat « {} ». Cliquez sur OK pour les garder.", self.draft.chat.mode), false);
                }
                None => self.notify("Version Electron introuvable sur ce PC.", true),
            }
        }
    }

    fn tab_stream(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        section(ui, "Destination");
        grid(ui, "stream", |ui| {
            ui.label("Service");
            super::extras::service_combo(ui, "service", &mut d.stream);
            ui.end_row();
            if d.stream.service != "restream" && d.stream.service != "multi" {
                ui.label("Serveur");
                ui.add(egui::TextEdit::singleline(&mut d.stream.server).hint_text("rtmp://live.twitch.tv/app").desired_width(300.0));
                ui.end_row();
                ui.label("Clé de stream");
                ui.add(egui::TextEdit::singleline(&mut d.stream.key).password(true).desired_width(300.0));
                ui.end_row();
            }
        });
        if d.stream.service == "restream" {
            hint(ui, "Le live part vers votre application Restream (onglet Restream), qui le relaie vers Twitch et Kick sans le réencoder.");
        }
        let mut open_multi = false;
        if d.stream.service == "multi" {
            let n = d.multistream.destinations.iter().filter(|x| x.enabled).count();
            hint(
                ui,
                &format!(
                    "MyStream encode le live une seule fois et l'envoie lui-même à chaque plateforme, sans réencodage : plus besoin de l'application Restream. {n} plateforme(s) activée(s)."
                ),
            );
            let total: u32 = d.multistream.destinations.iter().filter(|x| x.enabled).map(|x| x.bitrate(d.stream.video_bitrate) + d.stream.audio_bitrate).sum();
            let encodes = {
                let mut r: Vec<u32> = d.multistream.destinations.iter().filter(|x| x.enabled).map(|x| x.bitrate(d.stream.video_bitrate)).collect();
                r.sort();
                r.dedup();
                r.len()
            };
            hint(
                ui,
                &format!(
                    "Votre connexion envoie le flux une fois par plateforme : prévoyez au moins {} Mb/s en envoi. {}",
                    format!("{:.1}", total as f32 / 1000.0 * 1.2).replace('.', ","),
                    if encodes > 1 {
                        format!("{encodes} débits différents : {encodes} encodages (carte graphique un peu plus sollicitée).")
                    } else {
                        String::new()
                    }
                ),
            );
            open_multi = ui.button("🔀  Choisir les plateformes (onglet Multistream)").clicked();
        }
        if open_multi {
            self.settings_tab = Tab::Multistream;
            return;
        }
        let d = &mut self.draft;
        section(ui, "Qualité");
        grid(ui, "stream-q", |ui| {
            ui.label("Encodeur vidéo");
            egui::ComboBox::from_id_salt("enc").width(300.0).selected_text(output::encoder_label(&d.stream.encoder)).show_ui(ui, |ui| {
                ui.selectable_value(&mut d.stream.encoder, "auto".to_string(), output::encoder_label("auto"));
                for e in output::encoders() {
                    ui.selectable_value(&mut d.stream.encoder, e.clone(), output::encoder_label(e));
                }
            });
            ui.end_row();
            ui.label("Débit vidéo");
            ui.add(egui::DragValue::new(&mut d.stream.video_bitrate).range(500..=50000).speed(50).suffix(" kb/s"));
            ui.end_row();
            ui.label("Débit audio");
            egui::ComboBox::from_id_salt("ab").selected_text(format!("{} kb/s", d.stream.audio_bitrate)).show_ui(ui, |ui| {
                for b in [96, 128, 160, 192, 256, 320] {
                    ui.selectable_value(&mut d.stream.audio_bitrate, b, format!("{b} kb/s"));
                }
            });
            ui.end_row();
            if x264(&d.stream.encoder) {
                ui.label("Préréglage x264");
                preset_combo(ui, "preset-stream", &mut d.stream.preset);
                ui.end_row();
            }
        });
        hint(ui, "Twitch accepte jusqu'à 6 000 kb/s (8 000 pour les partenaires), Kick jusqu'à 8 000 kb/s.");
        // Débit trop haut pour une plateforme utilisée : elle coupe ou dégrade le live.
        // En multistream, seules les plateformes sans débit propre suivent ce réglage.
        let limit = if d.stream.service == "multi" {
            d.multistream.destinations.iter().filter(|x| x.enabled && x.video_bitrate == 0).filter_map(|x| x.max_bitrate()).min()
        } else {
            crate::model::Destination::new(&d.stream.service).max_bitrate()
        };
        if let Some(max) = limit.filter(|m| d.stream.video_bitrate > *m) {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!(
                        "{} kb/s, c'est plus que ce qu'accepte une de vos plateformes ({max} kb/s) : elle risque de couper ou de saccader.",
                        d.stream.video_bitrate
                    ))
                    .size(12.0)
                    .color(theme::DANGER),
                );
                if ui.button(format!("Régler sur {max} kb/s")).clicked() {
                    d.stream.video_bitrate = max;
                }
            });
        }
    }

    fn tab_multistream(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.x = 8.0;
        if self.draft.stream.service != "multi" {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Le multistream n'est pas le service choisi.").color(theme::DANGER));
                if ui.button("L'utiliser pour le live").clicked() {
                    self.draft.stream.service = "multi".into();
                }
            });
        }
        hint(
            ui,
            "MyStream envoie le live directement à plusieurs plateformes en même temps, sans réencodage (comme l'application Restream, mais intégré). Une plateforme qui tombe ne coupe pas les autres et se reconnecte toute seule.",
        );
        section(ui, "Plateformes");
        let mut remove = None;
        let common = self.draft.stream.video_bitrate;
        let twitch_connected = crate::accounts::account("twitch").connected();
        let kick_connected = crate::accounts::account("kick").connected();
        for (i, d) in self.draft.multistream.destinations.iter_mut().enumerate() {
            egui::Frame::new().fill(theme::BG).corner_radius(6).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.checkbox(&mut d.enabled, "");
                    let (r, _) = ui.allocate_exact_size(vec2(10.0, 14.0), egui::Sense::hover());
                    let c = crate::chat::platform_color(&d.platform);
                    ui.painter().circle_filled(r.center(), 4.0, Color32::from_rgb(c[0], c[1], c[2]));
                    if d.platform == "custom" {
                        ui.add(egui::TextEdit::singleline(&mut d.name).hint_text("Nom (ex. Trovo)").desired_width(180.0));
                    } else {
                        ui.label(theme::title(d.label()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::tool(ui, "🗑", "Retirer cette plateforme") {
                            remove = Some(i);
                        }
                    });
                });
                ui.add_enabled_ui(d.enabled, |ui| {
                    grid(ui, &format!("dest{i}"), |ui| {
                        ui.label("Serveur");
                        let hint_server = match d.platform.as_str() {
                            "kick" => "rtmps://….global-contribute.live-video.net:443",
                            _ => "rtmp://…",
                        };
                        ui.add(egui::TextEdit::singleline(&mut d.server).hint_text(hint_server).desired_width(300.0));
                        ui.end_row();
                        ui.label("Clé de stream");
                        let key_hint = match d.platform.as_str() {
                            "twitch" if twitch_connected => "vide : lue sur votre compte Twitch",
                            "kick" if kick_connected => "lue sur votre compte Kick à chaque live",
                            _ => "",
                        };
                        ui.add(egui::TextEdit::singleline(&mut d.key).password(true).hint_text(key_hint).desired_width(300.0));
                        ui.end_row();
                        ui.label("Débit vidéo");
                        ui.horizontal(|ui| {
                            let mut own = d.video_bitrate > 0;
                            if ui.checkbox(&mut own, "Propre à cette plateforme").changed() {
                                d.video_bitrate = if own { d.max_bitrate().unwrap_or(common).min(common.max(d.max_bitrate().unwrap_or(common))) } else { 0 };
                            }
                            if own {
                                ui.add(egui::DragValue::new(&mut d.video_bitrate).range(500..=50000).speed(50).suffix(" kb/s"));
                            } else {
                                ui.label(RichText::new(format!("comme Paramètres > Stream : {common} kb/s")).size(12.0).color(theme::MUTED));
                            }
                        });
                        ui.end_row();
                    });
                    if let Some(max) = d.max_bitrate().filter(|m| d.bitrate(common) > *m) {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{} accepte au plus {max} kb/s : au-delà, le live risque de couper ou de saccader.", d.label())).size(12.0).color(theme::DANGER));
                            if ui.button(format!("Régler sur {max} kb/s")).clicked() {
                                d.video_bitrate = max;
                            }
                        });
                    }
                    match d.platform.as_str() {
                        "twitch" => hint(ui, "Clé : dashboard.twitch.tv > Paramètres > Streaming. Avec votre compte Twitch connecté (plus bas), laissez-la vide : MyStream la récupère tout seul."),
                        "kick" if kick_connected => hint(ui, "Compte Kick connecté : MyStream récupère le serveur et la clé actuels à chaque live, rien à recopier."),
                        "kick" => hint(ui, "Serveur et clé : dashboard.kick.com > URL et clé du stream. Kick les change souvent : connectez votre compte Kick (plus bas) pour qu'ils soient récupérés tout seuls, ou recopiez-les avant le live. « /app » est ajouté automatiquement."),
                        "youtube" => hint(ui, "Clé : YouTube Studio > Passer au direct > Clé de flux."),
                        _ => {}
                    }
                });
            });
        }
        if let Some(i) = remove {
            self.draft.multistream.destinations.remove(i);
        }
        ui.menu_button("➕  Ajouter une plateforme", |ui| {
            for (p, l) in
                [("twitch", "Twitch"), ("kick", "Kick"), ("youtube", "YouTube"), ("facebook", "Facebook Live"), ("custom", "Serveur RTMP personnalisé")]
            {
                if ui.button(l).clicked() {
                    self.draft.multistream.destinations.push(crate::model::Destination::new(p));
                    ui.close();
                }
            }
        });

        section(ui, "Comptes : titre, catégorie et spectateurs");
        hint(
            ui,
            "Facultatif : connectez vos comptes pour changer le titre et la catégorie sur les deux plateformes d'un coup (dock « Titre et catégorie ») et voir vos spectateurs. Le live fonctionne sans.",
        );
        hint(
            ui,
            &format!("Il faut une application développeur gratuite par plateforme. Indiquez-y cette adresse de redirection : {}", crate::accounts::REDIRECT),
        );
        if ui.button("📋  Copier l'adresse de redirection").clicked() {
            ui.ctx().copy_text(crate::accounts::REDIRECT.to_string());
            self.notify("Adresse de redirection copiée.", false);
        }
        self.accounts_ui(ui);
    }

    fn accounts_ui(&mut self, ui: &mut egui::Ui) {
        let f = &mut self.acc_form;
        f.load();
        // Résultat d'une connexion terminée.
        if let Some((i, r)) = f.result.lock().take() {
            f.busy = None;
            match r {
                Ok(login) => {
                    let c = &mut self.draft.chat;
                    let channel = if i == 0 { &mut c.twitch_channel } else { &mut c.kick_channel };
                    if channel.trim().is_empty() {
                        *channel = login.clone();
                    }
                    if c.mode == "off" {
                        c.mode = "direct".into();
                    }
                    f.message = Some((format!("Compte {} connecté : {login}. Le chat de la chaîne est réglé (validez avec OK).", NAMES[i]), false));
                    self.live = Default::default();
                }
                Err(e) => f.message = Some((e, true)),
            }
        }
        for (i, p) in crate::accounts::PLATFORMS.iter().enumerate() {
            let acc = crate::accounts::account(p);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(theme::title(NAMES[i]));
                if acc.connected() {
                    ui.label(RichText::new(format!("✔ connecté : {}", acc.login)).color(theme::SUCCESS));
                } else {
                    ui.label(RichText::new("non connecté").color(theme::MUTED));
                }
            });
            grid(ui, &format!("app-{p}"), |ui| {
                ui.label("Client ID");
                ui.add(egui::TextEdit::singleline(&mut f.ids[i]).desired_width(300.0));
                ui.end_row();
                ui.label("Client Secret");
                ui.add(egui::TextEdit::singleline(&mut f.secrets[i]).password(true).desired_width(300.0));
                ui.end_row();
            });
            ui.horizontal(|ui| {
                let busy_here = f.busy.as_ref().is_some_and(|(b, _)| *b == i);
                if busy_here {
                    ui.spinner();
                    ui.label(RichText::new("Validez la connexion dans votre navigateur…").color(theme::MUTED));
                    if ui.button("Annuler").clicked()
                        && let Some((_, c)) = &f.busy
                    {
                        c.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                } else if acc.connected() {
                    if ui.button("Déconnecter").clicked() {
                        crate::accounts::disconnect(p);
                        self.live = Default::default();
                    }
                } else if ui.add_enabled(f.busy.is_none(), egui::Button::new(format!("Connecter mon compte {}", NAMES[i]))).clicked() {
                    crate::accounts::set_app(p, &f.ids[i], &f.secrets[i]);
                    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    f.busy = Some((i, cancel.clone()));
                    f.message = None;
                    let (result, ctx, p) = (f.result.clone(), ui.ctx().clone(), p.to_string());
                    std::thread::spawn(move || {
                        let r = crate::accounts::connect(&p, super::open_path, &cancel);
                        *result.lock() = Some((i, r));
                        ctx.request_repaint();
                    });
                }
                if ui.link(if i == 0 { "Créer l'application (dev.twitch.tv)" } else { "Créer l'application (kick.com)" }).clicked() {
                    super::open_path(if i == 0 { "https://dev.twitch.tv/console/apps" } else { "https://kick.com/settings/developer" });
                }
            });
        }
        if let Some((m, err)) = &f.message {
            ui.label(RichText::new(m).size(12.0).color(if *err { theme::DANGER } else { theme::SUCCESS }));
        }
    }

    fn tab_restream(&mut self, ui: &mut egui::Ui) {
        let chosen = self.draft.stream.service == "restream";
        if !chosen {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new("Restream n'est pas le service choisi : ces réglages ne sont pas utilisés.").color(theme::MUTED));
                if ui.button("Utiliser Restream pour le live").clicked() {
                    self.draft.stream.service = "restream".into();
                }
            });
        }
        let chosen = self.draft.stream.service == "restream";
        ui.add_enabled_ui(chosen, |ui| self.tab_restream_fields(ui));
    }

    fn tab_restream_fields(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        hint(ui, "Votre application Restream (BloopStudio) : MyStream lui envoie le live, lit le chat et gère titre, catégorie et spectateurs.");
        grid(ui, "restream", |ui| {
            let r = &mut d.restream;
            ui.label("Adresse de l'interface");
            ui.add(egui::TextEdit::singleline(&mut r.url).hint_text("http://localhost:3050").desired_width(300.0));
            ui.end_row();
            ui.label("Mot de passe (si défini)");
            ui.add(egui::TextEdit::singleline(&mut r.password).password(true).desired_width(300.0));
            ui.end_row();
            ui.label("Adresse RTMP");
            ui.add(egui::TextEdit::singleline(&mut r.rtmp_url).hint_text("seulement si différente de l'interface").desired_width(300.0));
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut r.allow_self_signed, "Accepter un certificat HTTPS auto-signé");
            ui.end_row();
        });
        let test = self.live.test.clone();
        ui.horizontal(|ui| {
            if ui.button("Tester la connexion").clicked() {
                let (cfg, test) = (d.restream.clone(), test.clone());
                *test.lock() = Some(("Test en cours…".into(), false));
                std::thread::spawn(move || {
                    let r = restream::ingest_url(&cfg).and_then(|(url, _)| restream::check_rtmp(&url).map(|_| url));
                    *test.lock() = Some(match r {
                        Ok(url) => (format!("Connexion réussie : le live partira vers {}", url.rsplit_once('/').map(|x| x.0).unwrap_or(&url)), false),
                        Err(e) => (e, true),
                    });
                });
            }
        });
        if let Some((m, err)) = test.lock().clone() {
            ui.label(RichText::new(m).size(12.0).color(if err { theme::DANGER } else { theme::SUCCESS }));
        }
    }

    fn tab_chat(&mut self, ui: &mut egui::Ui) {
        let restream_chosen = self.draft.stream.service == "restream";
        self.draft.restream_only_if_chosen();
        let c = &mut self.draft.chat;
        if c.mode == "twitch" {
            c.mode = "direct".into(); // ancien réglage « Twitch en direct »
        }
        grid(ui, "chat", |ui| {
            ui.label("Source du chat");
            let label = |m: &str| match m {
                "restream" => "Restream (Twitch + Kick, avec badges)",
                "direct" => "Direct (Twitch + Kick, sans compte)",
                _ => "Désactivé",
            };
            egui::ComboBox::from_id_salt("chatmode").width(300.0).selected_text(label(&c.mode)).show_ui(ui, |ui| {
                for m in ["off", "restream", "direct"] {
                    let allowed = m != "restream" || restream_chosen;
                    ui.add_enabled_ui(allowed, |ui| {
                        ui.selectable_value(&mut c.mode, m.to_string(), label(m))
                            .on_disabled_hover_text("Choisissez Restream comme service (Paramètres > Stream) pour l'utiliser.");
                    });
                }
            });
            ui.end_row();
            if c.mode == "direct" {
                ui.label("Chaîne Twitch");
                ui.add(egui::TextEdit::singleline(&mut c.twitch_channel).hint_text("nom de la chaîne").desired_width(300.0));
                ui.end_row();
                ui.label("Chaîne Kick");
                ui.add(egui::TextEdit::singleline(&mut c.kick_channel).hint_text("nom de la chaîne").desired_width(300.0));
                ui.end_row();
            }
        });
        match c.mode.as_str() {
            "restream" => hint(
                ui,
                "Restream regroupe les chats de Twitch et de Kick via leurs API officielles (badges et emotes inclus). Pour Kick, Restream doit être joignable en HTTPS (voir sa documentation).",
            ),
            "direct" => hint(
                ui,
                "Kick : MyStream lit la page de chat officielle de votre chaîne (celle que Kick fournit pour OBS), avec ses badges et emotes. Aucun compte n'est nécessaire.",
            ),
            _ => {}
        }
    }

    fn tab_video(&mut self, ui: &mut egui::Ui) {
        let busy = !self.shared.outputs.lock().is_empty();
        let d = &mut self.draft;
        ui.add_enabled_ui(!busy, |ui| {
            grid(ui, "video", |ui| {
                ui.label("Résolution de base (canevas)");
                egui::ComboBox::from_id_salt("res").selected_text(format!("{} × {}", d.width, d.height)).show_ui(ui, |ui| {
                    for (w, h) in RESOLUTIONS {
                        if ui.selectable_label(d.width == w && d.height == h, format!("{w} × {h}")).clicked() {
                            (d.width, d.height) = (w, h);
                        }
                    }
                });
                ui.end_row();
                ui.label("Images par seconde");
                egui::ComboBox::from_id_salt("fps").selected_text(d.fps.to_string()).show_ui(ui, |ui| {
                    for f in [24, 25, 30, 48, 50, 60] {
                        ui.selectable_value(&mut d.fps, f, f.to_string());
                    }
                });
                ui.end_row();
            });
        });
        if busy {
            hint(ui, "Arrêtez le streaming et l'enregistrement pour changer la vidéo.");
        }
        hint(ui, "Les captures sont limitées à cette cadence, même si le jeu tourne plus vite.");
    }

    fn tab_record(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        grid(ui, "rec", |ui| {
            ui.label("Dossier");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut d.record.folder).desired_width(230.0));
                if ui.button("Parcourir…").clicked()
                    && let Some(p) = rfd::FileDialog::new().set_directory(&d.record.folder).pick_folder()
                {
                    d.record.folder = p.to_string_lossy().into_owned();
                }
            });
            ui.end_row();
            ui.label("Format");
            let label = |f: &str| match f {
                "mp4" => "MP4 (H.264 / AAC)",
                "webm" => "WebM (VP9 / Opus), encodé par le processeur",
                _ => "MKV (H.264 / AAC), résiste aux coupures",
            };
            egui::ComboBox::from_id_salt("fmt").width(300.0).selected_text(label(&d.record.format)).show_ui(ui, |ui| {
                for f in ["mkv", "mp4", "webm"] {
                    ui.selectable_value(&mut d.record.format, f.to_string(), label(f));
                }
            });
            ui.end_row();
            ui.label("Débit vidéo");
            ui.add(egui::DragValue::new(&mut d.record.video_bitrate).range(2000..=150000).speed(100).suffix(" kb/s"));
            ui.end_row();
            ui.label("Débit audio");
            egui::ComboBox::from_id_salt("rab").selected_text(format!("{} kb/s", d.record.audio_bitrate)).show_ui(ui, |ui| {
                for b in [128, 160, 192, 256, 320] {
                    ui.selectable_value(&mut d.record.audio_bitrate, b, format!("{b} kb/s"));
                }
            });
            ui.end_row();
            if x264(&d.stream.encoder) && d.record.format != "webm" {
                ui.label("Préréglage x264");
                preset_combo(ui, "preset-rec", &mut d.record.preset);
                ui.end_row();
            }
        });
        hint(ui, "MKV est recommandé : le fichier reste lisible même si le PC s'arrête pendant l'enregistrement.");
    }

    fn tab_audio(&mut self, ui: &mut egui::Ui) {
        let a = &mut self.draft.audio;
        grid(ui, "audio", |ui| {
            ui.label("Micro / auxiliaire");
            let label = |m: &str| match m {
                "" => "Micro par défaut de Windows".to_string(),
                "off" => "Désactivé".to_string(),
                m => m.to_string(),
            };
            egui::ComboBox::from_id_salt("micro").width(300.0).selected_text(label(&a.mic_device)).show_ui(ui, |ui| {
                ui.selectable_value(&mut a.mic_device, String::new(), label(""));
                ui.selectable_value(&mut a.mic_device, "off".to_string(), label("off"));
                for m in crate::audio::input_devices() {
                    ui.selectable_value(&mut a.mic_device, m.clone(), m);
                }
            });
            ui.end_row();
            ui.label("");
            ui.checkbox(&mut a.desktop_audio, "Capturer le son du bureau (tout le PC, hors MyStream)");
            ui.end_row();
        });
        hint(ui, "Pour un autre micro ou une carte son en plus, ajoutez une source « Entrée audio » (avec suppression du bruit).");
    }

    fn tab_streamdeck(&mut self, ui: &mut egui::Ui) {
        let clients = self.remote.as_ref().map(|r| r.clients()).unwrap_or(0);
        let running = self.remote.is_some();
        let d = &mut self.draft.remote;
        hint(ui, "Télécommande compatible obs-websocket 5 : plugin Stream Deck MyStream, plugins OBS du Stream Deck, Touch Portal, Companion…");
        ui.checkbox(&mut d.enabled, "Activer la télécommande");
        ui.add_enabled_ui(d.enabled, |ui| {
            grid(ui, "remote", |ui| {
                ui.label("Port");
                ui.add(egui::DragValue::new(&mut d.port).range(1024..=65535));
                ui.end_row();
                ui.label("Mot de passe");
                ui.horizontal(|ui| {
                    let shown = self.show_password;
                    ui.add(egui::TextEdit::singleline(&mut d.password).password(!shown).desired_width(170.0));
                    if ui.button(if shown { "Masquer" } else { "Afficher" }).clicked() {
                        self.show_password = !shown;
                    }
                    if ui.button("Copier").clicked() {
                        ui.ctx().copy_text(d.password.clone());
                    }
                    if ui.button("Nouveau").on_hover_text("Génère un nouveau mot de passe (à recopier dans le Stream Deck)").clicked() {
                        d.password = crate::remote::random_token(16);
                    }
                });
                ui.end_row();
                ui.label("");
                ui.checkbox(&mut d.lan, "Accepter les autres appareils du réseau local (téléphone, autre PC)");
                ui.end_row();
                ui.label("État");
                let (text, color) = match (running, clients) {
                    (false, _) => ("Télécommande arrêtée".to_string(), theme::MUTED),
                    (true, 0) => ("En attente : aucun appareil connecté".to_string(), theme::WARN),
                    (true, n) => (format!("{n} appareil(s) connecté(s)"), theme::SUCCESS),
                };
                ui.label(RichText::new(text).color(color));
                ui.end_row();
            });
        });
        section(ui, "Plugin Stream Deck MyStream");
        hint(ui, "Dans le logiciel Stream Deck, réglages d'une touche MyStream > Connexion : adresse 127.0.0.1, ce port et ce mot de passe.");
        if ui.link(RichText::new("Télécharger le plugin Stream Deck MyStream").color(theme::ACCENT)).clicked() {
            super::open_path("https://github.com/TheDEMON78/mystream/raw/streamdeck-plugin/MyStream.streamDeckPlugin");
        }
    }

    fn tab_hotkeys(&mut self, ui: &mut egui::Ui) {
        hint(ui, "Fonctionnent même en jeu. Cliquez sur une case puis appuyez sur la combinaison voulue (Échap pour annuler).");
        ui.add_space(4.0);
        grid(ui, "hotkeys", |ui| {
            for (action, label) in HOTKEY_ACTIONS {
                ui.label(label);
                ui.horizontal(|ui| {
                    let current = self.draft.hotkeys.get(action).cloned().unwrap_or_default();
                    let capturing = self.capturing_hotkey.as_deref() == Some(action);
                    let text = if capturing {
                        RichText::new("Appuyez sur les touches…").color(theme::WARN)
                    } else if current.trim().is_empty() {
                        RichText::new("Aucun").color(theme::MUTED)
                    } else {
                        RichText::new(pretty_hotkey(&current)).color(theme::TEXT)
                    };
                    let b = egui::Button::new(text).min_size(vec2(200.0, 26.0)).fill(if capturing { theme::PANEL2 } else { theme::BG });
                    if ui.add(b).clicked() {
                        self.capturing_hotkey = Some(action.to_string());
                    }
                    if !current.is_empty() && ui.small_button("×").on_hover_text("Retirer le raccourci").clicked() {
                        self.draft.hotkeys.insert(action.to_string(), String::new());
                    }
                });
                ui.end_row();
            }
        });
    }

    /// Enregistre la combinaison tapée pour le raccourci en cours de saisie.
    fn capture_hotkey(&mut self, ctx: &egui::Context) {
        let Some(action) = self.capturing_hotkey.clone() else { return };
        let pressed = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key { key, pressed: true, modifiers, .. } => Some((*key, *modifiers)),
                _ => None,
            })
        });
        let Some((key, m)) = pressed else { return };
        if key == egui::Key::Escape {
            self.capturing_hotkey = None;
            return;
        }
        let Some(code) = key_code(key) else { return };
        let mut parts = Vec::new();
        if m.ctrl {
            parts.push("ctrl".to_string());
        }
        if m.shift {
            parts.push("shift".to_string());
        }
        if m.alt {
            parts.push("alt".to_string());
        }
        parts.push(code);
        self.draft.hotkeys.insert(action, parts.join("+"));
        self.capturing_hotkey = None;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn raccourci_lisible() {
        assert_eq!(super::pretty_hotkey("ctrl+shift+KeyS"), "Ctrl + Maj + S");
        assert_eq!(super::pretty_hotkey("alt+F9"), "Alt + F9");
        assert_eq!(super::pretty_hotkey("ctrl+Digit1"), "Ctrl + 1");
    }
}
