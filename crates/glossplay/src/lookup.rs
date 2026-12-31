//! One subtitle picker for local videos. Only one request may decide the
//! primary track. The generation also has to match the currently open video.
mod assrt;
mod jimaku;

use crate::app::App;
use crate::i18n::{Tr, t};
use crate::jobs::Msg;
use crate::session::{Load, Origin, Secondary, Session, SubTrack};
use crate::settings_ui::SettingsTab;
use eframe::egui;
use gp_ai::{AiError, SubtitleFile as File};
use gp_core::{Cue, SubFormat, config::Config};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Provider {
    #[default]
    Jimaku,
    Assrt,
}

impl Provider {
    pub fn active(cfg: &Config) -> Option<Self> {
        match gp_core::lang::normalize(&cfg.general.learn_lang).as_str() {
            "ja" if cfg.jimaku.enabled => Some(Self::Jimaku),
            "zh" if cfg.assrt.enabled => Some(Self::Assrt),
            _ => None,
        }
    }

    pub fn key(self, cfg: &Config) -> String {
        let (var, service) = match self {
            Self::Jimaku => ("JIMAKU_API_KEY", &cfg.jimaku),
            Self::Assrt => ("ASSRT_API_TOKEN", &cfg.assrt),
        };
        std::env::var(var)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| service.api_key.clone())
            .trim()
            .to_owned()
    }

    fn lang(self) -> &'static str {
        match self {
            Self::Jimaku => "ja",
            Self::Assrt => "zh",
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Jimaku => "Jimaku",
            Self::Assrt => "ASSRT",
        }
    }
    fn text(self, ja: Tr, zh: Tr) -> Tr {
        match self {
            Self::Jimaku => ja,
            Self::Assrt => zh,
        }
    }

    pub fn has_track(self, s: &Session) -> bool {
        s.tracks.iter().any(|tr| {
            tr.is_text()
                && !matches!(tr.load, Load::Failed(_))
                && tr.track.lang.as_deref() == Some(self.lang())
        })
    }
}

fn eligible(s: &Session, cfg: &Config) -> bool {
    Provider::active(cfg).is_some_and(|p| !p.has_track(s))
        && s.tracks_discovered
        && !s.is_url()
        && (crate::search_ui::is_video(&s.media)
            || s.media.rsplit_once('.').is_some_and(|(_, ext)| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "m2ts" | "ts" | "mts" | "ogm" | "flv" | "wmv"
                )
            }))
}

#[derive(Serialize, Deserialize)]
struct Preference {
    entry: u64,
    release: String,
}

