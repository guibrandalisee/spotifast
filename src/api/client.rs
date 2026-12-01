//! Typed Spotify requests adapted to the native account transport.
//!
//! Production has no Web API fallback. The legacy HTTP implementation remains
//! for isolated regression tests and backwards-compatible credential schemas.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Semaphore;

use super::ApiSource;
use super::models::*;
use crate::http::Http;

const BASE_URL: &str = "https://api.spotify.com/v1";
const MAX_IN_FLIGHT: usize = 6;
const RATE_LIMIT_RETRIES: u32 = 3;

fn rate_limit_wait(headers: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        // Missing or malformed headers must not cause a tight retry loop,
        // including queue appends which can retry beyond the usual budget.
        .unwrap_or_else(|| Duration::from_secs(1_u64 << attempt.saturating_sub(1).min(5)))
}

#[derive(Clone, Debug, Error)]
pub enum ApiError {
    #[error("not signed in")]
    NotSignedIn,
    #[error("{message}")]
    Status { status: u16, message: String },
    #[error("Spotify is rate limiting requests; try again in a moment")]
    RateLimited,
    #[error("Spotify's Development Mode quota is exhausted; try again after the quota resets")]
    QuotaExhausted,
    #[error("your Spotify sign-in expired; please sign in again")]
    SignInExpired { api_source: ApiSource },
    #[error("network error: {0}")]
    Network(String),
    #[error("unexpected response from Spotify: {0}")]
    Decode(String),
}

impl ApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn is_network(&self) -> bool {
        matches!(self, Self::Network(_))
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_decode() {
            Self::Decode(error.to_string())
        } else {
            Self::Network(error.to_string())
        }
    }
}

pub type Result<T> = std::result::Result<T, ApiError>;

fn is_quota_exhausted(body: &str) -> bool {
    serde_json::from_str::<ApiErrorBody>(body)
        .ok()
        .and_then(|body| body.error.reason)
        .is_some_and(|reason| reason == "QUOTA_EXCEEDED")
}

/// Where bearer tokens come from.
///
/// The Web API is driven by a registered application's PKCE grant, refreshed
/// on demand and persisted so the browser is needed once per machine. Tokens
/// minted for Spotify's own desktop client are throttled on the Web API, so
/// they are never used here. `Fixed` exists only for tests.
#[derive(Clone)]
pub enum TokenProvider {
    Web(std::sync::Arc<WebTokens>),
}

impl TokenProvider {
    async fn access_token(&self) -> Result<String> {
        match self {
            Self::Web(tokens) => tokens.access_token(false).await,
        }
    }

    async fn invalidate(&self) {
        let Self::Web(tokens) = self;
        let _ = tokens.access_token(true).await;
    }
}

/// The Web API grant, refreshed and persisted as it ages.
pub struct WebTokens {
    http: Http,
    token: tokio::sync::Mutex<crate::auth::StoredToken>,
    lease: crate::credentials::Lease,
    remember: std::sync::atomic::AtomicBool,
    storage_error: std::sync::Arc<dyn Fn(crate::credentials::Error) + Send + Sync>,
    source: ApiSource,
}

impl WebTokens {
    pub fn new(
        http: impl Into<Http>,
        token: crate::auth::StoredToken,
        lease: crate::credentials::Lease,
        source: ApiSource,
        storage_error: std::sync::Arc<dyn Fn(crate::credentials::Error) + Send + Sync>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            http: http.into(),
            token: tokio::sync::Mutex::new(token),
            lease,
            remember: std::sync::atomic::AtomicBool::new(false),
            storage_error,
            source,
        })
    }

    /// Start persistence only after the Web API has verified the account.
    pub async fn remember(&self) -> std::result::Result<(), crate::credentials::Error> {
        let token = self.token.lock().await;
        self.remember
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let pending = self
            .lease
            .save(crate::credentials::Grant::Web(token.clone()));
        drop(token);
        pending.await
    }

    /// Bind the protected grant to the account Spotify just verified.
    pub async fn remember_verified_account(
        &self,
        account_id: &str,
    ) -> std::result::Result<(), crate::credentials::Error> {
        let mut token = self.token.lock().await;
        token.account_id = Some(account_id.to_string());
        self.remember
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let pending = self
            .lease
            .save(crate::credentials::Grant::Web(token.clone()));
        drop(token);
        pending.await
    }

    /// A valid access token, refreshing first when it is close to expiry or
    /// `force` asks for a fresh one after a 401.
    async fn access_token(&self, force: bool) -> Result<String> {
        let mut guard = self.token.lock().await;
        if !self.lease.current() {
            return Err(ApiError::SignInExpired {
                api_source: self.source,
            });
        }
        if force || guard.needs_refresh() {
            let client_id = guard.client_id.clone();
            let refresh_token = guard.refresh_token.clone();
            match crate::auth::refresh(
                &self.http.client().map_err(ApiError::Network)?,
                &client_id,
                &refresh_token,
            )
            .await
            {
                Ok(response) => match crate::auth::StoredToken::from_response(
                    &client_id,
                    response,
                    Some(&refresh_token),
                ) {
                    Ok(mut updated) => {
                        updated.account_id = guard.account_id.clone();
                        if !self.lease.current() {
                            return Err(ApiError::SignInExpired {
                                api_source: self.source,
                            });
                        }
                        if self.remember.load(std::sync::atomic::Ordering::Relaxed) {
                            let pending = self
                                .lease
                                .save(crate::credentials::Grant::Web(updated.clone()));
                            let notice = self.storage_error.clone();
                            let lease = self.lease.clone();
                            tokio::spawn(async move {
                                if let Err(error) = pending.await
                                    && lease.current()
                                {
                                    notice(error);
                                }
                            });
                        }
                        *guard = updated;
                    }
                    Err(error) => {
                        log::warn!("token refresh returned an unusable response: {error}")
                    }
                },
                Err(crate::auth::TokenEndpointError::Rejected { .. }) => {
                    return Err(ApiError::SignInExpired {
                        api_source: self.source,
                    });
                }
                Err(crate::auth::TokenEndpointError::Unreachable(detail)) => {
                    if force || guard.expired() {
                        return Err(ApiError::Network(detail));
                    }
                    log::warn!("token refresh failed, using the current token: {detail}");
                }
            }
        }
        Ok(guard.access_token.clone())
    }
}

/// What to start playing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayRequest {
    pub context_uri: Option<String>,
    pub uris: Vec<String>,
    pub offset_uri: Option<String>,
    pub offset_position: Option<u32>,
    pub position_ms: u32,
}

