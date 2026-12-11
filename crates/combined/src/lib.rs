//! "All accounts": every streaming account and server the listener is signed in to, browsed as
//! one library and played each from its own account.
//!
//! It is an account like any other to the rest of the app. It signs in to nothing itself: it
//! opens the accounts that already have a sign-in kept, so it is offered once there are two of
//! them.

mod api;
mod ids;
mod merge;
mod playback;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use futures::future::join_all;
use music::{
    Capabilities, Catalog, InputSource, MusicProvider, PlaybackFactory, PromptSink,
    ProviderSession, Shape, SignIn,
};

pub use music::combined::SLUG;

/// What "All accounts" is called in the account menu.
pub const NAME: &str = "All accounts";

/// How long opening one account may take before "All accounts" opens without it.
const OPEN_WAIT: Duration = Duration::from_secs(20);

/// The order the listener ranked their accounts in, highest first, which decides whose copy of
/// a song the library keeps. Accounts it does not name follow, servers before services.
static ORDER: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// The accounts "All accounts" opened last, in the order their copies win.
static OPENED: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Keeps the listener's ranking of their accounts for the next time "All accounts" opens.
pub fn set_order(slugs: Vec<String>) {
    *ORDER.write().unwrap() = slugs;
}

/// The accounts "All accounts" opened last, highest-ranked first: the ones the listener ranked
/// in their order, then the rest with servers before services.
pub fn members() -> Vec<String> {
    OPENED.read().unwrap().clone()
}

pub struct Combined {
    /// Every provider the app knows, each account's first one; their further accounts are read
    /// from them when "All accounts" opens.
    providers: Vec<Arc<dyn MusicProvider>>,
}

impl Combined {
    pub fn new(providers: Vec<Arc<dyn MusicProvider>>) -> Self {
        Self { providers }
    }

    /// Every account with a sign-in kept, further accounts of a provider included.
    fn accounts(&self) -> Vec<Arc<dyn MusicProvider>> {
        self.providers
            .iter()
            .flat_map(|provider| std::iter::once(provider.clone()).chain(provider.siblings()))
            .filter(|provider| provider.stored())
            .collect()
    }

    fn label(provider: &dyn MusicProvider) -> String {
        match provider.keeps_several().then(|| provider.account_name()) {
            Some(Some(account)) => format!("{} ({account})", provider.name()),
            _ => provider.name().to_owned(),
        }
    }
}

/// Everything any account can do. A control that only some accounts answer is still offered,
/// and on another account's item it reports that the account cannot.
fn union(all: &[Capabilities]) -> Capabilities {
    let any = |pick: fn(&Capabilities) -> bool| all.iter().any(pick);
    Capabilities {
        follow_artists: any(|c| c.follow_artists),
        radio: any(|c| c.radio),
        // An account's own collection radio cannot be asked of another's collection, so the app
        // blends one from track radios instead, which every account with radio answers.
        collection_radio: &[],
        playcounts: any(|c| c.playcounts),
        pins: false,
        transcode: any(|c| c.transcode),
        playlist_covers: any(|c| c.playlist_covers),
        smart_playlists: false,
        playlist_order: any(|c| c.playlist_order),
        keeps: any(|c| c.keeps),
        downloads: any(|c| c.downloads),
        plain_downloads: false,
        qualities: &[],
        download_gap: all.iter().map(|c| c.download_gap).max().unwrap_or_default(),
        song_arrival: None,
        playlist_arrival: None,
        playlist_visibility: any(|c| c.playlist_visibility),
    }
}

#[async_trait]
impl MusicProvider for Combined {
    fn name(&self) -> &'static str {
        NAME
    }

    fn slug(&self) -> &'static str {
        SLUG
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        Vec::new()
    }

    /// Offered once two accounts have a sign-in kept, since one alone is that account.
    fn stored(&self) -> bool {
        self.accounts().len() >= 2
    }

    fn reach(&self) -> Option<String> {
        self.accounts().iter().find_map(|account| account.reach())
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        let accounts = self.accounts();
        if accounts.len() < 2 {
            return Ok(None);
        }
        let opened = join_all(accounts.iter().map(|account| async move {
            match tokio::time::timeout(OPEN_WAIT, account.restore()).await {
                Ok(Ok(Some(session))) => Some((account.clone(), session)),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    log::warn!("combined: {} did not open: {error:#}", account.slug());
                    None
                }
                Err(_) => {
                    log::warn!("combined: {} took too long to open", account.slug());
                    None
                }
            }
        }))
        .await;
        let mut opened: Vec<_> = opened.into_iter().flatten().collect();
        if opened.is_empty() {
            bail!("none of the accounts could be opened");
        }
        let order = ORDER.read().unwrap().clone();
        opened.sort_by_key(|(account, session)| {
            let ranked = order
                .iter()
                .position(|slug| slug == account.slug())
                .unwrap_or(usize::MAX);
            (ranked, !session.shape.is_catalog())
        });
        log::info!(
            "combined: opened {}",
            opened
                .iter()
                .map(|(account, _)| account.slug())
                .collect::<Vec<_>>()
                .join(", ")
        );
        *OPENED.write().unwrap() = opened
            .iter()
            .map(|(account, _)| account.slug().to_owned())
            .collect();
        let capabilities: Vec<Capabilities> = opened
            .iter()
            .map(|(_, session)| session.capabilities)
            .collect();
        let shape = match opened.iter().any(|(_, session)| session.shape.is_catalog()) {
            true => Shape::Catalog(Catalog::Fixed),
            false => Shape::Saved,
        };
        let authenticated = opened.iter().any(|(_, session)| session.authenticated);
        let mut factories: HashMap<String, Arc<dyn PlaybackFactory>> = HashMap::new();
        let members: Vec<api::Member> = opened
            .into_iter()
            .map(|(account, session)| {
                factories.insert(account.slug().to_owned(), session.playback);
                api::Member {
                    slug: account.slug().to_owned(),
                    name: Self::label(account.as_ref()),
                    api: session.api,
                    shape: session.shape,
                }
            })
            .collect();
        let api = Arc::new(api::Merged::new(members));
        let profile = music::MusicApi::profile(api.as_ref()).await?;
        Ok(Some(ProviderSession {
            profile,
            api,
            playback: Arc::new(playback::Factory::new(
                factories,
                tokio::runtime::Handle::current(),
            )),
            shape,
            authenticated,
            capabilities: union(&capabilities),
        }))
    }

    async fn sign_in(
        &self,
        _method: SignIn,
        _prompt: PromptSink,
        _input: InputSource,
    ) -> Result<ProviderSession> {
        match self.restore().await? {
            Some(session) => Ok(session),
            None => bail!("sign in to two accounts first, then All accounts shows them together"),
        }
    }

    /// Signing out of "All accounts" leaves each account signed in.
    fn sign_out(&self) {}
}
