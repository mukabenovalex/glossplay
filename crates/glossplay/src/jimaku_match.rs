//! Filename hints for Jimaku. A tie is a request for the user's choice.
use gp_ai::jimaku::{Entry, File};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Episode {
    pub title: String,
    pub number: u32,
    pub season: Option<u32>,
}

fn number(s: &str) -> Option<u32> {
    let n: u32 = s.parse().ok()?;
    (1..1900).contains(&n).then_some(n)
}

// An explicit E or EP marker disambiguates even episodes such as One Piece 720.
fn episode_token(token: &str) -> Option<(Option<u32>, u32, bool)> {
    let token = token.to_ascii_lowercase();
    let mut t = token.as_str();
    if let Some((base, version)) = t.rsplit_once('v')
        && number(version).is_some()
    {
        t = base;
    }
    if let Some((season, episode)) = t.strip_prefix('s').and_then(|s| s.split_once('e')) {
        return Some((Some(number(season)?), number(episode)?, true));
    }
    if let Some(ep) = t
        .strip_prefix("ep")
        .or_else(|| t.strip_prefix('e'))
        .or_else(|| t.strip_prefix('第')?.strip_suffix('話'))
    {
        return Some((None, number(ep)?, true));
    }
    let n = number(t)?;
    (!matches!(n, 360 | 480 | 576 | 720 | 1080 | 1440)).then_some((None, n, false))
}

// Most groups in brackets are team names, release metadata or a CRC.
fn words(s: &str) -> Vec<String> {
    let mut out = String::new();
    let mut group = None;
    for c in s.chars() {
        match c {
            '[' | '(' => {
                out.push(' ');
                group = Some(out.len());
            }
            ']' | ')' => {
                if let Some(start) = group.take() {
                    if episode_token(&out[start..]).is_none() {
                        out.truncate(start);
                    }
                    out.push(' ');
                }
            }
            '.' | '_' | '–' | '—' | '-' => out.push(' '),
            _ => out.push(c),
        }
    }
    out.split_whitespace().map(str::to_owned).collect()
}

fn strip_season(parts: &mut Vec<String>) -> Option<u32> {
    let last = parts.last()?.to_ascii_lowercase();
    if let Some(n) = last.strip_prefix('s').and_then(number) {
        parts.pop();
        return Some(n);
    }
    let n = number(&last)?;
    if parts.len() >= 2 && parts[parts.len() - 2].eq_ignore_ascii_case("season") {
        parts.truncate(parts.len() - 2);
        return Some(n);
    }
    None
}

pub fn parse(path: &Path) -> Option<Episode> {
    let mut parts = words(path.file_stem()?.to_str()?);
    let mut found = None;
    for (i, token) in parts.iter().enumerate() {
        let prev = i
            .checked_sub(1)
            .map(|p| parts[p].to_ascii_lowercase())
            .unwrap_or_default();
        if found.is_some() && matches!(prev.as_str(), "part" | "pt" | "cour" | "часть") {
            break;
        }
        if prev == "season" || is_crc(token) {
            continue;
        }
        if let Some((season, n, explicit)) = episode_token(token) {
            let marker = matches!(prev.as_str(), "ep" | "episode" | "e");
            found = Some((i - usize::from(marker), n, season));
            if explicit || marker {
                break;
            }
        }
        if matches!(
            token.to_ascii_lowercase().as_str(),
            "480p" | "720p" | "1080p" | "2160p" | "web" | "bluray"
        ) {
            break;
        }
    }
    let (end, number, season) = found?;
    parts.truncate(end);
    let mut season = season.or(strip_season(&mut parts));
    if season.is_none()
        && let Some(parent) = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
    {
        season = strip_season(&mut words(parent));
    }
    // 07.mkv, including the common Show/Season 2/07.mkv layout.
    if parts.is_empty() {
        for parent in path.ancestors().skip(1).take(2) {
            let Some(name) = parent.file_name().and_then(|s| s.to_str()) else {
                break;
            };
            parts = words(name);
            season = season.or(strip_season(&mut parts));
            if !parts.is_empty() {
                break;
            }
        }
    }
    Some(Episode {
        title: parts.join(" "),
        number,
        season,
    })
}

