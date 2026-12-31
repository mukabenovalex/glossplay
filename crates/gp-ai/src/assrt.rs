//! Chinese subtitle search, https://assrt.net/api/doc. Only the API sees the
//! bearer token. ASSRT supplies separate, short-lived links to individual files.
use crate::AiError;
pub use crate::SubtitleFile as File;
use gp_core::{SubFormat, subs::MAX_SUBTITLE_BYTES};
use serde_json::Value;
use std::fmt::Write;
use std::sync::OnceLock;
use std::time::Duration;

const SEARCH: &str = "https://api.assrt.net/v1/sub/search";
const DETAIL: &str = "https://api.assrt.net/v1/sub/detail";
const LIST_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub name: String,
    pub video: String,
}

pub fn search(key: &str, query: &str) -> Result<Vec<Entry>, AiError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let rows = list(key, SEARCH, &[("q", query)])?;
    Ok(entries(&rows))
}

pub fn detail(key: &str, id: u64) -> Result<Vec<File>, AiError> {
    let rows = list(key, DETAIL, &[("id", &id.to_string())])?;
    Ok(files(&rows))
}

pub fn download(file: &File) -> Result<Vec<u8>, AiError> {
    let url = download_url(file)
        .ok_or_else(|| AiError::BadResponse("invalid ASSRT subtitle link".into()))?;
    let (status, bytes) = get(&url, None, &[], MAX_SUBTITLE_BYTES as u64)?;
    check_status(status)?;
    Ok(bytes)
}

fn network_error(error: ureq::Error) -> AiError {
    // Don't include raw diagnostics: they may contain an API token or signed URL.
    match error {
        ureq::Error::Timeout(_) => AiError::TimedOut,
        ureq::Error::BodyExceedsLimit(_) => AiError::BadResponse("ASSRT response too large".into()),
        _ => AiError::Network("ASSRT request failed".into()),
    }
}

fn get(
    url: &str,
    key: Option<&str>,
    query: &[(&str, &str)],
    limit: u64,
) -> Result<(u16, Vec<u8>), AiError> {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(8)))
            .timeout_global(Some(Duration::from_secs(30)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into()
    });
    let mut request = agent.get(url).query_pairs(query.iter().copied());
    if let Some(key) = key {
        let key = key.trim();
        if key.is_empty() {
            return Err(AiError::MissingKey {
                provider: "ASSRT".into(),
            });
        }
        let mut token = ureq::http::HeaderValue::try_from(format!("Bearer {key}"))
            .map_err(|_| AiError::BadKey)?;
        token.set_sensitive(true);
        request = request.header("Authorization", token);
    }
    let mut response = request.call().map_err(network_error)?;
    let status = response.status().as_u16();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(network_error)?;
    Ok((status, bytes))
}

fn check_status(status: u16) -> Result<(), AiError> {
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(AiError::Http {
            status: if status == 509 { 429 } else { status },
            body: "ASSRT".into(),
        })
    }
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn list(key: &str, url: &str, params: &[(&str, &str)]) -> Result<Vec<Value>, AiError> {
    let (status, body) = get(url, Some(key), params, LIST_LIMIT)?;
    // ASSRT may send the same error status inside a 200, 4xx or 5xx response.
    let mut data = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    let code = number(&data["status"]);
    match code {
        Some(1 | 20000 | 20001) => return Err(AiError::BadKey),
        Some(30900) => {
            return Err(AiError::Http {
                status: 429,
                body: "ASSRT".into(),
            });
        }
        Some(101 | 20900) => return Ok(Vec::new()),
        _ if matches!(status, 401 | 403) => return Err(AiError::BadKey),
        _ => check_status(status)?,
    }
    if code == Some(0) {
        if let Some(rows) = data.pointer_mut("/sub/subs") {
            match rows.take() {
                Value::Array(items) => return Ok(items),
                Value::Null => return Ok(Vec::new()),
                _ => {}
            }
        } else if data["sub"]["result"] == "succeed" {
            return Ok(Vec::new());
        }
    }
    Err(AiError::BadResponse("invalid ASSRT listing".into()))
}

// Preserve ASSRT's result order among matches of the same language.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Language {
    Simplified,
    Chinese,
    Traditional,
    Bilingual,
    Unmarked,
    Other,
}

fn language(lang: &Value) -> Language {
    let desc = lang["desc"].as_str().unwrap_or_default();
    let tags = &lang["langlist"];
    if tags["langchs"] == true || desc.contains(['简', '簡']) {
        Language::Simplified
    } else if tags["langcht"] == true || desc.contains('繁') {
        Language::Traditional
    } else if tags["langchi"] == true || desc.contains('中') {
        Language::Chinese
    } else if tags["langdou"] == true || desc.contains(['双', '雙']) {
        Language::Bilingual
    } else if tags
        .as_object()
        .is_some_and(|t| t.values().any(|v| v == true))
        || desc.contains(['英', '日', '韩', '韓', '法', '德', '俄', '西'])
    {
        Language::Other
    } else {
        Language::Unmarked
    }
}

