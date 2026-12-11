//! Multi-source playback: a track picked on the provider being browsed plays from a copy that a
//! higher-ranked source holds, such as the listener's own Navidrome server, and from the
//! provider's own stream when no source has it.
//!
//! The listener ranks sources in `settings.json` under `playback_sources`, as account slugs.
//! [`Sources`] signs each of them in next to the browsing session and hands them to the
//! [`Router`], which finds a track's copy with `logic::matcher`. [`RoutedFactory`] wraps the
//! browsing provider's engine so `Playback` keeps driving one engine: a load is sent to the
//! source that holds the track, and that engine's events come back under the original track's
//! id. The queue, history, scrobbles and Discord status therefore never see the source's copy.
//! A copy the source then fails to play falls back to the provider's own stream.
//!
//! While "All accounts" is browsed, every account in it is a source too, so a song plays from
//! the first account in the order that holds it and from its own account otherwise. The ones
//! the listener did not rank follow the ranked ones, servers before services.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use gpui::{App, Context, Entity, Global, Task};
use logic::matcher::{self, Target};
use music::{
    MusicApi, MusicProvider, PlaybackConfig, PlaybackEvent, PlaybackEvents, PlaybackFactory,
    Player, Spectrum, Track,
};
use tokio::sync::mpsc;

use crate::session::{Session, SessionEvent};
use crate::settings::AppSettings;
use crate::{Io, join};

/// How long one source may search for a track before the next one is asked.
const SOURCE_WAIT: Duration = Duration::from_secs(4);
/// How long a load may wait on the sources altogether before it plays the provider's stream.
const ROUTE_DEADLINE: Duration = Duration::from_secs(6);
/// How long a track no source holds is remembered as missing, so a new album on the server is
/// found the same day without asking again for every play.
const MISSING_FOR: Duration = Duration::from_secs(30 * 60);

/// A source signed in next to the browsing session.
#[derive(Clone)]
pub struct Lane {
    pub slug: String,
    pub name: &'static str,
    api: Arc<dyn MusicApi>,
    factory: Arc<dyn PlaybackFactory>,
}

/// Where a track plays from: the source `slug` and its own id for the copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub slug: String,
    pub name: &'static str,
    pub id: String,
}

#[derive(Clone)]
enum Found {
    Copy(Route),
    Missing(Instant),
}

/// The ranked sources, and what each track was found as.
#[derive(Default)]
pub struct Router {
    lanes: Mutex<Vec<Lane>>,
    found: Mutex<HashMap<String, Found>>,
    /// The original id each copy plays for, so a source's events can be told apart.
    originals: Mutex<HashMap<String, String>>,
}

impl Router {
    pub fn has_lanes(&self) -> bool {
        !self.lanes.lock().unwrap().is_empty()
    }

    pub fn lanes(&self) -> Vec<Lane> {
        self.lanes.lock().unwrap().clone()
    }

    fn set_lanes(&self, lanes: Vec<Lane>) {
        let changed = {
            let held = self.lanes.lock().unwrap();
            held.iter()
                .map(|lane| &lane.slug)
                .ne(lanes.iter().map(|lane| &lane.slug))
        };
        log::info!(
            "sources: playing from {}",
            match lanes.is_empty() {
                true => "the browsing provider only".to_owned(),
                false => lanes
                    .iter()
                    .map(|lane| lane.name)
                    .collect::<Vec<_>>()
                    .join(", "),
            }
        );
        *self.lanes.lock().unwrap() = lanes;
        if changed {
            self.found.lock().unwrap().clear();
            self.originals.lock().unwrap().clear();
        }
    }

    fn lane(&self, slug: &str) -> Option<Lane> {
        self.lanes
            .lock()
            .unwrap()
            .iter()
            .find(|lane| lane.slug == slug)
            .cloned()
    }

    /// Where track `id` was found, when a source holds it.
    pub fn route_of(&self, id: &str) -> Option<Route> {
        match self.found.lock().unwrap().get(id) {
            Some(Found::Copy(route)) => Some(route.clone()),
            _ => None,
        }
    }

