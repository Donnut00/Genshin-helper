//! `(lang_tag, pin_id)` `PinGuideFetcher` & `HoYoLABLabelCatalog` (`src/pin_guide.py`).

use crate::community_guide::{
    CommentPage, CommunitySource, build_suggestions, looks_like_screenshot, text_for_hud_lang,
};
use crate::hd_assets::run_blocking_http;
use gh_core::guide_xref::GuideSource;
use gh_core::{CoreError, CoreResult, atomic_io};
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue, USER_AGENT};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

pub const API_BASE: &str = "https://sg-public-api.hoyolab.com/common/map_user/ys_obc";
pub const MAX_CACHE: usize = 64;
pub const MAX_CACHE_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_POINT_INFO_JSON_BYTES: usize = 512 * 1024;
pub const MAX_COMMENT_LIST_JSON_BYTES: usize = 512 * 1024;
pub const MAX_LABEL_TREE_JSON_BYTES: usize = 2 * 1024 * 1024;
pub const IMAGE_RESIZE_QS: &str = "x-oss-process=image/resize,w_960";
pub const LABEL_RETRY_BACKOFF_SECS: f64 = 60.0;
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) GenshinHelper";

/// The app is English-only: every requested language resolves to `"en"`.
pub fn short_lang(_lang: Option<&str>) -> &'static str {
    "en"
}

pub fn hoyolab_lang_tag(_lang: Option<&str>) -> &'static str {
    "en-us"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinGuide {
    pub pin_id: String,
    pub description: String,
    pub image_url: String,
    pub image_bytes: Option<Vec<u8>>,
    pub ok: bool,
    pub lang: String,
    /// `(index, total)`, 1-based, when this guide is one of several community suggestions
    /// the player can step through (`next_community_suggestion`).
    pub suggestion: Option<(usize, usize)>,
}

fn inline_guide_text(pin_id: &str, description: &str, lang: &str) -> String {
    let description = clean_guide_text(description);
    if pin_id.starts_with(GuideSource::Kongying.prefix()) {
        // The UI is English-only, but Kongying pin content follows the provider's language.
        description
    } else {
        text_for_hud_lang(&description, lang)
    }
}

/// Strips HoYoLAB rich-text markup down to plain multi-line text.
pub fn clean_guide_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }

    // 1. Convert <br>, <br/>, <br /> and </p> into newlines, strip all other tags.
    let mut stripped = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(lt) = rest.find('<') {
        stripped.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        if let Some(gt) = after_lt.find('>') {
            let tag_inner = &after_lt[..gt];
            if is_break_tag(tag_inner) {
                stripped.push('\n');
            }
            rest = &after_lt[gt + 1..];
        } else {
            stripped.push('<');
            stripped.push_str(after_lt);
            rest = "";
            break;
        }
    }
    stripped.push_str(rest);

    // 2. Unescape HTML entities.
    let unescaped = unescape_html(&stripped);

    // 3. Normalize line whitespace and drop blank lines.
    let normalized = unescaped.replace('\r', "");
    let lines: Vec<String> = normalized
        .split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    lines.join("\n").trim().to_owned()
}

fn is_break_tag(tag_inner: &str) -> bool {
    let trimmed = tag_inner.trim();
    if let Some(after_slash) = trimmed.strip_prefix('/') {
        return after_slash.trim().eq_ignore_ascii_case("p");
    }
    let without_trailing_slash = trimmed.strip_suffix('/').unwrap_or(trimmed).trim();
    without_trailing_slash.eq_ignore_ascii_case("br")
}

fn unescape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            // Limit entity length so stray '&' doesn't swallow whole paragraphs.
            if semi > 0 && semi <= 12 {
                let entity = &after_amp[..semi];
                if let Some(decoded) = decode_html_entity(entity) {
                    out.push(decoded);
                    rest = &after_amp[semi + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_html_entity(entity: &str) -> Option<char> {
    if let Some(num) = entity.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code);
    }

    match entity {
        "nbsp" => Some('\u{00A0}'),
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "lsquo" => Some('\u{2018}'),
        "rsquo" => Some('\u{2019}'),
        "ldquo" => Some('\u{201C}'),
        "rdquo" => Some('\u{201D}'),
        "ndash" => Some('\u{2013}'),
        "mdash" => Some('\u{2014}'),
        "hellip" => Some('\u{2026}'),
        "bull" => Some('\u{2022}'),
        "times" => Some('\u{00D7}'),
        "deg" => Some('\u{00B0}'),
        "copy" => Some('\u{00A9}'),
        "reg" => Some('\u{00AE}'),
        "trade" => Some('\u{2122}'),
        _ => None,
    }
}

fn url_path_is_gif(url: &str) -> bool {
    let before_query_frag = url.split(['?', '#']).next().unwrap_or(url);
    let path = if let Some(scheme_pos) = before_query_frag.find("://") {
        let after_scheme = &before_query_frag[scheme_pos + 3..];
        match after_scheme.find('/') {
            Some(slash_pos) => &after_scheme[slash_pos..],
            None => "",
        }
    } else {
        before_query_frag
    };
    path.trim().to_ascii_lowercase().ends_with(".gif")
}

const ALLOWED_IMAGE_DOMAINS: &[&str] = &["hoyoverse.com", "hoyolab.com", "mihoyo.com"];

/// Additional HTTPS image hosts verified for third-party map providers (Kongying, AppSample,
/// MapGenie, GameDot) used strictly for extension-supplied inline guide images (SSRF-safe).
const ALLOWED_PROVIDER_IMAGE_DOMAINS: &[&str] = &[
    "hoyoverse.com",
    "hoyolab.com",
    "mihoyo.com",
    "assets.yuanshen.site",
    "tiles.yuanshen.site",
    "oss.yuanshen.site",
    "game-cdn.appsample.com",
    "media.mapgenie.io",
    "assets.gamedot.org",
];

fn host_matches_allowlist(host: &str, allowlist: &[&str]) -> bool {
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return false;
    }
    allowlist.iter().any(|d| {
        host == *d
            || host
                .strip_suffix(d)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn is_allowed_hoyolab_host(host: &str) -> bool {
    host_matches_allowlist(host, ALLOWED_IMAGE_DOMAINS)
}

fn extract_verified_https_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains(':')
        || authority.contains('\\')
    {
        return None;
    }
    Some(authority.to_ascii_lowercase())
}

/// Returns `true` iff `url` is a valid HTTPS URL pointing to an official HoYoLAB /
/// HoYoverse / miHoYo image host (SSRF-safe).
pub fn is_allowed_image_url(url: &str) -> bool {
    extract_verified_https_host(url).is_some_and(|h| is_allowed_hoyolab_host(&h))
}

/// Returns `true` iff `url` is a valid HTTPS URL pointing to an allowlisted official or
/// verified third-party map provider image CDN (SSRF-safe).
pub fn is_allowed_provider_image_url(url: &str) -> bool {
    extract_verified_https_host(url)
        .is_some_and(|h| host_matches_allowlist(&h, ALLOWED_PROVIDER_IMAGE_DOMAINS))
}

fn http_loopback_authority(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let rest = trimmed.strip_prefix("http://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return None;
    }
    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port_opt = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        (host, port_opt)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if let Some(port) = port_opt
        && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let is_loopback =
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    is_loopback.then_some(authority)
}

fn is_allowed_image_url_for_base(url: &str, api_base: &str) -> bool {
    if is_allowed_image_url(url) {
        return true;
    }
    let Some(base_auth) = http_loopback_authority(api_base) else {
        return false;
    };
    let Some(img_auth) = http_loopback_authority(url) else {
        return false;
    };
    img_auth.eq_ignore_ascii_case(base_auth)
}

pub fn resized_image_url(url: &str) -> String {
    if url.is_empty() || url.contains("x-oss-process") {
        return url.to_owned();
    }
    let Some(scheme_pos) = url.find("://") else {
        return url.to_owned();
    };
    let after_scheme = &url[scheme_pos + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let netloc = &after_scheme[..authority_end];
    let host = netloc
        .split(':')
        .next()
        .unwrap_or(netloc)
        .to_ascii_lowercase();
    if !is_allowed_hoyolab_host(&host) {
        return url.to_owned();
    }
    let has_query = after_scheme
        .split('#')
        .next()
        .is_some_and(|before_frag| before_frag.contains('?'));
    let sep = if has_query { '&' } else { '?' };
    format!("{url}{sep}{IMAGE_RESIZE_QS}")
}

pub type JsonFetchHook = Arc<dyn Fn(&str) -> Result<Value, String> + Send + Sync>;
pub type BytesFetchHook = Arc<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync>;
pub type GuideCallback = Box<dyn FnOnce(PinGuide) + Send>;

/// Extensible guide provider abstraction implemented by [`PinGuideFetcher`]
/// so future verified guide backends can plug in without modifying callers.
pub trait GuideProvider: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn is_fetchable(&self, pin_id: &str) -> bool;
    fn get_cached(&self, pin_id: &str, lang: Option<&str>) -> Option<PinGuide>;
    fn is_loading(&self, pin_id: &str, lang: Option<&str>) -> bool;
    fn fetch_guide(&self, pin_id: &str, map_id: i32, lang: Option<&str>) -> PinGuide;
    fn request_guide(
        &self,
        pin_id: &str,
        map_id: i32,
        on_done: GuideCallback,
        lang: Option<&str>,
    ) -> bool;
}

pub struct PinGuideConfig {
    pub lang_getter: Arc<dyn Fn() -> String + Send + Sync>,
    pub api_base: String,
    pub fetch_json: Option<JsonFetchHook>,
    pub fetch_bytes: Option<BytesFetchHook>,
    pub timeout: Duration,
    /// When `true` (used by offline replay), skips all network requests and worker spawns.
    pub offline: bool,
}

impl Default for PinGuideConfig {
    fn default() -> Self {
        Self {
            lang_getter: Arc::new(|| "en".to_owned()),
            api_base: API_BASE.to_owned(),
            fetch_json: None,
            fetch_bytes: None,
            timeout: Duration::from_secs(8),
            offline: false,
        }
    }
}

enum GuideJobKind {
    Hoyolab { map_id: i32 },
    Inline { description: String, image_url: String },
    Community {
        source: CommunitySource,
        official_text: String,
        official_image: String,
        step: Step,
        epoch: u64,
    },
}

/// How a community job moves the comment cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Show the current card again (or the first when none is shown).
    Reload,
    Next,
    Prev,
}

type PendingJob = (String, String, GuideJobKind, GuideCallback);

/// Most pins whose community source is remembered; the map is cleared past this and refilled by
/// the next `/nearby_pins` push.
const MAX_COMMUNITY_SOURCES: usize = 20_000;
/// The cached first page is independent of which comment (if any) is selected.
#[derive(Debug, Clone)]
struct CommunityThread {
    page: CommentPage,
    index: Option<usize>,
}

fn step_comment(current: Option<usize>, len: usize, reset: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        Some(i) if !reset && i < len => Some((i + 1) % len),
        _ => Some(0),
    }
}

/// Mirror of `step_comment`: the previous index, wrapping to the last. No card shown (`None`),
/// `reset` or a stale cursor all land on the last comment.
fn step_comment_back(current: Option<usize>, len: usize, reset: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        Some(i) if !reset && 0 < i && i <= len => Some(i - 1),
        _ => Some(len - 1),
    }
}

/// What `next_community_suggestion` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextSuggestion {
    /// The next suggestion is loading; `on_done` gets it.
    Queued,
    /// The pin has one guide only.
    Single,
    /// The pin has no community guide (HoYoLAB / Kongying pins, or nothing loaded).
    Unavailable,
}

#[derive(Default)]
struct PinGuideState {
    cache: VecDeque<((String, String), PinGuide)>,
    cache_image_bytes: usize,
    pending: Option<PendingJob>,
    inflight: Option<(String, String)>,
    thread_alive: bool,
    stopped: bool,
    community_sources: HashMap<String, CommunitySource>,
    community_threads: HashMap<(String, String), CommunityThread>,
    community_epoch: u64,
    inflight_community_epoch: Option<u64>,
}

#[inline]
fn guide_image_bytes(guide: &PinGuide) -> usize {
    guide.image_bytes.as_ref().map_or(0, Vec::len)
}

struct PinGuideInner {
    lang_getter: Arc<dyn Fn() -> String + Send + Sync>,
    api_base: String,
    fetch_json: Option<JsonFetchHook>,
    fetch_bytes: Option<BytesFetchHook>,
    timeout: Duration,
    offline: bool,
    state: Mutex<PinGuideState>,
    cv: Condvar,
}

#[derive(Clone)]
pub struct PinGuideFetcher {
    inner: Arc<PinGuideInner>,
}

impl std::fmt::Debug for PinGuideFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinGuideFetcher")
            .field("api_base", &self.inner.api_base)
            .field("timeout", &self.inner.timeout)
            .finish()
    }
}

impl Default for PinGuideFetcher {
    fn default() -> Self {
        Self::with_config(PinGuideConfig::default())
    }
}

impl PinGuideFetcher {
    pub fn new(lang_getter: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        Self::with_config(PinGuideConfig {
            lang_getter,
            ..Default::default()
        })
    }

    /// Creates an offline-only `PinGuideFetcher` (for deterministic replay) that never spawns
    /// background fetch workers or issues any HTTP requests.
    pub fn new_offline(lang_getter: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        Self::with_config(PinGuideConfig {
            lang_getter,
            offline: true,
            ..Default::default()
        })
    }

    pub fn is_offline(&self) -> bool {
        self.inner.offline
    }

    pub fn with_config(cfg: PinGuideConfig) -> Self {
        let trimmed = cfg.api_base.trim().trim_end_matches('/').to_owned();
        Self {
            inner: Arc::new(PinGuideInner {
                lang_getter: cfg.lang_getter,
                api_base: if trimmed.is_empty() {
                    API_BASE.to_owned()
                } else {
                    trimmed
                },
                fetch_json: cfg.fetch_json,
                fetch_bytes: cfg.fetch_bytes,
                timeout: cfg.timeout.max(Duration::from_millis(50)),
                offline: cfg.offline,
                state: Mutex::new(PinGuideState::default()),
                cv: Condvar::new(),
            }),
        }
    }