struct Cache {
    subtitles: PathBuf,
    preference: Option<PathBuf>,
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Cache {
    fn jimaku(
        root: &Path,
        media_key: &str,
        video: &Path,
        ep: Option<&crate::jimaku_match::Episode>,
    ) -> Self {
        // A shared Downloads folder might have several shows, or several seasons.
        let preference = ep.filter(|ep| !ep.title.is_empty()).map(|ep| {
            let folder = video.parent().unwrap_or(Path::new("")).to_string_lossy();
            let id = digest(&format!(
                "{folder}\n{}\n{:?}",
                ep.title.to_lowercase(),
                ep.season
            ));
            root.join(format!("series-{id}.json"))
        });
        Self {
            subtitles: root.join(format!("{}.ja.srt", digest(media_key))),
            preference,
        }
    }

    fn assrt(root: &Path, media_key: &str) -> Self {
        Self {
            subtitles: root.join(format!("{}.zh.srt", digest(media_key))),
            preference: None,
        }
    }

    fn cached(&self, name: &str) -> Option<Reply> {
        Some(Reply::Ready {
            cues: self.load()?,
            name: name.into(),
            path: self.subtitles.clone(),
            pending: Some(Pending(Vec::new())),
        })
    }

    fn downloaded(&self, cues: Vec<Cue>, name: String, pref: Option<&Preference>) -> Reply {
        let pending = self.stage(&cues, pref).ok();
        Reply::Ready {
            cues,
            name,
            path: self.subtitles.clone(),
            pending,
        }
    }

    fn load(&self) -> Option<Vec<Cue>> {
        let path = &self.subtitles;
        if path.metadata().ok()?.len() > gp_core::subs::MAX_SUBTITLE_BYTES as u64 {
            return None;
        }
        gp_core::parse_subtitles(&std::fs::read(path).ok()?, Some(SubFormat::Srt)).ok()
    }

    fn preferred(&self) -> Option<Preference> {
        let path = self.preference.as_ref()?;
        if path.metadata().ok()?.len() > 8192 {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    fn stage(&self, cues: &[Cue], preference: Option<&Preference>) -> std::io::Result<Pending> {
        std::fs::create_dir_all(self.subtitles.parent().unwrap())?;
        let mut pending = Pending(Vec::new());
        pending.add(&self.subtitles, gp_core::write_srt(cues).as_bytes())?;
        if let (Some(path), Some(preference)) = (self.preference.as_ref(), preference) {
            pending.add(path, &serde_json::to_vec(preference)?)?;
        }
        Ok(pending)
    }
}

/// Write on the worker, but only publish the files after the UI has checked
/// both request and session. A cancelled download cannot undo a later choice.
pub struct Pending(Vec<(PathBuf, PathBuf)>);
impl Pending {
    fn add(&mut self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let mut out = std::fs::File::create_new(&tmp)?;
        self.0.push((tmp, path.to_owned()));
        out.write_all(data)
    }

    fn commit(mut self) -> std::io::Result<()> {
        while let Some((tmp, path)) = self.0.first() {
            std::fs::rename(tmp, path)?;
            self.0.remove(0);
        }
        Ok(())
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        for (tmp, _) in &self.0 {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

enum Action {
    Auto,
    Search(String),
    List(u64, u32),
    Download(u64, File),
}

pub struct Listing {
    id: u64,
    label: String,
}

pub enum Reply {
    Titles(Vec<Listing>),
    Files(u64, Vec<File>),
    Ready {
        cues: Vec<Cue>,
        name: String,
        path: PathBuf,
        pending: Option<Pending>,
    },
    Unknown,
}

// The downloaded text is the learning track. Re-evaluate the secondary track even
// when the only track previously found was Russian (and was thus primary).
fn attach(s: &mut Session, track: SubTrack, cfg: &Config) -> (usize, Secondary) {
    let other_language = track.track.lang.as_deref() != Some(cfg.general.native_lang.as_str());
    let secondary = if cfg.subtitles.auto_translate && other_language {
        Secondary::Translate
    } else {
        Secondary::Off
    };
    let at = s.tracks.len();
    s.tracks.push(track);
    let native = s.tracks[..at].iter().position(|tr| {
        tr.is_text()
            && !matches!(tr.load, Load::Failed(_))
            && tr.track.lang.as_deref() == Some(cfg.general.native_lang.as_str())
            && other_language
    });
    s.translate_failed_at = None;
    (at, native.map(Secondary::Track).unwrap_or(secondary))
}

#[derive(Default)]
pub struct State {
    provider: Provider,
    pub open: bool,
    resume: bool,
    automatic: bool,
    request: u64,
    busy: bool,
    title: String,
    episode: u32,
    entries: Vec<Listing>,
    files: Vec<File>,
    entry: Option<u64>,
    message: Option<Tr>,
}

impl State {
    pub fn pending_auto(&self) -> bool {
        self.automatic
    }
    fn accepts(&self, request: u64) -> bool {
        self.busy && self.request == request
    }
}

impl App {
    pub fn auto_asr_if_needed(&mut self) {
        if self.cfg.asr.enabled
            && self
                .session
                .as_ref()
                .is_some_and(|s| !s.asr_running && !s.tracks.iter().any(SubTrack::is_text))
        {
            self.start_asr();
        }
    }

    pub fn auto_lookup(&mut self) -> bool {
        let Some(provider) = Provider::active(&self.cfg) else {
            return false;
        };
        let Some(s) = &self.session else { return false };
        if !eligible(s, &self.cfg) {
            return false;
        }
        self.prepare_lookup(provider, true);
        self.lookup_send(Action::Auto);
        true
    }

    fn prepare_lookup(&mut self, provider: Provider, automatic: bool) {
        let Some(s) = &self.session else { return };
        let path = Path::new(&s.media);
        let (title, episode) = match provider {
            Provider::Jimaku => crate::jimaku_match::parse(path)
                .map(|ep| (ep.title, ep.number))
                .unwrap_or_else(|| (String::new(), 1)),
            Provider::Assrt => (
                crate::assrt_match::query(&crate::assrt_match::parse(path)),
                0,
            ),
        };
        self.lookup = State {
            provider,
            title,
            episode,
            automatic,
            request: self.lookup.request + 1,
            resume: self.lookup.resume,
            open: self.lookup.open,
            ..Default::default()
        };
    }

    fn show_lookup(&mut self) {
        if !self.lookup.open {
            self.lookup.open = true;
            self.lookup.resume = !self.snap.paused;
            if self.lookup.resume {
                self.player.set_paused(true);
            }
        }
    }

    pub fn manual_lookup(&mut self, provider: Provider) {
        if provider.key(&self.cfg).is_empty() {
            self.open_settings(Some(SettingsTab::Subtitles));
            return;
        }
        if self.session.as_ref().is_none_or(|s| s.is_url()) {
            return;
        }
        self.prepare_lookup(provider, self.lookup.automatic);
        self.show_lookup();
        if !self.lookup.title.is_empty() {
            self.lookup_send(Action::Search(self.lookup.title.clone()));
        }
    }

    fn lookup_send(&mut self, action: Action) {
        let Some(s) = &self.session else { return };
        let generation = s.generation;
        let video = PathBuf::from(&s.media);
        let media_key = s.media_key.clone();
        let provider = self.lookup.provider;
        let key = provider.key(&self.cfg);
        self.lookup.request += 1;
        let request = self.lookup.request;
        self.lookup.busy = true;
        self.lookup.message = None;
        self.jobs.spawn(move || {
            let root = crate::paths::data_dir();
            let result = match provider {
                Provider::Jimaku => {
                    jimaku::run(key, &root.join("jimaku"), &media_key, &video, action)
                }
                Provider::Assrt => assrt::run(key, &root.join("assrt"), &media_key, &video, action),
            };
            Msg::SubtitleLookup {
                generation,
                request,
                result,
            }
        });
    }

    pub fn cancel_lookup(&mut self, fallback: bool) {
        let old = std::mem::take(&mut self.lookup);
        self.lookup.request = old.request + 1;
        if old.resume {
            self.player.set_paused(false);
        }
        if fallback && old.automatic {
            self.auto_asr_if_needed();
        }
    }

    pub fn lookup_result(&mut self, request: u64, result: Result<Reply, AiError>) {
        if !self.lookup.accepts(request) {
            return;
        }
        self.lookup.busy = false;
        let provider = self.lookup.provider;
        let message = match result {
            Ok(Reply::Ready {
                cues,
                name,
                path,
                pending,
            }) => {
                let saved = pending.is_some_and(|p| p.commit().is_ok());
                let mut track = SubTrack::new(
                    name,
                    Some(provider.lang().into()),
                    Origin::External {
                        path: path.to_string_lossy().into_owned(),
                    },
                    Load::Ready,
                );
                track.set_cues(cues);
                self.cancel_lookup(false);
                let Some(s) = &mut self.session else {
                    return;
                };
                let (primary, secondary) = attach(s, track, &self.cfg);
                self.select_primary(Some(primary));
                self.set_secondary(secondary);
                self.toast(t(if saved {
                    provider.text(Tr::JimakuLoaded, Tr::AssrtLoaded)
                } else {
                    Tr::JimakuCache
                }));
                return;
            }
            Ok(Reply::Titles(entries)) => {
                self.lookup.files.clear();
                self.lookup.entry = None;
                self.lookup.entries = entries;
                if !self.lookup.entries.is_empty() {
                    self.show_lookup();
                    return;
                }
                provider.text(Tr::JimakuNone, Tr::AssrtNone)
            }
            Ok(Reply::Files(id, files)) => {
                self.lookup.entries.clear();
                self.lookup.entry = Some(id);
                self.lookup.files = files;
                if !self.lookup.files.is_empty() {
                    self.show_lookup();
                    return;
                }
                provider.text(Tr::JimakuNone, Tr::AssrtNone)
            }
            Ok(Reply::Unknown) => provider.text(Tr::JimakuUnknown, Tr::AssrtUnknown),
            Err(AiError::BadKey) => provider.text(Tr::JimakuInvalid, Tr::AssrtInvalid),
            Err(AiError::MissingKey { .. }) => provider.text(Tr::JimakuKey, Tr::AssrtKey),
            Err(AiError::Http { status: 429, .. }) => {
                provider.text(Tr::JimakuLimit, Tr::AssrtLimit)
            }
            Err(AiError::BadResponse(_)) => Tr::JimakuBroken,
            Err(_) => provider.text(Tr::JimakuFailed, Tr::AssrtFailed),
        };
        if self.lookup.open {
            self.lookup.message = Some(message);
        } else {
            self.cancel_lookup(true);
            self.toast(format!("{} · {}", provider.name(), t(message)));
        }
    }

    pub fn lookup_window(&mut self, ctx: &egui::Context) {
        if !self.lookup.open || self.settings_draft.is_some() {
            return;
        }
        let mut open = true;
        let mut cancel = false;
        let mut action = None;
        let state = &mut self.lookup;
        let provider = state.provider;
        let japanese = provider == Provider::Jimaku;
        egui::Window::new(if japanese {
            "Jimaku · 日本語"
        } else {
            "ASSRT · 中文"
        })
        .id(egui::Id::unique("subtitle-picker"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .default_width((ctx.content_rect().width() - 60.0).clamp(300., 620.))
        .show(ctx, |ui| {
            ui.add_enabled_ui(!state.busy, |ui| {
                ui.horizontal(|ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut state.title)
                            .hint_text(t(provider.text(Tr::JimakuTitle, Tr::AssrtTitle)))
                            .desired_width(
                                (ui.available_width() - if japanese { 220. } else { 100. })
                                    .max(60.),
                            ),
                    );
                    let changed = if japanese {
                        ui.label(t(Tr::JimakuEpisode));
                        ui.add(egui::DragValue::new(&mut state.episode).range(1..=65535))
                            .changed()
                    } else {
                        false
                    };
                    if response.changed() || changed {
                        state.files.clear();
                        state.entry = None;
                        state.message = None;
                        if response.changed() {
                            state.entries.clear();
                        }
                    }
                    let enter =
                        response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button(t(Tr::SearchButton)).clicked() || enter)
                        && !state.title.trim().is_empty()
                    {
                        action = Some(Action::Search(state.title.clone()));
                    }
                });
                if let Some(msg) = state.message {
                    ui.label(t(msg));
                }
                if state.busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(t(Tr::Searching));
                    });
                    return;
                }
                if !state.entries.is_empty() {
                    ui.label(t(provider.text(Tr::JimakuPickEntry, Tr::AssrtPickEntry)));
                }
                if let Some(id) = state.entry {
                    if !state.files.is_empty() {
                        ui.label(t(provider.text(Tr::JimakuPickFile, Tr::AssrtPickFile)));
                    }
                    if japanese && ui.link(t(Tr::JimakuAll)).clicked() {
                        action = Some(Action::List(id, 0));
                    }
                }
                egui::ScrollArea::vertical()
                    .max_height((ctx.content_rect().height() - 240.).clamp(100., 300.))
                    .show(ui, |ui| {
                        for entry in &state.entries {
                            if ui.selectable_label(false, &entry.label).clicked() {
                                action = Some(Action::List(entry.id, state.episode));
                            }
                        }
                        if let Some(id) = state.entry {
                            for file in &state.files {
                                if ui.selectable_label(false, &file.name).clicked() {
                                    action = Some(Action::Download(id, file.clone()));
                                }
                            }
                        }
                    });
            });
            ui.separator();
            cancel = ui.button(t(Tr::Cancel)).clicked();
        });
        if !open || cancel {
            self.cancel_lookup(true);
        } else if let Some(action) = action {
            self.lookup_send(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(lang: &str) -> SubTrack {
        SubTrack::new(
            lang.into(),
            Some(lang.into()),
            Origin::External {
                path: "test".into(),
            },
            Load::Ready,
        )
    }

    #[test]
    fn prefer_existing_japanese_and_use_russian_or_machine_translation() {
        let mut cfg = Config::default();
        cfg.general.learn_lang = "ja".into();
        let mut s = Session::new(1, "Neko - 01.mkv".into());
        s.tracks_discovered = true;
        assert!(!eligible(&s, &cfg));
        cfg.jimaku.enabled = true;
        assert!(eligible(&s, &cfg));
        assert_eq!(attach(&mut s, track("ja"), &cfg), (0, Secondary::Translate));
        assert!(!eligible(&s, &cfg));
        s.tracks = vec![track("ru")];
        assert!(eligible(&s, &cfg));
        assert_eq!(attach(&mut s, track("ja"), &cfg), (1, Secondary::Track(0)));
        s.tracks.clear();
        cfg.subtitles.auto_translate = false;
        assert_eq!(attach(&mut s, track("ja"), &cfg), (0, Secondary::Off));
        s.tracks.clear();
        s.media = "https://example.net/Neko-01.mp4".into();
        assert!(!eligible(&s, &cfg));
        s.media = "Neko-01.mp4".into();
        cfg.general.learn_lang = "en".into();
        assert!(!eligible(&s, &cfg));
    }

    #[test]
    fn switch_languages_without_crossing_providers_or_replacing_local_subs() {
        let mut cfg = Config::from_toml("[jimaku]\nenabled = true\napi_key = 'original'").unwrap();
        assert_eq!(cfg.jimaku.api_key, "original");
        assert!(!cfg.assrt.enabled);
        assert!(cfg.subtitles.pinyin);
        let mut s = Session::new(1, "Show S01E07.mkv".into());
        s.tracks_discovered = true;
        s.tracks = vec![track("ja"), track("ru")];
        cfg.general.learn_lang = "zh".into();
        assert!(!eligible(&s, &cfg));
        cfg.assrt.enabled = true;
        assert_eq!(Provider::active(&cfg), Some(Provider::Assrt));
        assert!(eligible(&s, &cfg));
        assert_eq!(attach(&mut s, track("zh"), &cfg), (2, Secondary::Track(1)));
        assert!(!eligible(&s, &cfg));
        cfg.general.learn_lang = "ja".into();
        assert_eq!(Provider::active(&cfg), Some(Provider::Jimaku));
        assert!(!eligible(&s, &cfg));
        cfg.general.learn_lang = "zh".into();
        s.tracks.clear();
        assert_eq!(attach(&mut s, track("zh"), &cfg), (0, Secondary::Translate));
        s.tracks.clear();
        s.media = "https://example.net/Show.S01E07.mkv".into();
        assert!(!eligible(&s, &cfg));
        s.media = "Show.S01E07.mp3".into();
        assert!(!eligible(&s, &cfg));
        cfg.subtitles.pinyin = false;
        assert_eq!(Config::from_toml(&cfg.to_toml()).unwrap(), cfg);
    }

    #[test]
    fn rejected_requests_cannot_change_the_selected_track() {
        let mut pending = State {
            busy: true,
            request: 12,
            ..Default::default()
        };
        assert!(!pending.accepts(11));
        assert!(pending.accepts(12));
        pending.busy = false;
        assert!(!pending.accepts(12));
    }
}