    /// Whether the sources were asked for track `id` and their answer still holds, so `route`
    /// would not search again.
    pub fn knows(&self, id: &str) -> bool {
        match self.found.lock().unwrap().get(id) {
            Some(Found::Copy(_)) => true,
            Some(Found::Missing(since)) => since.elapsed() < MISSING_FOR,
            None => false,
        }
    }

    /// Forgets which tracks no source held, so they are asked for again, as after new files
    /// reached a source's library.
    pub fn forget_missing(&self) {
        self.found
            .lock()
            .unwrap()
            .retain(|_, found| matches!(found, Found::Copy(_)));
    }

    /// Asks every source to read its library again now, for the ones that can, and then asks
    /// again for the tracks none of them held.
    pub async fn refresh_libraries(&self) {
        for lane in self.lanes() {
            match lane.api.rescan().await {
                Ok(()) => log::info!("sources: {} is rescanning its library", lane.name),
                Err(error) => log::debug!("sources: {} cannot rescan: {error:#}", lane.name),
            }
        }
        self.forget_missing();
    }

    /// Asks the sources for `track`, highest-ranked first, and remembers the answer.
    pub async fn route(&self, track: &Track) -> Option<Route> {
        let id = track.id.clone()?;
        match self.found.lock().unwrap().get(&id) {
            Some(Found::Copy(route)) => return Some(route.clone()),
            Some(Found::Missing(since)) if since.elapsed() < MISSING_FOR => return None,
            _ => {}
        }
        let lanes = self.lanes();
        if lanes.is_empty() {
            return None;
        }
        // A track of All accounts already plays from its own account, so only the sources the
        // listener ranked above that account are asked.
        let own = music::combined::split(&id).map(|(slug, _)| slug);
        let lanes: Vec<Lane> = lanes
            .into_iter()
            .take_while(|lane| Some(lane.slug.as_str()) != own)
            .collect();
        if lanes.is_empty() {
            self.remember(&id, None);
            return None;
        }
        let target = Target::of(track);
        let search = async {
            for lane in &lanes {
                let started = Instant::now();
                let copies = tokio::time::timeout(SOURCE_WAIT, matcher::find(&*lane.api, &target))
                    .await
                    .unwrap_or_else(|_| {
                        log::info!("sources: {} took too long for {}", lane.name, track.name);
                        Vec::new()
                    });
                if let Some(copy) = copies.into_iter().find_map(|copy| copy.id) {
                    log::info!(
                        "sources: {} by {} plays from {} ({} ms)",
                        track.name,
                        track.artists,
                        lane.name,
                        started.elapsed().as_millis()
                    );
                    return Some(Route {
                        slug: lane.slug.clone(),
                        name: lane.name,
                        id: copy,
                    });
                }
            }
            None
        };
        let route = tokio::time::timeout(ROUTE_DEADLINE, search)
            .await
            .ok()
            .flatten();
        if route.is_none() {
            log::debug!(
                "sources: no source holds {} by {}",
                track.name,
                track.artists
            );
        }
        self.remember(&id, route.clone());
        route
    }

    fn remember(&self, id: &str, route: Option<Route>) {
        let found = match &route {
            Some(route) => {
                self.originals
                    .lock()
                    .unwrap()
                    .insert(format!("{}\u{1f}{}", route.slug, route.id), id.to_owned());
                Found::Copy(route.clone())
            }
            None => Found::Missing(Instant::now()),
        };
        self.found.lock().unwrap().insert(id.to_owned(), found);
    }

    /// Takes the route of `id` back after its copy failed, so it plays from the provider.
    fn reject(&self, id: &str) {
        self.remember(id, None);
    }

    fn original_of(&self, slug: &str, copy: &str) -> Option<String> {
        self.originals
            .lock()
            .unwrap()
            .get(&format!("{slug}\u{1f}{copy}"))
            .cloned()
    }
}

/// The router `Playback` asks, set once at startup.
#[derive(Clone)]
pub(crate) struct SourceRouter(pub Arc<Router>);

impl Global for SourceRouter {}

pub(crate) fn router(cx: &App) -> Option<Arc<Router>> {
    cx.try_global::<SourceRouter>()
        .map(|router| router.0.clone())
}

