//! Optional, local-video-only subtitle lookup. Only a title and episode number
//! cross the network. All names on disk come from local identifiers.
use crate::app::App;
use crate::i18n::{Tr, t};
use crate::jimaku_match::{self as matching, Episode};
use crate::jobs::Msg;
use crate::session::{Load, Origin, Secondary, Session, SubTrack};
use crate::settings_ui::SettingsTab;
use eframe::egui;
use gp_ai::{
    AiError,
    jimaku::{self, Entry, File},
};
use gp_core::{
    Cue, SubFormat,
    config::{Config, Jimaku},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub fn key(config: &Jimaku) -> String {
    std::env::var("JIMAKU_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| config.api_key.clone())
        .trim()
        .to_owned()
}

fn eligible(s: &Session, cfg: &Config) -> bool {
    cfg.jimaku.enabled
        && gp_core::lang::normalize(&cfg.general.learn_lang) == "ja"
        && s.tracks_discovered
        && !s.is_url()
        && (crate::search_ui::is_video(&s.media)
            || s.media.rsplit_once('.').is_some_and(|(_, ext)| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "m2ts" | "ts" | "mts" | "ogm" | "flv" | "wmv"
                )
            }))
        && !s.tracks.iter().any(|tr| {
            tr.is_text()
                && !matches!(tr.load, Load::Failed(_))
                && tr.track.lang.as_deref() == Some("ja")
        })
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
    fn new(root: &Path, media_key: &str, video: &Path, ep: Option<&Episode>) -> Self {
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

    fn stage(&self, cues: &[Cue], preference: &Preference) -> std::io::Result<Pending> {
        std::fs::create_dir_all(self.subtitles.parent().unwrap())?;
        let mut pending = Pending(Vec::new());
        pending.add(&self.subtitles, gp_core::write_srt(cues).as_bytes())?;
        if let Some(path) = self.preference.as_ref() {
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
    Auto(Option<Episode>),
    Search(String),
    List(u64, u32),
    Download(u64, File),
}

pub enum Reply {
    Titles(Vec<Entry>),
    Files(u64, Vec<File>),
    Ready {
        cues: Vec<Cue>,
        name: String,
        path: PathBuf,
        pending: Option<Pending>,
    },
    Unknown,
}

// Keep the API boundary small so tests can run a complete lookup offline.
trait Source {
    fn search(&self, title: &str) -> Result<Vec<Entry>, AiError>;
    fn list(&self, id: u64, episode: u32) -> Result<Vec<File>, AiError>;
    fn download(&self, file: &File) -> Result<Vec<u8>, AiError>;
}
struct Api(String);
impl Source for Api {
    fn search(&self, title: &str) -> Result<Vec<Entry>, AiError> {
        jimaku::search(&self.0, title)
    }
    fn list(&self, id: u64, episode: u32) -> Result<Vec<File>, AiError> {
        jimaku::files(&self.0, id, episode)
    }
    fn download(&self, file: &File) -> Result<Vec<u8>, AiError> {
        jimaku::download(file)
    }
}

fn lookup(
    api: &impl Source,
    video: &Path,
    cache: &Cache,
    action: Action,
) -> Result<Reply, AiError> {
    let (entry, file) = match action {
        Action::Search(title) => return api.search(&title).map(Reply::Titles),
        Action::List(id, episode) => return Ok(Reply::Files(id, api.list(id, episode)?)),
        Action::Download(id, file) => (id, file),
        Action::Auto(ep) => {
            if let Some(cues) = cache.load() {
                return Ok(Reply::Ready {
                    cues,
                    name: "Jimaku · JA".into(),
                    path: cache.subtitles.clone(),
                    pending: Some(Pending(Vec::new())),
                });
            }
            let Some(ep) = ep.filter(|e| !e.title.is_empty()) else {
                return Ok(Reply::Unknown);
            };
            let preferred = cache.preferred();
            let entry = if let Some(pref) = &preferred {
                pref.entry
            } else {
                let entries = api.search(&ep.title)?;
                let Some(i) = matching::pick_entry(&ep, &entries) else {
                    return Ok(Reply::Titles(entries));
                };
                entries[i].id
            };
            let mut files = api.list(entry, ep.number)?;
            let preferred = preferred.as_ref().map(|p| p.release.as_str());
            let Some(i) = matching::pick_file(video, &files, preferred) else {
                return Ok(Reply::Files(entry, files));
            };
            (entry, files.swap_remove(i))
        }
    };
    let bytes = api.download(&file)?;
    let hint = file
        .name
        .rsplit_once('.')
        .and_then(|(_, ext)| SubFormat::from_extension(ext));
    let cues =
        gp_core::parse_subtitles(&bytes, hint).map_err(|e| AiError::BadResponse(e.to_string()))?;
    let preference = Preference {
        entry,
        release: matching::release(&file.name),
    };
    let pending = cache.stage(&cues, &preference).ok();
    Ok(Reply::Ready {
        cues,
        name: format!("Jimaku · {}", file.name),
        path: cache.subtitles.clone(),
        pending,
    })
}

// Japanese text is the learning track. Re-evaluate the secondary track even
// when the only track previously found was Russian (and was thus primary).
fn attach(s: &mut Session, track: SubTrack, cfg: &Config) -> (usize, Secondary) {
    let secondary = if cfg.subtitles.auto_translate && cfg.general.native_lang != "ja" {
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
            && cfg.general.native_lang != "ja"
    });
    s.translate_failed_at = None;
    (at, native.map(Secondary::Track).unwrap_or(secondary))
}

#[derive(Default)]
pub struct State {
    pub open: bool,
    resume: bool,
    automatic: bool,
    request: u64,
    busy: bool,
    title: String,
    episode: u32,
    entries: Vec<Entry>,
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

    pub fn auto_jimaku(&mut self) -> bool {
        let Some(s) = &self.session else { return false };
        if !eligible(s, &self.cfg) {
            return false;
        }
        let ep = matching::parse(Path::new(&s.media));
        self.prepare_jimaku(ep.as_ref());
        self.jimaku.automatic = true;
        self.jimaku_send(Action::Auto(ep));
        true
    }

    fn prepare_jimaku(&mut self, ep: Option<&Episode>) {
        let request = self.jimaku.request + 1;
        self.jimaku = State {
            request,
            title: ep.map(|e| e.title.clone()).unwrap_or_default(),
            episode: ep.map_or(1, |e| e.number),
            ..Default::default()
        };
    }

    fn show_jimaku(&mut self) {
        if !self.jimaku.open {
            self.jimaku.open = true;
            self.jimaku.resume = !self.snap.paused;
            if self.jimaku.resume {
                self.player.set_paused(true);
            }
        }
    }

    pub fn manual_jimaku(&mut self) {
        if key(&self.cfg.jimaku).is_empty() {
            self.open_settings(Some(SettingsTab::Subtitles));
            return;
        }
        let Some(s) = self.session.as_ref().filter(|s| !s.is_url()) else {
            return;
        };
        let ep = matching::parse(Path::new(&s.media));
        let pending = self.jimaku.automatic;
        self.prepare_jimaku(ep.as_ref());
        self.jimaku.automatic = pending;
        self.show_jimaku();
        if !self.jimaku.title.is_empty() {
            self.jimaku_send(Action::Search(self.jimaku.title.clone()));
        }
    }

    fn jimaku_send(&mut self, action: Action) {
        let Some(s) = &self.session else { return };
        let generation = s.generation;
        let video = PathBuf::from(&s.media);
        let media_key = s.media_key.clone();
        let api = Api(key(&self.cfg.jimaku));
        self.jimaku.request += 1;
        let request = self.jimaku.request;
        self.jimaku.busy = true;
        self.jimaku.message = None;
        self.jobs.spawn(move || {
            let cache = Cache::new(
                &crate::paths::data_dir().join("jimaku"),
                &media_key,
                &video,
                matching::parse(&video).as_ref(),
            );
            let result = lookup(&api, &video, &cache, action);
            Msg::Jimaku {
                generation,
                request,
                result,
            }
        });
    }

    pub fn cancel_jimaku(&mut self, fallback: bool) {
        let old = std::mem::take(&mut self.jimaku);
        self.jimaku.request = old.request + 1;
        if old.resume {
            self.player.set_paused(false);
        }
        if fallback && old.automatic {
            self.auto_asr_if_needed();
        }
    }

    pub fn jimaku_result(&mut self, request: u64, result: Result<Reply, AiError>) {
        if !self.jimaku.accepts(request) {
            return;
        }
        self.jimaku.busy = false;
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
                    Some("ja".into()),
                    Origin::External {
                        path: path.to_string_lossy().into_owned(),
                    },
                    Load::Ready,
                );
                track.set_cues(cues);
                self.cancel_jimaku(false);
                let Some(s) = &mut self.session else {
                    return;
                };
                let (primary, secondary) = attach(s, track, &self.cfg);
                self.select_primary(Some(primary));
                self.set_secondary(secondary);
                self.toast(t(if saved {
                    Tr::JimakuLoaded
                } else {
                    Tr::JimakuCache
                }));
                return;
            }
            Ok(Reply::Titles(entries)) => {
                self.jimaku.files.clear();
                self.jimaku.entry = None;
                self.jimaku.entries = entries;
                if !self.jimaku.entries.is_empty() {
                    self.show_jimaku();
                    return;
                }
                Tr::JimakuNone
            }
            Ok(Reply::Files(id, files)) => {
                self.jimaku.entries.clear();
                self.jimaku.entry = Some(id);
                self.jimaku.files = files;
                if !self.jimaku.files.is_empty() {
                    self.show_jimaku();
                    return;
                }
                Tr::JimakuNone
            }
            Ok(Reply::Unknown) => Tr::JimakuUnknown,
            Err(AiError::BadKey) => Tr::JimakuInvalid,
            Err(AiError::MissingKey { .. }) => Tr::JimakuKey,
            Err(AiError::Http { status: 429, .. }) => Tr::JimakuLimit,
            Err(AiError::BadResponse(_)) => Tr::JimakuBroken,
            Err(_) => Tr::JimakuFailed,
        };
        if self.jimaku.open {
            self.jimaku.message = Some(message);
        } else {
            self.cancel_jimaku(true);
            self.toast(format!("Jimaku · {}", t(message)));
        }
    }

    pub fn jimaku_window(&mut self, ctx: &egui::Context) {
        if !self.jimaku.open || self.settings_draft.is_some() {
            return;
        }
        let mut open = true;
        let mut cancel = false;
        let mut action = None;
        let state = &mut self.jimaku;
        egui::Window::new("Jimaku · 日本語")
            .id(egui::Id::unique("jimaku-picker"))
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
                                .hint_text(t(Tr::JimakuTitle))
                                .desired_width((ui.available_width() - 220.).max(60.)),
                        );
                        ui.label(t(Tr::JimakuEpisode));
                        let episode =
                            ui.add(egui::DragValue::new(&mut state.episode).range(1..=65535));
                        if response.changed() || episode.changed() {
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
                        ui.label(t(Tr::JimakuPickEntry));
                    }
                    if let Some(id) = state.entry {
                        if !state.files.is_empty() {
                            ui.label(t(Tr::JimakuPickFile));
                        }
                        if ui.link(t(Tr::JimakuAll)).clicked() {
                            action = Some(Action::List(id, 0));
                        }
                    }
                    egui::ScrollArea::vertical()
                        .max_height((ctx.content_rect().height() - 240.).clamp(100., 300.))
                        .show(ui, |ui| {
                            for entry in &state.entries {
                                let mut label = entry.name.clone();
                                if let Some(name) =
                                    entry.english.as_ref().filter(|name| **name != label)
                                {
                                    label.push_str(&format!(" · {name}"));
                                }
                                if ui.selectable_label(false, label).clicked() {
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
            self.cancel_jimaku(true);
        } else if let Some(action) = action {
            self.jimaku_send(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gp_core::scratch::TempDir;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Mock(RefCell<Vec<String>>);

    impl Source for Mock {
        fn search(&self, title: &str) -> Result<Vec<Entry>, AiError> {
            self.0.borrow_mut().push(format!("search {title}"));
            Ok(vec![Entry {
                id: 42,
                name: "Neko".into(),
                english: None,
                japanese: None,
            }])
        }
        fn list(&self, id: u64, episode: u32) -> Result<Vec<File>, AiError> {
            self.0.borrow_mut().push(format!("list {id} {episode}"));
            let groups = if episode == 1 {
                vec!["A"]
            } else {
                vec!["B", "A"]
            };
            Ok(groups
                .into_iter()
                .map(|g| File {
                    name: format!("[{g}] Neko - {episode:02}.srt"),
                    url: String::new(),
                })
                .collect())
        }
        fn download(&self, file: &File) -> Result<Vec<u8>, AiError> {
            self.0.borrow_mut().push(format!("download {}", file.name));
            if file.name == "bad.srt" {
                return Ok(b"<html>Error</html>".to_vec());
            }
            Ok("1\n00:00:00,000 --> 00:00:03,000\n猫です。\n"
                .as_bytes()
                .to_vec())
        }
    }

    #[test]
    fn auto_lookup_remembers_a_season_and_replays_cached_subs_offline() {
        let api = Mock::default();
        let root = TempDir::new("gp-jimaku");
        for (number, expected) in [
            (
                1,
                vec!["search Neko", "list 42 1", "download [A] Neko - 01.srt"],
            ),
            (2, vec!["list 42 2", "download [A] Neko - 02.srt"]),
            (1, vec![]),
        ] {
            let video = root.join(format!("Neko.S01E{number:02}.mkv"));
            let parsed = matching::parse(&video);
            let cache = Cache::new(&root, &number.to_string(), &video, parsed.as_ref());
            let Reply::Ready { cues, pending, .. } =
                lookup(&api, &video, &cache, Action::Auto(parsed)).unwrap()
            else {
                panic!("expected a track")
            };
            pending.unwrap().commit().unwrap();
            assert_eq!(cues[0].text, "猫です。");
            assert_eq!(api.0.take(), expected);
        }
    }

    #[test]
    fn ambiguous_files_need_a_choice_and_bad_downloads_never_replace_good_tracks() {
        let api = Mock::default();
        let root = TempDir::new("gp-jimaku-choice");
        let video = root.join("Neko.S02E02.mkv");
        let ep = matching::parse(&video);
        let cache = Cache::new(&root, "f:123", &video, ep.as_ref());
        assert!(matches!(
            lookup(&api, &video, &cache, Action::Auto(ep)),
            Ok(Reply::Titles(_))
        ));
        let video = root.join("Neko.S01E02.mkv");
        let ep = matching::parse(&video);
        let cache = Cache::new(&root, "f:456", &video, ep.as_ref());
        let Reply::Files(id, mut choices) = lookup(&api, &video, &cache, Action::Auto(ep)).unwrap()
        else {
            panic!()
        };
        assert!(!cache.subtitles.exists());
        let chosen = choices.remove(0);
        let Reply::Ready { pending, .. } =
            lookup(&api, &video, &cache, Action::Download(id, chosen)).unwrap()
        else {
            panic!()
        };
        // A cancelled choice must not affect the cache.
        drop(
            lookup(
                &api,
                &video,
                &cache,
                Action::Download(id, choices.remove(0)),
            )
            .unwrap(),
        );
        assert!(!cache.subtitles.exists());
        pending.unwrap().commit().unwrap();
        let before = cache.load().unwrap();
        let bad = File {
            name: "bad.srt".into(),
            url: String::new(),
        };
        assert!(lookup(&api, &video, &cache, Action::Download(id, bad)).is_err());
        assert_eq!(cache.load(), Some(before));
    }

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
