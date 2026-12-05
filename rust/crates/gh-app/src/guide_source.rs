//! Transient guide-source overrides; the selected navigation pin stays native.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use gh_core::cross_map_import::HoyolabPointLite;
use gh_core::guide_cycle::{
    Avail, AvailMap, CycleState, FlashIntent, badge_position, cycle_next, cycle_resolved,
};
use gh_core::guide_xref::{GuideSource, find_counterpart, find_hoyolab_counterpart};
use gh_core::map_bridge::{CategoryRegistry, MatchOptions};
use gh_core::nav_controller::{NavPin, NavigationController, normalize_raw_nav_pin};
use gh_hud::nav_hud::{GuideOverride, HudPalette, guide_source_name};
use gh_net::community_guide::CommunitySource;
use gh_net::cross_map_service::{load_cached_hoyolab_points, refresh_hoyolab_points};
use gh_net::pin_guide::{NextSuggestion, PinGuide, PinGuideFetcher, Step};
use serde_json::{Value, json};

use crate::state::AppState;

const CANDIDATE_TTL: Duration = Duration::from_secs(120);
const NEGATIVE_TTL: Duration = Duration::from_secs(60);
// Longer than the extension's throttled re-push (up to 1.5 s); the wait is on a worker thread.
const CANDIDATE_WAIT: Duration = Duration::from_secs(3);

struct Candidates {
    target_id: String,
    map_id: i32,
    pins: Vec<NavPin>,
    community: HashMap<String, CommunitySource>,
    received_at: Instant,
}

#[derive(Default)]
pub struct GuideSourceState {
    target_id: Option<String>,
    // Restore the provider's original card when leaving a numbered native comment.
    native_preview: Option<(String, String)>,
    comment_feedback: bool,
    cycle: Option<(String, CycleState)>,
    // These maps are scoped to one target (at most three entries each).
    misses: [Option<Instant>; 3],
    defer_source: Option<GuideSource>,
    foreign: [Option<ForeignGuide>; 3],
    // Also tracks a comments-only lookup that has queued its initial card but not published it.
    foreign_comment_id: Option<String>,
    candidates: HashMap<GuideSource, Arc<Candidates>>,
    hoyo_pts: HashMap<i32, Arc<Vec<HoyolabPointLite>>>,
    generation: u64,
    // Running lookup workers: (target, source) -> generation of the newest press.
    in_flight: HashMap<(String, GuideSource), u64>,
}

impl GuideSourceState {
    fn clear(&mut self, keep_candidates_for: Option<&str>) {
        self.generation = self.generation.wrapping_add(1);
        self.cycle = None;
        self.target_id = keep_candidates_for.map(str::to_owned);
        self.misses = Default::default();
        self.defer_source = None;
        self.foreign = Default::default();
        self.candidates
            .retain(|_, entry| keep_candidates_for == Some(entry.target_id.as_str()));
    }

    /// Returns true when the caller must spawn a worker; otherwise the running worker
    /// for the same (target, source) adopts this press's generation.
    fn begin_lookup(&mut self, lookup: &Lookup) -> bool {
        self.in_flight
            .insert((lookup.target.id.clone(), lookup.source), lookup.generation)
            .is_none()
    }

    /// Returns true when the worker is done; false when a newer press arrived meanwhile
    /// and `lookup` now carries its generation, so the lookup must run again.
    fn finish_lookup(&mut self, lookup: &mut Lookup) -> bool {
        let key = (lookup.target.id.clone(), lookup.source);
        match self.in_flight.get(&key) {
            Some(&newest) if newest != lookup.generation => {
                lookup.generation = newest;
                false
            }
            _ => {
                self.in_flight.remove(&key);
                true
            }
        }
    }

    fn availability(&self, native: GuideSource, now: Instant) -> AvailMap {
        GuideSource::ALL.map(|source| {
            let index = source as usize;
            if source == native || self.foreign[index].is_some() {
                Avail::Yes
            } else if self.misses[index].is_some_and(|at| now.duration_since(at) < NEGATIVE_TTL) {
                Avail::No
            } else {
                Avail::Unknown
            }
        })
    }

    fn active_foreign_thread(&self) -> Option<(&str, &ForeignThread)> {
        let (_, cycle) = self.cycle.as_ref()?;
        if cycle.native == cycle.current || cycle.current != GuideSource::AppSample {
            return None;
        }
        let guide = self.foreign[GuideSource::AppSample as usize].as_ref()?;
        Some((&guide.preview.pin_id, guide.thread.as_deref()?))
    }

    fn candidates(&self, target: &NavPin, source: GuideSource) -> Option<Arc<Candidates>> {
        let entry = self.candidates.get(&source)?;
        (entry.target_id == target.id
            && entry.map_id == target.map_id
            && entry.received_at.elapsed() < CANDIDATE_TTL)
            .then(|| Arc::clone(entry))
    }
}

#[derive(Clone)]
struct Lookup {
    target: NavPin,
    source: GuideSource,
    generation: u64,
}

impl Lookup {
    fn is_current(&self, session: &GuideSourceState) -> bool {
        session.generation == self.generation
            && session
                .cycle
                .as_ref()
                .is_some_and(|(id, cycle)| *id == self.target.id && cycle.current == self.source)
    }
}

struct ForeignGuide {
    preview: PinGuide,
    thread: Option<Box<ForeignThread>>,
}

struct ForeignThread {
    source: CommunitySource,
    official_text: String,
    official_image: String,
}

enum Found {
    Guide(ForeignGuide),
    /// Definitive miss: negative-cached.
    Missing,
    /// Candidates never arrived in time: not cached, so the next press asks again.
    TimedOut,
    Offline,
}

impl AppState {
    fn guide_session(&self) -> MutexGuard<'_, GuideSourceState> {
        self.guide_source.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn sync_guide_source_target(
        &self,
        nav: &mut NavigationController,
        target: Option<&str>,
    ) {
        let mut session = self.guide_session();
        if session.target_id.as_deref() != target {
            self.reset_native_comments(nav, &mut session);
            session.clear(target);
            self.nav_hud.set_guide_override(None);
        }
    }

    /// Single close point for the guide card: any close also ends the guide-source session.
    pub(crate) fn toggle_guide(&self) -> bool {
        let opened = self.nav_hud.toggle_guide();
        if !opened {
            self.clear_guide_source();
        }
        opened
    }

    pub(crate) fn clear_guide_source(&self) {
        let mut nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut session = self.guide_session();
        self.reset_native_comments(&mut nav, &mut session);
        session.clear(None);
        self.nav_hud.set_guide_override(None);
    }