/// Wraps the browsing provider's engine factory so its loads can be sent to a source.
pub(crate) fn wrap(factory: Arc<dyn PlaybackFactory>, cx: &App) -> Arc<dyn PlaybackFactory> {
    match router(cx) {
        Some(router) => Arc::new(RoutedFactory {
            inner: factory,
            router,
            handle: Io::global(cx).handle(),
        }),
        None => factory,
    }
}

/// Signs the ranked sources in and keeps the router's lanes in step with the settings and the
/// browsing session.
pub struct Sources {
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    router: Arc<Router>,
    io: Io,
    wanted: Vec<String>,
    browsing: Option<&'static str>,
    /// Whether the local library had loaded at the last refresh, since it can be a source.
    local_ready: bool,
    opened: HashMap<String, Lane>,
    task: Option<Task<()>>,
}

impl Sources {
    pub fn new(
        session: Entity<Session>,
        settings: Entity<AppSettings>,
        router: Arc<Router>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&settings, |this, _, cx| this.refresh(cx))
            .detach();
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn | SessionEvent::SignedOut | SessionEvent::LocalChanged => {
                this.refresh(cx)
            }
            _ => {}
        })
        .detach();
        let mut sources = Self {
            session,
            settings,
            router,
            io,
            wanted: Vec::new(),
            browsing: None,
            local_ready: false,
            opened: HashMap::new(),
            task: None,
        };
        sources.refresh(cx);
        sources
    }

    /// The sources playback asks, highest-ranked first, as they are signed in now.
    pub fn lanes(&self) -> Vec<Lane> {
        self.router.lanes()
    }

    /// Every source in the order they are asked, signed in or not: the ranked ones, and while
    /// "All accounts" is browsed the rest of its accounts after them.
    pub fn order(&self) -> &[String] {
        &self.wanted
    }

    /// Whether `slug` is a source only by being one of the accounts "All accounts" opened, and
    /// so stays in the order even when taken off the ranking.
    pub fn in_all_accounts(&self, slug: &str) -> bool {
        self.browsing == Some(music::combined::SLUG)
            && combined::members().iter().any(|held| held == slug)
    }

    /// The name of the source track `id` plays from, when a source rather than its own
    /// provider serves it.
    pub fn serving(&self, id: &str) -> Option<&'static str> {
        self.router.route_of(id).map(|route| route.name)
    }

    /// Whether source `slug` is signed in and being asked, as opposed to ranked but not open.
    pub fn is_open(&self, slug: &str) -> bool {
        self.router.lanes().iter().any(|lane| lane.slug == slug)
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let ranked = self.settings.read(cx).playback_sources().to_vec();
        combined::set_order(ranked.clone());
        let browsing = self.session.read(cx).provider_slug();
        let wanted = order(ranked, browsing);
        let local_ready = self.session.read(cx).local_client().is_some();
        if wanted == self.wanted
            && browsing == self.browsing
            && local_ready == self.local_ready
            && self.task.is_none()
        {
            return;
        }
        self.wanted = wanted.clone();
        self.browsing = browsing;
        self.local_ready = local_ready;

        let session = self.session.read(cx);
        let local = session.local_slug();
        // The provider being browsed already plays its own tracks.
        let mut pending: Vec<(String, Arc<dyn MusicProvider>)> = Vec::new();
        let mut ready: HashMap<String, Lane> = HashMap::new();
        for slug in wanted.iter().filter(|slug| Some(slug.as_str()) != browsing) {
            if slug == local {
                if let (Some(api), Some(factory)) =
                    (session.local_client(), session.local_playback())
                {
                    let lane = Lane {
                        slug: slug.clone(),
                        name: session.local_provider().name(),
                        api,
                        factory,
                    };
                    ready.insert(slug.clone(), lane);
                }
                continue;
            }
            if let Some(lane) = self.opened.get(slug) {
                ready.insert(slug.clone(), lane.clone());
                continue;
            }
            match session.stored_provider(slug) {
                Some(provider) => pending.push((slug.clone(), provider)),
                None => log::warn!("sources: {slug} has no account signed in, skipping it"),
            }
        }
        self.publish(&ready);
        if pending.is_empty() {
            self.task = None;
            return;
        }

        let io = self.io.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            for (slug, provider) in pending {
                let name = provider.name();
                let restored = join(io.spawn(async move { provider.restore().await })).await;
                let lane = match restored {
                    Ok(Some(session)) => Lane {
                        slug: slug.clone(),
                        name,
                        api: session.api,
                        factory: session.playback,
                    },
                    Ok(None) => {
                        log::warn!("sources: {name} has nothing stored, skipping it");
                        continue;
                    }
                    Err(error) => {
                        log::warn!("sources: cannot sign {name} in: {error:#}");
                        continue;
                    }
                };
                let stop = this
                    .update(cx, |this, _| {
                        this.opened.insert(slug.clone(), lane.clone());
                        ready.insert(slug, lane);
                        this.publish(&ready);
                    })
                    .is_err();
                if stop {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.task = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Hands the router every source signed in so far, in the listener's order.
    fn publish(&self, ready: &HashMap<String, Lane>) {
        let lanes = self
            .wanted
            .iter()
            .filter_map(|slug| ready.get(slug).cloned())
            .collect();
        self.router.set_lanes(lanes);
    }
}

/// The sources in the order they are asked. While "All accounts" is browsed every account it
/// opened is one, those the listener did not rank following the ranked ones in the order "All
/// accounts" keeps them, so with nothing ranked a server is asked before a service.
fn order(mut ranked: Vec<String>, browsing: Option<&str>) -> Vec<String> {
    if browsing == Some(music::combined::SLUG) {
        for slug in combined::members() {
            if !ranked.contains(&slug) {
                ranked.push(slug);
            }
        }
    }
    ranked
}

// ── The routed engine ───────────────────────────────────────────────────────────────────────

struct RoutedFactory {
    inner: Arc<dyn PlaybackFactory>,
    router: Arc<Router>,
    handle: tokio::runtime::Handle,
}

impl PlaybackFactory for RoutedFactory {
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
        let (primary, events) = self.inner.start(config.clone());
        let (tx, rx) = mpsc::unbounded_channel();
        let gain = AtomicU32::new(config.gain.to_bits());
        let shared = Arc::new(Shared {
            primary,
            lanes: Mutex::new(HashMap::new()),
            current: Mutex::new(Current::default()),
            router: self.router.clone(),
            config,
            gain,
            gated: AtomicBool::new(false),
            handle: self.handle.clone(),
            tx,
        });
        shared.pump(None, events);
        let events = RoutedEvents {
            rx,
            shared: Arc::downgrade(&shared),
        };
        (Box::new(RoutedPlayer(shared)), Box::new(events))
    }

    fn qualities(&self) -> Option<&'static [music::Offer]> {
        self.inner.qualities()
    }
}

