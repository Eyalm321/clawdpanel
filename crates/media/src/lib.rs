//! clawdpanel-media — the radio/VOD playback spine for the Rust/Slint rewrite
//! (S7, #54). A port of Go's `internal/audio` + `internal/radio` +
//! `internal/station`:
//!
//! * [`parse`] — station-source parsing ([`parse_item`], [`has_multiple_tracks`]).
//! * [`event`] — the [`Event`]/[`State`] spine + [`ResolvedTrack`].
//! * [`player`] / [`backend`] — the native [`Player`] trait + per-OS backends.
//! * [`controller`] — the single-track [`Controller`] (retry-once, sticky error,
//!   progress throttle, threading contract).
//! * [`station`] — the [`StationPlayer`] queue engine ([`TrackController`] seam).
//! * [`resolver`] — the [`StreamResolver`]/[`PlaylistExpander`] seams + the
//!   `rusty_ytdl` impl behind them (the XL extraction risk).
//! * `address` — which addresses the local proxy takes.
//! * `channel` — finds the live video a default station plays today.
//! * `ytdlp` — asks an installed yt-dlp for the sound of an ordinary video.
//! * [`proxy`] — the local HTTP proxy + VOD byte-cache.
//! * [`staticize`] — the live-DASH staticizer (the "playing but silent" fix).
//! * `limit` — reads an answer up to a size limit.
//! * `live` — reads a staticized window frame by frame, for Windows.

mod address;
pub mod backend;
mod channel;
pub mod controller;
pub mod engine;
pub mod error;
pub mod event;
mod limit;
#[cfg(any(windows, test))]
mod live;
pub mod parse;
pub mod player;
pub mod proxy;
pub mod resolver;
pub mod staticize;
pub mod station;
pub mod ytdl;
mod ytdlp;

pub use clawdpanel_types::{StationConfig, StationItem, StationItemKind};

pub use controller::Controller;
pub use engine::RadioEngine;
pub use error::{Error, Result};
pub use event::{EmitFn, Event, ResolvedTrack, State};
pub use parse::{has_multiple_tracks, parse_item};
pub use player::Player;
pub use resolver::{PlaylistExpander, StreamResolver};
pub use station::{StationPlayer, TrackController};
pub use ytdl::YtdlResolver;