    pub(crate) fn show_native_comments(self: &Arc<Self>, target: &NavPin, step: Step) {
        let advance = step != Step::Reload;
        let mut nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.engine_active.load(Ordering::Acquire)
            || nav
                .current_target_peek()
                .is_none_or(|pin| pin.id != target.id)
        {
            return;
        }
        self.sync_guide_source_target(&mut nav, Some(&target.id));
        let mut session = self.guide_session();
        if advance && !self.nav_hud.is_guide_open() {
            self.nav_hud.set_guide_open(true, None);
        }
        let foreign = session
            .cycle
            .as_ref()
            .is_some_and(|(_, cycle)| cycle.native != cycle.current);
        let (pin_id, official_text, official_image) = if foreign {
            if !advance {
                return;
            }
            let Some((id, thread)) = session.active_foreign_thread() else {
                self.nav_flash("hud.flash.guide_single", HudPalette::Info, 2.2, &[]);
                return;
            };
            let args = (
                id.to_owned(),
                thread.official_text.clone(),
                thread.official_image.clone(),
            );
            let source = thread.source.clone();
            self.activate_foreign_thread(&mut session, &args.0, source);
            args
        } else {
            if !self.guide_fetcher.has_community_source(&target.id) {
                if advance {
                    self.nav_flash("hud.flash.guide_no_suggestions", HudPalette::Info, 2.2, &[]);
                }
                return;
            }
            let (text, image) = session
                .native_preview
                .clone()
                .unwrap_or_else(|| (target.description.clone(), target.image_url.clone()));
            (target.id.clone(), text, image)
        };
        let generation = session.generation;
        let on_done = || {
            let weak = Arc::downgrade(self);
            let target_id = target.id.clone();
            move |guide: PinGuide| {
                if let Some(state) = weak.upgrade() {
                    state.finish_comment(generation, &target_id, foreign, guide);
                }
            }
        };
        if advance {
            session.comment_feedback = true;
            let queued = if step == Step::Prev {
                self.guide_fetcher.prev_community_suggestion(
                    &pin_id,
                    &official_text,
                    &official_image,
                    on_done(),
                    None,
                )
            } else {
                self.guide_fetcher
                    .next_community_suggestion(&pin_id, on_done(), None)
            };
            match queued {
                NextSuggestion::Queued => {
                    self.nav_flash("hud.flash.guide_next_loading", HudPalette::Info, 1.6, &[]);
                    return;
                }
                NextSuggestion::Single => {
                    session.comment_feedback = false;
                    self.flash_comment_position(1, 1);
                    return;
                }
                NextSuggestion::Unavailable => {}
            }
        }

        if self.guide_fetcher.request_community_guide(
            &pin_id,
            &official_text,
            &official_image,
            on_done(),
            None,
        ) {
            if !foreign {
                self.nav_hud.set_guide_status("loading");
            }
            if advance {
                self.nav_flash("hud.flash.guide_next_loading", HudPalette::Info, 1.6, &[]);
            }
        } else if let Some(guide) = self.guide_fetcher.get_cached(&pin_id, None) {
            self.present_comment(&mut nav, &mut session, &target.id, foreign, &guide);
            if advance && self.guide_fetcher.community_comments_empty(&pin_id, None) {
                session.comment_feedback = false;
                self.nav_flash("hud.flash.guide_no_comments", HudPalette::Info, 2.2, &[]);
            }
        }
    }

    fn finish_comment(&self, generation: u64, target_id: &str, foreign: bool, guide: PinGuide) {
        let mut nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut session = self.guide_session();
        if generation != session.generation
            || session.target_id.as_deref() != Some(target_id)
            || !self.engine_active.load(Ordering::Acquire)
            || nav
                .current_target_peek()
                .is_none_or(|pin| pin.id != target_id)
        {
            return;
        }
        let matches_source = if foreign {
            session
                .active_foreign_thread()
                .is_some_and(|(id, _)| id == guide.pin_id)
        } else {
            guide.pin_id == target_id
                && !session
                    .cycle
                    .as_ref()
                    .is_some_and(|(_, cycle)| cycle.native != cycle.current)
        };
        if !matches_source {
            return;
        }
        self.present_comment(&mut nav, &mut session, target_id, foreign, &guide);
        if std::mem::take(&mut session.comment_feedback) && self.nav_hud.is_guide_open() {
            if let Some((index, total)) = guide.suggestion {
                self.flash_comment_position(index, total);
            } else if guide.ok {
                self.nav_flash("hud.flash.guide_no_comments", HudPalette::Info, 2.2, &[]);
            }
        }
        drop(session);
        drop(nav);
        if !foreign {
            self.broadcast_active_target();
        }
    }

    fn present_comment(
        &self,
        nav: &mut NavigationController,
        session: &mut GuideSourceState,
        target_id: &str,
        foreign: bool,
        guide: &PinGuide,
    ) {
        if !foreign {
            self.present_native_comment(nav, session, guide);
        } else if guide.ok
            && (!guide.description.is_empty() || guide.image_bytes.is_some())
            && let Some((_, cycle)) = &session.cycle
        {
            if let Some(bytes) = &guide.image_bytes {
                self.nav_hud.put_guide_image(&guide.image_url, bytes);
            }
            let (index, total) = badge_position(
                cycle.native,
                cycle.current,
                &session.availability(cycle.native, Instant::now()),
            );
            self.set_foreign_guide(target_id, cycle.current, Some(guide), index, total);
        }
    }

    fn present_native_comment(
        &self,
        nav: &mut NavigationController,
        session: &mut GuideSourceState,
        guide: &PinGuide,
    ) {
        if let Some(pin) = nav.get_pin_mut(&guide.pin_id) {
            if guide.suggestion.is_some() && session.native_preview.is_none() {
                session.native_preview = Some((pin.description.clone(), pin.image_url.clone()));
            }
            if guide.ok {
                pin.description.clone_from(&guide.description);
                pin.image_url.clone_from(&guide.image_url);
            }
        }
        let decoded = guide
            .image_bytes
            .as_ref()
            .is_some_and(|bytes| self.nav_hud.put_guide_image(&guide.image_url, bytes));
        self.nav_hud
            .set_guide_status(if !guide.ok || (!guide.image_url.is_empty() && !decoded) {
                "error"
            } else if decoded || !guide.description.is_empty() {
                "ready"
            } else {
                "empty"
            });
        self.nav_hud
            .set_guide_suggestion(guide.suggestion.map(|(i, n)| (guide.pin_id.as_str(), i, n)));
    }

    fn flash_comment_position(&self, index: usize, total: usize) {
        self.nav_flash(
            "hud.flash.guide_comment",
            HudPalette::Info,
            1.6,
            &[("index", &index.to_string()), ("total", &total.to_string())],
        );
    }