/// What plays now: the original id, and the source and copy id when a source plays it.
#[derive(Clone, Debug, Default)]
struct Current {
    original: Option<String>,
    lane: Option<String>,
    copy: Option<String>,
}

struct Shared {
    primary: Box<dyn Player>,
    lanes: Mutex<HashMap<String, Box<dyn Player>>>,
    current: Mutex<Current>,
    router: Arc<Router>,
    config: PlaybackConfig,
    gain: AtomicU32,
    /// Set once the provider refused to stream, so a failed copy is not handed back to it.
    gated: AtomicBool,
    handle: tokio::runtime::Handle,
    tx: mpsc::UnboundedSender<(Option<String>, PlaybackEvent)>,
}

impl Shared {
    fn pump(&self, lane: Option<String>, mut events: Box<dyn PlaybackEvents>) {
        let tx = self.tx.clone();
        self.handle.spawn(async move {
            while let Some(event) = events.next().await {
                if tx.send((lane.clone(), event)).is_err() {
                    break;
                }
            }
        });
    }

    /// Runs `act` on the engine of source `slug`, starting it the first time.
    fn with_lane<T>(&self, slug: &str, act: impl FnOnce(&dyn Player) -> T) -> Option<T> {
        let mut lanes = self.lanes.lock().unwrap();
        if !lanes.contains_key(slug) {
            let lane = self.router.lane(slug)?;
            let config = PlaybackConfig {
                gain: f32::from_bits(self.gain.load(Ordering::Relaxed)),
                ..self.config.clone()
            };
            let (engine, events) = lane.factory.start(config);
            self.pump(Some(slug.to_owned()), events);
            lanes.insert(slug.to_owned(), engine);
        }
        lanes.get(slug).map(|engine| act(engine.as_ref()))
    }

