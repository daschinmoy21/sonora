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
    ProviderSession, Shape, SignIn, SignInFailure, SignInProblem,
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

/// The accounts whose service refused the sign-in they kept the last time "All accounts" opened,
/// so they were left out until the listener signs in to them again.
static REFUSED: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Keeps the listener's ranking of their accounts for the next time "All accounts" opens.
pub fn set_order(slugs: Vec<String>) {
    *ORDER.write().unwrap() = slugs;
}

/// The accounts "All accounts" opened last, highest-ranked first: the ones the listener ranked
/// in their order, then the rest with servers before services.
pub fn members() -> Vec<String> {
    OPENED.read().unwrap().clone()
}

/// The accounts "All accounts" left out when it last opened because their service refused the
/// sign-in they kept, as with cookies that expired. Each needs the listener to sign in again.
pub fn refused() -> Vec<String> {
    REFUSED.read().unwrap().clone()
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

    /// What an account is called among the others: its provider's name, with the account's own
    /// name behind it for a provider that keeps several.
    pub fn label(provider: &dyn MusicProvider) -> String {
        match provider.keeps_several().then(|| provider.account_name()) {
            Some(Some(account)) => format!("{} ({account})", provider.name()),
            _ => provider.name().to_owned(),
        }
    }
}

/// Whether `account`'s service refused the sign-in it kept, which only signing in again mends. A
/// provider answers that with nothing restored while the sign-in is still kept, or with a
/// credentials failure, after which some forget the sign-in. An account signed out while it was
/// being opened has nothing kept and was not refused.
fn turned_down(account: &dyn MusicProvider, restored: &Result<Option<ProviderSession>>) -> bool {
    match restored {
        Ok(Some(_)) => false,
        Ok(None) => account.stored(),
        Err(error) => matches!(
            error.downcast_ref(),
            Some(SignInFailure(SignInProblem::Credentials))
        ),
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
            REFUSED.write().unwrap().clear();
            return Ok(None);
        }
        let restored = join_all(
            accounts
                .iter()
                .map(|account| tokio::time::timeout(OPEN_WAIT, account.restore())),
        )
        .await;
        let mut opened = Vec::new();
        let mut refused = Vec::new();
        for (account, restored) in accounts.into_iter().zip(restored) {
            let slug = account.slug();
            let Ok(restored) = restored else {
                log::warn!("combined: {slug} took too long to open");
                continue;
            };
            if turned_down(account.as_ref(), &restored) {
                refused.push(slug.to_owned());
            }
            match restored {
                Ok(Some(session)) => opened.push((account, session)),
                Ok(None) => log::warn!("combined: {slug} has no usable sign-in, leaving it out"),
                Err(error) => log::warn!("combined: {slug} did not open: {error:#}"),
            }
        }
        *REFUSED.write().unwrap() = refused;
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