fn key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn unique_best(scores: impl Iterator<Item = (usize, u8)>) -> Option<usize> {
    let mut best = None;
    let mut high = 0;
    for (index, score) in scores {
        if score > high {
            high = score;
            best = Some(index);
        } else if score == high {
            best = None;
        }
    }
    best
}

pub fn pick_entry(ep: &Episode, entries: &[Entry]) -> Option<usize> {
    let title = key(&ep.title);
    if title.is_empty() {
        return None;
    }
    let season = ep.season.unwrap_or(1);
    let suffix = match season {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    };
    let variants = [
        format!("{title}season{season}"),
        format!("{title}{season}{suffix}season"),
        format!("{title}s{season}"),
        format!("{title}{season}期"),
        format!("{title}第{season}期"),
    ];
    unique_best(entries.iter().enumerate().map(|(i, e)| {
        let mut score = 0;
        for alias in [
            Some(e.name.as_str()),
            e.english.as_deref(),
            e.japanese.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let full = key(alias);
            if season == 1 && title == full {
                score = score.max(3);
            } else if variants.contains(&full) {
                score = score.max(2);
            } else if season == 1
                && alias.split_once([':', '：']).is_some_and(|(base, rest)| {
                    key(base) == title && !key(rest).contains("season") && !rest.contains('期')
                })
            {
                score = score.max(1);
            }
        }
        (i, score)
    }))
}