fn entries(rows: &[Value]) -> Vec<Entry> {
    let mut entries: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let id = number(&row["id"])?;
            let lang = language(&row["lang"]);
            if lang == Language::Other {
                return None;
            }
            let name = ["native_name", "title", "videoname", "filename"]
                .into_iter()
                .filter_map(|k| row[k].as_str().map(str::trim))
                .find(|s| !s.is_empty())?;
            let video = row["videoname"].as_str().unwrap_or_default().trim();
            Some((
                lang,
                Entry {
                    id,
                    name: name.into(),
                    video: video.into(),
                },
            ))
        })
        .collect();
    entries.sort_by_key(|(lang, _)| *lang);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

// The language of an archive describes all of its files together. Inspect
// individual names too so the English companion track isn't chosen as Chinese.
fn file_language(name: &str) -> Language {
    let name = name
        .to_ascii_lowercase()
        .replace("zh-tw", "zhtw")
        .replace("zh-cn", "zhcn");
    let mut lang = Language::Unmarked;
    if name.contains("简体") || name.contains("簡體") || name.contains("简中") {
        return Language::Simplified;
    }
    if name.contains("繁体") || name.contains("繁體") || name.contains("繁中") {
        lang = Language::Traditional;
    } else if name.contains("中文") || name.contains("中英") {
        lang = Language::Chinese;
    } else if name.contains("英文") || name.contains("日文") {
        lang = Language::Other;
    }
    for tag in name.split(|c: char| !c.is_alphanumeric()) {
        match tag {
            "简" | "簡" | "chs" | "hans" | "sc" | "gb" | "gb2312" | "simplified" | "zhcn" => {
                return Language::Simplified;
            }
            "繁" | "cht" | "hant" | "tc" | "big5" | "traditional" | "zhtw" => {
                lang = Language::Traditional
            }
            "chi" | "zho" | "zh" | "chinese" | "cn" if lang != Language::Traditional => {
                lang = Language::Chinese
            }
            "eng" | "en" | "english" | "ja" | "jpn" | "japanese" | "korean" | "ko" | "kor"
            | "ru" | "rus" | "fr" | "fra" | "de" | "deu" | "es" | "spa" | "pt" | "por"
                if lang == Language::Unmarked =>
            {
                lang = Language::Other
            }
            _ => {}
        }
    }
    lang
}

fn files(rows: &[Value]) -> Vec<File> {
    let mut ranked = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        if language(&row["lang"]) == Language::Other {
            continue;
        }
        let members = row["filelist"].as_array().into_iter().flatten();
        for item in members.chain(std::iter::once(row)) {
            let Some(name) = item["f"].as_str().or_else(|| item["filename"].as_str()) else {
                continue;
            };
            let lang = file_language(name);
            if lang == Language::Other {
                continue;
            }
            // Archive paths are metadata and never used as local filenames.
            let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
            let file = File {
                name: name.into(),
                url: item["url"].as_str().unwrap_or_default().into(),
            };
            if download_url(&file).is_some() && seen.insert(file.url.clone()) {
                ranked.push((lang, file));
            }
        }
    }
    ranked.sort_by_key(|(lang, _)| *lang);
    ranked.into_iter().map(|(_, file)| file).collect()
}