    pub fn is_fetchable_id(pin_id: &str) -> bool {
        let trimmed = pin_id.trim();
        !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit())
    }

    fn active_lang_tag(&self, lang: Option<&str>) -> &'static str {
        match lang {
            Some(l) => hoyolab_lang_tag(Some(l)),
            None => {
                let current = (self.inner.lang_getter)();
                hoyolab_lang_tag(Some(&current))
            }
        }
    }

    pub fn get_cached(&self, pin_id: &str, lang: Option<&str>) -> Option<PinGuide> {
        let key = (self.active_lang_tag(lang).to_owned(), pin_id.to_owned());
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let pos = st.cache.iter().position(|(k, _)| k == &key)?;
        let entry = st.cache.remove(pos)?;
        let out = entry.1.clone();
        st.cache.push_back(entry);
        Some(out)
    }

    pub fn is_loading(&self, pin_id: &str, lang: Option<&str>) -> bool {
        let key = (self.active_lang_tag(lang).to_owned(), pin_id.to_owned());
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.inflight.as_ref() == Some(&key)
            || st
                .pending
                .as_ref()
                .is_some_and(|(lt, pid, _, _)| lt == &key.0 && pid == &key.1)
    }

    pub fn request<F>(&self, pin_id: &str, map_id: i32, on_done: F, lang: Option<&str>) -> bool
    where
        F: FnOnce(PinGuide) + Send + 'static,
    {
        self.request_boxed(pin_id, map_id, Box::new(on_done), lang)
    }

    fn request_boxed(
        &self,
        pin_id: &str,
        map_id: i32,
        on_done: GuideCallback,
        lang: Option<&str>,
    ) -> bool {
        if self.inner.offline {
            return false;
        }
        let pid = pin_id.trim().to_owned();
        if !Self::is_fetchable_id(&pid) {
            return false;
        }
        let lang_tag = self.active_lang_tag(lang).to_owned();
        let cache_key = (lang_tag.clone(), pid.clone());

        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped {
            return false;
        }
        if st.cache.iter().any(|(k, _)| k == &cache_key) {
            return false;
        }
        if st.inflight.as_ref() == Some(&cache_key) {
            return false;
        }

        st.pending = Some((lang_tag, pid, GuideJobKind::Hoyolab { map_id }, on_done));
        if !st.thread_alive {
            st.thread_alive = true;
            let inner = Arc::clone(&self.inner);
            if std::thread::Builder::new()
                .name("GH_PinGuide".to_owned())
                .spawn(move || worker_loop(inner))
                .is_err()
            {
                st.thread_alive = false;
                st.pending = None;
                return false;
            }
        }
        self.inner.cv.notify_one();
        true
    }

    /// Registers a text-only inline guide supplied directly by a third-party map provider
    /// (e.g. Kongying / AppSample) into the LRU cache without hitting HoYoLAB HTTP APIs.
    pub fn register_inline_guide(
        &self,
        pin_id: &str,
        description: &str,
        image_url: &str,
        lang: Option<&str>,
    ) {
        let pid = pin_id.trim().to_owned();
        if pid.is_empty() {
            return;
        }
        let lang_tag = self.active_lang_tag(lang).to_owned();
        let clean_desc = inline_guide_text(&pid, description, &lang_tag);
        let safe_img = if is_allowed_provider_image_url(image_url) {
            image_url.trim().to_owned()
        } else {
            String::new()
        };
        if clean_desc.is_empty() && safe_img.is_empty() {
            return;
        }
        let cache_key = (lang_tag.clone(), pid.clone());
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.community_sources.contains_key(&pid) {
            // The community job owns this pin's guide (it already includes the official image).
            return;
        }
        if let Some((_, existing)) = st.cache.iter().find(|(k, _)| k == &cache_key)
            && existing.image_bytes.as_ref().is_some_and(|b| !b.is_empty())
        {
            return;
        }
        if safe_img.is_empty() {
            let guide = PinGuide {
                pin_id: pid,
                description: clean_desc,
                image_url: String::new(),
                image_bytes: None,
                ok: true,
                lang: lang_tag,
                suggestion: None,
            };
            insert_guide_into_cache(&mut st, cache_key, guide);
        }
    }

    /// Queues an SSRF-safe background image fetch for a third-party map provider pin whose
    /// description and allowlisted HTTPS `image_url` were supplied by the browser extension.
    pub fn request_inline_guide<F>(
        &self,
        pin_id: &str,
        description: &str,
        image_url: &str,
        on_done: F,
        lang: Option<&str>,
    ) -> bool
    where
        F: FnOnce(PinGuide) + Send + 'static,
    {
        if self.inner.offline {
            return false;
        }
        let pid = pin_id.trim().to_owned();
        if pid.is_empty() {
            return false;
        }
        let safe_img = if is_allowed_provider_image_url(image_url) {
            image_url.trim().to_owned()
        } else {
            String::new()
        };
        if safe_img.is_empty() {
            return false;
        }
        let lang_tag = self.active_lang_tag(lang).to_owned();
        let clean_desc = inline_guide_text(&pid, description, &lang_tag);
        let cache_key = (lang_tag.clone(), pid.clone());

        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped {
            return false;
        }
        if let Some((_, existing)) = st.cache.iter().find(|(k, _)| k == &cache_key)
            && existing.image_bytes.as_ref().is_some_and(|b| !b.is_empty())
        {
            return false;
        }
        if st.inflight.as_ref() == Some(&cache_key) {
            return false;
        }

        st.pending = Some((
            lang_tag,
            pid,
            GuideJobKind::Inline {
                description: clean_desc,
                image_url: safe_img,
            },
            Box::new(on_done),
        ));
        if !st.thread_alive {
            st.thread_alive = true;
            let inner = Arc::clone(&self.inner);
            if std::thread::Builder::new()
                .name("GH_PinGuide".to_owned())
                .spawn(move || worker_loop(inner))
                .is_err()
            {
                st.thread_alive = false;
                st.pending = None;
                return false;
            }
        }
        self.inner.cv.notify_one();
        true
    }

    /// Remembers where a third-party pin's community guide lives (AppSample comments thread).
    /// Called for every pin the extension reports with a community guide.
    pub fn register_community_source(&self, pin_id: &str, source: CommunitySource) {
        let pid = pin_id.trim();
        if pid.is_empty() || Self::is_fetchable_id(pid) {
            return;
        }
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.community_sources.len() >= MAX_COMMUNITY_SOURCES
            && !st.community_sources.contains_key(pid)
        {
            st.community_sources.clear();
        }
        st.community_sources.insert(pid.to_owned(), source);
    }

    pub fn has_community_source(&self, pin_id: &str) -> bool {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.community_sources.contains_key(pin_id.trim())
    }

    /// One-based position of the selected comment, not the official/summary fallback.
    pub fn community_position(&self, pin_id: &str, lang: Option<&str>) -> Option<(usize, usize)> {
        let key = (self.active_lang_tag(lang).to_owned(), pin_id.trim().to_owned());
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let thread = st.community_threads.get(&key)?;
        Some((thread.index? + 1, thread.page.comments.len()))
    }

    /// True only after a page loads with no usable comments (a fallback may still exist).
    pub fn community_comments_empty(&self, pin_id: &str, lang: Option<&str>) -> bool {
        let key = (
            self.active_lang_tag(lang).to_owned(),
            pin_id.trim().to_owned(),
        );
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.community_threads
            .get(&key)
            .is_some_and(|thread| thread.page.comments.is_empty())
    }

    /// Queues the current (or first) comment on a registered pin. The extension's official
    /// text/image is only a fallback. Returns `false` if already loaded/loading or unavailable.
    pub fn request_community_guide<F>(
        &self,
        pin_id: &str,
        official_text: &str,
        official_image: &str,
        on_done: F,
        lang: Option<&str>,
    ) -> bool
    where
        F: FnOnce(PinGuide) + Send + 'static,
    {
        if self.inner.offline {
            return false;
        }
        let pid = pin_id.trim().to_owned();
        let lang_tag = self.active_lang_tag(lang).to_owned();
        let cache_key = (lang_tag.clone(), pid.clone());
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(source) = st.community_sources.get(&pid).cloned() else {
            return false;
        };
        let epoch = st.community_epoch;
        if st.stopped
            || (st.community_threads.contains_key(&cache_key)
                && st.cache.iter().any(|(k, _)| k == &cache_key))
            || (st.inflight.as_ref() == Some(&cache_key)
                && st.inflight_community_epoch == Some(epoch))
            || st.pending.as_ref().is_some_and(|(lang, id, kind, _)| {
                lang == &lang_tag && id == &pid
                    && matches!(kind, GuideJobKind::Community { epoch: pending, .. } if *pending == epoch)
            })
        {
            return false;
        }
        let official_image = if is_allowed_provider_image_url(official_image) {
            official_image.trim().to_owned()
        } else {
            String::new()
        };
        let job = GuideJobKind::Community {
            source,
            official_text: official_text.to_owned(),
            official_image,
            step: Step::Reload,
            epoch,
        };
        self.enqueue_locked(st, (lang_tag, pid, job, Box::new(on_done)))
    }

    /// Moves a pin's guide to its next community suggestion (wrapping to the first).
    pub fn next_community_suggestion<F>(
        &self,
        pin_id: &str,
        on_done: F,
        lang: Option<&str>,
    ) -> NextSuggestion
    where
        F: FnOnce(PinGuide) + Send + 'static,
    {
        self.step_community_suggestion(pin_id, on_done, lang, Step::Next, "", "")
    }

    /// Moves a pin's guide to its previous community suggestion (wrapping to the last).
    pub fn prev_community_suggestion<F>(
        &self,
        pin_id: &str,
        official_text: &str,
        official_image: &str,
        on_done: F,
        lang: Option<&str>,
    ) -> NextSuggestion
    where
        F: FnOnce(PinGuide) + Send + 'static,
    {
        self.step_community_suggestion(
            pin_id,
            on_done,
            lang,
            Step::Prev,
            official_text,
            official_image,
        )
    }

    fn step_community_suggestion<F>(
        &self,
        pin_id: &str,
        on_done: F,
        lang: Option<&str>,
        step: Step,
        official_text: &str,
        official_image: &str,
    ) -> NextSuggestion
    where
        F: FnOnce(PinGuide) + Send + 'static,
    {
        if self.inner.offline {
            return NextSuggestion::Unavailable;
        }
        let pid = pin_id.trim().to_owned();
        let lang_tag = self.active_lang_tag(lang).to_owned();
        let key = (lang_tag.clone(), pid.clone());
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(source) = st.community_sources.get(&pid).cloned() else {
            return NextSuggestion::Unavailable;
        };
        // Prev may be the first action on a pin: the worker then loads the thread and
        // starts from the last comment. Next keeps the official Reload fallback.
        match st.community_threads.get(&key) {
            None if step == Step::Prev => {}
            None => return NextSuggestion::Unavailable,
            Some(thread) => match thread.page.comments.len() {
                0 => return NextSuggestion::Unavailable,
                1 if thread.index.is_some()
                    && (thread.page.comments[0].image_url.is_empty()
                        || st.cache.iter().any(|(k, guide)| {
                            k == &key && guide.image_url == thread.page.comments[0].image_url
                        })) =>
                {
                    return NextSuggestion::Single;
                }
                _ => {}
            },
        }
        if st.stopped {
            return NextSuggestion::Unavailable;
        }
        let job = GuideJobKind::Community {
            source,
            official_text: official_text.to_owned(),
            official_image: if is_allowed_provider_image_url(official_image) {
                official_image.trim().to_owned()
            } else {
                String::new()
            },
            step,
            epoch: st.community_epoch,
        };
        if self.enqueue_locked(st, (lang_tag, pid, job, Box::new(on_done))) {
            NextSuggestion::Queued
        } else {
            NextSuggestion::Unavailable
        }
    }

    fn enqueue_locked(
        &self,
        mut st: std::sync::MutexGuard<'_, PinGuideState>,
        job: PendingJob,
    ) -> bool {
        st.pending = Some(job);
        if !st.thread_alive {
            st.thread_alive = true;
            let inner = Arc::clone(&self.inner);
            if std::thread::Builder::new()
                .name("GH_PinGuide".to_owned())
                .spawn(move || worker_loop(inner))
                .is_err()
            {
                st.thread_alive = false;
                st.pending = None;
                return false;
            }
        }
        self.inner.cv.notify_one();
        true
    }

    /// Invalidates the selected card at a target/source-session boundary, retaining its page.
    pub fn reset_community_position(&self, pin_id: &str) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let pin_id = pin_id.trim();
        if !st.community_sources.contains_key(pin_id) {
            return;
        }
        st.community_epoch = st.community_epoch.wrapping_add(1);
        for ((_, id), thread) in &mut st.community_threads {
            if id == pin_id {
                thread.index = None;
            }
        }
        let mut removed_bytes = 0;
        st.cache.retain(|((_, id), guide)| {
            if id == pin_id && guide.suggestion.is_some() {
                removed_bytes += guide_image_bytes(guide);
                false
            } else {
                true
            }
        });
        st.cache_image_bytes -= removed_bytes;
    }

    /// Loads a provider image through the normal allowlist on a dedicated override worker.
    pub fn load_inline_override(
        &self,
        pin_id: &str,
        description: &str,
        image_url: &str,
    ) -> PinGuide {
        let lang = self.active_lang_tag(None);
        let description = inline_guide_text(pin_id, description, lang);
        if is_allowed_provider_image_url(image_url) {
            if let Some(mut cached) = self.get_cached(pin_id, None)
                && cached.image_url == image_url
                && cached.image_bytes.is_some()
            {
                cached.description = description;
                return cached;
            }
            if !self.is_offline() {
                return fetch_inline_image_inner(
                    &self.inner,
                    pin_id,
                    &description,
                    image_url,
                    lang,
                );
            }
        }
        PinGuide {
            pin_id: pin_id.to_owned(),
            description,
            image_url: String::new(),
            image_bytes: None,
            ok: true,
            lang: lang.to_owned(),
            suggestion: None,
        }
    }

    pub fn stop(&self) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stopped = true;
        st.pending = None;
        self.inner.cv.notify_all();
    }

    pub fn fetch_sync(&self, pin_id: &str, map_id: i32, lang: Option<&str>) -> PinGuide {
        let lang_tag = self.active_lang_tag(lang).to_owned();
        // Same rule as `request`: only bare HoYoLAB numeric ids reach the HoYoLAB API,
        // so namespaced third-party ids (`appsample:`, `kongying:`) never leak there.
        if self.inner.offline || !Self::is_fetchable_id(pin_id) {
            return PinGuide {
                pin_id: pin_id.to_owned(),
                description: String::new(),
                image_url: String::new(),
                image_bytes: None,
                ok: false,
                lang: lang_tag,
                suggestion: None,
            };
        }
        fetch_sync_inner(&self.inner, pin_id, map_id, &lang_tag)
    }
}

impl GuideProvider for PinGuideFetcher {
    fn provider_name(&self) -> &'static str {
        "hoyolab"
    }

    fn is_fetchable(&self, pin_id: &str) -> bool {
        Self::is_fetchable_id(pin_id)
    }

    fn get_cached(&self, pin_id: &str, lang: Option<&str>) -> Option<PinGuide> {
        PinGuideFetcher::get_cached(self, pin_id, lang)
    }

    fn is_loading(&self, pin_id: &str, lang: Option<&str>) -> bool {
        PinGuideFetcher::is_loading(self, pin_id, lang)
    }

    fn fetch_guide(&self, pin_id: &str, map_id: i32, lang: Option<&str>) -> PinGuide {
        PinGuideFetcher::fetch_sync(self, pin_id, map_id, lang)
    }

    fn request_guide(
        &self,
        pin_id: &str,
        map_id: i32,
        on_done: GuideCallback,
        lang: Option<&str>,
    ) -> bool {
        self.request_boxed(pin_id, map_id, on_done, lang)
    }
}

impl Drop for PinGuideFetcher {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.stop();
        }
    }
}

fn point_info_url(api_base: &str, map_id: i32, encoded_pid: &str, lang_tag: &str) -> String {
    format!(
        "{api_base}/v1/map/point/info?map_id={map_id}&point_id={encoded_pid}&app_sn=ys_obc&lang={lang_tag}"
    )
}

fn fetch_json_with_limit(
    inner: &PinGuideInner,
    url: &str,
    limit: usize,
) -> Result<Value, String> {
    match &inner.fetch_json {
        Some(hook) => hook(url),
        None => http_get_json(url, inner.timeout, limit),
    }
}

fn extract_url_from_item(item: &Value) -> Option<&str> {
    if let Some(s) = item.as_str() {
        return Some(s.trim());
    }
    let obj = item.as_object()?;
    for key in ["url", "src", "img"] {
        if let Some(trimmed) = obj.get(key).and_then(Value::as_str).map(str::trim)
            && !trimmed.is_empty()
        {
            return Some(trimmed);
        }
    }
    None
}

fn extract_first_allowed_image_from_array(arr: &[Value], api_base: &str) -> String {
    for item in arr {
        if let Some(candidate) = extract_url_from_item(item)
            && is_allowed_image_url_for_base(candidate, api_base)
        {
            return candidate.to_owned();
        }
    }
    String::new()
}