fn is_crc(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Retain release tags, drop changing episode numbers and CRC32s.
pub fn release(name: &str) -> String {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    stem.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty() && !is_crc(s))
        .map(|s| {
            if episode_token(s).is_some() {
                "#".to_owned()
            } else {
                s.to_lowercase()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn group(name: &str) -> Option<&str> {
    let (tag, _) = name.strip_prefix('[')?.split_once(']')?;
    (!tag.is_empty()).then_some(tag)
}

// Timing can differ between Blu-ray and streaming releases.
fn source(release: &str) -> Option<&str> {
    release.split_whitespace().find_map(|tag| match tag {
        "bd" | "bdrip" | "bluray" | "bdr" => Some("bd"),
        "web" | "webrip" | "webdl" => Some("web"),
        "nf" | "netflix" => Some("nf"),
        "cr" | "crunchyroll" => Some("cr"),
        "amzn" | "amazon" => Some("amzn"),
        _ => None,
    })
}

/// The API has already filtered by episode. Don't guess based on list order,
/// format or subtitle length when multiple releases are available.
pub fn pick_file(video: &Path, files: &[File], preferred: Option<&str>) -> Option<usize> {
    let video = video.file_name()?.to_str()?;
    let video_key = release(video);
    let video_source = source(&video_key);
    unique_best(files.iter().enumerate().filter_map(|(i, file)| {
        let (_, ext) = file.name.rsplit_once('.')?;
        if !matches!(
            ext.to_ascii_lowercase().as_str(),
            "ass" | "ssa" | "srt" | "vtt" | "webvtt"
        ) {
            return None;
        }
        let candidate = release(&file.name);
        let score = if preferred == Some(candidate.as_str()) && !candidate.is_empty() {
            5
        } else if candidate == video_key {
            4
        } else if group(video)
            .zip(group(&file.name))
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            3
        } else if video_source.is_some() && video_source == source(&candidate) {
            2
        } else {
            1
        };
        Some((i, score))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anime_and_tv_names() {
        for (path, title, number, season) in [
            ("Frieren.S01E02.1080p.WEB-DL.mkv", "Frieren", 2, Some(1)),
            (
                "[SubsPlease] Frieren - 03 (1080p) [A023BC45].mkv",
                "Frieren",
                3,
                None,
            ),
            (
                "[Fansub] Mob Psycho 100 - 09v2 [720p].mp4",
                "Mob Psycho 100",
                9,
                None,
            ),
            ("葬送のフリーレン 第03話.mkv", "葬送のフリーレン", 3, None),
            ("One.Piece.E720.mkv", "One Piece", 720, None),
            ("Frieren/07.mkv", "Frieren", 7, None),
            ("[Team]Frieren[07][720p].mkv", "Frieren", 7, None),
            ("Show/Season 2/07.mkv", "Show", 7, Some(2)),
            ("Show/Season 2/Show - 07.mkv", "Show", 7, Some(2)),
            ("Show - 07 - Part 2.mkv", "Show", 7, None),
            ("07.mkv", "", 7, None),
        ] {
            let ep = parse(Path::new(path)).unwrap();
            assert_eq!(
                ep,
                Episode {
                    title: title.into(),
                    number,
                    season
                },
                "{path}"
            );
        }
    }

    #[test]
    fn metadata_is_not_an_episode() {
        for path in [
            "Show (2023) [1080p].mkv",
            "Movie.2024.720p.x264.mkv",
            "Movie.1080.mkv",
            "Show.720.mkv",
            "Show [00000001].mkv",
            "Show Season 2.mkv",
        ] {
            assert_eq!(parse(Path::new(path)), None, "{path}");
        }
    }

    fn entry(name: &str) -> Entry {
        Entry {
            id: 1,
            name: name.into(),
            english: None,
            japanese: None,
        }
    }

    #[test]
    fn match_aliases_and_seasons_without_guessing() {
        let ep = parse(Path::new("Frieren.S01E02.mkv")).unwrap();
        let mut alias = entry("Sousou no Frieren");
        alias.english = Some("Frieren: Beyond Journey's End".into());
        alias.japanese = Some("葬送のフリーレン".into());
        let entries = [entry("Frieren 2nd Season"), alias];
        assert_eq!(pick_entry(&ep, &entries), Some(1));
        assert_eq!(
            pick_entry(
                &parse(Path::new("葬送のフリーレン - 01.mkv")).unwrap(),
                &entries
            ),
            Some(1)
        );
        let sequel = parse(Path::new("Frieren.S02E01.mkv")).unwrap();
        assert_eq!(pick_entry(&sequel, &entries), Some(0));
        assert_eq!(pick_entry(&sequel, &entries[1..]), None);
        assert_eq!(
            pick_entry(&ep, &[entry("Frieren"), entry("FRIEREN!")]),
            None
        );
        assert_eq!(pick_entry(&ep, &[entry("Frieren Movie")]), None);
    }

    fn file(name: &str) -> File {
        File {
            name: name.into(),
            url: String::new(),
        }
    }

    #[test]
    fn use_source_when_release_names_differ_but_do_not_break_ties() {
        let video = Path::new("Frieren.S01E02.1080p.BDRip.mkv");
        let files = [file("02.web.srt"), file("02.bd.ass"), file("02.bluray.vtt")];
        assert_eq!(pick_file(video, &files[..2], None), Some(1));
        assert_eq!(pick_file(video, &files, None), None);
    }

    #[test]
    fn prefer_known_release_and_ignore_archives() {
        let files = [
            file("[A] Show - 03.zip"),
            file("[B] Show - 03 [12AB34CD].ASS"),
            file("[A] Show - 03.ja.vtt"),
        ];
        let video = Path::new("[A] Show - 03.mkv");
        assert_eq!(pick_file(video, &files, None), Some(2));
        let preferred = release("[B] Show - 02 [ABCDEF12].ass");
        assert_eq!(pick_file(video, &files, Some(&preferred)), Some(1));
        assert_eq!(pick_file(video, &files[..1], None), None);
        assert_eq!(pick_file(Path::new("03.mkv"), &files, None), None);
        assert_eq!(pick_file(video, &[file("03.srt")], None), Some(0));
    }
}
