//! Imagine Me Here Please - core engine.
//!
//! GPS spoofing for iOS 17+ devices over USB or Wi-Fi, plus the map UI's API.
//! Used by the `imhp` CLI and the desktop app.

#![forbid(unsafe_code)]

pub mod api;
pub mod ddi;
pub mod device;
pub mod geo;
pub mod library;
pub mod potter;
pub mod route;
pub mod session;
pub mod tiles;