    /// Runs `act` on whichever engine plays now.
    fn with_current<T>(&self, act: impl FnOnce(&dyn Player) -> T) -> T {
        let lane = self.current.lock().unwrap().lane.clone();
        match lane {
            Some(slug) => {
                let lanes = self.lanes.lock().unwrap();
                match lanes.get(&slug) {
                    Some(engine) => act(engine.as_ref()),
                    None => act(self.primary.as_ref()),
                }
            }
            None => act(self.primary.as_ref()),
        }
    }

    /// Sends track `id` to the source that holds it, or to the provider, and silences whichever
    /// engine played before when that is another one.
    fn open(
        &self,
        id: &str,
        load: impl Fn(&dyn Player, &str, bool) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let route = self.router.route_of(id);
        let before = self.current.lock().unwrap().clone();
        let lane = route.as_ref().map(|route| route.slug.clone());
        let same_engine = before.lane == lane;
        if !same_engine {
            match &before.lane {
                Some(slug) => {
                    self.with_lane(slug, |engine| engine.pause());
                }
                None if before.original.is_some() => self.primary.pause(),
                None => {}
            }
        }
        *self.current.lock().unwrap() = Current {
            original: Some(id.to_owned()),
            lane,
            copy: route.as_ref().map(|route| route.id.clone()),
        };
        match route {
            Some(route) => self
                .with_lane(&route.slug, |engine| load(engine, &route.id, same_engine))
                .unwrap_or_else(|| {
                    // The source signed out since the track was found.
                    self.router.reject(id);
                    let mut current = self.current.lock().unwrap();
                    current.lane = None;
                    current.copy = None;
                    drop(current);
                    if self.gated.load(Ordering::Relaxed) {
                        anyhow::bail!("its source signed out and the provider is not streaming");
                    }
                    load(self.primary.as_ref(), id, false)
                }),
            None => load(self.primary.as_ref(), id, same_engine),
        }
    }

    /// Sends the current track back to the provider's own stream after its copy failed. When the
    /// provider cannot take it, the track is reported unavailable so playback moves on.
    fn fall_back(&self) -> Option<PlaybackEvent> {
        let current = {
            let mut current = self.current.lock().unwrap();
            let slug = current.lane.take()?;
            current.copy = None;
            (slug, current.original.clone())
        };
        let (slug, Some(original)) = current else {
            return None;
        };
        self.router.reject(&original);
        self.with_lane(&slug, |engine| engine.pause());
        let unavailable = PlaybackEvent::Unavailable {
            id: Some(original.clone()),
            timed_out: false,
        };
        if self.gated.load(Ordering::Relaxed) {
            log::warn!("sources: {slug} could not play its copy and the provider is not streaming");
            return Some(unavailable);
        }
        log::warn!("sources: {slug} could not play its copy, using the provider's stream");
        match self.primary.load(&original, Duration::ZERO, false) {
            Ok(()) => None,
            Err(error) => {
                log::warn!("sources: the provider cannot play it either: {error:#}");
                Some(unavailable)
            }
        }
    }

