//! Local episode hints and conservative checks for ASSRT titles and season packs.
use crate::jimaku_match;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Episode {
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

// Digits, digit-by-digit Chinese numerals (〇七), and multiples of ten (二十三).
fn ordinal(s: &str) -> Option<u32> {
    let (mut sum, mut digit) = (0, None);
    for c in s.chars() {
        let factor = match c {
            '千' => 1000,
            '百' => 100,
            '十' => 10,
            _ => {
                let d = match c {
                    '〇' => 0,
                    '两' | '兩' => 2,
                    _ => c.to_digit(10).or_else(|| {
                        "零一二三四五六七八九"
                            .chars()
                            .position(|v| v == c)
                            .map(|d| d as u32)
                    })?,
                };
                digit = Some(digit.unwrap_or(0) * 10 + d);
                if digit? > 9999 {
                    return None;
                }
                continue;
            }
        };
        sum += digit.take().unwrap_or(1) * factor;
        if sum > 9999 {
            return None;
        }
    }
    let n = sum + digit.unwrap_or(0);
    (n > 0).then_some(n)
}

// Normalise 第三季第07集 etc. before sharing the anime filename parser.
fn normalize(s: &str) -> String {
    let mut raw = String::new();
    for c in s.chars() {
        match c {
            'S' | 's' | 'E' | 'e' if raw.ends_with(|ch: char| !ch.is_ascii()) => {
                raw.push(' ');
                raw.push(c);
            }
            '０'..='９' => raw.push(char::from(b'0' + (c as u32 - '０' as u32) as u8)),
            '[' | '【' | '［' | '（' | '(' => raw.push_str(" ["),
            ']' | '】' | '］' | '）' | ')' => raw.push_str("] "),
            _ => raw.push(c),
        }
    }
    let mut name = String::new();
    let mut rest = raw.as_str();
    while let Some((before, after)) = rest.split_once('第') {
        name.push_str(before);
        if let Some((digits, tail)) = after.split_once(['第', '季', '集', '話', '话', '期'])
            && !after[digits.len()..].starts_with('第')
            && let Some(n) = ordinal(digits.trim())
        {
            let marker = if after[digits.len()..].starts_with('季') {
                'S'
            } else {
                'E'
            };
            name.push_str(&format!(" {marker}{n:02} "));
            rest = tail;
        } else {
            name.push('第');
            rest = after;
        }
    }
    name.push_str(rest);
    name.replace("[ ", "[").replace(" ]", "]")
}

fn label(name: &str) -> Episode {
    let name = normalize(name);
    // A name can be a bare search result, a folder or a filename with several suffixes.
    let parsed = jimaku_match::parse(Path::new(&format!("{name}.mkv")));
    let mut parts = Vec::new();
    let mut bracket = false;
    let base = parsed.as_ref().map_or(name.as_str(), |p| &p.title);
    for token in base
        .split(['.', ' ', '_', '-', '–', '—'])
        .filter(|s| !s.is_empty())
    {
        if bracket || token.starts_with(['[', '(']) {
            bracket = !token.ends_with([']', ')']);
            continue;
        }
        let lower = token.to_ascii_lowercase();
        const TAGS: &[&str] = &[
            "web", "webdl", "webrip", "bluray", "bdrip", "hdtv", "x264", "x265", "hevc", "h264",
            "h265", "chs", "cht", "zh", "srt", "ass", "ssa", "vtt", "zip", "rar", "全集", "简体",
            "繁体",
        ];
        if TAGS.contains(&lower.as_str())
            || (token.starts_with('全') && token.ends_with(['集', '话', '話']))
            || matches!(
                lower.trim_end_matches('p'),
                "360" | "480" | "576" | "720" | "1080" | "1440" | "2160"
            )
        {
            break;
        }
        if !parts.is_empty()
            && token
                .parse::<u32>()
                .is_ok_and(|n| (1900..=2100).contains(&n))
        {
            continue;
        }
        parts.push(token);
    }
    let mut season = parsed.as_ref().and_then(|p| p.season);
    if let Some(last) = parts.last()
        && let Some(n) = last.strip_prefix(['s', 'S']).and_then(ordinal)
    {
        parts.pop();
        season = Some(n);
    } else if parts.len() >= 2
        && parts[parts.len() - 2].eq_ignore_ascii_case("season")
        && let Some(n) = ordinal(parts[parts.len() - 1])
    {
        parts.truncate(parts.len() - 2);
        season = Some(n);
    }
    Episode {
        title: parts.join(" "),
        season,
        episode: parsed.map(|p| p.number),
    }
}

pub(crate) fn parse(path: &Path) -> Episode {
    let mut ep = label(
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default(),
    );
    if ep.episode.is_some() {
        for parent in path.ancestors().skip(1).take(2) {
            let Some(name) = parent.file_name().and_then(|n| n.to_str()) else {
                break;
            };
            let folder = label(name);
            ep.season = ep.season.or(folder.season);
            if ep.title.is_empty() {
                ep.title = folder.title;
            }
            if !ep.title.is_empty() {
                break;
            }
        }
    }
    ep
}

pub(crate) fn query(ep: &Episode) -> String {
    if ep.title.trim().is_empty() {
        return String::new();
    }
    match (ep.season, ep.episode) {
        (Some(s), Some(e)) => format!("{} S{s:02}E{e:02}", ep.title),
        (None, Some(e)) => format!("{} {e:02}", ep.title),
        _ => ep.title.clone(),
    }
}

fn key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

// ASSRT joins alternate titles with '/'. A season can be present in only one alias.
fn aliases(result: &str) -> impl Iterator<Item = Episode> + '_ {
    result.split(['/', '／', '|', '\\']).map(label)
}

