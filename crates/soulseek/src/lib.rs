//! A client for slskd, the Soulseek daemon a listener runs on their own server, and the reading
//! of what its searches find.
//!
//! Soulseek is not a source playback can stream from: a peer's upload queue can hold a file for
//! hours. Sonora uses it to fill the listener's library instead. slskd downloads into a folder
//! their Navidrome server reads, and the track then plays from Navidrome. This crate only talks to
//! slskd and ranks results; when to download and what happens after is the app's business.

mod client;
mod folders;

pub use client::{Client, Login, Search, SearchState, Transfer, TransferState};
pub use folders::{Folder, Format, Peer, Response, Shared, WireFile, folders};
