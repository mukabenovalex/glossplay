//! Season and release preferences are specific to Jimaku.
use super::{Action, Cache, Listing, Preference, Reply};
use crate::jimaku_match as matching;
use gp_ai::{
    AiError,
    jimaku::{self, Entry, File},
};
use gp_core::SubFormat;
use std::path::Path;

pub(super) fn run(
    key: String,
    root: &Path,
    media: &str,
    video: &Path,
    action: Action,
) -> Result<Reply, AiError> {
    let cache = Cache::jimaku(root, media, video, matching::parse(video).as_ref());
    lookup(&Api(key), video, &cache, action)
}

fn titles(entries: Vec<Entry>) -> Reply {
    Reply::Titles(
        entries
            .into_iter()
            .map(|entry| {
                let mut label = entry.name;
                if let Some(name) = entry.english.filter(|name| *name != label) {
                    label.push_str(&format!(" · {name}"));
                }
                Listing {
                    id: entry.id,
                    label,
                }
            })
            .collect(),
    )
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
        Action::Search(title) => return api.search(&title).map(titles),
        Action::List(id, episode) => return Ok(Reply::Files(id, api.list(id, episode)?)),
        Action::Download(id, file) => (id, file),
        Action::Auto => {
            if let Some(cached) = cache.cached("Jimaku · JA") {
                return Ok(cached);
            }
            let ep = matching::parse(video);
            let Some(ep) = ep.filter(|e| !e.title.is_empty()) else {
                return Ok(Reply::Unknown);
            };
            let preferred = cache.preferred();
            let entry = if let Some(pref) = &preferred {
                pref.entry
            } else {
                let entries = api.search(&ep.title)?;
                let Some(i) = matching::pick_entry(&ep, &entries) else {
                    return Ok(titles(entries));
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
    Ok(cache.downloaded(cues, format!("Jimaku · {}", file.name), Some(&preference)))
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
            let cache = Cache::jimaku(&root, &number.to_string(), &video, parsed.as_ref());
            let Reply::Ready { cues, pending, .. } =
                lookup(&api, &video, &cache, Action::Auto).unwrap()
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
        let cache = Cache::jimaku(&root, "f:123", &video, ep.as_ref());
        assert!(matches!(
            lookup(&api, &video, &cache, Action::Auto),
            Ok(Reply::Titles(_))
        ));
        let video = root.join("Neko.S01E02.mkv");
        let ep = matching::parse(&video);
        let cache = Cache::jimaku(&root, "f:456", &video, ep.as_ref());
        let Reply::Files(id, mut choices) = lookup(&api, &video, &cache, Action::Auto).unwrap()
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
}