    /// Puts an event from engine `lane` into the original track's terms, or drops it.
    fn translate(&self, lane: Option<String>, event: PlaybackEvent) -> Option<PlaybackEvent> {
        let current = self.current.lock().unwrap().clone();
        if !matches!(event, PlaybackEvent::Position { .. }) {
            log::debug!("sources: from {lane:?} while {current:?}: {event:?}");
        }
        if lane.is_none() && matches!(event, PlaybackEvent::Gated | PlaybackEvent::Refused) {
            self.gated.store(true, Ordering::Relaxed);
        }
        let from_current = lane == current.lane;
        match &event {
            // Engine-wide news is the output's, whichever engine saw it.
            PlaybackEvent::OutputChanged { heard } => {
                let heard = heard
                    .clone()
                    .map(|(id, at)| (self.original(&lane, &id), at));
                return Some(PlaybackEvent::OutputChanged { heard });
            }
            PlaybackEvent::Signal { id, track } => {
                return Some(PlaybackEvent::Signal {
                    id: self.original(&lane, id),
                    track: track.clone(),
                });
            }
            _ if !from_current => return None,
            _ => {}
        }
        let Some(slug) = lane else {
            return Some(event);
        };
        let failed = match &event {
            PlaybackEvent::Unavailable { id, .. } | PlaybackEvent::Throttled { id } => {
                id.is_none() || *id == current.copy
            }
            PlaybackEvent::Refused | PlaybackEvent::Gated | PlaybackEvent::Blocked => true,
            _ => false,
        };
        if failed {
            return self.fall_back();
        }
        let rename = |id: Option<String>| id.map(|id| self.original(&Some(slug.clone()), &id));
        Some(match event {
            PlaybackEvent::Loading { id, at } => PlaybackEvent::Loading { id: rename(id), at },
            PlaybackEvent::Playing { id, at } => PlaybackEvent::Playing { id: rename(id), at },
            PlaybackEvent::Paused { id, at } => PlaybackEvent::Paused { id: rename(id), at },
            PlaybackEvent::Position { id, at } => PlaybackEvent::Position { id: rename(id), at },
            PlaybackEvent::Seeked { id, at } => PlaybackEvent::Seeked { id: rename(id), at },
            PlaybackEvent::Length { id, duration } => PlaybackEvent::Length {
                id: rename(id),
                duration,
            },
            PlaybackEvent::Downloaded { id } => PlaybackEvent::Downloaded { id: rename(id) },
            PlaybackEvent::Ended { id } => PlaybackEvent::Ended { id: rename(id) },
            PlaybackEvent::SteppedBack { id } => PlaybackEvent::SteppedBack { id: rename(id) },
            PlaybackEvent::Unavailable { id, timed_out } => PlaybackEvent::Unavailable {
                id: rename(id),
                timed_out,
            },
            PlaybackEvent::Throttled { id } => PlaybackEvent::Throttled { id: rename(id) },
            other => other,
        })
    }

    /// The original id a copy plays for, or the id itself when it is the provider's own.
    fn original(&self, lane: &Option<String>, id: &str) -> String {
        match lane {
            Some(slug) => self
                .router
                .original_of(slug, id)
                .unwrap_or_else(|| id.to_owned()),
            None => id.to_owned(),
        }
    }
}

struct RoutedPlayer(Arc<Shared>);

impl Player for RoutedPlayer {
    fn load(&self, track_id: &str, at: Duration, seamless: bool) -> anyhow::Result<()> {
        self.0.open(track_id, |engine, id, same| {
            engine.load(id, at, seamless && same)
        })
    }

    fn load_paused_at(&self, track_id: &str, at: Duration) -> anyhow::Result<()> {
        self.0
            .open(track_id, |engine, id, _| engine.load_paused_at(id, at))
    }

    fn preload(&self, track_id: &str, segue: bool) -> anyhow::Result<()> {
        match self.0.router.route_of(track_id) {
            Some(route) => {
                let lane_now = self.0.current.lock().unwrap().lane.clone();
                let segue = segue && lane_now.as_deref() == Some(route.slug.as_str());
                self.0
                    .with_lane(&route.slug, |engine| engine.preload(&route.id, segue))
                    .unwrap_or(Ok(()))
            }
            None => {
                let segue = segue && self.0.current.lock().unwrap().lane.is_none();
                self.0.primary.preload(track_id, segue)
            }
        }
    }

    fn unline(&self) {
        self.0.with_current(|engine| engine.unline());
    }

    fn within(&self, collection: Option<&music::connect::Collection>) {
        self.0.primary.within(collection);
    }

    fn play(&self) {
        self.0.with_current(|engine| engine.play());
    }

    fn pause(&self) {
        self.0.with_current(|engine| engine.pause());
    }

    fn seek(&self, position: Duration) {
        self.0.with_current(|engine| engine.seek(position));
    }