pub(crate) fn matches(ep: &Episode, candidate: &str) -> bool {
    let title = key(&ep.title);
    if title.is_empty() {
        return false;
    }
    let wanted = ep.season.unwrap_or(1);
    let mut season_ok = wanted == 1;
    let mut title_ok = false;
    for alias in aliases(candidate) {
        if let Some(s) = alias.season {
            if s != wanted {
                return false;
            }
            season_ok = true;
        }
        title_ok |= key(&alias.title) == title;
    }
    title_ok && season_ok
}

// A range in a season-pack title (E01-E12) is not evidence that an unnumbered
// subtitle belongs to the first episode. Keep 01-1080p as an episode + quality.
pub(super) fn episode_range(name: &str) -> bool {
    name.match_indices(['-', '~', '～', '–', '—', '至'])
        .any(|(i, sep)| {
            let start = name[..i].trim_end().trim_end_matches(['集', '话', '話']);
            let end = name[i + sep.len()..]
                .trim_start()
                .trim_start_matches(['E', 'e', '第']);
            start.ends_with(char::is_numeric)
                && !(name[..i].ends_with(' ') && name[i + sep.len()..].starts_with(' '))
                && end.starts_with(char::is_numeric)
                && !end
                    .trim_start_matches(char::is_numeric)
                    .starts_with(['p', 'P'])
        })
}