fn parse_point_info(env: &Value, api_base: &str) -> (String, String) {
    let info = env.get("data").and_then(|d| d.get("info"));
    let raw_content = info
        .and_then(|i| i.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let desc = clean_guide_text(raw_content);

    let mut img_url = info
        .and_then(|i| i.get("img"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| is_allowed_image_url_for_base(u, api_base))
        .unwrap_or_default()
        .to_owned();
    if img_url.is_empty()
        && let Some(arr) = info
            .and_then(|i| i.get("url_list"))
            .and_then(Value::as_array)
    {
        img_url = extract_first_allowed_image_from_array(arr, api_base);
    }

    (desc, img_url)
}

fn fetch_point_info(
    inner: &PinGuideInner,
    map_id: i32,
    encoded_pid: &str,
    lang_tag: &str,
) -> Option<(String, String)> {
    let url = point_info_url(&inner.api_base, map_id, encoded_pid, lang_tag);
    let env = fetch_json_with_limit(inner, &url, MAX_POINT_INFO_JSON_BYTES).ok()?;
    if !is_retcode_ok(&env) {
        return None;
    }
    Some(parse_point_info(&env, &inner.api_base))
}

fn fetch_sync_inner(
    inner: &PinGuideInner,
    pin_id: &str,
    map_id: i32,
    lang_tag: &str,
) -> PinGuide {
    let encoded_pid = url_encode_component(pin_id);
    let primary_url = point_info_url(&inner.api_base, map_id, &encoded_pid, lang_tag);

    let Ok(env) = fetch_json_with_limit(inner, &primary_url, MAX_POINT_INFO_JSON_BYTES) else {
        return PinGuide {
            pin_id: pin_id.to_owned(),
            description: String::new(),
            image_url: String::new(),
            image_bytes: None,
            ok: false,
            lang: lang_tag.to_owned(),
            suggestion: None,
        };
    };

    if !is_retcode_ok(&env) {
        return PinGuide {
            pin_id: pin_id.to_owned(),
            description: String::new(),
            image_url: String::new(),
            image_bytes: None,
            ok: false,
            lang: lang_tag.to_owned(),
            suggestion: None,
        };
    }

    let (desc, mut img_url) = parse_point_info(&env, &inner.api_base);
    let effective_lang = lang_tag;

    // Tier 2 (New regions such as Snezhnaya / Nod-Krai): when screenshot is still empty after
    // the en-us lookup, borrow ONLY the language-neutral allowlisted image_url from official
    // HoYoLAB zh-cn / ja-jp point/info (never inject CJK text into the HUD descriptions).
    if img_url.is_empty() {
        for fallback_lang in ["zh-cn", "ja-jp"] {
            if fallback_lang == lang_tag {
                continue;
            }
            if let Some((_, fb_img)) = fetch_point_info(inner, map_id, &encoded_pid, fallback_lang)
                && !fb_img.is_empty()
            {
                img_url = fb_img;
                break;
            }
        }
    }

    let mut image_bytes = None;
    if !img_url.is_empty() && is_allowed_image_url_for_base(&img_url, &inner.api_base) {
        let resized = resized_image_url(&img_url);
        let img_total_timeout = inner
            .timeout
            .saturating_mul(3)
            .min(Duration::from_secs(25))
            .max(inner.timeout);
        let resized_timeout = if url_path_is_gif(&img_url) {
            inner.timeout
        } else {
            img_total_timeout
        };
        let fetch_img = |target: &str, total_timeout: Duration| -> Result<Vec<u8>, String> {
            let bytes = match &inner.fetch_bytes {
                Some(hook) => hook(target)?,
                None => http_get_bytes_with_timeouts(
                    target,
                    inner.timeout,
                    total_timeout,
                    MAX_IMAGE_BYTES,
                )?,
            };
            if bytes.is_empty() {
                return Err("empty image response".to_owned());
            }
            Ok(bytes)
        };
        if let Ok(bytes) = fetch_img(&resized, resized_timeout) {
            image_bytes = Some(bytes);
        } else if resized != img_url
            && let Ok(bytes) = fetch_img(&img_url, img_total_timeout)
        {
            image_bytes = Some(bytes);
        }
    }

    PinGuide {
        pin_id: pin_id.to_owned(),
        description: desc,
        image_url: img_url,
        image_bytes,
        ok: true,
        lang: effective_lang.to_owned(),
        suggestion: None,
    }
}

fn insert_guide_into_cache(st: &mut PinGuideState, cache_key: (String, String), guide: PinGuide) {
    if let Some(pos) = st.cache.iter().position(|(k, _)| k == &cache_key)
        && let Some((_, old)) = st.cache.remove(pos)
    {
        st.cache_image_bytes = st
            .cache_image_bytes
            .saturating_sub(guide_image_bytes(&old));
    }
    st.cache_image_bytes = st
        .cache_image_bytes
        .saturating_add(guide_image_bytes(&guide));
    st.cache.push_back((cache_key, guide));
    while st.cache.len() > MAX_CACHE
        || (st.cache_image_bytes > MAX_CACHE_IMAGE_BYTES && st.cache.len() > 1)
    {
        if let Some((_, evicted)) = st.cache.pop_front() {
            st.cache_image_bytes = st
                .cache_image_bytes
                .saturating_sub(guide_image_bytes(&evicted));
        } else {
            break;
        }
    }
}

fn fetch_inline_image_inner(
    inner: &PinGuideInner,
    pin_id: &str,
    description: &str,
    image_url: &str,
    lang_tag: &str,
) -> PinGuide {
    let mut image_bytes = None;
    if is_allowed_provider_image_url(image_url) {
        let img_total_timeout = inner
            .timeout
            .saturating_mul(3)
            .min(Duration::from_secs(25))
            .max(inner.timeout);
        let bytes_res = match &inner.fetch_bytes {
            Some(hook) => hook(image_url),
            None => http_get_bytes_with_timeouts(
                image_url,
                inner.timeout,
                img_total_timeout,
                MAX_IMAGE_BYTES,
            ),
        };
        if let Ok(bytes) = bytes_res
            && !bytes.is_empty()
        {
            image_bytes = Some(bytes);
        }
    }
    PinGuide {
        pin_id: pin_id.to_owned(),
        description: description.to_owned(),
        image_url: image_url.to_owned(),
        image_bytes,
        ok: true,
        lang: lang_tag.to_owned(),
        suggestion: None,
    }
}

const IMAGE_RETRY_DELAY: Duration = Duration::from_millis(250);

fn download_provider_image(inner: &PinGuideInner, url: &str) -> Result<Vec<u8>, String> {
    if !is_allowed_provider_image_url(url) {
        return Err("image host not allowlisted".to_owned());
    }
    let img_total_timeout = inner
        .timeout
        .saturating_mul(3)
        .min(Duration::from_secs(25))
        .max(inner.timeout);
    let fetch = || {
        let bytes = match &inner.fetch_bytes {
            Some(hook) => hook(url),
            None => {
                http_get_bytes_with_timeouts(url, inner.timeout, img_total_timeout, MAX_IMAGE_BYTES)
            }
        }?;
        if bytes.is_empty() {
            return Err("empty image response".to_owned());
        }
        Ok(bytes)
    };
    // One retry for transient failures (including an empty body); a 4xx answer will not change.
    match fetch() {
        Err(e) if !e.starts_with("HTTP 4") => {
            std::thread::sleep(IMAGE_RETRY_DELAY);
            fetch()
        }
        res => res,
    }
}

/// Loads the first page once and starts a fresh thread on its highest-voted usable picture.
fn fetch_community_inner(
    inner: &PinGuideInner,
    pin_id: &str,
    lang_tag: &str,
    source: &CommunitySource,
    official_text: &str,
    official_image: &str,
    step: Step,
) -> (PinGuide, Option<CommunityThread>, bool) {
    let key = (lang_tag.to_owned(), pin_id.to_owned());
    let mut guide = PinGuide {
        pin_id: pin_id.to_owned(),
        description: String::new(),
        image_url: String::new(),
        image_bytes: None,
        ok: true,
        lang: lang_tag.to_owned(),
        suggestion: None,
    };
    let existing = {
        let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.community_threads.get(&key).cloned()
    };
    let mut thread = match existing {
        Some(thread) => thread,
        None => {
            let Ok(body) =
                fetch_json_with_limit(inner, &source.comments_url(), MAX_COMMENT_LIST_JSON_BYTES)
            else {
                guide.ok = false;
                return (guide, None, false);
            };
            CommunityThread {
                page: build_suggestions(&body, lang_tag, official_text, official_image),
                index: None,
            }
        }
    };
    let comments = &mut thread.page.comments;
    let prefer_image = thread.index.is_none() && step != Step::Prev;
    let mut first_text = None;
    let mut index = match step {
        Step::Next => step_comment(thread.index, comments.len(), false),
        Step::Prev => step_comment_back(thread.index, comments.len(), false),
        Step::Reload => thread
            .index
            .or_else(|| step_comment(None, comments.len(), true)),
    };
    thread.index = None;
    // Visit each card at most once: unavailable image-only cards stay in the ring.
    for _ in 0..comments.len() {
        let Some(i) = index else { break };
        let comment = &mut comments[i];
        let bytes = if comment.image_url.is_empty() {
            None
        } else {
            match download_provider_image(inner, &comment.image_url) {
                Ok(bytes) if looks_like_screenshot(&bytes) => Some(bytes),
                Ok(_) => {
                    comment.image_url.clear();
                    None
                }
                Err(_) => None,
            }
        };
        let has_text = !comment.text.is_empty();
        if prefer_image && has_text {
            first_text.get_or_insert(i);
        }
        if bytes.is_some() || (!prefer_image && has_text) {
            guide.description = comment.text.clone();
            if bytes.is_some() {
                guide.image_url = comment.image_url.clone();
            }
            guide.image_bytes = bytes;
            guide.suggestion = Some((i + 1, comments.len()));
            thread.index = Some(i);
            break;
        }
        let remove = !has_text && comment.image_url.is_empty();
        index = if prefer_image {
            // Scan in vote order, without wrapping or downloading any card twice.
            let next = if remove {
                comments.remove(i);
                i
            } else {
                i + 1
            };
            (next < comments.len()).then_some(next)
        } else if remove {
            // Removing a rejected image-only card shifts its successor into this slot.
            comments.remove(i);
            if step == Step::Prev {
                step_comment_back(Some(i), comments.len(), false)
            } else if i < comments.len() {
                Some(i)
            } else {
                step_comment(None, comments.len(), true)
            }
        } else if step == Step::Prev {
            step_comment_back(Some(i), comments.len(), false)
        } else {
            step_comment(Some(i), comments.len(), false)
        };
    }
    if thread.index.is_none()
        && let Some(i) = first_text
    {
        thread.index = Some(i);
        guide.description = comments[i].text.clone();
        guide.suggestion = Some((i + 1, comments.len()));
    }
    if thread.index.is_none()
        && let Some(fallback) = &thread.page.fallback
    {
        guide.description = fallback.text.clone();
        if let Ok(bytes) = download_provider_image(inner, &fallback.image_url) {
            guide.image_url = fallback.image_url.clone();
            guide.image_bytes = Some(bytes);
        }
    }
    // A chosen card whose image is still set but has no bytes failed to download (an
    // invalid image would have been cleared); keep the thread but do not cache the guide.
    let incomplete = thread.index.is_some_and(|i| {
        thread
            .page
            .comments
            .get(i)
            .is_some_and(|c| !c.image_url.is_empty())
            && guide.image_bytes.is_none()
    });
    (guide, Some(thread), incomplete)
}

fn worker_loop(inner: Arc<PinGuideInner>) {
    loop {
        let (lang_tag, pid, job_kind, cb) = {
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.pending.is_none() && !st.stopped {
                let (guard, _wait_res) = inner
                    .cv
                    .wait_timeout(st, WORKER_IDLE_TIMEOUT)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if st.pending.is_none() && !st.stopped {
                    st.thread_alive = false;
                    return;
                }
            }
            if st.stopped {
                st.thread_alive = false;
                return;
            }
            let Some((lt, p, kind, callback)) = st.pending.take() else {
                continue;
            };
            st.inflight = Some((lt.clone(), p.clone()));
            st.inflight_community_epoch = match &kind {
                GuideJobKind::Community { epoch, .. } => Some(*epoch),
                _ => None,
            };
            (lt, p, kind, callback)
        };

        let mut community = None;
        let mut incomplete = false;
        let guide = match job_kind {
            GuideJobKind::Hoyolab { map_id } => fetch_sync_inner(&inner, &pid, map_id, &lang_tag),
            GuideJobKind::Inline {
                description,
                image_url,
            } => fetch_inline_image_inner(&inner, &pid, &description, &image_url, &lang_tag),
            GuideJobKind::Community {
                source,
                official_text,
                official_image,
                step,
                epoch,
            } => {
                let (guide, thread, failed_image) = fetch_community_inner(
                    &inner,
                    &pid,
                    &lang_tag,
                    &source,
                    &official_text,
                    &official_image,
                    step,
                );
                community = thread.map(|thread| (epoch, thread));
                incomplete = failed_image;
                guide
            }
        };
        let cache_key = (lang_tag, pid);

        let should_cache = guide.ok
            && !incomplete
            && (guide.image_url.is_empty()
                || guide.image_bytes.as_ref().is_some_and(|b| !b.is_empty()));

        {
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.inflight = None;
            st.inflight_community_epoch = None;
            let mut current = true;
            if let Some((epoch, mut thread)) = community {
                current = epoch == st.community_epoch;
                if !current {
                    thread.index = None;
                }
                if st.community_threads.len() >= MAX_CACHE
                    && !st.community_threads.contains_key(&cache_key)
                {
                    let live: HashSet<(String, String)> =
                        st.cache.iter().map(|(k, _)| k.clone()).collect();
                    st.community_threads.retain(|k, _| live.contains(k));
                }
                st.community_threads.insert(cache_key.clone(), thread);
            }
            if should_cache && current {
                insert_guide_into_cache(&mut st, cache_key, guide.clone());
            } else if incomplete && current {
                // The thread moved to a card whose image failed: drop the stale previous card
                // so the next reload requests this one instead of re-showing the old card.
                if let Some(pos) = st.cache.iter().position(|(k, _)| k == &cache_key)
                    && let Some((_, old)) = st.cache.remove(pos)
                {
                    st.cache_image_bytes = st
                        .cache_image_bytes
                        .saturating_sub(guide_image_bytes(&old));
                }
            }
        }

        cb(guide);
    }
}

pub type OnLabelsLoadedHook = Arc<dyn Fn(i32, &str) + Send + Sync>;

pub struct LabelCatalogConfig {
    pub api_base: String,
    pub fetch_json: Option<JsonFetchHook>,
    pub on_loaded: Option<OnLabelsLoadedHook>,
    pub timeout: Duration,
    /// When `true` (used by offline replay), disables all network fetches and background threads.
    pub offline: bool,
}

impl Default for LabelCatalogConfig {
    fn default() -> Self {
        Self {
            api_base: API_BASE.to_owned(),
            fetch_json: None,
            on_loaded: None,
            timeout: Duration::from_secs(8),
            offline: false,
        }
    }
}

fn allowlisted_icon_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_allowed_image_url(trimmed) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

#[derive(Default)]
struct LabelCatalogState {
    labels: HashMap<(i32, String), BTreeMap<i32, String>>,
    icons: HashMap<i32, BTreeMap<i32, String>>,
    inflight: HashSet<(i32, String)>,
    retry_after: HashMap<(i32, String), Instant>,
}

struct LabelCatalogInner {
    api_base: String,
    fetch_json: Option<JsonFetchHook>,
    on_loaded: Option<OnLabelsLoadedHook>,
    timeout: Duration,
    offline: bool,
    state: Mutex<LabelCatalogState>,
}

#[derive(Clone)]
pub struct HoYoLABLabelCatalog {
    inner: Arc<LabelCatalogInner>,
}

impl std::fmt::Debug for HoYoLABLabelCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoYoLABLabelCatalog")
            .field("api_base", &self.inner.api_base)
            .finish()
    }
}

impl Default for HoYoLABLabelCatalog {
    fn default() -> Self {
        Self::with_config(LabelCatalogConfig::default())
    }
}

