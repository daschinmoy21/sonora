//! Plays each track on the engine of the account it came from. Every account's engine starts the
//! first time one of its tracks is asked for, and only the engine playing now is heard from,
//! with its ids put back in "All accounts" terms.
//!
//! An account that refuses to stream, such as YouTube asking for a sign-in, only loses its own
//! tracks: each is reported unavailable, so playback moves on and the other accounts keep
//! playing, where on its own the account would stop playback altogether.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::future::BoxFuture;
use music::combined::{join, split};
use music::{
    Fraction, PlaybackConfig, PlaybackEvent, PlaybackEvents, PlaybackFactory, Player, Spectrum,
};
use tokio::sync::mpsc;

/// The engines of the accounts "All accounts" was opened with, by slug.
pub struct Factory {
    members: Arc<HashMap<String, Arc<dyn PlaybackFactory>>>,
    handle: tokio::runtime::Handle,
}

impl Factory {
    pub fn new(
        members: HashMap<String, Arc<dyn PlaybackFactory>>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            members: Arc::new(members),
            handle,
        }
    }
}

impl PlaybackFactory for Factory {
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            members: self.members.clone(),
            engines: Mutex::new(HashMap::new()),
            current: Mutex::new(None),
            loaded: Mutex::new(None),
            refusing: Mutex::new(HashSet::new()),
            gain: AtomicU32::new(config.gain.to_bits()),
            config,
            handle: self.handle.clone(),
            tx,
        });
        let events = Events {
            rx,
            shared: Arc::downgrade(&shared),
        };
        (Box::new(Dispatch(shared)), Box::new(events))
    }
}

struct Shared {
    members: Arc<HashMap<String, Arc<dyn PlaybackFactory>>>,
    engines: Mutex<HashMap<String, Box<dyn Player>>>,
    /// The account whose engine plays now.
    current: Mutex<Option<String>>,
    /// The "All accounts" id of the track loaded last, which a refusal is reported against.
    loaded: Mutex<Option<String>>,
    /// The accounts that refused to stream, whose tracks are reported unavailable from then on.
    refusing: Mutex<HashSet<String>>,
    gain: AtomicU32,
    config: PlaybackConfig,
    handle: tokio::runtime::Handle,
    tx: mpsc::UnboundedSender<(String, PlaybackEvent)>,
}

impl Shared {
    /// Runs `act` on account `slug`'s engine, starting it the first time.
    fn with<T>(&self, slug: &str, act: impl FnOnce(&dyn Player) -> T) -> Result<T> {
        let mut engines = self.engines.lock().unwrap();
        if !engines.contains_key(slug) {
            let factory = self
                .members
                .get(slug)
                .ok_or_else(|| anyhow!("the account {slug} is not open in All accounts"))?;
            let config = PlaybackConfig {
                gain: f32::from_bits(self.gain.load(Ordering::Relaxed)),
                ..self.config.clone()
            };
            let (engine, mut events) = factory.start(config);
            let tx = self.tx.clone();
            let owner = slug.to_owned();
            self.handle.spawn(async move {
                while let Some(event) = events.next().await {
                    if tx.send((owner.clone(), event)).is_err() {
                        break;
                    }
                }
            });
            engines.insert(slug.to_owned(), engine);
        }
        Ok(act(engines[slug].as_ref()))
    }

    fn with_current<T>(&self, act: impl FnOnce(&dyn Player) -> T) -> Option<T> {
        let slug = self.current.lock().unwrap().clone()?;
        self.with(&slug, act).ok()
    }

    /// Makes `slug` the account heard, quieting the one before it. Answers whether it was
    /// already the one, which a gapless segue needs.
    fn switch_to(&self, slug: &str) -> bool {
        let before = self.current.lock().unwrap().replace(slug.to_owned());
        match before {
            Some(before) if before == slug => true,
            Some(before) => {
                self.with(&before, |engine| engine.pause()).ok();
                false
            }
            None => false,
        }
    }

    /// Loads track `id` of account `slug` with `load`, or reports it unavailable at once when
    /// that account refused to stream.
    fn open(&self, track_id: &str, slug: &str, load: impl FnOnce() -> Result<()>) -> Result<()> {
        *self.loaded.lock().unwrap() = Some(track_id.to_owned());
        if !self.refusing.lock().unwrap().contains(slug) {
            return load();
        }
        let unavailable = PlaybackEvent::Unavailable {
            id: split(track_id).map(|(_, id)| id.to_owned()),
            timed_out: false,
        };
        self.tx.send((slug.to_owned(), unavailable)).ok();
        Ok(())
    }

    /// Notes that account `slug` refused to stream, and reports its track unavailable when it is
    /// the one heard, rather than passing on a refusal that would stop every account.
    fn refused(&self, slug: &str) -> Option<PlaybackEvent> {
        if self.refusing.lock().unwrap().insert(slug.to_owned()) {
            log::warn!("combined: {slug} refuses to stream, so its tracks are skipped");
        }
        if self.current.lock().unwrap().as_deref() != Some(slug) {
            return None;
        }
        let id = self
            .loaded
            .lock()
            .unwrap()
            .clone()
            .filter(|id| split(id).is_some_and(|(owner, _)| owner == slug));
        Some(PlaybackEvent::Unavailable {
            id,
            timed_out: false,
        })
    }

