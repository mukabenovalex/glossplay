//! Japanese subtitles from https://jimaku.cc/api/docs. Only the two listing
//! endpoints need the user's key. Downloads are public.

use crate::AiError;
use gp_core::{SubFormat, subs::MAX_SUBTITLE_BYTES};
use serde::{Deserialize, de::DeserializeOwned};
use std::sync::OnceLock;
use std::time::Duration;

const ORIGIN: &str = "https://jimaku.cc";
const MAX_LIST_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub name: String,
    #[serde(rename = "english_name")]
    pub english: Option<String>,
    #[serde(rename = "japanese_name")]
    pub japanese: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct File {
    pub name: String,
    pub url: String,
}

/// Jimaku's anime search matches romaji, Japanese and English titles.
pub fn search(key: &str, title: &str) -> Result<Vec<Entry>, AiError> {
    let title = title.trim();
    if title.is_empty() {
        // An empty query would ask Jimaku for its entire catalogue.
        return Ok(Vec::new());
    }
    list(key, "search", &[("query", title)])
}

/// An episode of zero requests the complete list. Jimaku's episode filter
/// guesses from filenames, so callers can offer the full list if it misses.
pub fn files(key: &str, id: u64, episode: u32) -> Result<Vec<File>, AiError> {
    let path = format!("{id}/files");
    let files: Vec<File> = if episode == 0 {
        list(key, &path, &[])?
    } else {
        list(key, &path, &[("episode", &episode.to_string())])?
    };
    Ok(files
        .into_iter()
        .filter(|f| f.download_path().is_some())
        .collect())
}

pub fn download(file: &File) -> Result<Vec<u8>, AiError> {
    let path = file
        .download_path()
        .ok_or_else(|| AiError::BadResponse("invalid Jimaku subtitle link".into()))?;
    get(
        &format!("{ORIGIN}{path}"),
        None,
        &[],
        MAX_SUBTITLE_BYTES as u64,
    )
}

impl File {
    // Keep Jimaku's percent encoding. Accept only the service's download route,
    // whether an API response carries a full URL or a root-relative path.
    fn download_path(&self) -> Option<&str> {
        let (_, ext) = self.name.rsplit_once('.')?;
        SubFormat::from_extension(ext)?;
        if self.name.contains(['/', '\\']) || self.name.chars().any(char::is_control) {
            return None;
        }
        let path = self.url.strip_prefix(ORIGIN).unwrap_or(&self.url);
        let (id, filename) = path.strip_prefix("/entry/")?.split_once("/download/")?;
        if id.is_empty()
            || !id.bytes().all(|b| b.is_ascii_digit())
            || matches!(filename, "" | "." | "..")
            || filename.contains(['/', '\\', '?', '#'])
            || filename.chars().any(char::is_control)
        {
            return None;
        }
        Some(path)
    }
}

fn list<T: DeserializeOwned>(
    key: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Vec<T>, AiError> {
    let url = format!("{ORIGIN}/api/entries/{path}");
    let body = get(&url, Some(key), query, MAX_LIST_BYTES)?;
    serde_json::from_slice(&body).map_err(|_| AiError::BadResponse("invalid Jimaku listing".into()))
}

fn network_error(error: ureq::Error) -> AiError {
    // Never echo header values, raw server bodies or request diagnostics.
    match error {
        ureq::Error::Timeout(_) => AiError::TimedOut,
        ureq::Error::BodyExceedsLimit(_) => {
            AiError::BadResponse("Jimaku response too large".into())
        }
        _ => AiError::Network("Jimaku request failed".into()),
    }
}

fn get(
    url: &str,
    key: Option<&str>,
    query: &[(&str, &str)],
    limit: u64,
) -> Result<Vec<u8>, AiError> {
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
                provider: "Jimaku".into(),
            });
        }
        let mut value = ureq::http::HeaderValue::try_from(key).map_err(|_| AiError::BadKey)?;
        value.set_sensitive(true);
        request = request.header("Authorization", value);
    }
    let mut response = request.call().map_err(network_error)?;
    let status = response.status();
    if key.is_some() && matches!(status.as_u16(), 401 | 403) {
        return Err(AiError::BadKey);
    }
    if !status.is_success() {
        return Err(AiError::Http {
            status: status.as_u16(),
            body: status.canonical_reason().unwrap_or("Jimaku").into(),
        });
    }
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(network_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::TestServer;

    #[test]
    fn reads_jimaku_titles_with_and_without_alternatives() {
        let data = r#"[{"id":42,"name":"Neko","english_name":"Cat","japanese_name":"猫",
                         "flags":{"anime":true}},{"id":43,"name":"Neko II"}]"#;
        let entries: Vec<Entry> = serde_json::from_str(data).unwrap();
        assert_eq!(entries[0].english.as_deref(), Some("Cat"));
        assert_eq!(entries[0].japanese.as_deref(), Some("猫"));
        assert!(entries[1].english.is_none());
    }

    #[test]
    fn only_loadable_files_on_the_download_route() {
        let data = r#"[{"name":"[Group] 01.ASS","size":1000,
                        "url":"https://jimaku.cc/entry/42/download/[Group]%2001.ASS"},
                       {"name":"02.srt","url":"/entry/42/download/02.srt"},
                       {"name":"season.zip","url":"/entry/42/download/season.zip"}]"#;
        let files: Vec<File> = serde_json::from_str(data).unwrap();
        assert_eq!(
            files[0].download_path(),
            Some("/entry/42/download/[Group]%2001.ASS")
        );
        assert_eq!(files[1].download_path(), Some("/entry/42/download/02.srt"));
        assert!(files[2].download_path().is_none());
        for url in [
            "http://jimaku.cc/entry/42/download/a.srt",
            "https://jimaku.cc@other.test/entry/42/download/a.srt",
            "https://jimaku.cc.other.test/entry/42/download/a.srt",
            "//other.test/entry/42/download/a.srt",
            "/entry/42/download/../a.srt",
            "/api/entries/search",
        ] {
            let file = File {
                name: "a.srt".into(),
                url: url.into(),
            };
            assert!(matches!(download(&file), Err(AiError::BadResponse(_))));
        }
    }

    #[test]
    fn key_only_in_listing_header_and_downloads_are_bounded() {
        let srv = TestServer::start(vec![(200, "data".into())]);
        let key = "test-key";
        get(&srv.url, Some(key), &[("query", "A&B")], 100).unwrap();
        assert!(get(&srv.url, None, &[], 3).is_err());
        let got = srv.received.lock().unwrap();
        assert_eq!(got[0].path.to_ascii_lowercase(), "/?query=a%26b");
        assert!(
            got[0]
                .headers
                .to_ascii_lowercase()
                .contains("authorization: test-key")
        );
        assert!(
            !got[1]
                .headers
                .to_ascii_lowercase()
                .contains("authorization:")
        );
    }

    #[test]
    fn refuses_redirects_and_does_not_echo_errors() {
        let srv = TestServer::start_with_headers(
            vec![
                (302, "test-key".into()),
                (401, "test-key".into()),
                (429, "test-key".into()),
            ],
            "Location: /elsewhere\r\n".into(),
        );
        let request = || get(&srv.url, Some("test-key"), &[], 100).unwrap_err();
        let redirect = request();
        assert!(matches!(redirect, AiError::Http { status: 302, .. }));
        assert!(!redirect.to_string().contains("test-key"));
        assert_eq!(srv.count(), 1);
        assert_eq!(request(), AiError::BadKey);
        assert!(request().is_transient());
    }
}