impl HoYoLABLabelCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn new_offline() -> Self {
        Self::with_config(LabelCatalogConfig {
            offline: true,
            ..Default::default()
        })
    }

    pub fn with_config(cfg: LabelCatalogConfig) -> Self {
        let trimmed = cfg.api_base.trim().trim_end_matches('/').to_owned();
        Self {
            inner: Arc::new(LabelCatalogInner {
                api_base: if trimmed.is_empty() {
                    API_BASE.to_owned()
                } else {
                    trimmed
                },
                fetch_json: cfg.fetch_json,
                on_loaded: cfg.on_loaded,
                timeout: cfg.timeout.max(Duration::from_millis(50)),
                offline: cfg.offline,
                state: Mutex::new(LabelCatalogState::default()),
            }),
        }
    }

    pub fn get_map_name(map_id: i32, _lang: Option<&str>, fallback: &str) -> String {
        let name: Option<&str> = match map_id {
            2 => Some("Teyvat Interactive Map"),
            7 => Some("Enkanomiya"),
            9 => Some("The Chasm: Underground Mines"),
            34 => Some("Sea of Bygone Eras"),
            36 => Some("Ancient Sacred Mountain"),
            37 => Some("Temple of Space"),
            40 => Some("Nod-Krai"),
            _ => None,
        };

        if let Some(en) = name
            && !en.is_empty()
        {
            return en.to_owned();
        }
        if !fallback.is_empty() {
            fallback.to_owned()
        } else {
            format!("Map {map_id}")
        }
    }

    pub fn fetch_sync(&self, map_id: i32, lang: Option<&str>) -> CoreResult<BTreeMap<i32, String>> {
        if self.inner.offline {
            return Err(CoreError::Sync("label catalog is offline".to_owned()));
        }
        let short = short_lang(lang).to_owned();
        let lang_tag = hoyolab_lang_tag(Some(&short));
        let url = format!(
            "{}/v1/map/label/tree?map_id={map_id}&app_sn=ys_obc&lang={lang_tag}",
            self.inner.api_base
        );

        let env = match &self.inner.fetch_json {
            Some(hook) => hook(&url).map_err(CoreError::Sync)?,
            None => http_get_json(&url, self.inner.timeout, MAX_LABEL_TREE_JSON_BYTES)
                .map_err(CoreError::Sync)?,
        };

        if !is_retcode_ok(&env) {
            return Err(CoreError::Sync(format!(
                "HoYoLAB label/tree error retcode={:?}",
                env.get("retcode")
            )));
        }

        let mut parsed = BTreeMap::new();
        let mut parsed_icons = BTreeMap::new();
        if let Some(tree) = env
            .get("data")
            .and_then(|d| d.get("tree"))
            .and_then(Value::as_array)
        {
            walk_label_tree(tree, &mut parsed);
            walk_label_icons(tree, &mut parsed_icons);
        }

        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (map_id, short);
        st.labels.insert(key.clone(), parsed.clone());
        let icon_entry = st.icons.entry(map_id).or_default();
        for (lid, icon_url) in parsed_icons {
            icon_entry.insert(lid, icon_url);
        }
        st.retry_after.remove(&key);
        Ok(parsed)
    }

    pub fn prefetch(&self, map_id: i32, lang: Option<&str>) {
        if self.inner.offline {
            return;
        }
        let short = short_lang(lang).to_owned();
        let key = (map_id, short.clone());
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.labels.contains_key(&key) || st.inflight.contains(&key) {
                return;
            }
            if let Some(until) = st.retry_after.get(&key)
                && Instant::now() < *until
            {
                return;
            }
            st.inflight.insert(key.clone());
        }

        let catalog = self.clone();
        let _ = std::thread::Builder::new()
            .name(format!("GH_Labels_{map_id}_{short}"))
            .spawn(move || {
                let ok = match catalog.fetch_sync(map_id, Some(&short)) {
                    Ok(_) => true,
                    Err(_) => {
                        let mut st = catalog.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.retry_after.insert(
                            key.clone(),
                            Instant::now() + Duration::from_secs_f64(LABEL_RETRY_BACKOFF_SECS),
                        );
                        false
                    }
                };
                {
                    let mut st = catalog.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.inflight.remove(&key);
                }
                if ok && let Some(cb) = &catalog.inner.on_loaded {
                    cb(map_id, &short);
                }
            });
    }

    pub fn get_label(
        &self,
        map_id: i32,
        label_id: Option<i32>,
        lang: Option<&str>,
    ) -> Option<String> {
        let lid = label_id?;
        let short = short_lang(lang);
        let cached = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.labels
                .get(&(map_id, short.to_owned()))
                .and_then(|m| m.get(&lid).cloned())
        };
        if let Some(name) = cached {
            return Some(name);
        }
        let is_loaded = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.labels.contains_key(&(map_id, short.to_owned()))
        };
        if !is_loaded {
            self.prefetch(map_id, Some(short));
        }
        None
    }

    pub fn has_icons_for_map(&self, map_id: i32) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .icons
            .contains_key(&map_id)
    }

    pub fn get_icon_url(&self, map_id: i32, label_id: i32) -> Option<String> {
        let cached = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.icons
                .get(&map_id)
                .and_then(|m| m.get(&label_id).cloned())
        };
        if let Some(url) = cached {
            return Some(url);
        }
        let is_loaded = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.icons.contains_key(&map_id)
        };
        if !is_loaded {
            self.prefetch(map_id, None);
        }
        None
    }
}

fn walk_label_tree(nodes: &[Value], out: &mut BTreeMap<i32, String>) {
    for item in nodes {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_id = obj.get("id").and_then(|v| match v {
            Value::Number(n) => n.as_i64().and_then(|i| i32::try_from(i).ok()),
            Value::String(s) => s.trim().parse::<i32>().ok(),
            _ => None,
        });
        let raw_name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if let Some(lid) = raw_id
            && !raw_name.is_empty()
        {
            out.insert(lid, raw_name.to_owned());
        }
        if let Some(children) = obj.get("children").and_then(Value::as_array)
            && !children.is_empty()
        {
            walk_label_tree(children, out);
        }
    }
}

fn walk_label_icons(nodes: &[Value], out: &mut BTreeMap<i32, String>) {
    for item in nodes {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_id = obj.get("id").and_then(|v| match v {
            Value::Number(n) => n.as_i64().and_then(|i| i32::try_from(i).ok()),
            Value::String(s) => s.trim().parse::<i32>().ok(),
            _ => None,
        });
        if let Some(lid) = raw_id
            && let Some(raw_icon) = obj.get("icon").and_then(Value::as_str)
            && let Some(safe_url) = allowlisted_icon_url(raw_icon)
        {
            out.insert(lid, safe_url);
        }
        if let Some(children) = obj.get("children").and_then(Value::as_array)
            && !children.is_empty()
        {
            walk_label_icons(children, out);
        }
    }
}

fn is_retcode_ok(env: &Value) -> bool {
    match env.get("retcode") {
        Some(Value::Number(n)) => n.as_i64() == Some(0),
        Some(Value::String(s)) => s.trim() == "0",
        _ => false,
    }
}

const MAX_PIN_ICON_BYTES: usize = 512 * 1024;

/// Official HoYoLAB Interactive Map marker UI sprite assets (fetched lazily at runtime from
/// HoYoLAB/HoYoVerse official static CDN into `%LOCALAPPDATA%\GenshinHelper\cache\lan_icons\`
/// — never bundled inside the repository or installer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkerUiAsset {
    BgNormal,
    BgSelected,
    SelectedFrame,
    UndergroundMark,
    UndergroundMarkSelected,
    WaterholeMark,
    WaterholeMarkSelected,
    ZLevelUpper,
    ZLevelMiddle,
    ZLevelLower,
}

impl MarkerUiAsset {
    pub const ALL: &'static [MarkerUiAsset] = &[
        Self::BgNormal,
        Self::BgSelected,
        Self::SelectedFrame,
        Self::UndergroundMark,
        Self::UndergroundMarkSelected,
        Self::WaterholeMark,
        Self::WaterholeMarkSelected,
        Self::ZLevelUpper,
        Self::ZLevelMiddle,
        Self::ZLevelLower,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::BgNormal => "marker_bg_normal",
            Self::BgSelected => "marker_bg_selected",
            Self::SelectedFrame => "marker_selected_frame",
            Self::UndergroundMark => "marker_ug_mark",
            Self::UndergroundMarkSelected => "marker_ug_mark_selected",
            Self::WaterholeMark => "marker_wh_mark",
            Self::WaterholeMarkSelected => "marker_wh_mark_selected",
            Self::ZLevelUpper => "marker_z_upper",
            Self::ZLevelMiddle => "marker_z_middle",
            Self::ZLevelLower => "marker_z_lower",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim() {
            "marker_bg_normal" => Some(Self::BgNormal),
            "marker_bg_selected" => Some(Self::BgSelected),
            "marker_selected_frame" => Some(Self::SelectedFrame),
            "marker_ug_mark" => Some(Self::UndergroundMark),
            "marker_ug_mark_selected" => Some(Self::UndergroundMarkSelected),
            "marker_wh_mark" => Some(Self::WaterholeMark),
            "marker_wh_mark_selected" => Some(Self::WaterholeMarkSelected),
            "marker_z_upper" => Some(Self::ZLevelUpper),
            "marker_z_middle" => Some(Self::ZLevelMiddle),
            "marker_z_lower" => Some(Self::ZLevelLower),
            _ => None,
        }
    }

    pub const fn url(self) -> &'static str {
        match self {
            Self::BgNormal => {
                "https://webstatic.hoyoverse.com/upload/static-resource/2022/01/27/bb4d956a2e14e03a9e7358b5e1f07691_6147235523146565799.png"
            }
            Self::BgSelected => {
                "https://webstatic.hoyoverse.com/upload/static-resource/2022/01/27/6cb7603c4fc3a043efe759713afbe456_543711165073740768.png"
            }
            Self::SelectedFrame => {
                "https://fastcdn.hoyoverse.com/static-resource-v2/2023/07/25/2fd02937dbad1352d1968a27e9d23e06_1503232752462054040.png"
            }
            Self::UndergroundMark => {
                "https://webstatic.hoyoverse.com/upload/static-resource/2022/12/29/7231b674fa743b10683c47aa029fcca2_794741109522805089.png"
            }
            Self::UndergroundMarkSelected => {
                "https://webstatic.hoyoverse.com/upload/static-resource/2022/12/29/983a7e71a36b724a4695a7d6049a2f6d_9173445168215857636.png"
            }
            Self::WaterholeMark => {
                "https://fastcdn.hoyoverse.com/static-resource-v2/2023/07/24/58ee86376c7a82c6dab2bf13156e49ed_4378193350715894241.png"
            }
            Self::WaterholeMarkSelected => {
                "https://fastcdn.hoyoverse.com/static-resource-v2/2023/07/24/2e0d1bbd60825dccd46a7d4d59bbc2e4_7268773892301601185.png"
            }
            Self::ZLevelUpper => {
                "https://fastcdn.hoyoverse.com/static-resource-v2/2023/07/25/702c6564136a8c156238f16df7e5cdb8_8183566117316619790.png"
            }
            Self::ZLevelMiddle => {
                "https://fastcdn.hoyoverse.com/static-resource-v2/2023/07/25/4b9e60d62f9aab681d468e1f8ed06288_6257723206515617428.png"
            }
            Self::ZLevelLower => {
                "https://fastcdn.hoyoverse.com/static-resource-v2/2023/07/25/407dc5416bbd774922d2cf378d13d9ae_9179121067510537665.png"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum IconWorkerJob {
    Label(i32, i32),
    UiAsset(MarkerUiAsset),
}

#[derive(Default)]
struct PinIconState {
    closed: bool,
    inflight: HashSet<(i32, i32)>,
    missing: HashSet<(i32, i32)>,
    ui_inflight: HashSet<MarkerUiAsset>,
}

struct PinIconInner {
    disk_dir: PathBuf,
    catalog: Arc<HoYoLABLabelCatalog>,
    timeout: Duration,
    offline: bool,
    generation: AtomicU64,
    state: Mutex<PinIconState>,
    worker_tx: Mutex<Option<mpsc::Sender<IconWorkerJob>>>,
}

/// Lazy, zero-overhead-when-unused disk cache for HoYoLAB category pin icons
/// (`{disk_dir}/{map_id}_{label_id}.img`), shared by Native Live Radar Map & LAN Companion.
///
/// Spawns zero threads until [`Self::request_icon_async`] is invoked, and only downloads URLs
/// resolved from [`HoYoLABLabelCatalog`] that pass the HoYoLAB/HoYoVerse SSRF allowlist.
#[derive(Clone)]
pub struct PinIconCache {
    inner: Arc<PinIconInner>,
}

impl std::fmt::Debug for PinIconCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinIconCache")
            .field("disk_dir", &self.inner.disk_dir)
            .field("generation", &self.generation())
            .finish()
    }
}

impl PinIconCache {
    pub fn new(disk_dir: PathBuf, catalog: Arc<HoYoLABLabelCatalog>, timeout: Duration) -> Self {
        Self::new_with_offline(disk_dir, catalog, timeout, false)
    }

    pub fn new_offline(
        disk_dir: PathBuf,
        catalog: Arc<HoYoLABLabelCatalog>,
        timeout: Duration,
    ) -> Self {
        Self::new_with_offline(disk_dir, catalog, timeout, true)
    }

    fn new_with_offline(
        disk_dir: PathBuf,
        catalog: Arc<HoYoLABLabelCatalog>,
        timeout: Duration,
        offline: bool,
    ) -> Self {
        Self {
            inner: Arc::new(PinIconInner {
                disk_dir,
                catalog,
                timeout: timeout.max(Duration::from_millis(50)),
                offline,
                generation: AtomicU64::new(0),
                state: Mutex::new(PinIconState::default()),
                worker_tx: Mutex::new(None),
            }),
        }
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.load(AtomicOrdering::Acquire)
    }

    pub fn disk_dir(&self) -> &Path {
        &self.inner.disk_dir
    }

    pub fn icon_path(&self, map_id: i32, label_id: i32) -> PathBuf {
        self.inner
            .disk_dir
            .join(format!("{map_id}_{label_id}.img"))
    }

    pub fn ui_asset_path(&self, asset: MarkerUiAsset) -> PathBuf {
        self.inner
            .disk_dir
            .join(format!("ui_{}.img", asset.key()))
    }

    /// Reads cached icon bytes from disk (`>= 8` bytes, valid image header). Never blocks on network.
    pub fn get_cached_bytes(&self, map_id: i32, label_id: i32) -> Option<Vec<u8>> {
        if label_id <= 0 {
            return None;
        }
        let path = self.icon_path(map_id, label_id);
        let bytes = std::fs::read(&path).ok()?;
        if is_valid_icon_bytes(&bytes) {
            Some(bytes)
        } else {
            None
        }
    }

    /// Reads cached official HoYoLAB marker UI sprite bytes from disk. Never blocks on network.
    pub fn get_ui_asset_bytes(&self, asset: MarkerUiAsset) -> Option<Vec<u8>> {
        let path = self.ui_asset_path(asset);
        let bytes = std::fs::read(&path).ok()?;
        if is_valid_icon_bytes(&bytes) {
            Some(bytes)
        } else {
            None
        }
    }

    /// Returns cached icon bytes or synchronously fetches, validates, and persists them into the
    /// single shared disk cache (`{disk_dir}/{map_id}_{label_id}.img`), bumping `generation` so
    /// Native Live Radar and LAN Companion share one unified asset pool.
    pub fn get_or_fetch_icon_bytes_sync(&self, map_id: i32, label_id: i32) -> Option<Vec<u8>> {
        if label_id <= 0 {
            return None;
        }
        if let Some(cached) = self.get_cached_bytes(map_id, label_id) {
            return Some(cached);
        }
        if self.inner.offline {
            return None;
        }
        self.inner.fetch_and_save_one_sync(map_id, label_id)
    }

    /// Returns cached HoYoLAB marker UI sprite bytes or synchronously fetches, validates, and
    /// persists them into the shared cache (`ui_{key}.img`), bumping `generation`.
    pub fn get_or_fetch_ui_asset_bytes_sync(&self, asset: MarkerUiAsset) -> Option<Vec<u8>> {
        if let Some(cached) = self.get_ui_asset_bytes(asset) {
            return Some(cached);
        }
        if self.inner.offline {
            return None;
        }
        self.inner.fetch_and_save_ui_asset_sync(asset)
    }

    fn ensure_worker_and_send(&self, job: IconWorkerJob) -> bool {
        let mut tx_guard = self.inner.worker_tx.lock().unwrap_or_else(|e| e.into_inner());
        if tx_guard.is_none() {
            let (tx, rx) = mpsc::channel::<IconWorkerJob>();
            let inner = Arc::clone(&self.inner);
            let spawned = std::thread::Builder::new()
                .name("gh-pin-icon-worker".to_owned())
                .spawn(move || {
                    for req in rx {
                        let is_closed = {
                            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.closed
                        };
                        match req {
                            IconWorkerJob::Label(mid, lid) => {
                                if is_closed {
                                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                                    st.inflight.remove(&(mid, lid));
                                    continue;
                                }
                                inner.fetch_and_save_one(mid, lid);
                            }
                            IconWorkerJob::UiAsset(asset) => {
                                if is_closed {
                                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                                    st.ui_inflight.remove(&asset);
                                    continue;
                                }
                                inner.fetch_and_save_ui_asset(asset);
                            }
                        }
                    }
                });
            if spawned.is_ok() {
                *tx_guard = Some(tx);
            } else {
                return false;
            }
        }
        tx_guard
            .as_ref()
            .is_some_and(|tx| tx.send(job).is_ok())
    }

    /// Enqueues an async background download for `(map_id, label_id)` if not cached/inflight/missing.
    pub fn request_icon_async(&self, map_id: i32, label_id: i32) {
        if self.inner.offline || label_id <= 0 {
            return;
        }
        if self.icon_path(map_id, label_id).is_file() {
            return;
        }
        let key = (map_id, label_id);
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed || st.inflight.contains(&key) || st.missing.contains(&key) {
                return;
            }
            st.inflight.insert(key);
        }