    /// Puts an event from account `slug`'s engine in "All accounts" terms, or drops it when that
    /// engine is not the one heard.
    fn translate(&self, slug: &str, event: PlaybackEvent) -> Option<PlaybackEvent> {
        let tag = |id: Option<String>| id.map(|id| join(slug, &id));
        if matches!(event, PlaybackEvent::Gated | PlaybackEvent::Refused) {
            return self.refused(slug);
        }
        match event {
            PlaybackEvent::Signal { id, track } => {
                return Some(PlaybackEvent::Signal {
                    id: join(slug, &id),
                    track,
                });
            }
            PlaybackEvent::OutputChanged { heard } => {
                return Some(PlaybackEvent::OutputChanged {
                    heard: heard.map(|(id, at)| (join(slug, &id), at)),
                });
            }
            _ if self.current.lock().unwrap().as_deref() != Some(slug) => return None,
            _ => {}
        }
        Some(match event {
            PlaybackEvent::Loading { id, at } => PlaybackEvent::Loading { id: tag(id), at },
            PlaybackEvent::Playing { id, at } => PlaybackEvent::Playing { id: tag(id), at },
            PlaybackEvent::Paused { id, at } => PlaybackEvent::Paused { id: tag(id), at },
            PlaybackEvent::Position { id, at } => PlaybackEvent::Position { id: tag(id), at },
            PlaybackEvent::Seeked { id, at } => PlaybackEvent::Seeked { id: tag(id), at },
            PlaybackEvent::Length { id, duration } => PlaybackEvent::Length {
                id: tag(id),
                duration,
            },
            PlaybackEvent::Downloaded { id } => PlaybackEvent::Downloaded { id: tag(id) },
            PlaybackEvent::Ended { id } => PlaybackEvent::Ended { id: tag(id) },
            PlaybackEvent::SteppedBack { id } => PlaybackEvent::SteppedBack { id: tag(id) },
            PlaybackEvent::Unavailable { id, timed_out } => PlaybackEvent::Unavailable {
                id: tag(id),
                timed_out,
            },
            PlaybackEvent::Throttled { id } => PlaybackEvent::Throttled { id: tag(id) },
            other => other,
        })
    }
}

/// The account and own id of an "All accounts" track id.
fn parts(id: &str) -> Result<(&str, &str)> {
    split(id).ok_or_else(|| anyhow!("{id} is not a track of All accounts"))
}

struct Dispatch(Arc<Shared>);

impl Player for Dispatch {
    fn load(&self, track_id: &str, at: Duration, seamless: bool) -> Result<()> {
        let (slug, id) = parts(track_id)?;
        let same = self.0.switch_to(slug);
        self.0.open(track_id, slug, || {
            self.0
                .with(slug, |engine| engine.load(id, at, seamless && same))?
        })
    }

    fn load_paused_at(&self, track_id: &str, at: Duration) -> Result<()> {
        let (slug, id) = parts(track_id)?;
        self.0.switch_to(slug);
        self.0.open(track_id, slug, || {
            self.0.with(slug, |engine| engine.load_paused_at(id, at))?
        })
    }

    fn preload(&self, track_id: &str, segue: bool) -> Result<()> {
        let (slug, id) = parts(track_id)?;
        if self.0.refusing.lock().unwrap().contains(slug) {
            return Ok(());
        }
        let same = self.0.current.lock().unwrap().as_deref() == Some(slug);
        self.0
            .with(slug, |engine| engine.preload(id, segue && same))?
    }

    fn unline(&self) {
        self.0.with_current(|engine| engine.unline());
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
        for engine in self.0.engines.lock().unwrap().values() {
            engine.set_gain(gain);
        }
    }

    fn spectrum(&self) -> Option<Spectrum> {
        self.0.with_current(|engine| engine.spectrum()).flatten()
    }

    fn download(&self, track_id: &str, progress: Fraction) -> BoxFuture<'static, Result<()>> {
        match parts(track_id) {
            Ok((slug, id)) => match self.0.with(slug, |engine| engine.download(id, progress)) {
                Ok(download) => download,
                Err(error) => Box::pin(async move { Err(error) }),
            },
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    fn downloaded(&self, track_id: &str) -> bool {
        parts(track_id)
            .and_then(|(slug, id)| self.0.with(slug, |engine| engine.downloaded(id)))
            .unwrap_or(false)
    }

    fn plays_offline(&self, track_id: &str) -> bool {
        parts(track_id)
            .and_then(|(slug, id)| self.0.with(slug, |engine| engine.plays_offline(id)))
            .unwrap_or(false)
    }

    fn discard(&self, track_id: &str) {
        if let Ok((slug, id)) = parts(track_id) {
            self.0.with(slug, |engine| engine.discard(id)).ok();
        }
    }

    fn unseal(&self, track_ids: Vec<String>) -> BoxFuture<'static, ()> {
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for track_id in &track_ids {
            if let Ok((slug, id)) = parts(track_id) {
                grouped
                    .entry(slug.to_owned())
                    .or_default()
                    .push(id.to_owned());
            }
        }
        let jobs: Vec<_> = grouped
            .into_iter()
            .filter_map(|(slug, ids)| self.0.with(&slug, |engine| engine.unseal(ids)).ok())
            .collect();
        Box::pin(async move {
            futures::future::join_all(jobs).await;
        })
    }
}

struct Events {
    rx: mpsc::UnboundedReceiver<(String, PlaybackEvent)>,
    shared: Weak<Shared>,
}

#[async_trait]
impl PlaybackEvents for Events {
    async fn next(&mut self) -> Option<PlaybackEvent> {
        loop {
            let (slug, event) = self.rx.recv().await?;
            let shared = self.shared.upgrade()?;
            if let Some(event) = shared.translate(&slug, event) {
                return Some(event);
            }
        }
    }
}