    pub(crate) fn store_guide_candidates(&self, payload: &Value) -> Value {
        let ignored = |reason| json!({"ok": true, "stored": 0, "ignored": reason});
        if !self.engine_active.load(Ordering::Acquire) {
            return ignored("engine_inactive");
        }
        let provider = payload["provider_id"].as_str().unwrap_or_default();
        let source = match provider {
            "appsample" => GuideSource::AppSample,
            "kongying" => GuideSource::Kongying,
            _ => return ignored("unsupported_provider"),
        };
        let Some(target_id) = payload["target_id"].as_str() else {
            return ignored("target_mismatch");
        };
        let map_id = payload["map_id"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok());
        let resolver = self.floor_resolver();
        let mut community = HashMap::new();
        let pins = if let Some(map_id) = map_id {
            payload["pins"]
                .as_array()
                .into_iter()
                .flatten()
                .take(12)
                .filter_map(|raw| {
                    let mut pin = normalize_raw_nav_pin(raw, map_id, Some(&resolver))?;
                    if pin.map_id != map_id
                        || !pin
                            .id
                            .strip_prefix(source.prefix())
                            .is_some_and(|id| !id.is_empty())
                    {
                        return None;
                    }
                    if !gh_net::pin_guide::is_allowed_provider_image_url(&pin.image_url) {
                        pin.image_url.clear();
                    }
                    pin.description = gh_net::pin_guide::clean_guide_text(&pin.description);
                    if source == GuideSource::AppSample
                        && raw["community_guide"].as_bool() == Some(true)
                        && let Some(thread) = CommunitySource::appsample(
                            raw["type_code"].as_str().unwrap_or_default(),
                            pin.id.strip_prefix(source.prefix()).unwrap_or_default(),
                        )
                    {
                        community.insert(pin.id.clone(), thread);
                    }
                    Some(pin)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        // Always acquire navigation before the session when both are needed.
        let nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(target) = nav.current_target_peek().filter(|pin| pin.id == target_id) else {
            return ignored("target_mismatch");
        };
        if GuideSource::of_pin_id(&target.id) == Some(source) {
            return ignored("provider_same_as_target");
        }
        if map_id != Some(target.map_id) {
            return ignored("target_mismatch");
        }
        let mut session = self.guide_session();
        if !self.engine_active.load(Ordering::Acquire) {
            return ignored("engine_inactive");
        }
        let stored = pins.len();
        session.candidates.insert(
            source,
            Arc::new(Candidates {
                target_id: target_id.to_owned(),
                map_id: target.map_id,
                pins,
                community,
                received_at: Instant::now(),
            }),
        );
        json!({"ok": true, "stored": stored, "provider": provider})
    }

    pub fn handle_nav_guide_source_hotkey(self: &Arc<Self>) {
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        let mut nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(target) = nav.current_target().cloned() else {
            self.nav_flash("hud.flash.no_target", HudPalette::Warning, 2.6, &[]);
            return;
        };
        let Some(native) = GuideSource::of_pin_id(&target.id) else {
            self.nav_flash(
                "hud.flash.guide_source_none",
                HudPalette::Warning,
                2.6,
                &[("source", guide_source_name(&target.id))],
            );
            return;
        };
        self.sync_guide_source_target(&mut nav, Some(&target.id));
        let mut session = self.guide_session();
        if !self.engine_active.load(Ordering::Acquire) {
            return;
        }
        if !self.nav_hud.is_guide_open() {
            self.nav_hud.set_guide_open(true, None);
        }
        let mut avail = session.availability(native, Instant::now());
        // A non-responding tab must not trap the cycle on the first foreign source.
        // Only defer it for the next press, and only if there is another source to try.
        if let Some(deferred) = session.defer_source.take()
            && session.candidates(&target, deferred).is_none()
            && GuideSource::ALL.into_iter().any(|source| {
                source != deferred && source != native && avail[source as usize] != Avail::No
            })
        {
            avail[deferred as usize] = Avail::No;
        }
        let initial = session.cycle.as_ref().map_or(
            CycleState {
                native,
                current: native,
            },
            |(_, cycle)| *cycle,
        );
        let (cycle, intent) = cycle_next(initial, &avail);
        session.cycle = Some((target.id.clone(), cycle));
        let mut reload_native = false;
        let lookup = match intent {
            FlashIntent::Switched {
                source,
                index,
                total,
            } => {
                session.generation = session.generation.wrapping_add(1);
                self.reset_native_comments(&mut nav, &mut session);
                self.apply_foreign_guide(
                    &target.id,
                    source,
                    session.foreign[source as usize]
                        .as_ref()
                        .map(|guide| &guide.preview),
                    index,
                    total,
                );
                reload_native = source == native && native == GuideSource::AppSample;
                None
            }
            FlashIntent::Pending { source } => {
                session.generation = session.generation.wrapping_add(1);
                self.reset_native_comments(&mut nav, &mut session);
                self.nav_hud.set_guide_override(None);
                self.nav_flash(
                    "hud.flash.guide_source_pending",
                    HudPalette::Info,
                    2.6,
                    &[("source", source.display())],
                );
                let request =
                    source != GuideSource::HoyoLab && session.candidates(&target, source).is_none();
                let lookup = Lookup {
                    target,
                    source,
                    generation: session.generation,
                };
                let spawn = session.begin_lookup(&lookup);
                Some((lookup, request, spawn))
            }
            FlashIntent::NoneAvailable { tried } | FlashIntent::NoGuide { source: tried } => {
                self.flash_missing_guide(tried);
                None
            }
        };
        drop(session);
        let native_target = reload_native
            .then(|| nav.current_target_peek().cloned())
            .flatten();
        drop(nav);
        if let Some(target) = native_target {
            self.show_native_comments(&target, Step::Reload);
        }
        if let Some((lookup, request, spawn)) = lookup {
            if request {
                self.broadcast_active_target();
            }
            if !spawn {
                return;
            }
            let weak = Arc::downgrade(self);
            std::thread::spawn(move || {
                let Some(state) = weak.upgrade() else { return };
                let mut lookup = lookup;
                loop {
                    let result = state.lookup_guide(&lookup);
                    if state.guide_session().finish_lookup(&mut lookup) {
                        state.resolve_guide(lookup, result);
                        return;
                    }
                }
            });
        }
    }

    fn reset_native_comments(
        &self,
        nav: &mut NavigationController,
        session: &mut GuideSourceState,
    ) {
        self.nav_hud.set_guide_suggestion(None);
        session.comment_feedback = false;
        if let Some(id) = session.foreign_comment_id.take() {
            self.guide_fetcher.reset_community_position(&id);
            let foreign = &mut session.foreign[GuideSource::AppSample as usize];
            // A comments-only guide must load its first card again to restore the cursor
            // when reselected. Inline previews are independent of comment position.
            if foreign
                .as_ref()
                .is_some_and(|guide| guide.preview.suggestion.is_some())
            {
                *foreign = None;
            }
        }
        let preview = session.native_preview.take();
        if let Some(id) = &session.target_id {
            if let Some((description, image_url)) = preview
                && let Some(pin) = nav.get_pin_mut(id)
            {
                pin.description = description;
                pin.image_url = image_url;
            }
            self.guide_fetcher.reset_community_position(id);
        }
    }

    fn activate_foreign_thread(
        &self,
        session: &mut GuideSourceState,
        id: &str,
        source: CommunitySource,
    ) {
        self.guide_fetcher.register_community_source(id, source);
        if session.foreign_comment_id.as_deref() != Some(id) {
            self.guide_fetcher.reset_community_position(id);
            session.foreign_comment_id = Some(id.to_owned());
        }
    }

    fn flash_missing_guide(&self, source: GuideSource) {
        self.nav_flash(
            "hud.flash.guide_source_none",
            HudPalette::Warning,
            2.6,
            &[("source", source.display())],
        );
    }

    fn apply_foreign_guide(
        &self,
        target_id: &str,
        source: GuideSource,
        guide: Option<&PinGuide>,
        index: usize,
        total: usize,
    ) {
        self.set_foreign_guide(target_id, source, guide, index, total);
        self.nav_flash(
            "hud.flash.guide_source",
            HudPalette::Info,
            2.6,
            &[
                ("source", source.display()),
                ("index", &index.to_string()),
                ("total", &total.to_string()),
            ],
        );
    }

    fn set_foreign_guide(
        &self,
        target_id: &str,
        source: GuideSource,
        guide: Option<&PinGuide>,
        index: usize,
        total: usize,
    ) {
        self.nav_hud
            .set_guide_override(guide.map(|guide| GuideOverride {
                target_id: target_id.to_owned(),
                source,
                description: guide.description.clone(),
                image_url: guide.image_url.clone(),
                index,
                total,
            }));
    }

    fn lookup_guide(&self, lookup: &Lookup) -> Found {
        let target = &lookup.target;
        let source = lookup.source;
        let opts = MatchOptions::default();
        let (counterpart, inline_pins) = if source == GuideSource::HoyoLab {
            let Some(points) = self.hoyolab_guide_points(target.map_id) else {
                return if self.guide_fetcher.is_offline() {
                    Found::Offline
                } else {
                    Found::Missing
                };
            };
            (
                find_hoyolab_counterpart(target, &points, CategoryRegistry::embedded(), opts),
                None,
            )
        } else {
            let deadline = Instant::now() + CANDIDATE_WAIT;
            let pins = loop {
                {
                    let session = self.guide_session();
                    if !lookup.is_current(&session) {
                        return Found::Missing;
                    }
                    if let Some(pins) = session.candidates(target, source) {
                        break pins;
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Found::TimedOut;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            };
            (
                find_counterpart(target, &pins.pins, CategoryRegistry::embedded(), opts),
                Some(pins),
            )
        };
        let Some(counterpart) = counterpart else {
            return Found::Missing;
        };
        if !lookup.is_current(&self.guide_session()) {
            return Found::Missing;
        }
        let (preview, thread) = if let Some(pins) = inline_pins {
            let Some(pin) = pins.pins.iter().find(|pin| pin.id == counterpart.id) else {
                return Found::Missing;
            };
            let mut inline =
                self.guide_fetcher
                    .load_inline_override(&pin.id, &pin.description, &pin.image_url);
            // Reused image bytes may have come from a numbered cached comment.
            inline.suggestion = None;
            let thread = pins.community.get(&pin.id).map(|source| {
                Box::new(ForeignThread {
                    source: source.clone(),
                    official_text: pin.description.clone(),
                    official_image: pin.image_url.clone(),
                })
            });
            let preview = if inline.description.is_empty()
                && inline.image_bytes.is_none()
                && let Some(thread) = &thread
            {
                if self.guide_fetcher.is_offline() {
                    return Found::Offline;
                }
                let mut session = self.guide_session();
                if !lookup.is_current(&session) {
                    return Found::Missing;
                }
                self.activate_foreign_thread(&mut session, &pin.id, thread.source.clone());
                let (tx, rx) = std::sync::mpsc::channel();
                if self.guide_fetcher.request_community_guide(
                    &pin.id,
                    &thread.official_text,
                    &thread.official_image,
                    move |guide| {
                        let _ = tx.send(guide);
                    },
                    None,
                ) {
                    drop(session);
                    match rx.recv_timeout(Duration::from_secs(10)) {
                        Ok(guide) => guide,
                        Err(_) => return Found::TimedOut,
                    }
                } else if let Some(guide) = self.guide_fetcher.get_cached(&pin.id, None) {
                    guide
                } else {
                    return Found::TimedOut;
                }
            } else {
                inline
            };
            (preview, thread)
        } else {
            if !PinGuideFetcher::is_fetchable_id(&counterpart.id) {
                return Found::Missing;
            }
            let preview = if let Some(guide) = self.guide_fetcher.get_cached(&counterpart.id, None)
            {
                guide
            } else if self.guide_fetcher.is_offline() {
                return Found::Offline;
            } else {
                // Already on a dedicated worker. Do not displace or get displaced by the
                // native HUD fetcher's single pending job slot.
                self.guide_fetcher
                    .fetch_sync(&counterpart.id, target.map_id, None)
            };
            (preview, None)
        };
        if preview.ok && (!preview.description.is_empty() || preview.image_bytes.is_some()) {
            Found::Guide(ForeignGuide { preview, thread })
        } else {
            Found::Missing
        }
    }

    fn hoyolab_guide_points(&self, map_id: i32) -> Option<Arc<Vec<HoyolabPointLite>>> {
        if let Some(points) = self.guide_session().hoyo_pts.get(&map_id).cloned() {
            return Some(points);
        }
        let points =
            load_cached_hoyolab_points(&self.paths.cache_dir, i64::from(map_id)).or_else(|| {
                if self.guide_fetcher.is_offline() {
                    return None;
                }
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?
                    .block_on(async {
                        tokio::time::timeout(
                            Duration::from_secs(10),
                            refresh_hoyolab_points(&self.paths.cache_dir, i64::from(map_id)),
                        )
                        .await
                        .ok()?
                        .ok()
                    })
            })?;
        if points.is_empty() {
            return None;
        }
        Some(
            self.guide_session()
                .hoyo_pts
                .entry(map_id)
                .or_insert_with(|| Arc::new(points))
                .clone(),
        )
    }

    fn resolve_guide(&self, lookup: Lookup, result: Found) {
        if let Found::Guide(guide) = &result
            && let Some(bytes) = &guide.preview.image_bytes
        {
            self.nav_hud
                .put_guide_image(&guide.preview.image_url, bytes);
        }
        let nav = self
            .nav_controller
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut session = self.guide_session();
        if !lookup.is_current(&session)
            || !self.engine_active.load(Ordering::Acquire)
            || !self.nav_hud.is_guide_open()
            || !nav
                .current_target_peek()
                .is_some_and(|pin| pin.id == lookup.target.id && pin.map_id == lookup.target.map_id)
        {
            return;
        }
        let Some((_, cycle)) = session.cycle.as_mut() else {
            return;
        };
        let (next, _) = cycle_resolved(*cycle, lookup.source, matches!(result, Found::Guide(_)));
        *cycle = next;
        if next.current != lookup.source
            && let Some(id) = session.foreign_comment_id.take()
        {
            self.guide_fetcher.reset_community_position(&id);
        }
        match result {
            Found::Guide(guide) => {
                let (index, total) = badge_position(
                    next.native,
                    lookup.source,
                    &session.availability(next.native, Instant::now()),
                );
                self.apply_foreign_guide(
                    &lookup.target.id,
                    lookup.source,
                    Some(&guide.preview),
                    index,
                    total,
                );
                session.foreign[lookup.source as usize] = Some(guide);
            }
            Found::Missing => {
                session.misses[lookup.source as usize] = Some(Instant::now());
                self.flash_missing_guide(lookup.source);
            }
            Found::TimedOut => {
                session.defer_source = Some(lookup.source);
                self.flash_missing_guide(lookup.source);
            }
            Found::Offline => self.nav_flash(
                "hud.flash.guide_source_offline",
                HudPalette::Warning,
                2.6,
                &[("source", lookup.source.display())],
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{dispatch_hotkey_action, make_test_state_with_guide_fetcher};
    use gh_core::i18n::t;
    use gh_net::pin_guide::PinGuideConfig;
    use std::sync::atomic::AtomicUsize;

    #[test]
    #[ignore = "release benchmark; run with --ignored --nocapture --test-threads=1"]
    fn bench_guide_candidates_payload() {
        use std::hint::black_box;

        let root = std::env::temp_dir().join(format!("gh_guide_bench_{}", std::process::id()));
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::with_config(PinGuideConfig::default()),
        );
        let target = NavPin {
            id: "100".into(),
            map_id: 2,
            lat: 100.0,
            lng: 200.0,
            category: "Mint".into(),
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        let pins: Vec<_> = (0..12)
            .map(|i| {
                json!({
                    "id": format!("kongying:{i}"), "map_id": 2, "lat": 100.0, "lng": 201.0 + f64::from(i),
                    "category": "Mint", "description": "<p>Guide text with a little markup</p>",
                    "image_url": "https://example.invalid/guide.png"
                })
            })
            .collect();
        let body = serde_json::to_vec(&json!({
            "provider_id":"kongying", "target_id":"100", "map_id":2, "pins":pins
        }))
        .unwrap();
        let registry = CategoryRegistry::embedded();
        let store = || {
            let payload = serde_json::from_slice(black_box(&body)).unwrap();
            state.store_guide_candidates(&payload)
        };
        let lookup = || {
            let pins = state
                .guide_session()
                .candidates(&target, GuideSource::Kongying)
                .unwrap();
            find_counterpart(&target, &pins.pins, registry, MatchOptions::default())
        };
        assert_eq!(store()["stored"], 12);
        assert_eq!(lookup().unwrap().id, "kongying:0");
        for _ in 0..32 {
            black_box(store());
            black_box(lookup());
        }
        let cases: [(&str, &dyn Fn()); 2] = [
            ("parse/store", &|| drop(black_box(store()))),
            ("cached lookup", &|| drop(black_box(lookup()))),
        ];
        for (label, op) in cases {
            let mut samples = [0; 31];
            for sample in &mut samples {
                let start = Instant::now();
                for _ in 0..128 {
                    op();
                }
                *sample = start.elapsed().as_nanos() / 128;
            }
            samples.sort_unstable();
            println!(
                "guide_candidates 12 {label}: median={} ns min={} ns",
                samples[samples.len() / 2],
                samples[0],
            );
        }
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn session_with_pending_lookup(state: &Arc<AppState>, source: GuideSource) -> Lookup {
        let target = NavPin {
            id: "kongying:9".into(),
            category: "Cache test chest".into(),
            map_id: 2,
            lat: 100.0,
            lng: 200.0,
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        state.nav_hud.set_guide_open(true, None);
        let mut session = state.guide_session();
        session.generation = 5;
        session.cycle = Some((
            target.id.clone(),
            CycleState {
                native: GuideSource::Kongying,
                current: source,
            },
        ));
        Lookup {
            target,
            source,
            generation: 5,
        }
    }

    fn close_test_state(state: &Arc<AppState>, root: &std::path::Path) {
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn guide_review_candidate_timeout_is_not_negative_cached_but_a_real_miss_is() {
        let root = std::env::temp_dir().join(format!("gh_guide_timeout_{}", std::process::id()));
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::new_offline(Arc::new(|| "en".to_owned())),
        );
        let lookup = session_with_pending_lookup(&state, GuideSource::AppSample);
        state.resolve_guide(lookup.clone(), Found::TimedOut);
        assert!(state.guide_session().misses[GuideSource::AppSample as usize].is_none());
        // The press falls back to the native guide, so a later press asks again.
        let lookup = session_with_pending_lookup(&state, GuideSource::AppSample);
        state.resolve_guide(lookup, Found::Missing);
        assert!(state.guide_session().misses[GuideSource::AppSample as usize].is_some());
        close_test_state(&state, &root);
    }

    #[test]
    fn guide_source_browser_timeout_does_not_block_hoyolab_on_next_press() {
        let root = std::env::temp_dir().join(format!("gh_guide_skip_{}", std::process::id()));
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::with_config(PinGuideConfig {
                fetch_json: Some(Arc::new(|url| {
                    assert!(url.contains("point_id=76"));
                    Ok(json!({"retcode":0, "data":{"info":{"content":"HoYoLAB hint"}}}))
                })),
                ..Default::default()
            }),
        );
        // AppSample fixture 301 is 0.05 canonical px from HoYoLAB point 76.
        let target = NavPin {
            id: "appsample:301".into(),
            label_id: Some(5),
            category: "Anemoculus".into(),
            map_id: 2,
            lat: -550.8960858442177,
            lng: -1050.9810838480585,
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(target.lat, target.lng, None, 2, None, false, "TRACKING", "");
        }
        state.nav_hud.set_guide_open(true, None);
        {
            let mut session = state.guide_session();
            session.target_id = Some(target.id.clone());
            session.cycle = Some((
                target.id.clone(),
                CycleState {
                    native: GuideSource::AppSample,
                    current: GuideSource::Kongying,
                },
            ));
        }
        std::fs::create_dir_all(&state.paths.cache_dir).unwrap();
        std::fs::write(
            state.paths.cache_dir.join("crossmap_hoyo_pts_map2_v1.json"),
            r#"{"data":{"label_list":[{"id":5,"name":"Anemoculus"}],"point_list":[{"id":76,"label_id":5,"x_pos":-1051,"y_pos":-550.8450886389103}]}}"#,
        ).unwrap();
        state.resolve_guide(
            Lookup {
                target,
                source: GuideSource::Kongying,
                generation: 0,
            },
            Found::TimedOut,
        );
        dispatch_hotkey_action(&state, "nav_guide_source");
        let selected = state.guide_session().cycle.as_ref().unwrap().1.current;
        assert_eq!(selected, GuideSource::HoyoLab);
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.guide_session().foreign[GuideSource::HoyoLab as usize].is_none() {
            assert!(
                Instant::now() < deadline,
                "HoYoLAB guide did not resolve: {:?}",
                state.nav_hud.flash_text()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        close_test_state(&state, &root);
    }

    #[test]
    fn guide_source_loads_appsample_community_only_counterpart() {
        let root = std::env::temp_dir().join(format!("gh_guide_comments_{}", std::process::id()));
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::with_config(PinGuideConfig {
                lang_getter: Arc::new(|| "en".to_owned()),
                fetch_json: Some(Arc::new(|url| {
                    assert!(url.contains("collection=o5&docId=301"), "{url}");
                    Ok(json!({"data": {"summary": {"content": "Above the ledge."}}}))
                })),
                ..Default::default()
            }),
        );
        let target = NavPin {
            id: "76".into(),
            category: "Anemoculus".into(),
            label_id: Some(5),
            map_id: 2,
            lat: -550.8450886389103,
            lng: -1051.0,
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(target.lat, target.lng, None, 2, None, false, "TRACKING", "");
        }
        state.guide_session().cycle = Some((
            target.id.clone(),
            CycleState {
                native: GuideSource::HoyoLab,
                current: GuideSource::AppSample,
            },
        ));
        assert_eq!(state.store_guide_candidates(&json!({
            "provider_id": "appsample", "target_id": "76", "map_id": 2,
            "pins": [{"id": "appsample:301", "lat": -550.8960858442177, "lng": -1050.9810838480585,
                "category": "Anemoculus", "label_id": 5, "type_code": "o5", "community_guide": true}]
        }))["stored"], 1);
        let found = state.lookup_guide(&Lookup {
            target,
            source: GuideSource::AppSample,
            generation: 0,
        });
        assert!(
            matches!(found, Found::Guide(ref g) if g.preview.description == "Above the ledge."),
            "a matched pin with an AppSample comments guide was reported missing"
        );
        close_test_state(&state, &root);
    }

    fn foreign_comment_test_state(
        name: &str,
        official: &str,
        comments: &[&str],
    ) -> (Arc<AppState>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("{name}_{}", std::process::id()));
        let comments: Vec<_> = comments
            .iter()
            .map(|text| json!({"content": text, "lang": "en"}))
            .collect();
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::with_config(PinGuideConfig {
                fetch_json: Some(Arc::new(move |url| {
                    assert!(url.contains("collection=o5&docId=301&"), "{url}");
                    Ok(json!({"data": {"comments": comments}}))
                })),
                ..Default::default()
            }),
        );
        let target = NavPin {
            id: "76".into(),
            description: "Native hint".into(),
            category: "Anemoculus".into(),
            label_id: Some(5),
            map_id: 2,
            lat: -550.8450886389103,
            lng: -1051.0,
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(target.lat, target.lng, None, 2, None, false, "TRACKING", "");
        }
        assert_eq!(state.store_guide_candidates(&json!({
            "provider_id": "appsample", "target_id": "76", "map_id": 2,
            "pins": [{"id": "appsample:301", "lat": -550.8960858442177, "lng": -1050.9810838480585,
                "category": "Anemoculus", "label_id": 5, "type_code": "o5", "community_guide": true,
                "description": official}]
        }))["stored"], 1);
        dispatch_hotkey_action(&state, "nav_guide_source");
        wait_flash(
            &state,
            &format!("Guide source: AppSample (2/{})", GuideSource::ALL.len()),
        );
        (state, root)
    }

    #[test]
    fn foreign_appsample_comments_cycle_from_the_comments_only_preview() {
        let (state, root) =
            foreign_comment_test_state("gh_foreign_ring", "", &["one", "two", "three"]);
        for (action, position, description) in [
            ("nav_guide_next", "Comment 2/3", "two"),
            ("nav_guide_next", "Comment 3/3", "three"),
            ("nav_guide_next", "Comment 1/3", "one"),
            ("nav_guide_prev", "Comment 3/3", "three"),
        ] {
            dispatch_hotkey_action(&state, action);
            wait_flash(&state, position);
            assert_eq!(
                state
                    .guide_fetcher
                    .get_cached("appsample:301", None)
                    .unwrap()
                    .description,
                description
            );
            let target = state.build_active_target_payload();
            assert_eq!(target["id"], "76");
            assert_eq!(target["description"], "Native hint");
        }
        close_test_state(&state, &root);
    }

    #[test]
    fn foreign_appsample_comments_cold_prev_opens_last_and_source_switch_resets_cursor() {
        let (state, root) = foreign_comment_test_state(
            "gh_foreign_cold",
            "Official hint",
            &["one", "two", "three"],
        );
        dispatch_hotkey_action(&state, "nav_guide_prev");
        wait_flash(&state, "Comment 3/3");
        for _ in 0..GuideSource::ALL.len() {
            dispatch_hotkey_action(&state, "nav_guide_source");
        }
        dispatch_hotkey_action(&state, "nav_guide_next");
        wait_flash(&state, "Comment 1/3");
        close_test_state(&state, &root);
    }

    #[test]
    fn foreign_appsample_comments_keep_official_fallback_on_cold_prev() {
        let (state, root) = foreign_comment_test_state("gh_foreign_fallback", "Official hint", &[]);
        dispatch_hotkey_action(&state, "nav_guide_prev");
        wait_flash(&state, &t("hud.flash.guide_no_comments", &[]));
        let guide = state
            .guide_fetcher
            .get_cached("appsample:301", None)
            .unwrap();
        assert_eq!(guide.description, "Official hint");
        assert_eq!(guide.suggestion, None);
        assert_eq!(
            state.build_active_target_payload()["description"],
            "Native hint"
        );
        close_test_state(&state, &root);
    }

    #[test]
    fn foreign_appsample_comments_reject_stale_or_mismatched_completions() {
        let (state, root) =
            foreign_comment_test_state("gh_foreign_stale", "Official hint", &["one"]);
        let old_generation = state.guide_session().generation;
        for _ in 0..GuideSource::ALL.len() {
            dispatch_hotkey_action(&state, "nav_guide_source");
        }
        let current_generation = state.guide_session().generation;
        let before = state.nav_hud.flash_text();
        for (generation, target_id, pin_id) in [
            (old_generation, "76", "appsample:301"),
            (current_generation, "77", "appsample:301"),
            (current_generation, "76", "appsample:302"),
        ] {
            state.guide_session().comment_feedback = true;
            state.finish_comment(
                generation,
                target_id,
                true,
                PinGuide {
                    pin_id: pin_id.to_owned(),
                    description: "Stale comment".to_owned(),
                    image_url: String::new(),
                    image_bytes: None,
                    ok: true,
                    lang: "en".to_owned(),
                    suggestion: Some((1, 1)),
                },
            );
            assert_eq!(state.nav_hud.flash_text(), before);
            assert!(state.guide_session().comment_feedback);
        }
        close_test_state(&state, &root);
    }

    fn prev_test_state(
        name: &str,
        comments: &[&str],
    ) -> (Arc<AppState>, std::path::PathBuf, NavPin) {
        let root = std::env::temp_dir().join(format!("{name}_{}", std::process::id()));
        let comments: Vec<Value> = comments
            .iter()
            .map(|text| json!({"content": text, "lang": "en"}))
            .collect();
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::with_config(PinGuideConfig {
                fetch_json: Some(Arc::new(move |_| {
                    Ok(json!({"data": {"comments": comments.clone()}}))
                })),
                ..Default::default()
            }),
        );
        let target = NavPin {
            id: "appsample:1".into(),
            description: "Official hint".into(),
            map_id: 2,
            lat: 100.0,
            lng: 200.0,
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        state
            .guide_fetcher
            .register_community_source(&target.id, CommunitySource::appsample("o3", "1").unwrap());
        (state, root, target)
    }

    fn wait_flash(state: &Arc<AppState>, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.nav_hud.flash_text().as_deref() != Some(expected) {
            assert!(
                Instant::now() < deadline,
                "expected flash {expected:?}, got {:?}",
                state.nav_hud.flash_text()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn prev_comment_hotkey_steps_back_after_next_and_wraps() {
        let (state, root, _) = prev_test_state("gh_comment_prev", &["one", "two", "three"]);
        dispatch_hotkey_action(&state, "nav_guide_next");
        wait_flash(&state, "Comment 1/3");
        dispatch_hotkey_action(&state, "nav_guide_prev");
        wait_flash(&state, "Comment 3/3");
        dispatch_hotkey_action(&state, "nav_guide_prev");
        wait_flash(&state, "Comment 2/3");
        dispatch_hotkey_action(&state, "nav_guide_next");
        wait_flash(&state, "Comment 3/3");
        assert!(state.nav_hud.is_guide_open());
        close_test_state(&state, &root);
    }

    #[test]
    fn prev_comment_hotkey_is_a_noop_while_engine_inactive() {
        let (state, root, _) = prev_test_state("gh_comment_prev_inactive", &["one", "two"]);
        state.engine_active.store(false, Ordering::Release);
        dispatch_hotkey_action(&state, "nav_guide_prev");
        assert!(!state.nav_hud.is_guide_open());
        assert_eq!(state.nav_hud.flash_text(), None);
        close_test_state(&state, &root);
    }

    #[test]
    fn prev_comment_hotkey_flashes_like_next_on_a_source_override() {
        let (state, root, target) = prev_test_state("gh_comment_prev_override", &["one", "two"]);
        {
            let mut session = state.guide_session();
            session.target_id = Some(target.id.clone());
            session.cycle = Some((
                target.id.clone(),
                CycleState {
                    native: GuideSource::AppSample,
                    current: GuideSource::HoyoLab,
                },
            ));
        }
        dispatch_hotkey_action(&state, "nav_guide_prev");
        assert_eq!(
            state.nav_hud.flash_text(),
            Some(t("hud.flash.guide_single", &[]))
        );
        close_test_state(&state, &root);
    }

    #[test]
    fn prev_comment_hotkey_without_community_source_flashes_no_suggestions() {
        let root =
            std::env::temp_dir().join(format!("gh_comment_prev_none_{}", std::process::id()));
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::new_offline(Arc::new(|| "en".to_owned())),
        );
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(
                vec![NavPin {
                    id: "101".into(),
                    map_id: 2,
                    lat: 100.0,
                    lng: 200.0,
                    ..Default::default()
                }],
                true,
                None,
            );
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        dispatch_hotkey_action(&state, "nav_guide_prev");
        assert_eq!(
            state.nav_hud.flash_text(),
            Some(t("hud.flash.guide_no_suggestions", &[]))
        );
        close_test_state(&state, &root);
    }

    #[test]
    fn guide_review_real_miss_expires_after_sixty_seconds() {
        let mut session = GuideSourceState::default();
        let missed_at = Instant::now();
        session.misses[GuideSource::AppSample as usize] = Some(missed_at);
        let at = |secs| {
            session.availability(GuideSource::Kongying, missed_at + Duration::from_secs(secs))
        };
        assert_eq!(at(59)[GuideSource::AppSample as usize], Avail::No);
        assert_eq!(at(60)[GuideSource::AppSample as usize], Avail::Unknown);
    }

    #[tokio::test]
    async fn delayed_comment_cannot_change_card_or_flash_after_a_b_a_target_switch() {
        use std::sync::{Mutex, atomic::AtomicBool, mpsc::channel};

        let root = std::env::temp_dir().join(format!("gh_comment_aba_{}", std::process::id()));
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(640, 360)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let bytes = png.into_inner();
        let (entered_tx, entered_rx) = channel();
        let (release_tx, release_rx) = channel();
        let release_rx = Mutex::new(release_rx);
        let delay_restart = Arc::new(AtomicBool::new(false));
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(|_| {
                Ok(json!({"data": {"comments": [
                    {"content": "First", "lang": "en", "image": "/gim/comments/o3/1/first.jpg"},
                    {"content": "Second", "lang": "en", "image": "/gim/comments/o3/1/second.jpg"}
                ]}}))
            })),
            fetch_bytes: Some({
                let delay_restart = Arc::clone(&delay_restart);
                Arc::new(move |url| {
                    if url.ends_with("/second.jpg") || delay_restart.load(Ordering::Acquire) {
                        entered_tx.send(url.to_owned()).unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                    }
                    Ok(bytes.clone())
                })
            }),
            ..Default::default()
        });
        let state = make_test_state_with_guide_fetcher(&root, fetcher);
        let a = NavPin {
            id: "appsample:1".into(),
            description: "Official hint".into(),
            map_id: 2,
            lat: 100.0,
            lng: 200.0,
            ..Default::default()
        };
        let b = NavPin {
            id: "appsample:2".into(),
            lng: 260.0,
            ..a.clone()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![a.clone(), b.clone()], true, None);
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        state
            .guide_fetcher
            .register_community_source(&a.id, CommunitySource::appsample("o3", "1").unwrap());
        let wait_first = || async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while state.nav_hud.flash_text().as_deref() != Some("Comment 1/2") {
                assert!(Instant::now() < deadline, "first comment was not shown");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        assert_eq!(state.build_active_target_payload()["id"], a.id);
        state.handle_nav_guide_next_hotkey();
        wait_first().await;
        state.handle_nav_guide_next_hotkey();
        let entered = || entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(entered().ends_with("/second.jpg"));
        state.handle_nav_next_hotkey();
        assert_eq!(state.build_active_target_payload()["id"], b.id);
        state.handle_nav_prev_hotkey();
        assert_eq!(state.build_active_target_payload()["id"], a.id);
        delay_restart.store(true, Ordering::Release);
        state.handle_nav_guide_next_hotkey();
        let snapshot = || {
            let target = state.build_active_target_payload();
            (
                target["description"].clone(),
                target["image_url"].clone(),
                state.nav_hud.flash_text(),
            )
        };
        let before = snapshot();
        assert_eq!(before.0, a.description);
        release_tx.send(()).unwrap();
        // The worker has delivered the old A callback but cannot yet deliver the new one.
        assert!(entered().ends_with("/first.jpg"));
        let after = snapshot();
        release_tx.send(()).unwrap();
        assert_eq!(after, before);
        wait_first().await;
        close_test_state(&state, &root);
    }

    #[test]
    fn native_comment_refetch_uses_provider_description_after_thread_eviction() {
        use gh_net::pin_guide::MAX_CACHE;
        use std::sync::mpsc::channel;

        let root = std::env::temp_dir().join(format!("gh_comment_eviction_{}", std::process::id()));
        let fetches = AtomicUsize::new(0);
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(move |url| {
                if url.contains("docId=1&") && fetches.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Ok(
                        json!({"data": {"comments": [{"content": "A comment", "lang": "en"}]}}),
                    );
                }
                Ok(json!({"data": {"comments": []}}))
            })),
            ..Default::default()
        });
        let state = make_test_state_with_guide_fetcher(&root, fetcher);
        let target = NavPin {
            id: "appsample:1".into(),
            description: "Official hint".into(),
            map_id: 2,
            lat: 100.0,
            lng: 200.0,
            ..Default::default()
        };
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(vec![target.clone()], true, None);
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        state
            .guide_fetcher
            .register_community_source(&target.id, CommunitySource::appsample("o3", "1").unwrap());
        state.show_native_comments(&target, Step::Reload);
        let current = || {
            state
                .nav_controller
                .lock()
                .unwrap()
                .get_pin(&target.id)
                .unwrap()
                .clone()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while current().description != "A comment" {
            assert!(Instant::now() < deadline, "first comment was not shown");
            std::thread::sleep(Duration::from_millis(5));
        }
        for doc in 2..=MAX_CACHE + 2 {
            let id = format!("appsample:{doc}");
            state.guide_fetcher.register_community_source(
                &id,
                CommunitySource::appsample("o3", &doc.to_string()).unwrap(),
            );
            let (tx, rx) = channel();
            assert!(state.guide_fetcher.request_community_guide(
                &id,
                "",
                "",
                move |guide| tx.send(guide).unwrap(),
                None,
            ));
            assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap().ok);
        }
        assert!(
            state
                .guide_fetcher
                .community_position(&target.id, None)
                .is_none()
        );
        let preview = current();
        assert_eq!(preview.description, "A comment");
        state.show_native_comments(&preview, Step::Reload);
        let deadline = Instant::now() + Duration::from_secs(5);
        let fallback = loop {
            if let Some(guide) = state.guide_fetcher.get_cached(&target.id, None) {
                break guide;
            }
            assert!(Instant::now() < deadline, "refetched guide was not cached");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(fallback.suggestion, None);
        assert_eq!(fallback.description, target.description);
        close_test_state(&state, &root);
    }

    #[test]
    fn guide_review_stale_generation_result_is_dropped() {
        let root = std::env::temp_dir().join(format!("gh_guide_stale_{}", std::process::id()));
        let state = make_test_state_with_guide_fetcher(
            &root,
            PinGuideFetcher::new_offline(Arc::new(|| "en".to_owned())),
        );
        let lookup = session_with_pending_lookup(&state, GuideSource::AppSample);
        state.guide_session().generation += 1; // The user moved on after the worker started.
        state.resolve_guide(lookup, Found::Missing);
        assert!(state.guide_session().misses[GuideSource::AppSample as usize].is_none());
        close_test_state(&state, &root);
    }

    #[test]
    fn guide_review_same_lookup_is_not_spawned_twice_and_adopts_the_newest_press() {
        let mut session = GuideSourceState::default();
        let key = ("kongying:9".to_owned(), GuideSource::AppSample);
        let mut lookup = Lookup {
            target: NavPin {
                id: key.0.clone(),
                ..Default::default()
            },
            source: key.1,
            generation: 1,
        };
        assert!(session.begin_lookup(&lookup));
        let mut newer = lookup.clone();
        newer.generation = 2;
        assert!(
            !session.begin_lookup(&newer),
            "a worker already runs for this key"
        );
        // The running worker re-checks before resolving and picks up the newest press.
        assert!(!session.finish_lookup(&mut lookup));
        assert_eq!(lookup.generation, 2);
        assert!(session.finish_lookup(&mut lookup));
        assert!(
            session.begin_lookup(&newer),
            "finished lookups can run again"
        );
    }

    #[test]
    fn guide_source_worker_uses_disk_points_and_reuses_the_matched_guide() {
        let root = std::env::temp_dir().join(format!("gh_guide_worker_{}", std::process::id()));
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let fetcher = PinGuideFetcher::with_config(PinGuideConfig {
            fetch_json: Some(Arc::new(move |url| {
                assert!(url.contains("point_id=4321"));
                if url.contains("lang=en-us") {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                Ok(json!({"retcode":0, "data":{"info":{"content":"HoYoLAB hint"}}}))
            })),
            ..Default::default()
        });
        let state = make_test_state_with_guide_fetcher(&root, fetcher);
        std::fs::create_dir_all(&state.paths.cache_dir).unwrap();
        std::fs::write(
            state.paths.cache_dir.join("crossmap_hoyo_pts_map2_v1.json"),
            r#"{"data":{"label_list":[{"id":99999,"name":"Cache test chest"}],"point_list":[{"id":4321,"label_id":99999,"x_pos":200.0,"y_pos":100.0}]}}"#,
        ).unwrap();
        {
            let mut nav = state.nav_controller.lock().unwrap();
            nav.set_pins(
                vec![NavPin {
                    id: "kongying:9".into(),
                    description: "Native hint".into(),
                    category: "Cache test chest".into(),
                    map_id: 2,
                    lat: 100.0,
                    lng: 200.0,
                    ..Default::default()
                }],
                true,
                None,
            );
            nav.compute_guidance(100.0, 200.5, None, 2, None, false, "TRACKING", "");
        }
        assert_eq!(
            state.store_guide_candidates(&json!({
                "provider_id":"kongying", "target_id":"kongying:9", "map_id":2, "pins":[]
            }))["ignored"],
            "provider_same_as_target"
        );

        let await_flash = |expected: &str| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while state.nav_hud.flash_text().as_deref() != Some(expected) {
                assert!(
                    Instant::now() < deadline,
                    "expected {expected:?}; got {:?}",
                    state.nav_hud.flash_text()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        dispatch_hotkey_action(&state, "nav_guide_source");
        await_flash("Guide source: HoYoLAB (1/3)");
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        state.store_guide_candidates(&json!({
            "provider_id":"appsample", "target_id":"kongying:9", "map_id":2, "pins":[]
        }));
        dispatch_hotkey_action(&state, "nav_guide_source");
        await_flash("No guide on AppSample for this pin");
        dispatch_hotkey_action(&state, "nav_guide_source");
        await_flash("Guide source: HoYoLAB (1/2)");
        dispatch_hotkey_action(&state, "nav_guide_source");
        await_flash("Guide source: Kongying (2/2)");
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(
            state.build_active_target_payload()["description"],
            "Native hint"
        );
        state.nav_hud.close();
        state.hud_toast.close();
        state.guide_fetcher.stop();
        state.audio.close();
        state.capturer.close();
        let _ = std::fs::remove_dir_all(&root);
    }
}