        if !self.ensure_worker_and_send(IconWorkerJob::Label(map_id, label_id)) {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.inflight.remove(&key);
        }
    }

    /// Enqueues an async background download for an official HoYoLAB marker UI sprite.
    pub fn request_ui_asset_async(&self, asset: MarkerUiAsset) {
        if self.inner.offline || self.ui_asset_path(asset).is_file() {
            return;
        }
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed || st.ui_inflight.contains(&asset) {
                return;
            }
            st.ui_inflight.insert(asset);
        }

        if !self.ensure_worker_and_send(IconWorkerJob::UiAsset(asset)) {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.ui_inflight.remove(&asset);
        }
    }

    /// Stops the lazy icon worker thread and clears transient state (zero overhead when Radar is OFF).
    pub fn stop(&self) {
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.inflight.clear();
            st.ui_inflight.clear();
        }
        let mut tx_guard = self.inner.worker_tx.lock().unwrap_or_else(|e| e.into_inner());
        *tx_guard = None;
    }

    /// Re-arms the icon cache after a previous `stop()` (still spawns zero threads until needed).
    pub fn reopen(&self) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = false;
    }

    #[cfg(test)]
    fn has_active_worker(&self) -> bool {
        self.inner
            .worker_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

impl PinIconInner {
    fn fetch_and_save_one_sync(&self, map_id: i32, label_id: i32) -> Option<Vec<u8>> {
        // Ensure label/tree is hydrated synchronously before deciding an icon is missing;
        // otherwise cold startup races permanently poison `missing`.
        let mut url_opt = self.catalog.get_icon_url(map_id, label_id);
        if url_opt.is_none() && !self.catalog.has_icons_for_map(map_id) {
            let _ = self.catalog.fetch_sync(map_id, None);
            url_opt = self.catalog.get_icon_url(map_id, label_id);
        }
        let Some(url) = url_opt else {
            // Only mark permanently missing if the map's catalog actually loaded.
            if self.catalog.has_icons_for_map(map_id) {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.missing.insert((map_id, label_id));
            }
            return None;
        };
        if !is_allowed_image_url(&url) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.missing.insert((map_id, label_id));
            return None;
        }
        let Ok(bytes) = http_get_bytes(&url, self.timeout, MAX_PIN_ICON_BYTES) else {
            return None;
        };
        if !is_valid_icon_bytes(&bytes) {
            return None;
        }
        let _ = std::fs::create_dir_all(&self.disk_dir);
        let path = self.disk_dir.join(format!("{map_id}_{label_id}.img"));
        if atomic_io::write_bytes_atomic(&path, &bytes).is_ok() {
            self.generation.fetch_add(1, AtomicOrdering::AcqRel);
        }
        Some(bytes)
    }

    fn fetch_and_save_one(&self, map_id: i32, label_id: i32) {
        struct Guard<'a> {
            state: &'a Mutex<PinIconState>,
            key: (i32, i32),
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.inflight.remove(&self.key);
            }
        }
        let _guard = Guard {
            state: &self.state,
            key: (map_id, label_id),
        };
        let _ = self.fetch_and_save_one_sync(map_id, label_id);
    }

    fn fetch_and_save_ui_asset_sync(&self, asset: MarkerUiAsset) -> Option<Vec<u8>> {
        let url = asset.url();
        if !is_allowed_image_url(url) {
            return None;
        }
        let Ok(bytes) = http_get_bytes(url, self.timeout, MAX_PIN_ICON_BYTES) else {
            return None;
        };
        if !is_valid_icon_bytes(&bytes) {
            return None;
        }
        let _ = std::fs::create_dir_all(&self.disk_dir);
        let path = self.disk_dir.join(format!("ui_{}.img", asset.key()));
        if atomic_io::write_bytes_atomic(&path, &bytes).is_ok() {
            self.generation.fetch_add(1, AtomicOrdering::AcqRel);
        }
        Some(bytes)
    }

    fn fetch_and_save_ui_asset(&self, asset: MarkerUiAsset) {
        struct UiGuard<'a> {
            state: &'a Mutex<PinIconState>,
            asset: MarkerUiAsset,
        }
        impl Drop for UiGuard<'_> {
            fn drop(&mut self) {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.ui_inflight.remove(&self.asset);
            }
        }
        let _guard = UiGuard {
            state: &self.state,
            asset,
        };
        let _ = self.fetch_and_save_ui_asset_sync(asset);
    }
}

fn is_valid_icon_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || bytes.len() > MAX_PIN_ICON_BYTES {
        return false;
    }
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"GIF8")
}

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn http_get_bytes(url: &str, timeout: Duration, limit: usize) -> Result<Vec<u8>, String> {
    http_get_bytes_with_timeouts(url, timeout, timeout, limit)
}

