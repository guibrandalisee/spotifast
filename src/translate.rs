//! Lyrics translation through the user's own DeepL API key.
//!
//! Off by default. When it is on, the lines of the playing song's lyrics go to
//! DeepL (`api-free.deepl.com` for Free keys, `api.deepl.com` otherwise) with
//! the key from the platform credential store, and nothing else: no track,
//! artist or account. Answers are cached on disk per text and target language,
//! so a song is translated once.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::i18n::Locale;

/// Translations do not change; a cached answer is good for this long.
const CACHE_LIFETIME: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// DeepL accepts at most this many texts in one request.
const BATCH: usize = 50;
const TIMEOUT: Duration = Duration::from_secs(20);

/// Stable failure codes, translated by the lyrics views.
pub const KEY_REJECTED: &str = "translation-key-rejected";
pub const QUOTA_EXCEEDED: &str = "translation-quota-exceeded";
pub const UNAVAILABLE: &str = "translation-unavailable";

/// The words to translate, one entry per lyrics line. Empty lines stay empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The track the answer is for, so a stale one is ignored.
    pub uri: String,
    pub lines: Vec<String>,
    /// The lyrics' language when the source names it (`"en"`), so a song
    /// already in the reader's language costs no request.
    pub source: Option<String>,
    pub target: Locale,
}

/// DeepL's code for the interface language.
pub fn target_code(locale: Locale) -> &'static str {
    match locale {
        Locale::English => "EN-US",
        Locale::German => "DE",
        Locale::Spanish => "ES",
        Locale::Dutch => "NL",
        Locale::PortugueseBrazil => "PT-BR",
        Locale::PortuguesePortugal => "PT-PT",
        Locale::French => "FR",
        Locale::Swedish => "SV",
        Locale::Polish => "PL",
        Locale::Russian => "RU",
        Locale::Italian => "IT",
        Locale::Japanese => "JA",
        Locale::ChineseSimplified => "ZH-HANS",
        Locale::ChineseTraditional => "ZH-HANT",
        Locale::Turkish => "TR",
    }
}

/// The language part of a tag, lower case: `"PT-BR"` and `"pt"` are both `"pt"`.
fn language(tag: &str) -> String {
    tag.split(['-', '_'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Free API keys end in `:fx` and have their own host.
fn endpoint(key: &str) -> &'static str {
    if key.trim_end().ends_with(":fx") {
        "https://api-free.deepl.com"
    } else {
        "https://api.deepl.com"
    }
}

/// The lines in `target`'s language, aligned with the request's lines, or
/// `None` when the lyrics are already in that language.
pub async fn translate(
    http: &reqwest::Client,
    cache_dir: &Path,
    key: &str,
    request: &Request,
) -> Result<Option<Vec<String>>> {
    translate_at(http, cache_dir, key, request, endpoint(key)).await
}

async fn translate_at(
    http: &reqwest::Client,
    cache_dir: &Path,
    key: &str,
    request: &Request,
    api: &str,
) -> Result<Option<Vec<String>>> {
    let target = target_code(request.target);
    if request
        .source
        .as_deref()
        .is_some_and(|source| language(source) == language(target))
    {
        return Ok(None);
    }
    let path = cache_path(cache_dir, &request.lines, target);
    if let Some(cached) = read_cache(&path) {
        return Ok(cached);
    }
    // Only lines with words are sent; the answer is put back in place.
    let words: Vec<(usize, &str)> = request
        .lines
        .iter()
        .enumerate()
        .map(|(index, line)| (index, line.trim()))
        .filter(|(_, line)| !line.is_empty() && *line != "\u{266a}")
        .collect();
    if words.is_empty() {
        return Ok(None);
    }
    let mut translated = vec![String::new(); request.lines.len()];
    let mut detected = Vec::new();
    for batch in words.chunks(BATCH) {
        let texts: Vec<&str> = batch.iter().map(|(_, line)| *line).collect();
        let answer = post(http, api, key, &texts, target).await?;
        if answer.translations.len() != texts.len() {
            return Err(anyhow!("unexpected answer from DeepL"));
        }
        for ((index, _), translation) in batch.iter().zip(answer.translations) {
            if let Some(source) = translation.detected_source_language {
                detected.push(language(&source));
            }
            translated[*index] = translation.text;
        }
    }
    // Most lines already in the reader's language: nothing to show.
    let same = detected
        .iter()
        .filter(|source| **source == language(target))
        .count();
    let found = (same * 2 <= detected.len()).then_some(translated);
    write_cache(&path, &found);
    Ok(found)
}

#[derive(Serialize)]
struct Body<'a> {
    text: &'a [&'a str],
    target_lang: &'a str,
}

#[derive(Deserialize)]
struct Answer {
    translations: Vec<Translation>,
}

#[derive(Deserialize)]
struct Translation {
    #[serde(default)]
    detected_source_language: Option<String>,
    text: String,
}

async fn post(
    http: &reqwest::Client,
    api: &str,
    key: &str,
    texts: &[&str],
    target: &str,
) -> Result<Answer> {
    let response = http
        .post(format!("{api}/v2/translate"))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("DeepL-Auth-Key {}", key.trim()),
        )
        .timeout(TIMEOUT)
        .json(&Body {
            text: texts,
            target_lang: target,
        })
        .send()
        .await
        // The URL is fine to show, but never the request: it carries the key.
        .map_err(|error| anyhow!(UNAVAILABLE).context(error.without_url()))?;
    match response.status().as_u16() {
        200..=299 => response
            .json::<Answer>()
            .await
            .map_err(|_| anyhow!("unexpected answer from DeepL")),
        401 | 403 => Err(anyhow!(KEY_REJECTED)),
        456 => Err(anyhow!(QUOTA_EXCEEDED)),
        _ => Err(anyhow!(UNAVAILABLE)),
    }
}