impl PlayRequest {
    pub fn context(uri: impl Into<String>) -> Self {
        Self {
            context_uri: Some(uri.into()),
            ..Self::default()
        }
    }

    pub fn tracks(uris: Vec<String>) -> Self {
        Self {
            uris,
            ..Self::default()
        }
    }

    pub fn starting_at_uri(mut self, uri: impl Into<String>) -> Self {
        self.offset_uri = Some(uri.into());
        self
    }

    pub fn starting_at_index(mut self, index: u32) -> Self {
        self.offset_position = Some(index);
        self
    }

    fn body(&self) -> Value {
        let mut body = serde_json::Map::new();
        // The Web API plays a lone track or episode only as `uris`; as a
        // `context_uri` it answers 400 "Non supported context uri". (librespot
        // takes a track as a context, so local playback keeps that form.)
        let single_item = self
            .context_uri
            .as_deref()
            .filter(|uri| matches!(crate::util::uri_kind(uri), Some("track" | "episode")))
            // A resume can name a later song than the context's (autoplay moved
            // on): the named song is the one to play.
            .map(|context| self.offset_uri.as_deref().unwrap_or(context));
        if let Some(item) = single_item {
            body.insert("uris".into(), json!([item]));
        } else if let Some(context) = &self.context_uri {
            body.insert("context_uri".into(), json!(context));
        } else if !self.uris.is_empty() {
            body.insert("uris".into(), json!(self.uris));
        }
        // A single item is the start: an offset naming it adds nothing.
        let offset = single_item.is_none();
        if let Some(uri) = self.offset_uri.as_ref().filter(|_| offset) {
            body.insert("offset".into(), json!({ "uri": uri }));
        } else if let Some(position) = self.offset_position.filter(|_| offset) {
            body.insert("offset".into(), json!({ "position": position }));
        }
        if self.position_ms > 0 {
            body.insert("position_ms".into(), json!(self.position_ms));
        }
        Value::Object(body)
    }
}

/// Live view of the client's traffic, shared with the interface so it can
/// show that the app is talking to Spotify rather than being slow itself.
pub struct NetActivity {
    started_at: Instant,
    in_flight: AtomicUsize,
    /// Milliseconds since `started_at` when the oldest current burst began.
    busy_since_ms: AtomicU64,
}

impl Default for NetActivity {
    fn default() -> Self {
        Self {
            started_at: Instant::now(),
            in_flight: AtomicUsize::new(0),
            busy_since_ms: AtomicU64::new(0),
        }
    }
}

impl NetActivity {
    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn begin(&self) {
        if self.in_flight.fetch_add(1, Ordering::SeqCst) == 0 {
            self.busy_since_ms.store(self.now_ms(), Ordering::SeqCst);
        }
    }

    fn end(&self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Requests have been in flight continuously for at least `for_at_least`.
    pub fn busy(&self, for_at_least: Duration) -> bool {
        self.in_flight.load(Ordering::SeqCst) > 0
            && self
                .now_ms()
                .saturating_sub(self.busy_since_ms.load(Ordering::SeqCst))
                >= for_at_least.as_millis() as u64
    }
}

/// Decrements the in-flight count even if the request future is dropped.
struct ActivityGuard<'a>(&'a NetActivity);

impl Drop for ActivityGuard<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

pub struct ApiClient {
    #[cfg(test)]
    base_url: Option<String>,
    http: Http,
    tokens: Mutex<Option<TokenProvider>>,
    native: Mutex<Option<Arc<crate::internal::Client>>>,
    native_required: bool,
    limiter: Semaphore,
    queue_writes: tokio::sync::Mutex<()>,
    cooldown_until: tokio::sync::Mutex<Instant>,
    recovering: AtomicBool,
    recovery_probe: tokio::sync::Mutex<()>,
    search_limit: u32,
    artist_albums_limit: u32,
    source: ApiSource,
    activity: Arc<NetActivity>,
}

impl ApiClient {
    pub fn new(
        http: impl Into<Http>,
        activity: Arc<NetActivity>,
        search_limit: u32,
        artist_albums_limit: u32,
        source: ApiSource,
    ) -> Self {
        Self {
            #[cfg(test)]
            base_url: None,
            http: http.into(),
            tokens: Mutex::new(None),
            native: Mutex::new(None),
            native_required: !cfg!(test),
            limiter: Semaphore::new(MAX_IN_FLIGHT),
            queue_writes: tokio::sync::Mutex::new(()),
            cooldown_until: tokio::sync::Mutex::new(Instant::now()),
            recovering: AtomicBool::new(false),
            recovery_probe: tokio::sync::Mutex::new(()),
            search_limit,
            artist_albums_limit,
            source,
            activity,
        }
    }

    pub(crate) fn http_handle(&self) -> Http {
        self.http.clone()
    }
    pub(crate) fn activity_handle(&self) -> Arc<NetActivity> {
        self.activity.clone()
    }

    pub fn set_native(&self, native: Option<Arc<crate::internal::Client>>) {
        *self.native.lock().unwrap_or_else(|p| p.into_inner()) = native;
    }