fn download_url(file: &File) -> Option<String> {
    SubFormat::from_extension(file.name.rsplit_once('.')?.1)?;
    if file.name.contains(['/', '\\']) || file.name.chars().any(char::is_control) {
        return None;
    }
    // Older replies use http://file0.assrt.net and raw Unicode names. Upgrade
    // them to HTTPS and preserve any escapes already in the signed URL.
    let rest = file
        .url
        .strip_prefix("https://")
        .or_else(|| file.url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    if !(host == "assrt.net" || host.ends_with(".assrt.net"))
        || !host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        || path.contains(['\\', '#'])
        || path.chars().any(char::is_control)
    {
        return None;
    }
    let route = path
        .strip_prefix("download/")
        .or_else(|| path.strip_prefix("onthefly/"))?;
    let (id, name) = route.split_once('/')?;
    if id.is_empty()
        || !id.bytes().all(|b| b.is_ascii_digit())
        || name.is_empty()
        || name.split('/').any(|p| matches!(p, "." | ".."))
    {
        return None;
    }
    let mut url = format!("https://{host}/");
    for b in path.bytes() {
        if b.is_ascii_graphic()
            && !matches!(b, b'"' | b'<' | b'>' | b'{' | b'}' | b'|' | b'^' | b'\x60')
        {
            url.push(b as char);
        } else {
            write!(url, "%{b:02X}").ok()?;
        }
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::TestServer;
    use serde_json::json;

    #[test]
    fn search_prefers_simplified_and_keeps_unmarked_entries() {
        let results = entries(&[
            json!({"id":8, "native_name":"Only English", "lang":{"langlist":{"langeng":true}}}),
            json!({"id":9, "native_name":"Old version", "lang":{"desc":"繁"}}),
            json!({"id":"10", "native_name":"", "videoname":"Show.S01E02", "lang":{"langlist":{"langchs":true,"langeng":true}}}),
            json!({"id":11, "title":"Show (unspecified)"}),
            json!({"id":12, "native_name":"Japanese", "lang":{"desc":"日"}}),
            json!({"id":13, "native_name":"剧名 / Show", "lang":{"desc":"简"}}),
        ]);
        assert_eq!(
            results.iter().map(|r| r.id).collect::<Vec<_>>(),
            [10, 13, 9, 11]
        );
        assert_eq!(results[0].name, "Show.S01E02");
        assert_eq!(results[0].video, "Show.S01E02");
        assert_eq!(results[1].name, "剧名 / Show");
        assert!(search("token", " ").unwrap().is_empty());
    }

    #[test]
    fn finds_files_inside_an_archive_and_standalone_tracks() {
        let results = files(&[
            json!({"filename":"show.zip", "url":"https://file0.assrt.net/download/1/show.zip",
            "filelist":[
                {"f":"Show.en.srt","url":"https://file0.assrt.net/onthefly/1/-/1/Show.en.srt"},
                {"f":"Show.cht.ass","url":"https://file0.assrt.net/onthefly/1/-/2/Show.cht.ass"},
                {"f":"subs/Show.chs.srt","url":"https://file0.assrt.net/onthefly/1/-/3/Show.chs.srt"},
                {"f":"readme.txt","url":"https://file0.assrt.net/onthefly/1/-/4/readme.txt"},
                {"f":"Show.chs.ass","url":"https://unrelated.example/download/1/Show.chs.ass"}
            ]}),
            json!({"filename":"Show.zh.VTT","url":"https://assrt.net/download/2/Show.zh.VTT"}),
            json!({"filename":"Unknown.ssa","url":"http://file0.assrt.net/download/3/Unknown.ssa"}),
        ]);
        assert_eq!(
            results.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Show.chs.srt", "Show.zh.VTT", "Show.cht.ass", "Unknown.ssa"]
        );
    }

    #[test]
    fn signed_urls_are_confined_upgraded_encoded_and_redacted() {
        let file = |url: &str| File {
            name: "test.srt".into(),
            url: url.into(),
        };
        let good = file("http://file0.assrt.net/onthefly/592/-/1/猫 a%20b.srt?_=12&-=sign&api=1");
        assert_eq!(
            download_url(&good).unwrap(),
            "https://file0.assrt.net/onthefly/592/-/1/%E7%8C%AB%20a%20b.srt?_=12&-=sign&api=1"
        );
        assert!(!format!("{good:?}").contains("sign"));
        for url in [
            "https://assrt.net.evil.example/download/1/test.srt",
            "https://notassrt.net/download/1/test.srt",
            "https://evil.example:443@file0.assrt.net/download/1/test.srt",
            "https://file1.assrt.net:8080/download/1/test.srt",
            "https://file0.assrt.net/download/1/../test.srt",
            "https://api.assrt.net/v1/user/quota",
            "https://file0.assrt.net/download/1/test.srt\n",
            "file:///download/1/test.srt",
        ] {
            assert!(
                matches!(download(&file(url)), Err(AiError::BadResponse(_))),
                "{url}"
            );
        }
    }

    #[test]
    fn bearer_only_for_listings_and_no_unbounded_downloads() {
        let server = TestServer::start(vec![(200, r#"{"status":0,"sub":{"subs":[]}}"#.into())]);
        let key = "testKey";
        assert!(list(key, &server.url, &[("q", "A&B")]).unwrap().is_empty());
        assert!(get(&server.url, None, &[], 3).is_err());
        let requests = server.received.lock().unwrap();
        assert_eq!(requests[0].path.to_ascii_lowercase(), "/?q=a%26b");
        assert!(requests[0].headers.contains("Bearer testKey"));
        assert!(
            !requests[1]
                .headers
                .to_ascii_lowercase()
                .contains("authorization:")
        );
    }

    #[test]
    fn handles_provider_error_codes_and_refuses_redirects_without_leaks() {
        let server = TestServer::start_with_headers(
            vec![
                (302, "token".into()),
                (401, "token".into()),
                (200, r#"{"status":20001,"errmsg":"token"}"#.into()),
                (509, r#"{"status":"30900"}"#.into()),
                (200, r#"{"status":30900}"#.into()),
                (404, r#"{"status":20900}"#.into()),
                (200, "token".into()),
            ],
            "Location: /elsewhere\r\n".into(),
        );
        let request = || list("token", &server.url, &[]);
        let redirect = request().unwrap_err();
        assert!(matches!(redirect, AiError::Http { status: 302, .. }));
        assert!(!redirect.to_string().contains("token"));
        assert_eq!(server.count(), 1);
        assert_eq!(request().unwrap_err(), AiError::BadKey);
        assert_eq!(request().unwrap_err(), AiError::BadKey);
        for _ in 0..2 {
            assert!(matches!(request(), Err(AiError::Http { status: 429, .. })));
        }
        assert!(request().unwrap().is_empty());
        assert!(!request().unwrap_err().to_string().contains("token"));
    }
}