/// The stable failure code in an error from [`translate`], if it has one.
pub fn failure_code(error: &anyhow::Error) -> String {
    for code in [KEY_REJECTED, QUOTA_EXCEEDED, UNAVAILABLE] {
        if error.chain().any(|cause| cause.to_string() == code) {
            return code.to_string();
        }
    }
    format!("{error:#}")
}

#[derive(Serialize, Deserialize)]
struct Cached {
    found: Option<Vec<String>>,
}

fn cache_path(cache_dir: &Path, lines: &[String], target: &str) -> PathBuf {
    let mut digest = Sha1::new();
    digest.update(target.as_bytes());
    for line in lines {
        digest.update(b"\n");
        digest.update(line.as_bytes());
    }
    let name: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    cache_dir.join(format!("translation-{name}.json"))
}

fn read_cache(path: &Path) -> Option<Option<Vec<String>>> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    if modified.elapsed().unwrap_or(CACHE_LIFETIME) >= CACHE_LIFETIME {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Cached>(&text)
        .ok()
        .map(|cached| cached.found)
}

fn write_cache(path: &Path, found: &Option<Vec<String>>) {
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(parent);
    let Ok(text) = serde_json::to_string(&Cached {
        found: found.clone(),
    }) else {
        return;
    };
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, text).is_ok() {
        let _ = crate::util::replace_file(&temporary, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct TestCache(PathBuf);

    impl TestCache {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("spotifast-translation-{}", rand::random::<u128>()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestCache {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Answers each request in turn on loopback and records what was asked.
    async fn serve(replies: Vec<(&'static str, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            let mut replies = replies.into_iter();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    if socket.read(&mut byte).await.unwrap() == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&request).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                record
                    .lock()
                    .unwrap()
                    .push(format!("{head}{}", String::from_utf8_lossy(&body)));
                let (status, body) = replies
                    .next()
                    .unwrap_or(("500 Internal Server Error", String::new()));
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        (api, seen)
    }

    fn request(lines: &[&str], source: Option<&str>) -> Request {
        Request {
            uri: "spotify:track:dummy".into(),
            lines: lines.iter().map(|line| line.to_string()).collect(),
            source: source.map(str::to_string),
            target: Locale::PortugueseBrazil,
        }
    }

    #[tokio::test]
    async fn lines_are_translated_in_place_sent_with_the_key_and_cached() {
        let cache = TestCache::new();
        let (api, seen) = serve(vec![(
            "200 OK",
            r#"{"translations":[{"detected_source_language":"EN","text":"Olá"},{"detected_source_language":"EN","text":"Adeus"}]}"#.into(),
        )])
        .await;
        let http = reqwest::Client::new();
        let asked = request(&["Hello", "", "\u{266a}", "Goodbye"], None);
        let found = translate_at(&http, &cache.0, "dummy-key:fx", &asked, &api)
            .await
            .unwrap();
        assert_eq!(
            found,
            Some(vec![
                "Olá".into(),
                String::new(),
                String::new(),
                "Adeus".into()
            ])
        );
        let sent = seen.lock().unwrap().join("");
        assert!(sent.contains("DeepL-Auth-Key dummy-key:fx"));
        assert!(sent.contains(r#""target_lang":"PT-BR""#));
        assert!(sent.contains(r#""text":["Hello","Goodbye"]"#));
        // The second time is answered from disk; the server has no reply left.
        let again = translate_at(&http, &cache.0, "dummy-key:fx", &asked, &api)
            .await
            .unwrap();
        assert_eq!(again, found);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn words_already_in_the_readers_language_are_not_shown_twice() {
        let cache = TestCache::new();
        let (api, seen) = serve(vec![(
            "200 OK",
            r#"{"translations":[{"detected_source_language":"PT","text":"Olá"}]}"#.into(),
        )])
        .await;
        let http = reqwest::Client::new();
        // A source that names the language costs no request at all.
        let named = request(&["Olá mundo"], Some("pt"));
        assert_eq!(
            translate_at(&http, &cache.0, "dummy-key", &named, &api)
                .await
                .unwrap(),
            None
        );
        assert!(seen.lock().unwrap().is_empty());
        // Otherwise DeepL's detection decides.
        let detected = request(&["Olá"], None);
        assert_eq!(
            translate_at(&http, &cache.0, "dummy-key", &detected, &api)
                .await
                .unwrap(),
            None
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_rejected_key_and_a_spent_quota_have_their_own_codes_and_are_not_cached() {
        let cache = TestCache::new();
        let (api, _) = serve(vec![
            ("403 Forbidden", String::new()),
            ("456 Quota Exceeded", String::new()),
        ])
        .await;
        let http = reqwest::Client::new();
        let asked = request(&["Hello"], None);
        let error = translate_at(&http, &cache.0, "dummy-key", &asked, &api)
            .await
            .unwrap_err();
        assert_eq!(failure_code(&error), KEY_REJECTED);
        let error = translate_at(&http, &cache.0, "dummy-key", &asked, &api)
            .await
            .unwrap_err();
        assert_eq!(failure_code(&error), QUOTA_EXCEEDED);
    }

    #[test]
    fn free_keys_use_the_free_host_and_languages_compare_by_their_first_part() {
        assert_eq!(endpoint("abc:fx"), "https://api-free.deepl.com");
        assert_eq!(endpoint("abc"), "https://api.deepl.com");
        assert_eq!(language("PT-BR"), language("pt"));
        assert_eq!(language(target_code(Locale::English)), "en");
        assert_eq!(target_code(Locale::ChineseTraditional), "ZH-HANT");
    }
}