    pub fn native(&self) -> Option<Arc<crate::internal::Client>> {
        self.native
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_token_provider(&self, provider: Option<TokenProvider>) {
        *self.tokens.lock().unwrap_or_else(|p| p.into_inner()) = provider;
    }

    /// A new authorization gets its own provider and request cooldown. An old
    /// request must never pick up a replacement account's credentials.
    pub fn for_authorization(&self, provider: TokenProvider) -> Self {
        let client = Self::new(
            self.http.clone(),
            self.activity.clone(),
            self.search_limit,
            self.artist_albums_limit,
            self.source,
        );
        client.set_token_provider(Some(provider));
        client
    }

    fn provider(&self) -> Result<TokenProvider> {
        self.tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or(ApiError::NotSignedIn)
    }

    async fn wait_for_cooldown(&self) {
        loop {
            let until = *self.cooldown_until.lock().await;
            let Some(wait) = until.checked_duration_since(Instant::now()) else {
                return;
            };
            tokio::time::sleep(wait).await;
        }
    }

    async fn extend_cooldown(&self, wait: Duration) {
        let mut until = self.cooldown_until.lock().await;
        *until = (*until).max(Instant::now() + wait);
        self.recovering.store(true, Ordering::SeqCst);
    }

    // ---- transport -------------------------------------------------------

    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<String> {
        self.send_body(method, path, query, body, None, true).await
    }

    async fn send_body(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        jpeg: Option<&str>,
        retry_rate_limits: bool,
    ) -> Result<String> {
        if let Some(native) = self.native() {
            self.activity.begin();
            let _activity = ActivityGuard(&self.activity);
            return native.api_shape(method, path, query, body, jpeg).await;
        }
        if self.native_required {
            return Err(ApiError::NotSignedIn);
        }
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            #[cfg(test)]
            let base = self.base_url.as_deref().unwrap_or(BASE_URL);
            #[cfg(not(test))]
            let base = BASE_URL;
            format!("{base}{path}")
        };
        let provider = self.provider()?;
        let started = Instant::now();
        // This is one logical request even when it waits for another request
        // or for a Retry-After cooldown. Keep the interface's activity signal
        // alive for that whole wait, not only while bytes are on the wire.
        self.activity.begin();
        let _activity = ActivityGuard(&self.activity);

        let mut attempt = 0;
        let queue_write = method == Method::POST && path == "/me/player/queue";
        loop {
            attempt = u32::saturating_add(attempt, 1);
            self.wait_for_cooldown().await;
            let permit = self
                .limiter
                .acquire()
                .await
                .map_err(|_| ApiError::NotSignedIn)?;
            let token = provider.access_token().await?;
            // A request can spend time waiting for a permit or a token refresh.
            // Another request may have installed a cooldown in the meantime.
            // After a 429, let one request test the quota before releasing
            // the whole waiting burst. Cancellation releases this lock too.
            let mut probe = None;
            loop {
                self.wait_for_cooldown().await;
                if probe.is_some() || !self.recovering.load(Ordering::SeqCst) {
                    break;
                }
                probe = Some(self.recovery_probe.lock().await);
            }
            if !self.recovering.load(Ordering::SeqCst) {
                probe = None;
            }
            let mut request = self
                .http
                .client()
                .map_err(ApiError::Network)?
                .request(method.clone(), &url)
                .bearer_auth(&token)
                .query(query);
            if let Some(jpeg) = jpeg {
                request = request
                    .header(reqwest::header::CONTENT_TYPE, "image/jpeg")
                    .body(jpeg.to_owned());
            } else if let Some(body) = body {
                request = request.json(body);
            } else if matches!(method, Method::PUT | Method::POST | Method::DELETE) {
                request = request.header(reqwest::header::CONTENT_LENGTH, "0");
            }
            let response = request.send().await?;
            let status = response.status();

            if status == StatusCode::UNAUTHORIZED && attempt == 1 {
                drop(permit);
                provider.invalidate().await;
                continue;
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait = rate_limit_wait(response.headers(), attempt);
                // Publish the full deadline before reading the response body
                // or releasing the permit to another waiting request.
                self.extend_cooldown(wait).await;
                let text = response.text().await.unwrap_or_default();
                if is_quota_exhausted(&text) {
                    return Err(ApiError::QuotaExhausted);
                }
                // Bound the number of retries, never Spotify's requested wait.
                // Queue appends retain their place in the write lock.
                log::warn!("Spotify rate limit source={} wait={wait:?}", self.source);
                log::info!(
                    "Spotify cooldown source={} duration_ms={}",
                    self.source,
                    wait.as_millis()
                );
                drop(permit);
                if !retry_rate_limits || (!queue_write && attempt > RATE_LIMIT_RETRIES) {
                    return Err(ApiError::RateLimited);
                }
                continue;
            }
            if status.is_server_error() && method == Method::GET && attempt == 1 {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(800)).await;
                continue;
            }
            let text = response.text().await?;
            log::debug!(
                "Spotify request source={} method={} status={} duration_ms={}",
                self.source,
                method,
                status.as_u16(),
                started.elapsed().as_millis()
            );
            if status.is_success() {
                if probe.is_some() {
                    let until = self.cooldown_until.lock().await;
                    // A concurrent, older request may have received another
                    // 429 while this probe was in flight. Keep its deadline.
                    if *until <= Instant::now() {
                        self.recovering.store(false, Ordering::SeqCst);
                    }
                }
                return Ok(text);
            }
            let message = serde_json::from_str::<ApiErrorBody>(&text)
                .ok()
                .map(|body| body.error.message)
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| {
                    status
                        .canonical_reason()
                        .unwrap_or("request failed")
                        .to_string()
                });
            return Err(ApiError::Status {
                status: status.as_u16(),
                message,
            });
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        self.get_with_rate_limit_retries(path, query, true).await
    }

    async fn get_with_rate_limit_retries<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        retry_rate_limits: bool,
    ) -> Result<T> {
        let text = self
            .send_body(Method::GET, path, query, None, None, retry_rate_limits)
            .await?;
        if text.trim().is_empty() {
            return serde_json::from_value(Value::Null)
                .map_err(|error| ApiError::Decode(error.to_string()));
        }
        serde_json::from_str(&text).map_err(|error| ApiError::Decode(error.to_string()))
    }

    async fn get_optional<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Option<T>> {
        // Spotify answers 204 with no body when nothing is playing.
        let text = self.send(Method::GET, path, query, None).await?;
        if text.trim().is_empty() || text.trim() == "null" {
            return Ok(None);
        }
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| ApiError::Decode(error.to_string()))
    }

    /// Performs a change. The status decides success; the body is only
    /// consulted where a caller needs something from it, because Spotify's
    /// replies to player commands are not reliably JSON and contain nothing
    /// this client uses. Treating an unparseable body as failure told people
    /// their music had not started while it was already playing.
    async fn write(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Option<Value>> {
        let text = self.send(method, path, query, body).await?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        match serde_json::from_str(&text) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                log::debug!(
                    "Spotify write source={} returned a non-JSON success body: {error}",
                    self.source
                );
                Ok(None)
            }
        }
    }

    // ---- identity and player ---------------------------------------------

    pub async fn me(&self) -> Result<User> {
        self.get("/me", &[]).await
    }

    /// Sign-in already retries transient failures; one request per Spotify
    /// cooldown avoids multiplying 429s inside that outer retry loop.
    pub async fn me_for_verification(&self) -> Result<User> {
        self.get_with_rate_limit_retries("/me", &[], false).await
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        let list: DeviceList = self.get("/me/player/devices", &[]).await?;
        Ok(list.devices)
    }

    pub async fn playback_state(&self) -> Result<Option<PlaybackState>> {
        self.get_optional(
            "/me/player",
            &[("additional_types", "track,episode".to_string())],
        )
        .await
    }

    pub async fn queue(&self) -> Result<Queue> {
        self.get("/me/player/queue", &[]).await
    }

    pub async fn recently_played(
        &self,
        limit: u32,
        after: Option<&str>,
        before: Option<&str>,
    ) -> Result<CursorPage<PlayHistory>> {
        let mut query = vec![("limit", limit.to_string())];
        if let Some(after) = after {
            query.push(("after", after.to_string()));
        }
        if let Some(before) = before {
            query.push(("before", before.to_string()));
        }
        self.get("/me/player/recently-played", &query).await
    }

    fn device_query(device_id: Option<&str>) -> Vec<(&'static str, String)> {
        device_id
            .map(|id| vec![("device_id", id.to_string())])
            .unwrap_or_default()
    }

    pub async fn play(&self, device_id: Option<&str>, request: Option<&PlayRequest>) -> Result<()> {
        let body = request.map(PlayRequest::body);
        self.write(
            Method::PUT,
            "/me/player/play",
            &Self::device_query(device_id),
            body.as_ref(),
        )
        .await?;
        Ok(())
    }

    pub async fn pause(&self, device_id: Option<&str>) -> Result<()> {
        self.write(
            Method::PUT,
            "/me/player/pause",
            &Self::device_query(device_id),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn next(&self, device_id: Option<&str>) -> Result<()> {
        self.write(
            Method::POST,
            "/me/player/next",
            &Self::device_query(device_id),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn previous(&self, device_id: Option<&str>) -> Result<()> {
        self.write(
            Method::POST,
            "/me/player/previous",
            &Self::device_query(device_id),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn seek(&self, position_ms: u32, device_id: Option<&str>) -> Result<()> {
        let mut query = Self::device_query(device_id);
        query.push(("position_ms", position_ms.to_string()));
        self.write(Method::PUT, "/me/player/seek", &query, None)
            .await?;
        Ok(())
    }

    pub async fn set_volume(&self, percent: u8, device_id: Option<&str>) -> Result<()> {
        let mut query = Self::device_query(device_id);
        query.push(("volume_percent", percent.min(100).to_string()));
        self.write(Method::PUT, "/me/player/volume", &query, None)
            .await?;
        Ok(())
    }

    pub async fn set_shuffle(&self, state: bool, device_id: Option<&str>) -> Result<()> {
        let mut query = Self::device_query(device_id);
        query.push(("state", state.to_string()));
        self.write(Method::PUT, "/me/player/shuffle", &query, None)
            .await?;
        Ok(())
    }

    /// `state` is `off`, `context`, or `track`.
    pub async fn set_repeat(&self, state: &str, device_id: Option<&str>) -> Result<()> {
        let mut query = Self::device_query(device_id);
        query.push(("state", state.to_string()));
        self.write(Method::PUT, "/me/player/repeat", &query, None)
            .await?;
        Ok(())
    }

    pub async fn transfer(&self, device_id: &str, play: bool) -> Result<()> {
        let body = json!({ "device_ids": [device_id], "play": play });
        self.write(Method::PUT, "/me/player", &[], Some(&body))
            .await?;
        Ok(())
    }

    pub async fn add_to_queue(&self, uri: &str, device_id: Option<&str>) -> Result<()> {
        let _write = self.queue_writes.lock().await;
        self.append_to_queue(uri, device_id).await
    }

    async fn append_to_queue(&self, uri: &str, device_id: Option<&str>) -> Result<()> {
        let mut query = Self::device_query(device_id);
        query.push(("uri", uri.to_string()));
        self.write(Method::POST, "/me/player/queue", &query, None)
            .await?;
        Ok(())
    }

    /// Spotify appends one song per request. Await each write to keep an
    /// album's order, including repeated tracks, and stop on the first error.
    pub async fn add_many_to_queue(
        &self,
        uris: &[String],
        device_id: Option<&str>,
    ) -> (usize, Result<()>) {
        let _write = self.queue_writes.lock().await;
        for (added, uri) in uris.iter().enumerate() {
            if let Err(error) = self.append_to_queue(uri, device_id).await {
                return (added, Err(error));
            }
        }
        (uris.len(), Ok(()))
    }

    // ---- playlists ---------------------------------------------------------

    pub async fn my_playlists(&self, offset: u32, limit: u32) -> Result<Page<Playlist>> {
        self.get(
            "/me/playlists",
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
    }

    pub async fn playlist(&self, id: &str) -> Result<Playlist> {
        self.get(&format!("/playlists/{id}"), &[]).await
    }

    pub async fn playlist_items(
        &self,
        id: &str,
        offset: u32,
        limit: u32,
    ) -> Result<Page<PlaylistItem>> {
        self.get::<PositionedPage<PlaylistItem>>(
            &format!("/playlists/{id}/items"),
            &[
                ("limit", limit.to_string()),
                ("offset", offset.to_string()),
                ("additional_types", "track,episode".to_string()),
            ],
        )
        .await
        .map(Into::into)
    }

    /// Requested songs already present in a playlist.
    ///
    /// Spotify has no membership endpoint for playlists, so walk its pages
    /// until every requested URI has been found or the playlist ends.
    pub async fn playlist_duplicates(&self, id: &str, uris: &[String]) -> Result<Vec<String>> {
        let wanted: HashSet<&str> = uris.iter().map(String::as_str).collect();
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let mut found = HashSet::new();
        let mut offset = 0;
        loop {
            let page = self.playlist_items(id, offset, 50).await?;
            for uri in page
                .items
                .iter()
                .filter_map(PlaylistItem::playable)
                .map(PlayableItem::uri)
            {
                if wanted.contains(uri) {
                    found.insert(uri.to_string());
                }
            }
            if found.len() == wanted.len() {
                break;
            }
            let Some(next) = page.next_offset() else {
                break;
            };
            offset = next;
        }
        Ok(uris
            .iter()
            .filter(|uri| found.contains(uri.as_str()))
            .cloned()
            .collect())
    }

    pub async fn create_playlist(
        &self,
        name: &str,
        public: bool,
        description: &str,
    ) -> Result<Playlist> {
        let body = json!({ "name": name, "public": public, "description": description });
        let value = self
            .write(Method::POST, "/me/playlists", &[], Some(&body))
            .await?
            .unwrap_or(Value::Null);
        serde_json::from_value(value).map_err(|error| ApiError::Decode(error.to_string()))
    }

    pub async fn upload_playlist_cover(&self, id: &str, encoded: &str) -> Result<()> {
        if encoded.is_empty() || encoded.len() > crate::playlist_cover::MAX_PAYLOAD {
            return Err(ApiError::Status {
                status: 413,
                message: "Choose a smaller image.".into(),
            });
        }
        self.send_body(
            Method::PUT,
            &format!("/playlists/{id}/images"),
            &[],
            None,
            Some(encoded),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn update_playlist(
        &self,
        id: &str,
        name: Option<&str>,
        description: Option<&str>,
        public: Option<bool>,
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        if let Some(name) = name {
            body.insert("name".into(), json!(name));
        }
        if let Some(description) = description {
            body.insert("description".into(), json!(description));
        }
        if let Some(public) = public {
            body.insert("public".into(), json!(public));
        }
        self.write(
            Method::PUT,
            &format!("/playlists/{id}"),
            &[],
            Some(&Value::Object(body)),
        )
        .await?;
        Ok(())
    }

    pub async fn add_playlist_items(
        &self,
        id: &str,
        uris: &[String],
        position: Option<u32>,
    ) -> Result<Option<String>> {
        let mut body = json!({ "uris": uris });
        if let Some(position) = position {
            body["position"] = json!(position);
        }
        let value = self
            .write(
                Method::POST,
                &format!("/playlists/{id}/items"),
                &[],
                Some(&body),
            )
            .await?;
        Ok(Self::snapshot(value))
    }

    pub async fn remove_playlist_items(
        &self,
        id: &str,
        uris: &[String],
        snapshot_id: Option<&str>,
    ) -> Result<Option<String>> {
        let entries: Vec<Value> = uris.iter().map(|uri| json!({ "uri": uri })).collect();
        let mut body = json!({ "items": entries });
        if let Some(snapshot) = snapshot_id {
            body["snapshot_id"] = json!(snapshot);
        }
        let value = self
            .write(
                Method::DELETE,
                &format!("/playlists/{id}/items"),
                &[],
                Some(&body),
            )
            .await?;
        Ok(Self::snapshot(value))
    }

    pub async fn reorder_playlist(
        &self,
        id: &str,
        range_start: u32,
        insert_before: u32,
        snapshot_id: Option<&str>,
    ) -> Result<Option<String>> {
        let mut body = json!({
            "range_start": range_start,
            "insert_before": insert_before,
            "range_length": 1,
        });
        if let Some(snapshot) = snapshot_id {
            body["snapshot_id"] = json!(snapshot);
        }
        let value = self
            .write(
                Method::PUT,
                &format!("/playlists/{id}/items"),
                &[],
                Some(&body),
            )
            .await?;
        Ok(Self::snapshot(value))
    }

    fn snapshot(value: Option<Value>) -> Option<String> {
        value
            .and_then(|value| serde_json::from_value::<SnapshotId>(value).ok())
            .and_then(|snapshot| snapshot.snapshot_id)
    }

    pub async fn follow_playlist(&self, id: &str) -> Result<()> {
        self.write(
            Method::PUT,
            "/me/library",
            &[("uris", format!("spotify:playlist:{id}"))],
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn unfollow_playlist(&self, id: &str) -> Result<()> {
        self.write(
            Method::DELETE,
            "/me/library",
            &[("uris", format!("spotify:playlist:{id}"))],
            None,
        )
        .await?;
        Ok(())
    }

    // ---- library -----------------------------------------------------------

    pub async fn saved_tracks(&self, offset: u32, limit: u32) -> Result<Page<SavedTrack>> {
        self.get(
            "/me/tracks",
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
    }

    pub async fn saved_albums(&self, offset: u32, limit: u32) -> Result<Page<SavedAlbum>> {
        self.get(
            "/me/albums",
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
    }

    pub async fn followed_artists(
        &self,
        after: Option<&str>,
        limit: u32,
    ) -> Result<CursorPage<Artist>> {
        let mut query = vec![("type", "artist".to_string()), ("limit", limit.to_string())];
        if let Some(after) = after {
            query.push(("after", after.to_string()));
        }
        let followed: FollowedArtists = self.get("/me/following", &query).await?;
        Ok(followed.artists)
    }

    pub async fn saved_shows(&self, offset: u32, limit: u32) -> Result<Page<SavedShow>> {
        self.get(
            "/me/shows",
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
    }

    pub async fn saved_episodes(&self, offset: u32, limit: u32) -> Result<Page<SavedEpisode>> {
        self.get(
            "/me/episodes",
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
    }

    pub async fn top_tracks(
        &self,
        time_range: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Page<Track>> {
        self.get(
            "/me/top/tracks",
            &[
                ("limit", limit.to_string()),
                ("offset", offset.to_string()),
                ("time_range", time_range.to_string()),
            ],
        )
        .await
    }

    pub async fn top_artists(&self, time_range: &str, limit: u32) -> Result<Page<Artist>> {
        self.get(
            "/me/top/artists",
            &[
                ("limit", limit.to_string()),
                ("time_range", time_range.to_string()),
            ],
        )
        .await
    }

    async fn library_write(&self, method: Method, uris: &[String]) -> Result<()> {
        self.write(method, "/me/library", &[("uris", uris.join(","))], None)
            .await?;
        Ok(())
    }

    /// Saves tracks, albums, artists, shows, episodes, or playlists.
    pub async fn save(&self, uris: &[String]) -> Result<()> {
        self.library_write(Method::PUT, uris).await
    }

    pub async fn unsave(&self, uris: &[String]) -> Result<()> {
        self.library_write(Method::DELETE, uris).await
    }

    /// Whether each URI is in the library, in the same order as `uris`.
    pub async fn contains(&self, uris: &[String]) -> Result<Vec<bool>> {
        self.get("/me/library/contains", &[("uris", uris.join(","))])
            .await
    }

    // ---- catalog -----------------------------------------------------------

    pub async fn search(&self, query: &str, types: &[&str]) -> Result<SearchResults> {
        self.get(
            "/search",
            &[
                ("q", query.to_string()),
                ("type", types.join(",")),
                ("limit", self.search_limit.to_string()),
            ],
        )
        .await
    }

    pub async fn artist(&self, id: &str) -> Result<Artist> {
        self.get(&format!("/artists/{id}"), &[]).await
    }

    pub async fn artist_top_tracks(&self, id: &str) -> Result<Vec<Track>> {
        self.get::<TopTracks>(&format!("/artists/{id}/top-tracks"), &[])
            .await
            .map(|top| top.tracks)
    }

    pub async fn artist_albums(
        &self,
        id: &str,
        include_groups: &str,
        offset: u32,
        limit: u32,
    ) -> Result<Page<Album>> {
        let limit = limit.min(self.artist_albums_limit);
        self.get(
            &format!("/artists/{id}/albums"),
            &[
                ("include_groups", include_groups.to_string()),
                ("limit", limit.to_string()),
                ("offset", offset.to_string()),
            ],
        )
        .await
    }

    pub async fn related_artists(&self, id: &str) -> Result<Vec<Artist>> {
        let related: RelatedArtists = self
            .get(&format!("/artists/{id}/related-artists"), &[])
            .await?;
        Ok(related.artists)
    }

    pub async fn album(&self, id: &str) -> Result<Album> {
        self.get(&format!("/albums/{id}"), &[]).await
    }

    pub async fn album_tracks(&self, id: &str, offset: u32, limit: u32) -> Result<Page<Track>> {
        self.get::<PositionedPage<Track>>(
            &format!("/albums/{id}/tracks"),
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
        .map(Into::into)
    }

    pub async fn show(&self, id: &str) -> Result<Show> {
        self.get(&format!("/shows/{id}"), &[]).await
    }

    pub async fn show_episodes(&self, id: &str, offset: u32, limit: u32) -> Result<Page<Episode>> {
        self.get(
            &format!("/shows/{id}/episodes"),
            &[("limit", limit.to_string()), ("offset", offset.to_string())],
        )
        .await
    }

    pub async fn track(&self, id: &str) -> Result<Track> {
        self.get(&format!("/tracks/{id}"), &[]).await
    }

    pub async fn episode(&self, id: &str) -> Result<Episode> {
        self.get(&format!("/episodes/{id}"), &[]).await
    }

    pub async fn recommendations(
        &self,
        seed_tracks: &[String],
        seed_artists: &[String],
        limit: u32,
    ) -> Result<Vec<Track>> {
        let mut query = vec![("limit", limit.to_string())];
        if !seed_tracks.is_empty() {
            query.push(("seed_tracks", seed_tracks.join(",")));
        }
        if !seed_artists.is_empty() {
            query.push(("seed_artists", seed_artists.join(",")));
        }
        let recommendations: Recommendations = self.get("/recommendations", &query).await?;
        Ok(recommendations.tracks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_only_client_rejects_public_transport_without_a_session() {
        let mut client = ApiClient::new(
            reqwest::Client::new(),
            Arc::new(NetActivity::default()),
            20,
            50,
            ApiSource::Shared,
        );
        client.native_required = true;
        assert!(matches!(client.me().await, Err(ApiError::NotSignedIn)));
        assert!(matches!(
            client.play(None, None).await,
            Err(ApiError::NotSignedIn)
        ));
    }

    fn local_client(address: std::net::SocketAddr) -> Arc<ApiClient> {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut client = ApiClient::new(
            http.clone(),
            Arc::new(NetActivity::default()),
            20,
            50,
            ApiSource::Shared,
        );
        client.base_url = Some(format!("http://{address}"));
        client.set_token_provider(Some(TokenProvider::Web(WebTokens::new(
            http,
            crate::auth::StoredToken {
                access_token: "test-only".into(),
                expires_at: u64::MAX,
                ..Default::default()
            },
            crate::credentials::Store::in_memory(crate::paths::AppDirs {
                config: std::env::temp_dir().join("unused-rate-limit-token/config"),
                state: std::env::temp_dir().join("unused-rate-limit-token/state"),
                cache: std::env::temp_dir().join("unused-rate-limit-token/cache"),
            })
            .lease(crate::credentials::Slot::Shared),
            ApiSource::Shared,
            Arc::new(|_| {}),
        ))));
        Arc::new(client)
    }

    async fn read_test_request(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
            assert!(request.len() < 8192);
        }
    }

    async fn reply_test_user(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncWriteExt;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"id\":\"alice\"}").await.unwrap();
    }

    #[test]
    fn rate_limit_wait_keeps_server_deadlines_and_backs_off_without_them() {
        let mut headers = reqwest::header::HeaderMap::new();
        for (attempt, seconds) in [(1, 1), (2, 2), (3, 4), (6, 32), (u32::MAX, 32)] {
            assert_eq!(
                rate_limit_wait(&headers, attempt),
                Duration::from_secs(seconds)
            );
        }
        headers.insert(reqwest::header::RETRY_AFTER, "invalid".parse().unwrap());
        assert_eq!(rate_limit_wait(&headers, 3), Duration::from_secs(4));
        for seconds in [0, 1, 120, 3600] {
            headers.insert(
                reqwest::header::RETRY_AFTER,
                seconds.to_string().parse().unwrap(),
            );
            assert_eq!(rate_limit_wait(&headers, 3), Duration::from_secs(seconds));
        }
    }

    #[tokio::test]
    async fn ordinary_reads_publish_full_cooldown_before_reading_the_body() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = local_client(listener.local_addr().unwrap());
        let request = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.me().await }
        });
        let (mut socket, _) = listener.accept().await.unwrap();
        read_test_request(&mut socket).await;
        // Leave the body outstanding to verify the deadline is published as
        // soon as the headers arrive, rather than after a slow body download.
        socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: 1\r\nConnection: close\r\n\r\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !client.recovering.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(*client.cooldown_until.lock().await >= Instant::now() + Duration::from_secs(119));
        socket.write_all(b" ").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(client.limiter.available_permits(), MAX_IN_FLIGHT);
        assert_eq!(client.activity.in_flight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn requests_waiting_for_a_permit_observe_a_new_cooldown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = local_client(listener.local_addr().unwrap());
        let permits = client
            .limiter
            .acquire_many(MAX_IN_FLIGHT as u32)
            .await
            .unwrap();
        let request = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.me().await }
        });
        // Poll the request into its semaphore wait before installing a 429.
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.activity.in_flight.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        client.extend_cooldown(Duration::from_secs(1)).await;
        drop(permits);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        read_test_request(&mut socket).await;
        reply_test_user(&mut socket).await;
        assert_eq!(request.await.unwrap().unwrap().id, "alice");
    }

    #[tokio::test]
    async fn cancelled_recovery_probe_releases_the_next_waiting_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = local_client(listener.local_addr().unwrap());
        client.extend_cooldown(Duration::ZERO).await;
        let first = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.me().await }
        });
        let (mut socket, _) = listener.accept().await.unwrap();
        read_test_request(&mut socket).await;
        let second = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.me().await }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        read_test_request(&mut socket).await;
        reply_test_user(&mut socket).await;
        assert_eq!(second.await.unwrap().unwrap().id, "alice");
        assert_eq!(client.limiter.available_permits(), MAX_IN_FLIGHT);
        assert!(!client.recovering.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cooldown_recovery_sends_one_probe_before_releasing_waiters() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = local_client(listener.local_addr().unwrap());
        client.extend_cooldown(Duration::ZERO).await;
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..MAX_IN_FLIGHT {
            let client = Arc::clone(&client);
            requests.spawn(async move { client.me().await });
        }
        let (mut socket, _) = listener.accept().await.unwrap();
        read_test_request(&mut socket).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        reply_test_user(&mut socket).await;
        for _ in 1..MAX_IN_FLIGHT {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            read_test_request(&mut socket).await;
            reply_test_user(&mut socket).await;
        }
        while let Some(result) = requests.join_next().await {
            assert_eq!(result.unwrap().unwrap().id, "alice");
        }
        assert!(!client.recovering.load(Ordering::SeqCst));
        assert_eq!(client.limiter.available_permits(), MAX_IN_FLIGHT);
    }

    #[tokio::test]
    async fn verification_sends_one_request_per_rate_limit_cooldown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                    assert!(request.len() < 8192);
                }
                if index == 0 {
                    socket
                        .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                } else {
                    let body = br#"{"id":"alice"}"#;
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    socket.write_all(body).await.unwrap();
                }
            }
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut client = ApiClient::new(
            http.clone(),
            Arc::new(NetActivity::default()),
            20,
            50,
            ApiSource::Shared,
        );
        client.base_url = Some(format!("http://{address}"));
        client.set_token_provider(Some(TokenProvider::Web(WebTokens::new(
            http,
            crate::auth::StoredToken {
                access_token: "test-only".into(),
                expires_at: u64::MAX,
                ..Default::default()
            },
            crate::credentials::Store::in_memory(crate::paths::AppDirs {
                config: std::env::temp_dir().join("unused-verification-token/config"),
                state: std::env::temp_dir().join("unused-verification-token/state"),
                cache: std::env::temp_dir().join("unused-verification-token/cache"),
            })
            .lease(crate::credentials::Slot::Shared),
            ApiSource::Shared,
            Arc::new(|_| {}),
        ))));
        let started = Instant::now();
        assert!(matches!(
            client.me_for_verification().await,
            Err(ApiError::RateLimited)
        ));
        assert_eq!(client.me_for_verification().await.unwrap().id, "alice");
        assert!(started.elapsed() >= Duration::from_secs(1));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn revoked_provider_cannot_return_or_persist_its_token() {
        let root =
            std::env::temp_dir().join(format!("spotifast-revoked-provider-{}", std::process::id()));
        let store = crate::credentials::Store::in_memory(crate::paths::AppDirs {
            config: root.join("config"),
            state: root.join("state"),
            cache: root.join("cache"),
        });
        let slot = crate::credentials::Slot::Shared;
        let tokens = WebTokens::new(
            reqwest::Client::new(),
            crate::auth::StoredToken {
                client_id: crate::auth::DEFAULT_WEB_CLIENT_ID.into(),
                access_token: "dummy-access".into(),
                refresh_token: "dummy-refresh".into(),
                expires_at: u64::MAX,
                scope: String::new(),
                account_id: None,
            },
            store.lease(slot),
            ApiSource::Shared,
            std::sync::Arc::new(|_| {}),
        );
        // Verification can use a token in memory without persisting it yet.
        assert_eq!(tokens.access_token(false).await.unwrap(), "dummy-access");
        assert!(store.lease(slot).load().await.unwrap().grant.is_none());
        tokens.remember_verified_account("alice").await.unwrap();
        assert!(matches!(
            store.lease(slot).load().await.unwrap().grant,
            Some(crate::credentials::Grant::Web(token)) if token.account_id.as_deref() == Some("alice")
        ));
        store.revoke_spotify().unwrap();
        store.lease(slot).delete().await.unwrap();
        assert!(matches!(
            tokens.access_token(false).await,
            Err(ApiError::SignInExpired { .. })
        ));
        assert_eq!(
            tokens.remember().await,
            Err(crate::credentials::Error::Stale)
        );
        assert!(store.lease(slot).load().await.unwrap().grant.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn queue_batch_preserves_order_and_duplicates_and_stops_on_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (fail, rate_limit) in [(false, false), (true, false), (false, true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let first_request = Arc::new(tokio::sync::Notify::new());
            let notify = Arc::clone(&first_request);
            let server = tokio::spawn(async move {
                let mut paths = Vec::new();
                let mut cooldown_started: Option<Instant> = None;
                for index in 0..if fail {
                    2
                } else if rate_limit {
                    8
                } else {
                    4
                } {
                    let (mut socket, _) =
                        tokio::time::timeout(Duration::from_secs(5), listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                    if index == 2 && rate_limit {
                        assert!(cooldown_started.unwrap().elapsed() >= Duration::from_secs(1));
                    }
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                        assert!(request.len() < 8192);
                    }
                    paths.push(
                        String::from_utf8(request)
                            .unwrap()
                            .lines()
                            .next()
                            .unwrap()
                            .to_string(),
                    );
                    if index == 0 {
                        notify.notify_one();
                    }
                    assert!(
                        tokio::time::timeout(Duration::from_millis(10), listener.accept())
                            .await
                            .is_err(),
                        "the next append must wait for this response"
                    );
                    let limited = rate_limit && (1..=4).contains(&index);
                    let status = if limited {
                        "429 Too Many Requests"
                    } else if fail && index == 1 {
                        "403 Forbidden"
                    } else {
                        "204 No Content"
                    };
                    let retry_after = if limited && index == 1 { 1 } else { 0 };
                    cooldown_started = Some(Instant::now());
                    socket.write_all(format!("HTTP/1.1 {status}\r\nRetry-After: {retry_after}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                }
                paths
            });
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut client = ApiClient::new(
                http.clone(),
                Arc::new(NetActivity::default()),
                20,
                50,
                ApiSource::Shared,
            );
            client.base_url = Some(format!("http://{address}"));
            client.set_token_provider(Some(TokenProvider::Web(WebTokens::new(
                http,
                crate::auth::StoredToken {
                    access_token: "test-only".into(),
                    expires_at: u64::MAX,
                    ..Default::default()
                },
                crate::credentials::Store::in_memory(crate::paths::AppDirs {
                    config: std::env::temp_dir().join("unused-queue-token/config"),
                    state: std::env::temp_dir().join("unused-queue-token/state"),
                    cache: std::env::temp_dir().join("unused-queue-token/cache"),
                })
                .lease(crate::credentials::Slot::Shared),
                ApiSource::Shared,
                Arc::new(|_| {}),
            ))));
            let mut uris = vec![
                "spotify:track:a".into(),
                "spotify:track:b".into(),
                "spotify:track:a".into(),
            ];
            let (added, result) = if fail {
                client.add_many_to_queue(&uris, Some("phone")).await
            } else {
                let (album, later_song) =
                    tokio::join!(client.add_many_to_queue(&uris, Some("phone")), async {
                        first_request.notified().await;
                        client
                            .add_to_queue("spotify:track:later", Some("phone"))
                            .await
                    });
                later_song.unwrap();
                uris.push("spotify:track:later".into());
                album
            };
            assert_eq!(result.is_err(), fail);
            assert_eq!(added, if fail { 1 } else { 3 });
            if fail {
                assert_eq!(result.unwrap_err().status(), Some(403));
            }
            let paths = server.await.unwrap();
            if rate_limit {
                // Only the rejected song is retried, even beyond the normal
                // request retry budget. The later single still follows the album.
                uris.splice(1..1, std::iter::repeat_n("spotify:track:b".into(), 4));
            }
            assert_eq!(paths.len(), if fail { 2 } else { uris.len() });
            for (path, expected) in paths.iter().zip(uris) {
                assert!(path.starts_with("POST /me/player/queue?"));
                let url = reqwest::Url::parse(&format!(
                    "http://test{}",
                    path.split_whitespace().nth(1).unwrap()
                ))
                .unwrap();
                let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(query["uri"], expected);
                assert_eq!(query["device_id"], "phone");
            }
        }
    }

    #[tokio::test]
    async fn cover_upload_sends_raw_base64_jpeg_and_reports_spotify_errors() {
        use std::io::{Read, Write};
        for status in [202, 403, 413] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut received = Vec::new();
                let mut buffer = [0; 1024];
                loop {
                    let count = socket.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    received.extend_from_slice(&buffer[..count]);
                    if let Some(end) = received.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&received[..end]).to_lowercase();
                        let length: usize = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .unwrap()
                            .parse()
                            .unwrap();
                        if received.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                write!(
                    socket,
                    "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                received
            });
            let http = reqwest::Client::new();
            let mut client = ApiClient::new(
                http.clone(),
                Arc::new(NetActivity::default()),
                20,
                50,
                ApiSource::Shared,
            );
            client.base_url = Some(format!("http://{address}"));
            client.set_token_provider(Some(TokenProvider::Web(WebTokens::new(
                http,
                crate::auth::StoredToken {
                    access_token: "test-only".into(),
                    expires_at: u64::MAX,
                    ..Default::default()
                },
                crate::credentials::Store::in_memory(crate::paths::AppDirs {
                    config: std::env::temp_dir().join("unused-cover-token/config"),
                    state: std::env::temp_dir().join("unused-cover-token/state"),
                    cache: std::env::temp_dir().join("unused-cover-token/cache"),
                })
                .lease(crate::credentials::Slot::Shared),
                ApiSource::Shared,
                Arc::new(|_| {}),
            ))));
            let result = client
                .upload_playlist_cover("test-playlist", "/9j/test")
                .await;
            if status == 202 {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.unwrap_err().status(), Some(status));
            }
            let received = String::from_utf8(server.join().unwrap()).unwrap();
            assert!(received.starts_with("PUT /playlists/test-playlist/images HTTP/1.1"));
            assert!(received.to_lowercase().contains("content-type: image/jpeg"));
            assert_eq!(received.split("\r\n\r\n").nth(1), Some("/9j/test"));
        }
    }

    #[tokio::test]
    async fn oversized_cover_is_rejected_before_authentication_or_network() {
        let client = ApiClient::new(
            reqwest::Client::new(),
            Arc::new(NetActivity::default()),
            20,
            50,
            ApiSource::Shared,
        );
        let result = client
            .upload_playlist_cover("test", &"x".repeat(crate::playlist_cover::MAX_PAYLOAD + 1))
            .await;
        assert_eq!(result.unwrap_err().status(), Some(413));
    }

    #[test]
    fn play_request_body_shapes() {
        let context = PlayRequest::context("spotify:album:x").starting_at_uri("spotify:track:y");
        assert_eq!(
            context.body(),
            json!({ "context_uri": "spotify:album:x", "offset": { "uri": "spotify:track:y" } })
        );
        let tracks = PlayRequest::tracks(vec!["spotify:track:a".into()]).starting_at_index(0);
        assert_eq!(
            tracks.body(),
            json!({ "uris": ["spotify:track:a"], "offset": { "position": 0 } })
        );
        // A lone track or episode as a context is sent as the only uri.
        let mut song = PlayRequest::context("spotify:track:t").starting_at_uri("spotify:track:t");
        song.position_ms = 5_000;
        assert_eq!(
            song.body(),
            json!({ "uris": ["spotify:track:t"], "position_ms": 5_000 })
        );
        assert_eq!(
            PlayRequest::context("spotify:episode:e").body(),
            json!({ "uris": ["spotify:episode:e"] })
        );
        // A resume whose song moved past the one-song context plays that song.
        let mut resumed =
            PlayRequest::context("spotify:track:a").starting_at_uri("spotify:track:b");
        resumed.position_ms = 42_000;
        assert_eq!(
            resumed.body(),
            json!({ "uris": ["spotify:track:b"], "position_ms": 42_000 })
        );
    }

    #[test]
    fn quota_exhaustion_is_distinct_from_an_ordinary_rate_limit() {
        assert!(is_quota_exhausted(
            r#"{"error":{"status":429,"reason":"QUOTA_EXCEEDED"}}"#
        ));
        assert!(!is_quota_exhausted(
            r#"{"error":{"status":429,"message":"Too many requests"}}"#
        ));
    }

    #[tokio::test]
    async fn cooldown_state_is_owned_by_one_session() {
        let activity = Arc::new(NetActivity::default());
        let shared = ApiClient::new(
            reqwest::Client::new(),
            activity.clone(),
            20,
            50,
            ApiSource::Shared,
        );
        let personal = ApiClient::new(
            reqwest::Client::new(),
            activity,
            10,
            10,
            ApiSource::Personal,
        );
        shared.extend_cooldown(Duration::from_secs(10)).await;
        assert!(*shared.cooldown_until.lock().await > Instant::now());
        assert!(*personal.cooldown_until.lock().await <= Instant::now());
    }
}