    fn set_gain(&self, gain: f32) {
        self.0.gain.store(gain.to_bits(), Ordering::Relaxed);
        self.0.primary.set_gain(gain);
        for engine in self.0.lanes.lock().unwrap().values() {
            engine.set_gain(gain);
        }
    }

    fn spectrum(&self) -> Option<Spectrum> {
        self.0.with_current(|engine| engine.spectrum())
    }

    fn download(
        &self,
        track_id: &str,
        progress: music::Fraction,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        self.0.primary.download(track_id, progress)
    }

    fn downloaded(&self, track_id: &str) -> bool {
        self.0.primary.downloaded(track_id)
    }

    fn plays_offline(&self, track_id: &str) -> bool {
        self.0.primary.plays_offline(track_id)
    }

    fn discard(&self, track_id: &str) {
        self.0.primary.discard(track_id)
    }

    fn unseal(&self, track_ids: Vec<String>) -> BoxFuture<'static, ()> {
        self.0.primary.unseal(track_ids)
    }
}

struct RoutedEvents {
    rx: mpsc::UnboundedReceiver<(Option<String>, PlaybackEvent)>,
    shared: Weak<Shared>,
}

#[async_trait]
impl PlaybackEvents for RoutedEvents {
    async fn next(&mut self) -> Option<PlaybackEvent> {
        loop {
            let (lane, event) = self.rx.recv().await?;
            let shared = self.shared.upgrade()?;
            if let Some(event) = shared.translate(lane, event) {
                return Some(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use music::equalizer::{Curve, EqualizerWriter};

    use super::*;

    const ORIGINAL: &str = "yt:beat-it";
    const COPY: &str = "local:beat-it";

    /// What the fake engines were asked to do, in order.
    #[derive(Clone, Default)]
    struct Calls(Arc<Mutex<Vec<String>>>);

    impl Calls {
        fn push(&self, call: String) {
            self.0.lock().unwrap().push(call);
        }

        fn taken(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    /// An engine that records its calls under `name` and plays nothing.
    struct Fake {
        name: &'static str,
        calls: Calls,
    }

    impl Player for Fake {
        fn load(&self, track_id: &str, _at: Duration, seamless: bool) -> anyhow::Result<()> {
            self.calls
                .push(format!("{} load {track_id} {seamless}", self.name));
            Ok(())
        }

        fn load_paused_at(&self, track_id: &str, _at: Duration) -> anyhow::Result<()> {
            self.calls.push(format!("{} hold {track_id}", self.name));
            Ok(())
        }

        fn preload(&self, track_id: &str, segue: bool) -> anyhow::Result<()> {
            self.calls
                .push(format!("{} preload {track_id} {segue}", self.name));
            Ok(())
        }

        fn play(&self) {}

        fn pause(&self) {
            self.calls.push(format!("{} pause", self.name));
        }

        fn seek(&self, _position: Duration) {}

        fn set_gain(&self, _gain: f32) {}
    }

    /// A routed engine over a fake provider and one fake source, with `ORIGINAL` found as
    /// `COPY` on the source.
    fn routed(calls: &Calls) -> (Shared, tokio::runtime::Runtime) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let router = Arc::new(Router::default());
        router.remember(
            ORIGINAL,
            Some(Route {
                slug: "local".to_owned(),
                name: "Local",
                id: COPY.to_owned(),
            }),
        );
        let config = PlaybackConfig {
            normalisation: false,
            gapless: true,
            position_interval: Duration::from_millis(500),
            gain: 1.0,
            equalizer: EqualizerWriter::new(false, Curve::bands(&[])).reader(),
            transcode: Default::default(),
            quality: Default::default(),
            meter: Default::default(),
            analyzer: Default::default(),
            vault: None,
        };
        let (tx, _) = mpsc::unbounded_channel();
        let lane: Box<dyn Player> = Box::new(Fake {
            name: "lane",
            calls: calls.clone(),
        });
        let shared = Shared {
            primary: Box::new(Fake {
                name: "provider",
                calls: calls.clone(),
            }),
            lanes: Mutex::new(HashMap::from([("local".to_owned(), lane)])),
            current: Mutex::new(Current::default()),
            router,
            config,
            gain: AtomicU32::new(1f32.to_bits()),
            gated: AtomicBool::new(false),
            handle: runtime.handle().clone(),
            tx,
        };
        (shared, runtime)
    }

    fn open(shared: &Shared, id: &str) {
        shared
            .open(id, |engine, id, same| engine.load(id, Duration::ZERO, same))
            .unwrap();
    }

    fn lane() -> Option<String> {
        Some("local".to_owned())
    }

    #[test]
    fn a_track_a_source_holds_loads_there_and_reports_as_the_original() {
        let calls = Calls::default();
        let (shared, _runtime) = routed(&calls);
        open(&shared, ORIGINAL);
        assert_eq!(calls.taken(), [format!("lane load {COPY} false")]);

        let playing = shared.translate(
            lane(),
            PlaybackEvent::Playing {
                id: Some(COPY.to_owned()),
                at: Duration::ZERO,
            },
        );
        assert_eq!(
            playing,
            Some(PlaybackEvent::Playing {
                id: Some(ORIGINAL.to_owned()),
                at: Duration::ZERO,
            })
        );
    }

    #[test]
    fn the_provider_refusing_while_a_source_plays_is_dropped() {
        let calls = Calls::default();
        let (shared, _runtime) = routed(&calls);
        open(&shared, ORIGINAL);
        assert_eq!(shared.translate(None, PlaybackEvent::Gated), None);
        assert_eq!(
            shared.translate(
                None,
                PlaybackEvent::Ended {
                    id: Some("yt:other".to_owned())
                }
            ),
            None
        );
    }

    #[test]
    fn a_failed_copy_falls_back_to_the_provider() {
        let calls = Calls::default();
        let (shared, _runtime) = routed(&calls);
        open(&shared, ORIGINAL);
        calls.taken();

        let failed = PlaybackEvent::Unavailable {
            id: Some(COPY.to_owned()),
            timed_out: false,
        };
        assert_eq!(shared.translate(lane(), failed), None);
        assert_eq!(
            calls.taken(),
            [
                "lane pause".to_owned(),
                format!("provider load {ORIGINAL} false")
            ]
        );
        assert_eq!(shared.router.route_of(ORIGINAL), None);
        assert!(shared.router.knows(ORIGINAL));

        // the provider now plays it, so its own events pass through untouched
        let playing = PlaybackEvent::Playing {
            id: Some(ORIGINAL.to_owned()),
            at: Duration::ZERO,
        };
        assert_eq!(shared.translate(None, playing.clone()), Some(playing));
    }

    #[test]
    fn a_failed_copy_is_unavailable_while_the_provider_is_gated() {
        let calls = Calls::default();
        let (shared, _runtime) = routed(&calls);
        open(&shared, ORIGINAL);
        assert_eq!(shared.translate(None, PlaybackEvent::Gated), None);
        calls.taken();

        assert_eq!(
            shared.translate(lane(), PlaybackEvent::Refused),
            Some(PlaybackEvent::Unavailable {
                id: Some(ORIGINAL.to_owned()),
                timed_out: false,
            })
        );
        assert_eq!(calls.taken(), ["lane pause".to_owned()]);
    }

    #[test]
    fn a_track_no_source_holds_goes_to_the_provider_and_silences_the_source() {
        let calls = Calls::default();
        let (shared, _runtime) = routed(&calls);
        open(&shared, ORIGINAL);
        calls.taken();
        open(&shared, "yt:thriller");
        assert_eq!(
            calls.taken(),
            [
                "lane pause".to_owned(),
                "provider load yt:thriller false".to_owned()
            ]
        );
        // a late event from the source's copy no longer reaches playback
        let late = PlaybackEvent::Ended {
            id: Some(COPY.to_owned()),
        };
        assert_eq!(shared.translate(lane(), late), None);
    }

    #[test]
    fn the_router_knows_a_track_it_was_asked_about() {
        let router = Router::default();
        assert!(!router.knows(ORIGINAL));
        router.remember(ORIGINAL, None);
        assert!(router.knows(ORIGINAL));
        assert_eq!(router.route_of(ORIGINAL), None);
    }
}
