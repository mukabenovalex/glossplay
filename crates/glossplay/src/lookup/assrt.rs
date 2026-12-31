//! ASSRT lists releases, including archives for a whole season. Use the
//! individual download links provided by the API, never unpack an archive.
use super::{Action, Cache, Listing, Reply};
use crate::assrt_match::{self as matching, Episode};
use gp_ai::{
    AiError, SubtitleFile as File,
    assrt::{self, Entry},
};
use std::path::Path;

pub(super) fn run(
    key: String,
    root: &Path,
    media: &str,
    video: &Path,
    action: Action,
) -> Result<Reply, AiError> {
    lookup(&Api(key), video, &Cache::assrt(root, media), action)
}

trait Source {
    fn search(&self, query: &str) -> Result<Vec<Entry>, AiError>;
    fn detail(&self, id: u64) -> Result<Vec<File>, AiError>;
    fn download(&self, file: &File) -> Result<Vec<u8>, AiError>;
}

struct Api(String);
impl Source for Api {
    fn search(&self, query: &str) -> Result<Vec<Entry>, AiError> {
        assrt::search(&self.0, query)
    }
    fn detail(&self, id: u64) -> Result<Vec<File>, AiError> {
        assrt::detail(&self.0, id)
    }
    fn download(&self, file: &File) -> Result<Vec<u8>, AiError> {
        assrt::download(file)
    }
}

fn label(entry: &Entry) -> String {
    if entry.video.is_empty() || entry.name.contains(&entry.video) {
        entry.name.clone()
    } else {
        format!("{} / {}", entry.name, entry.video)
    }
}

fn titles(entries: Vec<Entry>) -> Reply {
    Reply::Titles(
        entries
            .into_iter()
            .map(|e| Listing {
                id: e.id,
                label: label(&e),
            })
            .collect(),
    )
}

fn download(api: &impl Source, cache: &Cache, file: &File) -> Result<Reply, AiError> {
    let bytes = api.download(file)?;
    let cues = gp_core::subs::parse_chinese_subtitles(&bytes, &file.name)
        .map_err(|e| AiError::BadResponse(e.to_string()))?;
    // Unlabelled releases can be for a different language.
    if !cues.iter().any(|cue| {
        cue.text
            .chars()
            .any(|c| matches!(c, '㐀'..='鿿' | '豈'..='﫿'))
    }) {
        return Err(AiError::BadResponse("no Chinese text".into()));
    }
    Ok(cache.downloaded(cues, format!("ASSRT · {}", file.name), None))
}

fn lookup(
    api: &impl Source,
    video: &Path,
    cache: &Cache,
    action: Action,
) -> Result<Reply, AiError> {
    match action {
        Action::Search(query) => return api.search(&query).map(titles),
        Action::List(id, _) => return Ok(Reply::Files(id, api.detail(id)?)),
        Action::Download(_, file) => return download(api, cache, &file),
        Action::Auto => {}
    }
    if let Some(cached) = cache.cached("ASSRT · 中文") {
        return Ok(cached);
    }
    let ep = matching::parse(video);
    let query = matching::query(&ep);
    if query.is_empty() {
        return Ok(Reply::Unknown);
    }
    // A season pack often has no episode number in its title. At most two
    // searches and two detail requests, including when a release is unusable.
    let mut entries = api.search(&query)?;
    if ep.title != query && !entries.iter().any(|e| priority(&ep, e) == 0) {
        for entry in api.search(&ep.title)? {
            if !entries.iter().any(|e| e.id == entry.id) {
                entries.push(entry);
            }
        }
    }
    entries.sort_by_cached_key(|e| priority(&ep, e));
    let mut fallback = None;
    for entry in entries.iter().take(2) {
        if priority(&ep, entry) > 1 {
            break;
        }
        let release = label(entry);
        let files = api.detail(entry.id)?;
        if let Some(file) = files
            .iter()
            .find(|f| matching::number_matches(&ep, &f.name, &release))
        {
            return download(api, cache, file);
        }
        if fallback.is_none() && !files.is_empty() {
            fallback = Some(Reply::Files(entry.id, files));
        }
    }
    Ok(fallback.unwrap_or_else(|| titles(entries)))
}