fn http_get_bytes_with_timeouts(
    url: &str,
    connect_timeout: Duration,
    total_timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let url_owned = url.to_owned();
    let res = run_blocking_http(move || {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json, image/*"));
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(total_timeout)
            .build()
            .ok()?;
        let resp = client.get(&url_owned).headers(headers).send().ok()?;
        if !resp.status().is_success() {
            return Some(Err(format!("HTTP {}", resp.status())));
        }
        let mut buf = Vec::new();
        let mut limited = resp.take((limit + 1) as u64);
        if let Err(e) = limited.read_to_end(&mut buf) {
            return Some(Err(format!("read failed: {e}")));
        }
        if buf.len() > limit {
            return Some(Err("response too large".to_owned()));
        }
        Some(Ok(buf))
    });
    match res {
        Some(Ok(bytes)) => Ok(bytes),
        Some(Err(e)) => Err(e),
        None => Err("HTTP request failed".to_owned()),
    }
}

fn http_get_json(url: &str, timeout: Duration, limit: usize) -> Result<Value, String> {
    let bytes = http_get_bytes(url, timeout, limit)?;
    serde_json::from_slice::<Value>(&bytes).map_err(|e| format!("invalid JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::Query;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn clean_guide_text_and_resized_image_url_match_python() {
        assert_eq!(
            clean_guide_text(
                "Va <b>tout droit</b> au pont<br/>tourne à gauche&nbsp;après la pierre"
            ),
            "Va tout droit au pont\ntourne à gauche après la pierre"
        );
        assert_eq!(
            clean_guide_text(
                "<p>Derrière la cascade</p><p>Prends le coffre&amp;ouvre la serrure&#33;</p>"
            ),
            "Derrière la cascade\nPrends le coffre&ouvre la serrure!"
        );
        assert_eq!(
            clean_guide_text("  &#x41; &lt;tag&gt; &quot;ok&quot; &apos;hi&apos;\r\n\r\n  line2  "),
            "A <tag> \"ok\" 'hi'\nline2"
        );
        assert_eq!(clean_guide_text(""), "");

        assert_eq!(
            resized_image_url("https://upload-os-bbs.hoyolab.com/a.png"),
            "https://upload-os-bbs.hoyolab.com/a.png?x-oss-process=image/resize,w_960"
        );
        assert_eq!(
            resized_image_url("https://act-webstatic.hoyoverse.com/a.png?v=1"),
            "https://act-webstatic.hoyoverse.com/a.png?v=1&x-oss-process=image/resize,w_960"
        );
        assert_eq!(
            resized_image_url("https://cdn.mihoyo.com/a.png?x-oss-process=image/resize,w_480"),
            "https://cdn.mihoyo.com/a.png?x-oss-process=image/resize,w_480"
        );
        assert_eq!(
            resized_image_url("https://example.com/a.png"),
            "https://example.com/a.png"
        );
    }

    #[test]
    fn verify_nav_ux_v54_guide_fetcher_contract() {
        let seen_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_urls_json = Arc::clone(&seen_urls);
        let seen_img_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_img_urls_hook = Arc::clone(&seen_img_urls);

        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_json: Some(Arc::new(move |url| {
                seen_urls_json.lock().unwrap().push(url.to_owned());
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "info": {
                            "content": "<p>Behind the waterfall</p>",
                            "img": "https://upload-os-bbs.hoyoverse.com/guide.png"
                        }
                    }
                }))
            })),
            fetch_bytes: Some(Arc::new(move |url| {
                seen_img_urls_hook.lock().unwrap().push(url.to_owned());
                Ok(b"PNG_DATA".to_vec())
            })),
            ..Default::default()
        });

        // Rejects non-digit IDs
        assert!(!PinGuideFetcher::is_fetchable_id("pin_1.0_2.0"));
        assert!(!fetcher.request("pin_1.0_2.0", 2, |_| {}, None));

        // Async request + wait
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(fetcher.request(
            "107596",
            2,
            move |g| {
                let _ = tx.send(g);
            },
            None
        ));
        let guide = rx.recv_timeout(Duration::from_secs(3)).expect("guide");
        assert!(guide.ok);
        assert_eq!(guide.pin_id, "107596");
        assert_eq!(guide.description, "Behind the waterfall");
        assert_eq!(guide.image_bytes.as_deref(), Some(b"PNG_DATA".as_slice()));
        assert_eq!(guide.lang, "en-us");

        let api_url = &seen_urls.lock().unwrap()[0];
        assert!(api_url.contains("point_id=107596"));
        assert!(api_url.contains("lang=en-us"));
        assert!(seen_img_urls.lock().unwrap()[0].contains("x-oss-process=image/resize,w_960"));

        // Second request for same (lang_tag, pin_id) hits cache -> returns false
        assert!(!fetcher.request("107596", 2, |_| {}, None));
        assert!(fetcher.get_cached("107596", None).is_some());
    }

    #[test]
    fn english_cache_and_label_catalog() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_json: Some(Arc::new(|_url| {
                Ok(json!({
                    "retcode": 0,
                    "data": { "info": { "content": "English community tip", "img": "" } }
                }))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(Vec::new()))),
            ..Default::default()
        });

        let (tx1, rx1) = std::sync::mpsc::channel();
        assert!(fetcher.request(
            "12345",
            2,
            move |g| {
                let _ = tx1.send(g);
            },
            None
        ));
        let g_en = rx1.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(g_en.description, "English community tip");
        assert_eq!(g_en.lang, "en-us");

        // Any requested language resolves to the single English cache entry.
        assert_eq!(
            fetcher.get_cached("12345", None).unwrap().description,
            "English community tip"
        );
        assert_eq!(
            fetcher.get_cached("12345", Some("en")).unwrap().description,
            "English community tip"
        );

        // HoYoLABLabelCatalog lookup + map names
        let loaded_events = Arc::new(Mutex::new(Vec::<(i32, String)>::new()));
        let loaded_hook = Arc::clone(&loaded_events);
        let catalog = HoYoLABLabelCatalog::with_config(LabelCatalogConfig {
            fetch_json: Some(Arc::new(|_url| {
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "tree": [{
                            "id": 1,
                            "name": "Root",
                            "children": [{ "id": 18, "name": "Time Trial Challenge" }]
                        }]
                    }
                }))
            })),
            on_loaded: Some(Arc::new(move |mid, short| {
                loaded_hook.lock().unwrap().push((mid, short.to_owned()));
            })),
            ..Default::default()
        });

        catalog.fetch_sync(2, Some("en")).unwrap();
        assert_eq!(
            catalog.get_label(2, Some(18), Some("en")).as_deref(),
            Some("Time Trial Challenge")
        );
        assert_eq!(
            HoYoLABLabelCatalog::get_map_name(2, Some("en"), ""),
            "Teyvat Interactive Map"
        );
        assert_eq!(
            HoYoLABLabelCatalog::get_map_name(999, Some("en"), "Fallback"),
            "Fallback"
        );
        assert_eq!(
            HoYoLABLabelCatalog::get_map_name(999, Some("en"), ""),
            "Map 999"
        );

        // Async prefetch triggers on_loaded callback
        catalog.prefetch(7, Some("en"));
        for _ in 0..750 {
            if !loaded_events.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            loaded_events
                .lock()
                .unwrap()
                .contains(&(7, "en".to_owned()))
        );
    }

    #[test]
    fn lru_eviction_at_max_cache_64() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|url| {
                Ok(json!({
                    "retcode": 0,
                    "data": { "info": { "content": format!("tip:{url}"), "img": "" } }
                }))
            })),
            ..Default::default()
        });

        for i in 1..=65u32 {
            let (tx, rx) = std::sync::mpsc::channel();
            assert!(fetcher.request(
                &i.to_string(),
                2,
                move |g| {
                    let _ = tx.send(g);
                },
                Some("en")
            ));
            let g = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(g.ok);
        }

        // Pin "1" was oldest and should be evicted, while "2".."65" remain cached
        assert!(fetcher.get_cached("1", Some("en")).is_none());
        assert!(fetcher.get_cached("2", Some("en")).is_some());
        assert!(fetcher.get_cached("65", Some("en")).is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_http_pin_guide_and_label_catalog_inside_tokio() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = Router::new()
            .route(
                "/v1/map/point/info",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let c = Arc::clone(&calls_srv);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        let pid = q.get("point_id").cloned().unwrap_or_default();
                        axum::Json(json!({
                            "retcode": 0,
                            "data": {
                                "info": {
                                    "content": format!("Pin <b>{pid}</b><br/>ready"),
                                    "url_list": [{ "url": format!("http://{addr}/img.png") }]
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/v1/map/label/tree",
                get(|| async {
                    axum::Json(json!({
                        "retcode": "0",
                        "data": { "tree": [{ "id": 1, "name": "Cat", "children": [{ "id": 2, "name": "Teleport" }] }] }
                    }))
                }),
            )
            .route(
                "/img.png",
                get(|| async { ([(axum::http::header::CONTENT_TYPE, "image/png")], b"FAKEPNG".to_vec()).into_response() }),
            );

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });

        let base = format!("http://{addr}");
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            api_base: base.clone(),
            ..Default::default()
        });
        let guide = fetcher.fetch_sync("42", 2, Some("en"));
        assert!(guide.ok);
        assert_eq!(guide.description, "Pin 42\nready");
        assert_eq!(guide.image_bytes.as_deref(), Some(b"FAKEPNG".as_slice()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let catalog = HoYoLABLabelCatalog::with_config(LabelCatalogConfig {
            api_base: base,
            ..Default::default()
        });
        let labels = catalog.fetch_sync(2, Some("en")).unwrap();
        assert_eq!(labels.get(&2).map(String::as_str), Some("Teleport"));

        let _ = tx.send(());
    }

    #[test]
    fn label_catalog_extracts_allowlisted_icons_and_rejects_untrusted_hosts() {
        let catalog = HoYoLABLabelCatalog::with_config(LabelCatalogConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "tree": [{
                            "id": 1,
                            "name": "Teleports",
                            "icon": "https://act-webstatic.hoyoverse.com/map_manage/tp.png",
                            "children": [
                                {
                                    "id": 2,
                                    "name": "Statue",
                                    "icon": "https://upload-os-bbs.hoyolab.com/statue.webp?v=2"
                                },
                                {
                                    "id": 6,
                                    "name": "Anemoculus",
                                    "icon": "https://act.hoyoverse.com/map_manage/anemo.png"
                                },
                                {
                                    "id": 7,
                                    "name": "LegacyStatic",
                                    "icon": "https://upload-static.hoyoverse.com/map_manage/conch.png"
                                },
                                {
                                    "id": 8,
                                    "name": "UploadStaticNoDash",
                                    "icon": "https://uploadstatic.hoyoverse.com/map_manage/chest.png"
                                },
                                {
                                    "id": 3,
                                    "name": "UntrustedHttp",
                                    "icon": "http://act-webstatic.hoyoverse.com/bad.png"
                                },
                                {
                                    "id": 4,
                                    "name": "UntrustedHost",
                                    "icon": "https://evil.example.com/pwn.png"
                                },
                                {
                                    "id": 5,
                                    "name": "UserInfoBypass",
                                    "icon": "https://act.hoyolab.com@evil.example.com/pwn.png"
                                }
                            ]
                        }]
                    }
                }))
            })),
            ..Default::default()
        });

        catalog.fetch_sync(2, Some("en")).unwrap();
        assert_eq!(
            catalog.get_icon_url(2, 1).as_deref(),
            Some("https://act-webstatic.hoyoverse.com/map_manage/tp.png")
        );
        assert_eq!(
            catalog.get_icon_url(2, 2).as_deref(),
            Some("https://upload-os-bbs.hoyolab.com/statue.webp?v=2")
        );
        assert_eq!(
            catalog.get_icon_url(2, 6).as_deref(),
            Some("https://act.hoyoverse.com/map_manage/anemo.png")
        );
        assert_eq!(
            catalog.get_icon_url(2, 7).as_deref(),
            Some("https://upload-static.hoyoverse.com/map_manage/conch.png")
        );
        assert_eq!(
            catalog.get_icon_url(2, 8).as_deref(),
            Some("https://uploadstatic.hoyoverse.com/map_manage/chest.png")
        );
        assert!(catalog.get_icon_url(2, 3).is_none());
        assert!(catalog.get_icon_url(2, 4).is_none());
        assert!(catalog.get_icon_url(2, 5).is_none());
    }

    #[test]
    fn gif_fallback_on_empty_or_failed_resize_and_retry_when_image_fails() {
        assert_eq!(MAX_IMAGE_BYTES, 16 * 1024 * 1024);
        assert!(url_path_is_gif("https://upload-os-bbs.hoyolab.com/clip.GIF?v=1#top"));
        assert!(!url_path_is_gif("https://example.gif/clip.png"));
        assert!(!url_path_is_gif("https://example.gif"));

        // 1. Resized OSS URL returning empty body or error falls back to raw GIF URL.
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_hook = Arc::clone(&calls);
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "info": {
                            "content": "Animated guide",
                            "img": "https://upload-os-bbs.hoyoverse.com/demo.gif"
                        }
                    }
                }))
            })),
            fetch_bytes: Some(Arc::new(move |url| {
                calls_hook.lock().unwrap().push(url.to_owned());
                if url.contains("x-oss-process") {
                    Ok(Vec::new()) // empty body must fall back to original URL
                } else {
                    Ok(b"GIF89a_FALLBACK".to_vec())
                }
            })),
            ..Default::default()
        });

        let g = fetcher.fetch_sync("777", 2, Some("en"));
        assert!(g.ok);
        assert_eq!(g.image_bytes.as_deref(), Some(b"GIF89a_FALLBACK".as_slice()));
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert!(recorded[0].contains("x-oss-process"));
        assert_eq!(recorded[1], "https://upload-os-bbs.hoyoverse.com/demo.gif");

        // 2. Failed image download with non-empty image_url must NOT be cached so request() retries.
        let attempt = Arc::new(AtomicUsize::new(0));
        let attempt_hook = Arc::clone(&attempt);
        let retry_fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "info": {
                            "content": "",
                            "img": "https://upload-os-bbs.hoyoverse.com/retry.gif"
                        }
                    }
                }))
            })),
            fetch_bytes: Some(Arc::new(move |_| {
                let n = attempt_hook.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    Err("HTTP 504".to_owned())
                } else {
                    Ok(b"GIF89a_OK".to_vec())
                }
            })),
            ..Default::default()
        });

        let (tx1, rx1) = std::sync::mpsc::channel();
        assert!(retry_fetcher.request(
            "888",
            2,
            move |g| {
                let _ = tx1.send(g);
            },
            Some("en")
        ));
        let first = rx1.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(first.ok);
        assert!(first.image_bytes.is_none());
        assert!(retry_fetcher.get_cached("888", Some("en")).is_none());

        let (tx2, rx2) = std::sync::mpsc::channel();
        assert!(retry_fetcher.request(
            "888",
            2,
            move |g| {
                let _ = tx2.send(g);
            },
            Some("en")
        ));
        let second = rx2.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(second.ok);
        assert_eq!(second.image_bytes.as_deref(), Some(b"GIF89a_OK".as_slice()));
        assert!(retry_fetcher.get_cached("888", Some("en")).is_some());
    }

    #[test]
    fn byte_cap_evicts_oldest_large_guide_images() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "info": {
                            "content": "big guide",
                            "img": "https://upload-os-bbs.hoyoverse.com/big.png"
                        }
                    }
                }))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(vec![0xAB; 6 * 1024 * 1024]))),
            ..Default::default()
        });

        for pid in ["101", "102", "103"] {
            let (tx, rx) = std::sync::mpsc::channel();
            assert!(fetcher.request(
                pid,
                2,
                move |g| {
                    let _ = tx.send(g);
                },
                Some("en")
            ));
            let g = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(g.ok);
        }

        // 3 x 6 MiB = 18 MiB > MAX_CACHE_IMAGE_BYTES (16 MiB), so "101" must be evicted.
        assert!(fetcher.get_cached("101", Some("en")).is_none());
        assert!(fetcher.get_cached("102", Some("en")).is_some());
        assert!(fetcher.get_cached("103", Some("en")).is_some());
        let st = fetcher.inner.state.lock().unwrap();
        assert!(st.cache_image_bytes <= MAX_CACHE_IMAGE_BYTES);
    }

    struct MockHttpServer {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(std::net::SocketAddr, &str) -> (u16, &'static str, Vec<u8>) + Send + 'static,
        {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("local_addr");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_srv.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while let Ok(n) = stream.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() >= 16384 {
                            break;
                        }
                    }
                    if req_buf.is_empty() {
                        continue;
                    }
                    let req_text = String::from_utf8_lossy(&req_buf);
                    let target = req_text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, content_type, body) = handler(addr, target);
                    let status_text = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn json_response(body: Value) -> (u16, &'static str, Vec<u8>) {
        (200, "application/json", body.to_string().into_bytes())
    }

    #[test]
    fn is_allowed_image_url_enforces_hoyolab_hosts_and_blocks_ssrf() {
        assert!(is_allowed_image_url(
            "https://upload-os-bbs.hoyolab.com/a.png"
        ));
        assert!(is_allowed_image_url(
            "https://upload-os-bbs.hoyoverse.com/b.webp?v=1"
        ));
        assert!(is_allowed_image_url(
            "https://act-webstatic.hoyoverse.com/c.png"
        ));
        assert!(is_allowed_image_url("https://cdn.mihoyo.com/d.jpg"));
        assert!(is_allowed_image_url("https://hoyolab.com/e.png"));

        assert!(!is_allowed_image_url(""));
        assert!(!is_allowed_image_url(
            "http://upload-os-bbs.hoyolab.com/a.png"
        ));
        assert!(!is_allowed_image_url("https://evil.example.com/a.png"));
        assert!(!is_allowed_image_url("https://evil-hoyolab.com/a.png"));
        assert!(!is_allowed_image_url("https://hoyolab.com.evil.com/a.png"));
        assert!(!is_allowed_image_url(
            "https://upload-os-bbs.hoyolab.com@evil.example.com/a.png"
        ));
        assert!(!is_allowed_image_url(
            "https://upload-os-bbs.hoyolab.com:8443/a.png"
        ));
        assert!(!is_allowed_image_url(
            "https://upload-os-bbs.hoyolab.com\\@evil.example.com/a.png"
        ));
        assert!(!is_allowed_image_url("https://127.0.0.1/a.png"));
        assert!(!is_allowed_image_url(
            "https://upload-os-bbs.hoyolab.com/a.png\r\nX-Inject: 1"
        ));

        let loopback_base = "http://127.0.0.1:41234";
        assert!(is_allowed_image_url_for_base(
            "http://127.0.0.1:41234/img.png",
            loopback_base
        ));
        assert!(!is_allowed_image_url_for_base(
            "http://127.0.0.1:9999/img.png",
            loopback_base
        ));
        assert!(!is_allowed_image_url_for_base(
            "http://127.0.0.1:41234/img.png",
            API_BASE
        ));
        assert!(!is_allowed_image_url_for_base(
            "http://evil.example.com/img.png",
            loopback_base
        ));
        assert!(!is_allowed_image_url_for_base(
            "https://evil.example.com/img.png",
            loopback_base
        ));
    }

    #[test]
    fn mock_http_empty_image_falls_back_to_zh_ja_image_only_and_rejects_disallowed_hosts() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        let server = MockHttpServer::start(move |addr, target| {
            seen_srv.lock().unwrap().push(target.to_owned());
            if target.starts_with("/v1/map/point/info") && target.contains("point_id=3001") {
                if target.contains("lang=zh-cn") {
                    json_response(json!({
                        "retcode": 0,
                        "data": {
                            "info": {
                                "content": "中文说明不应进入HUD",
                                "img": format!("http://{addr}/snez_zh.png")
                            }
                        }
                    }))
                } else {
                    json_response(json!({
                        "retcode": 0,
                        "data": { "info": { "content": "", "img": "", "url_list": [] } }
                    }))
                }
            } else if target.starts_with("/v1/map/point/info") && target.contains("point_id=3002") {
                if target.contains("lang=en-us") {
                    json_response(json!({
                        "retcode": 0,
                        "data": { "info": { "content": "<p>Open the mechanism on the left</p>", "img": "" } }
                    }))
                } else if target.contains("lang=zh-cn") {
                    json_response(json!({
                        "retcode": 0,
                        "data": {
                            "info": {
                                "content": "恶意链接",
                                "img": "https://evil.example.com/steal.png",
                                "url_list": ["https://upload-os-bbs.hoyolab.com@evil.example.com/bypass.png"]
                            }
                        }
                    }))
                } else if target.contains("lang=ja-jp") {
                    json_response(json!({
                        "retcode": 0,
                        "data": {
                            "info": {
                                "content": "日本語説明",
                                "img": format!("http://{addr}/snez_ja.png")
                            }
                        }
                    }))
                } else {
                    json_response(json!({
                        "retcode": 0,
                        "data": { "info": { "content": "", "img": "" } }
                    }))
                }
            } else if target == "/snez_zh.png" {
                (200, "image/png", b"SNEZ_ZH_IMG".to_vec())
            } else if target == "/snez_ja.png" {
                (200, "image/png", b"SNEZ_JA_IMG".to_vec())
            } else {
                (404, "text/plain", b"not found".to_vec())
            }
        });

        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            api_base: server.base_url(),
            ..Default::default()
        });

        // Tier 1 (en-us) empty -> Tier 2 (zh-cn) image-only (no CJK text!).
        let g1 = fetcher.fetch_sync("3001", 2, Some("en"));
        assert!(g1.ok);
        assert!(
            g1.description.is_empty(),
            "must never inject zh-cn text into the HUD"
        );
        assert_eq!(g1.image_url, format!("{}/snez_zh.png", server.base_url()));
        assert_eq!(g1.image_bytes.as_deref(), Some(b"SNEZ_ZH_IMG".as_slice()));
        assert_eq!(g1.lang, "en-us");
        {
            let hits = seen.lock().unwrap();
            assert_eq!(hits.len(), 3);
            assert!(hits.iter().all(|h| !h.contains("/v1/map/comment/list")));
            assert!(hits[0].contains("lang=en-us"));
            assert!(hits[1].contains("lang=zh-cn"));
            assert_eq!(hits[2], "/snez_zh.png");
        }

        // en-us text preserved, zh-cn evil hosts rejected -> ja-jp allowlisted screenshot borrowed.
        seen.lock().unwrap().clear();
        let g2 = fetcher.fetch_sync("3002", 2, Some("en"));
        assert!(g2.ok);
        assert_eq!(g2.description, "Open the mechanism on the left");
        assert_eq!(g2.image_url, format!("{}/snez_ja.png", server.base_url()));
        assert_eq!(g2.image_bytes.as_deref(), Some(b"SNEZ_JA_IMG".as_slice()));
        assert_eq!(g2.lang, "en-us");
        {
            let hits = seen.lock().unwrap();
            assert_eq!(hits.len(), 4);
            assert!(hits[1].contains("lang=zh-cn"));
            assert!(hits[2].contains("lang=ja-jp"));
            assert_eq!(hits[3], "/snez_ja.png");
        }
    }

    #[test]
    fn third_party_provider_inline_guide_ssrf_allowlist_and_async_fetch() {
        assert!(is_allowed_provider_image_url(
            "https://assets.yuanshen.site/images/560.jpg"
        ));
        assert!(is_allowed_provider_image_url(
            "https://game-cdn.appsample.com/gim/images/123.jpg"
        ));
        assert!(!is_allowed_provider_image_url(
            "http://assets.yuanshen.site/images/560.jpg"
        ));
        assert!(!is_allowed_provider_image_url(
            "https://127.0.0.1/evil.png"
        ));
        assert!(!is_allowed_provider_image_url(
            "https://evil.example.com/assets.yuanshen.site/a.png"
        ));

        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_bytes: Some(Arc::new(|url| {
                assert_eq!(url, "https://assets.yuanshen.site/images/560.jpg");
                Ok(b"KY_IMG_OK".to_vec())
            })),
            ..Default::default()
        });
        assert!(!PinGuideFetcher::is_fetchable_id("kongying:560"));
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(fetcher.request_inline_guide(
            "kongying:560",
            "<b>Under the bridge</b>",
            "https://assets.yuanshen.site/images/560.jpg",
            move |g| {
                let _ = tx.send(g);
            },
            Some("en"),
        ));
        let g = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(g.ok);
        assert_eq!(g.description, "Under the bridge");
        assert_eq!(g.image_bytes.as_deref(), Some(b"KY_IMG_OK".as_slice()));
        assert!(fetcher.get_cached("kongying:560", Some("en")).is_some());
        fetcher.stop();
    }

    #[test]
    fn guide_provider_trait_delegates_cleanly() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|url| {
                if url.contains("/v1/map/point/info") && url.contains("lang=en-us") {
                    Ok(json!({
                        "retcode": 0,
                        "data": { "info": { "content": "<b>Provider</b> tip", "img": "" } }
                    }))
                } else {
                    Ok(json!({
                        "retcode": 0,
                        "data": { "info": { "content": "", "img": "" } }
                    }))
                }
            })),
            ..Default::default()
        });

        let provider: &dyn GuideProvider = &fetcher;
        assert_eq!(provider.provider_name(), "hoyolab");
        assert!(provider.is_fetchable("4001"));
        assert!(!provider.is_fetchable("bad_pin"));
        assert!(provider.get_cached("4001", Some("en")).is_none());

        let sync_guide = provider.fetch_guide("4001", 2, Some("en"));
        assert!(sync_guide.ok);
        assert_eq!(sync_guide.description, "Provider tip");
        assert_eq!(sync_guide.lang, "en-us");

        let (tx, rx) = std::sync::mpsc::channel();
        assert!(provider.request_guide(
            "4001",
            2,
            Box::new(move |g| {
                let _ = tx.send(g);
            }),
            Some("en")
        ));
        let async_guide = rx.recv_timeout(Duration::from_secs(3)).expect("async guide");
        assert!(async_guide.ok);
        assert_eq!(async_guide.description, "Provider tip");
        assert!(provider.get_cached("4001", Some("en")).is_some());
        assert!(!provider.is_loading("4001", Some("en")));
    }

    #[test]
    fn pin_icon_cache_lazy_zero_threads_and_disk_hit_plus_ssrf_guard() {
        let dir = std::env::temp_dir().join(format!(
            "gh_pin_icon_cache_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let catalog = Arc::new(HoYoLABLabelCatalog::new());
        let cache = PinIconCache::new(dir.clone(), catalog, Duration::from_secs(2));

        // Zero threads spawned until async request is made.
        assert!(!cache.has_active_worker());
        assert!(cache.get_cached_bytes(2, 42).is_none());

        // Valid PNG magic on disk returns immediately with zero worker threads.
        let png_stub = b"\x89PNG\r\n\x1a\nFAKE_ICON_BYTES".to_vec();
        std::fs::write(cache.icon_path(2, 42), &png_stub).unwrap();
        assert_eq!(cache.get_cached_bytes(2, 42).as_deref(), Some(png_stub.as_slice()));
        assert!(!cache.has_active_worker());

        // Invalid / corrupt payload is rejected cleanly.
        std::fs::write(cache.icon_path(2, 43), b"<html>nope</html>").unwrap();
        assert!(cache.get_cached_bytes(2, 43).is_none());

        // Official HoYoLAB MarkerUiAsset catalog: every URL passes strict SSRF allowlist & round-trips keys.
        assert_eq!(MarkerUiAsset::ALL.len(), 10);
        for &asset in MarkerUiAsset::ALL {
            assert_eq!(MarkerUiAsset::from_key(asset.key()), Some(asset));
            assert!(
                is_allowed_image_url(asset.url()),
                "official asset {} must pass image URL allowlist",
                asset.key()
            );
        }
        assert_eq!(MarkerUiAsset::from_key("../evil"), None);
        assert!(cache.get_ui_asset_bytes(MarkerUiAsset::BgNormal).is_none());
        std::fs::write(cache.ui_asset_path(MarkerUiAsset::BgNormal), &png_stub).unwrap();
        assert_eq!(
            cache.get_ui_asset_bytes(MarkerUiAsset::BgNormal).as_deref(),
            Some(png_stub.as_slice())
        );
        assert!(!cache.has_active_worker());

        cache.stop();
        assert!(!cache.has_active_worker());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_pin_guide_label_catalog_and_icon_cache_make_zero_requests() {
        use std::sync::atomic::AtomicUsize;

        let json_calls = Arc::new(AtomicUsize::new(0));
        let bytes_calls = Arc::new(AtomicUsize::new(0));
        let jc1 = Arc::clone(&json_calls);
        let bc1 = Arc::clone(&bytes_calls);

        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            offline: true,
            fetch_json: Some(Arc::new(move |_url| {
                jc1.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(json!({"retcode": 0, "data": {"info": {"content": "x", "img": ""}}}))
            })),
            fetch_bytes: Some(Arc::new(move |_url| {
                bc1.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(vec![1, 2, 3, 4])
            })),
            ..Default::default()
        });
        assert!(fetcher.is_offline());

        let (tx, _rx) = std::sync::mpsc::channel();
        assert!(!fetcher.request("12345", 2, move |g| { let _ = tx.send(g); }, Some("en")));
        assert!(!fetcher.is_loading("12345", Some("en")));
        assert!(!fetcher.request_inline_guide(
            "appsample:9",
            "desc",
            "https://game-cdn.appsample.com/x.png",
            |_| {},
            Some("en"),
        ));
        let sync_res = fetcher.fetch_sync("12345", 2, Some("en"));
        assert!(!sync_res.ok);

        // Text-only inline registration still works offline with zero HTTP calls.
        fetcher.register_inline_guide("appsample:9", "<b>Local</b> tip", "", Some("en"));
        let cached = fetcher.get_cached("appsample:9", Some("en")).expect("inline cached");
        assert_eq!(cached.description, "Local tip");

        let jc2 = Arc::clone(&json_calls);
        let catalog = Arc::new(HoYoLABLabelCatalog::with_config(LabelCatalogConfig {
            offline: true,
            fetch_json: Some(Arc::new(move |_url| {
                jc2.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(json!({"retcode": 0, "data": {"tree": []}}))
            })),
            ..Default::default()
        }));
        assert!(catalog.fetch_sync(2, Some("en")).is_err());
        catalog.prefetch(2, Some("en"));
        assert!(catalog.get_label(2, Some(44), Some("en")).is_none());
        assert!(catalog.get_icon_url(2, 44).is_none());

        let dir = std::env::temp_dir().join(format!(
            "gh_pin_icon_offline_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let icon_cache = PinIconCache::new_offline(dir.clone(), catalog, Duration::from_secs(1));
        icon_cache.request_icon_async(2, 44);
        icon_cache.request_ui_asset_async(MarkerUiAsset::BgNormal);
        assert!(icon_cache.get_or_fetch_icon_bytes_sync(2, 44).is_none());
        assert!(icon_cache.get_or_fetch_ui_asset_bytes_sync(MarkerUiAsset::BgNormal).is_none());
        assert!(!icon_cache.has_active_worker());

        assert_eq!(json_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(bytes_calls.load(AtomicOrdering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn namespaced_and_non_numeric_pin_ids_never_hit_hoyolab_network() {
        let json_calls = Arc::new(AtomicUsize::new(0));
        let jc = Arc::clone(&json_calls);

        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(move |_url| {
                jc.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(json!({
                    "retcode": 0,
                    "data": {
                        "info": {
                            "content": "HoYoLAB tip",
                            "img": "https://upload-os-bbs.hoyoverse.com/tip.png"
                        }
                    }
                }))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(b"PNG_OK".to_vec()))),
            ..Default::default()
        });
        let provider: &dyn GuideProvider = &fetcher;

        for invalid_id in [
            "appsample:7201",
            "kongying:777",
            "custom:1",
            "",
            "   ",
            "abc",
            "123abc",
            "-42",
            "12.34",
            "123:456",
        ] {
            assert!(
                !PinGuideFetcher::is_fetchable_id(invalid_id),
                "expected is_fetchable_id({invalid_id:?}) == false"
            );
            assert!(
                !provider.is_fetchable(invalid_id),
                "expected provider.is_fetchable({invalid_id:?}) == false"
            );
            assert!(
                !fetcher.request(invalid_id, 2, |_| {}, Some("en")),
                "fetcher.request({invalid_id:?}) must return false"
            );
            assert!(
                !provider.request_guide(invalid_id, 2, Box::new(|_| {}), Some("en")),
                "provider.request_guide({invalid_id:?}) must return false"
            );
            let g = fetcher.fetch_sync(invalid_id, 2, Some("en"));
            assert!(!g.ok, "fetcher.fetch_sync({invalid_id:?}) must not succeed");
            assert_eq!(g.pin_id, invalid_id);
            assert!(g.description.is_empty() && g.image_bytes.is_none());
            let g = provider.fetch_guide(invalid_id, 2, Some("en"));
            assert!(!g.ok, "provider.fetch_guide({invalid_id:?}) must not succeed");
        }
        assert_eq!(
            json_calls.load(AtomicOrdering::SeqCst),
            0,
            "namespaced/non-numeric IDs must trigger 0 HoYoLAB network calls via request_guide, fetch_sync or fetch_guide"
        );

        // Pure-digit HoYoLAB IDs are fetchable and perform the HoYoLAB call when fetched.
        for valid_id in ["1", "42", "107596", " 999 "] {
            assert!(
                PinGuideFetcher::is_fetchable_id(valid_id),
                "expected is_fetchable_id({valid_id:?}) == true"
            );
            assert!(provider.is_fetchable(valid_id));
        }
        let g = provider.fetch_guide("107596", 2, Some("en"));
        assert!(g.ok);
        assert_eq!(g.description, "HoYoLAB tip");
        assert_eq!(json_calls.load(AtomicOrdering::SeqCst), 1);

        fetcher.stop();
    }

    #[test]
    fn allowed_provider_image_domains_exhaustive_ssrf_allow_and_deny() {
        assert_eq!(
            ALLOWED_PROVIDER_IMAGE_DOMAINS,
            &[
                "hoyoverse.com",
                "hoyolab.com",
                "mihoyo.com",
                "assets.yuanshen.site",
                "tiles.yuanshen.site",
                "oss.yuanshen.site",
                "game-cdn.appsample.com",
                "media.mapgenie.io",
                "assets.gamedot.org",
            ]
        );

        // Every allowlisted domain and valid subdomain over HTTPS must be accepted;
        // every plain HTTP variant must be rejected.
        for &domain in ALLOWED_PROVIDER_IMAGE_DOMAINS {
            let exact = format!("https://{domain}/img/pin.png");
            let sub = format!("https://cdn.{domain}/img/pin.webp?v=2");
            let http = format!("http://{domain}/img/pin.png");
            assert!(is_allowed_provider_image_url(&exact), "must accept {exact}");
            assert!(is_allowed_provider_image_url(&sub), "must accept {sub}");
            assert!(!is_allowed_provider_image_url(&http), "must reject {http}");
        }

        // SSRF, IP literals, suffix spoofs, userinfo tricks, non-HTTPS schemes, ports, control chars.
        let rejected = [
            "",
            "   ",
            "https://127.0.0.1/a.png",
            "https://[::1]/a.png",
            "https://169.254.169.254/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/internal.png",
            "https://evil-appsample.com/a.png",
            "https://evil-game-cdn.appsample.com/a.png",
            "https://yuanshen.site.evil.com/a.png",
            "https://assets.yuanshen.site.evil.com/a.png",
            "https://media.mapgenie.io.evil.com/a.png",
            "https://assets.gamedot.org.evil.com/a.png",
            "https://not-hoyolab.com/a.png",
            "https://appsample.com@evil.com/a.png",
            "https://game-cdn.appsample.com@evil.com/a.png",
            "https://assets.yuanshen.site:443@evil.com/a.png",
            "https://assets.yuanshen.site\\@evil.com/a.png",
            "https://assets.yuanshen.site:8443/a.png",
            "https://.assets.yuanshen.site/a.png",
            "file:///C:/Windows/win.ini",
            "file://assets.yuanshen.site/a.png",
            "data:image/png;base64,iVBORw0KGgo=",
            "javascript:void(0)",
            "ftp://assets.yuanshen.site/a.png",
            "https://assets.yuanshen.site/a.png\r\nX-Inject: 1",
        ];
        for url in rejected {
            assert!(
                !is_allowed_provider_image_url(url),
                "must reject untrusted/SSRF URL: {url:?}"
            );
        }
    }

    #[test]
    fn kongying_image_only_guide_loads_from_oss() {
        // Marker 1288 in tests/fixtures/providers/kongying_state.json, without its text.
        let pin_id = "kongying:1288";
        let url = concat!(
            "https://oss.yuanshen.site/kyjg/2024-12-14/",
            "d5352ac95226005d9c5ef2c3d56aa669c244ef214a9e16fafa8471c35f951ed3.png"
        );
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_bytes: Some(Arc::new(move |requested| {
                assert_eq!(requested, url);
                Ok(png_bytes(32, 32))
            })),
            ..Default::default()
        });

        let guide = fetcher.load_inline_override(pin_id, "", url);
        assert!(guide.ok);
        assert!(guide.description.is_empty());
        assert_eq!(guide.image_url, url);
        assert!(guide.image_bytes.is_some());

        let native = wait_guide(|cb| fetcher.request_inline_guide(pin_id, "", url, cb, None));
        assert!(native.ok);
        assert!(native.description.is_empty());
        assert_eq!(native.image_bytes, guide.image_bytes);
        fetcher.stop();
    }

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(w, h))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn community_fetcher(json_calls: Arc<AtomicUsize>) -> PinGuideFetcher {
        PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_json: Some(Arc::new(move |url| {
                json_calls.fetch_add(1, Ordering::SeqCst);
                assert!(url.starts_with("https://cache-v2.lemonapi.com/comments/v2?"), "{url}");
                assert!(url.contains("collection=o17&docId=900"), "{url}");
                Ok(json!({"data": {
                    "summary": {"content": "Behind the crates."},
                    "comments": [
                        {"content": "my favourite character", "lang": "en", "vote": 90, "image": "/gim/comments/o17/900/banner.jpg"},
                        {"content": "behind the crates", "lang": "en", "vote": 80, "image": "/gim/comments/o17/900/good1.jpg"},
                        {"content": "lol", "lang": "en", "vote": 70, "image": "/gim/comments/o17/900/tiny.jpg"},
                        {"content": "here", "lang": "en", "vote": 60, "image": "/gim/comments/o17/900/broken.jpg"},
                        {"content": "next to the stairs", "lang": "en", "vote": 50, "image": "/gim/comments/o17/900/good2.jpg"}
                    ]
                }}))
            })),
            fetch_bytes: Some(Arc::new(|url| {
                if url.ends_with("/banner.jpg") {
                    Ok(png_bytes(800, 200))
                } else if url.ends_with("/tiny.jpg") {
                    Ok(png_bytes(250, 154))
                } else if url.ends_with("/broken.jpg") {
                    Err("HTTP 503".to_owned())
                } else {
                    Ok(png_bytes(1280, 720))
                }
            })),
            ..Default::default()
        })
    }

    #[test]
    fn comment_cursor_visits_every_index_before_wrapping() {
        assert_eq!(step_comment(None, 0, false), None);
        assert_eq!(step_comment(Some(usize::MAX), 0, true), None);
        for len in 1..=100 {
            assert_eq!(step_comment(Some(usize::MAX), len, false), Some(0));
            assert_eq!(step_comment(Some(len), len, false), Some(0));
            for i in 0..len {
                assert_eq!(step_comment(Some(i), len, true), Some(0));
            }
            let first = step_comment(None, len, false);
            assert_eq!(first, Some(0));
            let mut cursor = first;
            let mut seen = vec![false; len];
            for _ in 0..len {
                let i = cursor.expect("nonempty ring");
                assert!(i < len && !seen[i]);
                seen[i] = true;
                cursor = step_comment(cursor, len, false);
            }
            assert!(seen.into_iter().all(|visited| visited));
            assert_eq!(cursor, first);
        }
    }

    #[test]
    #[ignore]
    fn bench_comment_cycling_of_100() {
        use std::{hint::black_box, time::Instant};

        const COMMENTS: usize = 100;
        const STEPS_PER_SAMPLE: usize = 10_000;
        let len = black_box(COMMENTS);
        let reset = black_box(false);
        let mut cursor_samples = Vec::with_capacity(101);
        for _ in 0..101 {
            let mut cursor = Some(0);
            let start = Instant::now();
            for _ in 0..STEPS_PER_SAMPLE {
                cursor = step_comment(black_box(cursor), len, reset);
            }
            black_box(cursor);
            cursor_samples.push(start.elapsed().as_nanos());
            assert_eq!(cursor, Some(0));
        }
        cursor_samples.sort_unstable();
        let cursor_median =
            cursor_samples[cursor_samples.len() / 2] as f64 / STEPS_PER_SAMPLE as f64;
        println!("100-comment cursor median: {cursor_median:.2} ns/step");

        let image = png_bytes(1280, 720);
        let memory_image = image.clone();
        let comments: Vec<_> = (0..COMMENTS)
            .map(|i| {
                json!({"content": format!("Readable comment {i}"), "lang": "en", "vote": i,
                       "image": "/gim/comments/o17/900/guide.png"})
            })
            .collect();
        let page = json!({"data": {"comments": comments}});
        let json_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&json_calls);
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_json: Some(Arc::new(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(page.clone())
            })),
            fetch_bytes: Some(Arc::new(move |_| Ok(memory_image.clone()))),
            ..Default::default()
        });
        let pid = "appsample:900";
        fetcher.register_community_source(pid, CommunitySource::appsample("o17", "900").unwrap());
        let check_card = |card: PinGuide, index: usize| {
            assert!(card.ok);
            assert_eq!(card.suggestion, Some((index + 1, COMMENTS)));
            assert_eq!(
                card.description,
                format!("Readable comment {}", COMMENTS - 1 - index)
            );
            assert!(card.image_url.ends_with("/gim/comments/o17/900/guide.png"));
            assert_eq!(card.image_bytes.as_deref(), Some(image.as_slice()));
        };
        check_card(
            wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None)),
            0,
        );

        // Queue to card-ready callback, including worker wakeup, cache updates, and
        // image handling but excluding network, UI rendering, and receiver wakeup.
        let (tx, rx) = std::sync::mpsc::channel();
        let mut warm_samples = Vec::with_capacity(1001);
        for step in 1..=COMMENTS + 1001 {
            let tx = tx.clone();
            let start = Instant::now();
            assert_eq!(
                fetcher.next_community_suggestion(
                    pid,
                    move |card| {
                        let elapsed = start.elapsed().as_nanos();
                        tx.send((elapsed, card)).unwrap();
                    },
                    None,
                ),
                NextSuggestion::Queued
            );
            let (elapsed, card) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            check_card(card, step % COMMENTS);
            if step > COMMENTS {
                warm_samples.push(elapsed);
            }
        }
        fetcher.stop();
        assert_eq!(json_calls.load(Ordering::SeqCst), 1);
        warm_samples.sort_unstable();
        println!(
            "100-comment warm Alt+N median (memory-backed images): {} ns",
            warm_samples[warm_samples.len() / 2]
        );
    }

    #[test]
    fn community_guide_keeps_text_when_screenshot_is_rejected() {
        let fetcher = community_fetcher(Arc::new(AtomicUsize::new(0)));
        let pid = "appsample:900";
        fetcher.register_community_source(pid, CommunitySource::appsample("o17", "900").unwrap());
        let first = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(first.suggestion, Some((2, 5)));
        let guide = wait_guide(|cb| {
            fetcher.prev_community_suggestion(pid, "", "", cb, None) == NextSuggestion::Queued
        });
        assert_eq!(guide.description, "my favourite character");
        assert!(guide.image_url.is_empty());
        assert_eq!(guide.suggestion, Some((1, 5)));
    }

    fn wait_guide(f: impl FnOnce(Box<dyn FnOnce(PinGuide) + Send>) -> bool) -> PinGuide {
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(f(Box::new(move |g| {
            let _ = tx.send(g);
        })));
        rx.recv_timeout(Duration::from_secs(5)).expect("guide")
    }

    #[test]
    fn community_guide_cycles_text_and_surviving_images_without_refetching() {
        let json_calls = Arc::new(AtomicUsize::new(0));
        let fetcher = community_fetcher(Arc::clone(&json_calls));
        let pid = "appsample:900";
        assert!(!fetcher.request_community_guide(pid, "", "", |_| {}, None));
        assert_eq!(
            fetcher.next_community_suggestion(pid, |_| {}, None),
            NextSuggestion::Unavailable
        );
        fetcher.register_community_source(pid, CommunitySource::appsample("o17", "900").unwrap());
        let first = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(first.suggestion, Some((2, 5)));
        let next = || {
            wait_guide(|cb| {
                fetcher.next_community_suggestion(pid, cb, None) == NextSuggestion::Queued
            })
        };
        for (index, description, suffix) in [
            (3, "lol", None),
            (4, "here", None),
            (5, "next to the stairs", Some("/good2.jpg")),
            (1, "my favourite character", None),
            (2, "behind the crates", Some("/good1.jpg")),
        ] {
            let guide = next();
            assert_eq!(guide.description, description);
            assert_eq!(guide.suggestion, Some((index, 5)));
            assert_eq!(fetcher.community_position(pid, None), guide.suggestion);
            if index == 4 {
                // The 503 card is incomplete: it is shown but not cached.
                assert_ne!(
                    fetcher.get_cached(pid, None).and_then(|g| g.suggestion),
                    guide.suggestion
                );
            } else {
                assert_eq!(
                    fetcher.get_cached(pid, None).unwrap().suggestion,
                    guide.suggestion
                );
            }
            if let Some(suffix) = suffix {
                assert!(guide.image_url.ends_with(suffix));
                assert!(guide.image_bytes.is_some());
            } else {
                assert!(guide.image_url.is_empty());
            }
        }
        assert_eq!(next().suggestion, Some((3, 5)));
        fetcher.reset_community_position(pid);
        assert_eq!(fetcher.community_position(pid, None), None);
        assert!(fetcher.get_cached(pid, None).is_none());
        assert_eq!(next().description, first.description);
        assert_eq!(json_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn community_first_visit_picks_the_first_accepted_image_without_reordering_votes() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"content": "Top text", "lang": "en", "vote": 300},
                    {"image": "/gim/comments/o3/5/image.png", "vote": 100}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(png_bytes(640, 360)))),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let first = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(first.suggestion, Some((2, 2)));
        assert!(first.image_bytes.is_some());
        let next = wait_guide(|cb| {
            fetcher.next_community_suggestion(pid, cb, None) == NextSuggestion::Queued
        });
        assert_eq!(next.suggestion, Some((1, 2)));
        assert_eq!(next.description, "Top text");
    }

    #[test]
    fn square_comment_image_reaches_the_guide() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"image": "/gim/comments/o3/5/image.png"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(png_bytes(1080, 1080)))),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert!(guide.image_bytes.is_some());
    }

    #[test]
    fn rejected_image_only_comment_is_removed_before_counting_the_next_card() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"image": "/gim/comments/o3/5/image.jpg"},
                    {"content": "By the door", "lang": "en"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(png_bytes(32, 32)))),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "By the door");
        assert_eq!(guide.suggestion, Some((1, 1)));
        assert_eq!(fetcher.next_community_suggestion(pid, |_| {}, None), NextSuggestion::Single);
    }

    #[test]
    fn transient_image_only_comment_is_retried_on_the_next_cycle() {
        let calls = AtomicUsize::new(0);
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"image": "/gim/comments/o3/5/image.jpg"},
                    {"content": "By the door", "lang": "en"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(move |_| {
                // Fails the first attempt and its in-request retry.
                if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err("unavailable".to_owned())
                } else {
                    Ok(png_bytes(640, 360))
                }
            })),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "By the door");
        assert_eq!(guide.suggestion, Some((2, 2)));
        let guide = wait_guide(|cb| {
            fetcher.next_community_suggestion(pid, cb, None) == NextSuggestion::Queued
        });
        assert_eq!(guide.suggestion, Some((1, 2)));
        assert!(guide.image_bytes.is_some());
    }

    #[test]
    fn transient_image_failure_shows_text_and_retries_the_single_comment() {
        let calls = AtomicUsize::new(0);
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"content": "By the door", "lang": "en", "image": "/gim/comments/o3/5/image.jpg"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(move |_| {
                // Fails the first attempt and its in-request retry.
                if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err("unavailable".to_owned())
                } else {
                    Ok(png_bytes(640, 360))
                }
            })),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "By the door");
        assert!(guide.image_url.is_empty());
        assert!(guide.image_bytes.is_none());
        // The incomplete text-only guide must not be cached: the pin is requested again.
        assert!(fetcher.get_cached(pid, None).is_none());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.suggestion, Some((1, 1)));
        assert_eq!(guide.description, "By the door");
        assert!(guide.image_bytes.is_some());
        assert!(fetcher.get_cached(pid, None).is_some());
        assert_eq!(
            fetcher.next_community_suggestion(pid, |_| {}, None),
            NextSuggestion::Single
        );
    }

    fn single_image_comment_fetcher(
        fetch: impl Fn(&str) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    ) -> PinGuideFetcher {
        PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"content": "By the door", "lang": "en", "image": "/gim/comments/o3/5/image.jpg"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(fetch)),
            ..Default::default()
        })
    }

    #[test]
    fn image_download_is_retried_once_within_one_request() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let fetcher = single_image_comment_fetcher(move |_| {
            if hook_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("connection reset".to_owned())
            } else {
                Ok(png_bytes(640, 360))
            }
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert!(guide.image_bytes.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(fetcher.get_cached(pid, None).is_some());
    }

    #[test]
    fn empty_image_body_is_retried_within_one_request() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let fetcher = single_image_comment_fetcher(move |_| {
            if hook_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Vec::new())
            } else {
                Ok(png_bytes(640, 360))
            }
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert!(guide.image_bytes.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn single_card_image_failure_recovers_via_next_suggestion() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let fetcher = single_image_comment_fetcher(move |_| {
            // Fails the first attempt and its in-request retry.
            if hook_calls.fetch_add(1, Ordering::SeqCst) < 2 {
                Err("unavailable".to_owned())
            } else {
                Ok(png_bytes(640, 360))
            }
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert!(guide.image_bytes.is_none());
        let guide = wait_guide(|cb| {
            fetcher.next_community_suggestion(pid, cb, None) == NextSuggestion::Queued
        });
        assert_eq!(guide.suggestion, Some((1, 1)));
        assert!(guide.image_bytes.is_some());
        assert_eq!(
            fetcher.next_community_suggestion(pid, |_| {}, None),
            NextSuggestion::Single
        );
    }

    #[test]
    fn failed_card_image_invalidates_previous_cached_card_so_reload_requests_it() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"content": "First", "lang": "en", "image": "/gim/comments/o3/5/image.jpg"},
                    {"content": "Second", "lang": "en", "image": "/gim/comments/o3/5/image2.jpg"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(move |url| {
                // The second card's image fails twice (attempt + retry), then recovers.
                if url.contains("image2") && hook_calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err("unavailable".to_owned())
                } else {
                    Ok(png_bytes(640, 360))
                }
            })),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "First");
        let guide = wait_guide(|cb| {
            fetcher.next_community_suggestion(pid, cb, None) == NextSuggestion::Queued
        });
        assert_eq!(guide.description, "Second");
        assert!(guide.image_bytes.is_none());
        // The stale first card must not stay cached for the reload path.
        assert!(fetcher.get_cached(pid, None).is_none());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "Second");
        assert_eq!(guide.suggestion, Some((2, 2)));
        assert!(guide.image_bytes.is_some());
    }

    #[test]
    fn image_download_http_4xx_is_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let fetcher = single_image_comment_fetcher(move |_| {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            Err("HTTP 404 Not Found".to_owned())
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "By the door");
        assert!(guide.image_bytes.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn community_summary_fallback_has_no_position() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"summary": {"content": "On the roof."}, "comments": []}}))
            })),
            fetch_bytes: Some(Arc::new(|_| Err("no images expected".to_owned()))),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let guide = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(guide.description, "On the roof.");
        assert_eq!(guide.suggestion, None);
        assert_eq!(
            fetcher.next_community_suggestion(pid, |_| {}, None),
            NextSuggestion::Unavailable
        );
    }

    const KONGYING_DESCRIPTION: &str =
        "在此处击败【丘丘人】解锁【精致的宝箱】\n内有【原石×2、风之印×3】、【冒险阅历+30】";

    #[test]
    fn kongying_chinese_only_guide_is_cached_in_english_ui() {
        let fetcher = PinGuideFetcher::new_offline(Arc::new(|| "en".to_owned()));
        let pin_id = "kongying:1288";
        fetcher.register_inline_guide(pin_id, KONGYING_DESCRIPTION, "", None);
        let guide = fetcher.get_cached(pin_id, None).expect("text-only guide");
        assert!(guide.ok);
        assert_eq!(guide.description, KONGYING_DESCRIPTION);
        assert!(guide.image_url.is_empty());
    }

    #[test]
    fn kongying_chinese_only_override_keeps_provider_text() {
        let fetcher = PinGuideFetcher::new_offline(Arc::new(|| "en".to_owned()));
        let guide = fetcher.load_inline_override("kongying:1288", KONGYING_DESCRIPTION, "");
        assert!(guide.ok);
        assert_eq!(guide.description, KONGYING_DESCRIPTION);
        assert!(guide.image_url.is_empty());
    }

    #[test]
    fn kongying_inline_image_job_keeps_provider_text() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_bytes: Some(Arc::new(|_| Ok(png_bytes(32, 32)))),
            ..Default::default()
        });
        let guide = wait_guide(|cb| {
            fetcher.request_inline_guide(
                "kongying:1288",
                KONGYING_DESCRIPTION,
                "https://oss.yuanshen.site/kyjg/guide.png",
                cb,
                None,
            )
        });
        assert!(guide.image_bytes.is_some());
        assert_eq!(guide.description, KONGYING_DESCRIPTION);
        fetcher.stop();
    }

    #[test]
    fn appsample_inline_text_follows_hoyolab_language_rule() {
        let fetcher = PinGuideFetcher::new_offline(Arc::new(|| "en".to_owned()));
        fetcher.register_inline_guide("appsample:1", "宝箱在箱子后面", "", None);
        assert!(fetcher.get_cached("appsample:1", None).is_none());
        fetcher.register_inline_guide("appsample:2", "Chest behind the wooden crate", "", None);
        assert_eq!(
            fetcher.get_cached("appsample:2", None).unwrap().description,
            "Chest behind the wooden crate"
        );

        // A pin with a community source is left to the community job.
        fetcher.register_community_source("appsample:7", CommunitySource::appsample("o3", "7").unwrap());
        fetcher.register_inline_guide("appsample:7", "text", "", None);
        assert!(fetcher.get_cached("appsample:7", None).is_none());
    }

    #[test]
    fn comment_cursor_back_table_and_wrap() {
        assert_eq!(step_comment_back(None, 0, false), None);
        assert_eq!(step_comment_back(Some(0), 0, true), None);
        for len in 1..=100 {
            // No card shown / reset: previous shows the last comment.
            assert_eq!(step_comment_back(None, len, false), Some(len - 1));
            assert_eq!(step_comment_back(Some(0), len, true), Some(len - 1));
            // Stale cursor past the end: last comment.
            assert_eq!(step_comment_back(Some(len), len, false), Some(len - 1));
            assert_eq!(
                step_comment_back(Some(usize::MAX), len, false),
                Some(len - 1)
            );
            // Wrap from the first to the last.
            assert_eq!(step_comment_back(Some(0), len, false), Some(len - 1));
            for i in 1..len {
                assert_eq!(step_comment_back(Some(i), len, false), Some(i - 1));
            }
        }
    }

    #[test]
    fn comment_cursor_back_and_forward_are_inverse_and_in_range() {
        for len in 1..=64 {
            for i in 0..len {
                let fwd = step_comment(Some(i), len, false);
                assert_eq!(
                    step_comment_back(fwd, len, false),
                    Some(i),
                    "len {len} i {i}"
                );
                let back = step_comment_back(Some(i), len, false);
                assert!(back.is_some_and(|b| b < len));
                assert_eq!(step_comment(back, len, false), Some(i), "len {len} i {i}");
            }
            // len steps forward then len steps back returns to the start.
            let mut cursor = Some(0);
            for _ in 0..len {
                cursor = step_comment(cursor, len, false);
            }
            for _ in 0..len {
                cursor = step_comment_back(cursor, len, false);
            }
            assert_eq!(cursor, Some(0));
        }
    }

    #[test]
    fn prev_comment_wraps_and_inverts_next_without_refetching() {
        let json_calls = Arc::new(AtomicUsize::new(0));
        let fetcher = community_fetcher(Arc::clone(&json_calls));
        let pid = "appsample:900";
        assert_eq!(
            fetcher.prev_community_suggestion(pid, "", "", |_| {}, None),
            NextSuggestion::Unavailable
        );
        fetcher.register_community_source(pid, CommunitySource::appsample("o17", "900").unwrap());
        let first = wait_guide(|cb| fetcher.request_community_guide(pid, "", "", cb, None));
        assert_eq!(first.suggestion, Some((2, 5)));
        let prev = || {
            wait_guide(|cb| {
                fetcher.prev_community_suggestion(pid, "", "", cb, None) == NextSuggestion::Queued
            })
        };
        let next = || {
            wait_guide(|cb| {
                fetcher.next_community_suggestion(pid, cb, None) == NextSuggestion::Queued
            })
        };
        assert_eq!(prev().suggestion, Some((1, 5)));
        // 1 -> wraps to 5 (with image), then 4.
        let last = prev();
        assert_eq!(last.suggestion, Some((5, 5)));
        assert_eq!(last.description, "next to the stairs");
        assert!(last.image_url.ends_with("/good2.jpg") && last.image_bytes.is_some());
        assert_eq!(prev().suggestion, Some((4, 5)));
        // Next after Prev returns to the same card.
        let back = next();
        assert_eq!(back.suggestion, Some((5, 5)));
        assert_eq!(back.description, last.description);
        assert_eq!(fetcher.community_position(pid, None), Some((5, 5)));
        // Prev from "no card shown" (position reset) shows the last comment.
        fetcher.reset_community_position(pid);
        assert_eq!(prev().suggestion, Some((5, 5)));
        assert_eq!(json_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn prev_as_first_action_shows_the_last_comment() {
        let json_calls = Arc::new(AtomicUsize::new(0));
        let fetcher = community_fetcher(Arc::clone(&json_calls));
        let pid = "appsample:900";
        fetcher.register_community_source(pid, CommunitySource::appsample("o17", "900").unwrap());
        // No thread loaded yet: Prev must still queue and start from the last card.
        let last = wait_guide(|cb| {
            fetcher.prev_community_suggestion(pid, "", "", cb, None) == NextSuggestion::Queued
        });
        assert_eq!(last.suggestion, Some((5, 5)));
        assert_eq!(last.description, "next to the stairs");
        assert_eq!(json_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cold_prev_on_empty_thread_keeps_official_fallback() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            lang_getter: Arc::new(|| "en".to_owned()),
            fetch_json: Some(Arc::new(|_| Ok(json!({"data": {"comments": []}})))),
            fetch_bytes: Some(Arc::new(|_| Ok(png_bytes(1280, 720)))),
            ..Default::default()
        });
        let pid = "appsample:7";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "7").unwrap());
        let official_image = "https://game-cdn.appsample.com/gim/images/123.jpg";
        let guide = wait_guide(|cb| {
            fetcher.prev_community_suggestion(pid, "Official text", official_image, cb, None)
                == NextSuggestion::Queued
        });
        assert_eq!(guide.suggestion, None);
        assert_eq!(guide.description, "Official text");
        assert_eq!(guide.image_url, official_image);
        assert!(guide.image_bytes.is_some());
    }

    #[test]
    fn prev_removes_rejected_image_only_comment_walking_backwards() {
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"content": "A", "lang": "en"},
                    {"image": "/gim/comments/o3/5/image.jpg"},
                    {"content": "C", "lang": "en"}
                ]}}))
            })),
            fetch_bytes: Some(Arc::new(|_| Ok(png_bytes(32, 32)))),
            ..Default::default()
        });
        let pid = "appsample:5";
        fetcher.register_community_source(pid, CommunitySource::appsample("o3", "5").unwrap());
        let prev = || {
            wait_guide(|cb| {
                fetcher.prev_community_suggestion(pid, "", "", cb, None) == NextSuggestion::Queued
            })
        };
        let last = prev();
        assert_eq!(
            (last.description.as_str(), last.suggestion),
            ("C", Some((3, 3)))
        );
        // The rejected card is dropped and the walk continues backwards to "A".
        let back = prev();
        assert_eq!(
            (back.description.as_str(), back.suggestion),
            ("A", Some((1, 2)))
        );
    }
}