pub(crate) fn number_matches(ep: &Episode, file: &str, result: &str) -> bool {
    // Pack members override the result, which may refer to a range of episodes.
    let mut episode = None;
    for alias in aliases(file) {
        if alias.season.is_some_and(|s| s != ep.season.unwrap_or(1)) {
            return false;
        }
        episode = alias.episode.or(episode);
    }
    if episode_range(file) || (episode.is_none() && episode_range(result)) {
        return false;
    }
    let mut found = false;
    for alias in aliases(result) {
        if alias.season.is_some_and(|s| s != ep.season.unwrap_or(1)) {
            return false;
        }
        if episode.is_none() && alias.episode.is_some() {
            if alias.episode != ep.episode {
                return false;
            }
            found = true;
        }
    }
    if episode.is_some() {
        return episode == ep.episode;
    }
    found || ep.episode.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_series() {
        for (path, title, season, episode, search) in [
            (
                "时光代理人第二季第０７集.mkv",
                "时光代理人",
                Some(2),
                Some(7),
                "时光代理人 S02E07",
            ),
            (
                "时光代理人/第二季/第七集.mp4",
                "时光代理人",
                Some(2),
                Some(7),
                "时光代理人 S02E07",
            ),
            (
                "凡人修仙传 第三百零二話.mkv",
                "凡人修仙传",
                None,
                Some(302),
                "凡人修仙传 302",
            ),
            (
                "【字幕组】斗罗大陆【第23集】【1080P】.mkv",
                "斗罗大陆",
                None,
                Some(23),
                "斗罗大陆 23",
            ),
            (
                "[Group] Link Click - 04v2 [1080p] [12345678].mkv",
                "Link Click",
                None,
                Some(4),
                "Link Click 04",
            ),
            (
                "Link.Click.2023.S02E07.1080p.WEB-DL.mkv",
                "Link Click",
                Some(2),
                Some(7),
                "Link Click S02E07",
            ),
            (
                "Link Click/Season 2/07.mp4",
                "Link Click",
                Some(2),
                Some(7),
                "Link Click S02E07",
            ),
            (
                "流浪地球.2019.1080p.WEB-DL.mkv",
                "流浪地球",
                None,
                None,
                "流浪地球",
            ),
            ("First.2024.720p.x264.mkv", "First", None, None, "First"),
            (
                "七月与安生.1080.mkv",
                "七月与安生",
                None,
                None,
                "七月与安生",
            ),
            ("三体EP03.mkv", "三体", None, Some(3), "三体 03"),
            ("07.mkv", "", None, Some(7), ""),
        ] {
            let ep = parse(Path::new(path));
            assert_eq!(
                ep,
                Episode {
                    title: title.into(),
                    season,
                    episode
                },
                "{path}"
            );
            assert_eq!(query(&ep), search);
        }
    }

    #[test]
    fn aliases_and_seasons() {
        let ep = parse(Path::new("Link.Click.S02E03.mkv"));
        assert!(matches(&ep, "时光代理人 第二季/Link Click S02"));
        assert!(matches(
            &ep,
            "时光代理人 第二季/Link.Click.2023.S02E03.WEB-DL"
        ));
        assert!(matches(&ep, "Link Click Season 2"));
        assert!(matches(&ep, "Link Click 第二季全12集"));
        assert!(!matches(&ep, "Link Click Special S02E03"));
        assert!(!matches(&ep, "Link Click S03E03"));
        assert!(!matches(&ep, "Link Click"));
        assert!(!matches(&ep, "时光代理人 第一季/Link Click S02E03"));
        assert!(!matches(&ep, "A Different Series S02E03"));
    }

    #[test]
    fn file_number_overrides_pack_but_missing_number_needs_evidence() {
        let ep = parse(Path::new("Link.Click.S02E03.mkv"));
        assert!(number_matches(&ep, "03.chs.srt", "Link Click S02"));
        assert!(number_matches(
            &ep,
            "简中.srt",
            "时光代理人第2季第3集/Link Click S02E03"
        ));
        assert!(number_matches(&ep, "第二季/第3集.ass", "Link Click S02"));
        assert!(!number_matches(&ep, "简中.srt", "Link Click S02"));
        assert!(!number_matches(&ep, "S01E03.ass", "Link Click S02"));
        assert!(!number_matches(&ep, "04.chs.srt", "Link Click S02E03"));
        assert!(!number_matches(&ep, "03.chs.srt", "Link Click S01E03"));
        assert!(!number_matches(&ep, "简中.srt", "Link Click S02E01-E03"));
        let first = parse(Path::new("Link.Click.S02E01.mkv"));
        assert!(!number_matches(&first, "简中.srt", "Link Click S02E01-E03"));
        assert!(number_matches(
            &first,
            "01-1080p.ass",
            "Link Click S02E01-E03"
        ));
    }

    #[test]
    fn movies_never_auto_select_an_episode() {
        let ep = parse(Path::new("流浪地球.2019.1080p.WEB-DL.mkv"));
        assert!(matches(&ep, "流浪地球/The Wandering Earth"));
        assert!(number_matches(&ep, "流浪地球.2019.chs.srt", "流浪地球"));
        assert!(!number_matches(&ep, "流浪地球.07.srt", "流浪地球"));
    }
}
