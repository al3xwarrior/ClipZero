//! ClipZero: lightweight game clipping for Windows.
//!
//! Recording pipeline: [`capture`] (WGC) → [`encoder`] (GPU NV12 conversion +
//! hardware H.264 MFT) and [`audio`] (WASAPI → AAC) → [`replay`] (bounded ring of
//! compressed packets) → [`mux`] (MP4, no re-encode). [`session`] wires one
//! recording together.
//!
//! App: [`app`] (tray, hotkey, notifications) uses [`games`] for detection,
//! [`settings`], [`hotkey`], [`autostart`] and [`log`]. Its main window is
//! [`ui`] (Slint, `ui/*.slint`) with the clip index in [`library`].

pub mod app;
pub mod audio;
pub mod autostart;
pub mod capture;
pub mod cloud;
pub mod diag;
pub mod encoder;
pub mod games;
pub mod hotkey;
pub mod import;
pub mod library;
pub mod log;
pub mod mux;
pub mod player;
pub mod replay;
pub mod session;
pub mod settings;
pub mod share;
pub mod telemetry;
pub mod trim;
pub mod ui;
pub mod update;