// Preserve the service's language preference within each group. Only the
// user may select a different series, season, or explicitly different episode.
fn priority(ep: &Episode, entry: &Entry) -> u8 {
    let candidate = label(entry);
    if !matching::matches(ep, &candidate) {
        return 3;
    }
    if matching::number_matches(ep, "", &candidate) {
        return 0;
    }
    let pack = Episode {
        episode: None,
        ..ep.clone()
    };
    if matching::episode_range(&candidate) || matching::number_matches(&pack, "", &candidate) {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gp_core::scratch::TempDir;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Mock(RefCell<Vec<String>>);

    fn file(name: &str) -> File {
        File {
            name: name.into(),
            url: String::new(),
        }
    }

    impl Source for Mock {
        fn search(&self, query: &str) -> Result<Vec<Entry>, AiError> {
            self.0.borrow_mut().push(format!("search {query}"));
            let (id, name, video) = match query {
                "Link Click S02E03" => (11, "时光代理人第二季第三集", "Link.Click.S02E03"),
                "Link Click" => (12, "时光代理人第二季", "Link Click S02E01-E12"),
                "Unknown" => (13, "Different", "Different.S01E01"),
                _ => return Ok(Vec::new()),
            };
            Ok(vec![Entry {
                id,
                name: name.into(),
                video: video.into(),
            }])
        }
        fn detail(&self, id: u64) -> Result<Vec<File>, AiError> {
            self.0.borrow_mut().push(format!("detail {id}"));
            Ok(match id {
                11 => vec![file("简中.srt")],
                12 => vec![file("S01E04.srt"), file("03.chs.srt"), file("04.chs.srt")],
                _ => panic!("must not inspect unrelated releases"),
            })
        }
        fn download(&self, file: &File) -> Result<Vec<u8>, AiError> {
            self.0.borrow_mut().push(format!("download {}", file.name));
            let text = match file.name.as_str() {
                "wrong.srt" => "Hello",
                "broken.srt" => return Ok(b"<html>Error</html>".to_vec()),
                _ => "你好！",
            };
            Ok(format!("1\n00:00:00,000 --> 00:00:03,000\n{text}\n").into_bytes())
        }
    }

    #[test]
    fn direct_match_and_season_pack_use_the_right_episode_and_hit_cache() {
        let api = Mock::default();
        let root = TempDir::new("gp-assrt");
        for (ep, calls) in [
            (
                "03",
                vec!["search Link Click S02E03", "detail 11", "download 简中.srt"],
            ),
            (
                "04",
                vec![
                    "search Link Click S02E04",
                    "search Link Click",
                    "detail 12",
                    "download 04.chs.srt",
                ],
            ),
            ("03", vec![]),
        ] {
            let cache = Cache::assrt(&root, ep);
            let video = root.join(format!("Link.Click.S02E{ep}.1080p.mkv"));
            let Reply::Ready { pending, cues, .. } =
                lookup(&api, &video, &cache, Action::Auto).unwrap()
            else {
                panic!("no automatic match for {ep}")
            };
            pending.unwrap().commit().unwrap();
            assert_eq!(cues[0].text, "你好！");
            assert_eq!(api.0.take(), calls);
        }
    }

    #[test]
    fn no_guessing_an_unrelated_show_and_manual_replacement_only_on_success() {
        let api = Mock::default();
        let root = TempDir::new("gp-assrt-manual");
        let cache = Cache::assrt(&root, "one");
        let video = Path::new("Unknown.S01E01.mp4");
        let request = |a| lookup(&api, video, &cache, a).unwrap();
        assert!(matches!(request(Action::Auto), Reply::Titles(_)));
        assert!(matches!(
            request(Action::Search("Link Click".into())),
            Reply::Titles(_)
        ));
        assert!(matches!(request(Action::List(12, 0)), Reply::Files(12, _)));
        drop(request(Action::Download(12, file("03.chs.srt"))));
        assert!(!cache.subtitles.exists());
        let Reply::Ready { pending, .. } = request(Action::Download(12, file("04.chs.srt"))) else {
            panic!()
        };
        pending.unwrap().commit().unwrap();
        let before = cache.load().unwrap();
        for bad in ["wrong.srt", "broken.srt"] {
            assert!(lookup(&api, video, &cache, Action::Download(12, file(bad))).is_err());
            assert_eq!(cache.load(), Some(before.clone()));
        }
    }
}
