//! manifest — the engine: read a manifest.json and make the running system (or
//! a mounted root) match it, by orchestrating standard tools (the package
//! manager, systemctl, git, …).
//!
//! It knows nothing about disks or installers. Manifest OS, a separate project,
//! builds on this crate: its installer bootstraps a base system and then runs
//! `manifest install` inside it.

pub mod advice;
mod alpm;
pub mod android;
pub mod answers;
pub mod apt;
pub mod base;
pub mod bedrock;
pub mod beside;
pub mod boot;
pub mod branding;
pub mod brl;
pub mod conditions;
pub mod defaults;
pub mod describe;
pub mod desktop;
pub mod diff;
pub mod disk;
pub mod dnf;
pub mod dotfiles;
pub mod drift;
pub mod esp;
pub mod exec;
pub mod export;
pub mod files;
pub mod flatpak;
pub mod follow;
pub mod gestures;
pub mod graphics;
pub mod hardware;
pub mod history;
pub mod initramfs;
pub mod install;
pub mod keybindings;
pub mod kernel;
pub mod leftovers;
pub mod load;
pub mod lookup;
pub mod manifest;
pub(crate) mod merge;
pub mod outcomes;
pub mod packages;
pub mod pacman;
pub mod pkglock;
pub mod placement;
pub mod port;
pub mod plugins;
pub mod printing;
pub mod proton;
pub mod renew;
pub mod repos;
pub mod restore;
pub mod scaling;
pub mod secureboot;
pub mod segment;
pub mod session;
pub mod snippets;
pub mod snapshot;
pub mod strata;
pub mod survey;
pub mod system;
pub mod theming;
pub mod unsynced;
pub mod update;
pub mod winapps;
pub mod zypp;
pub mod wincompat;
pub mod windows;
pub mod winopen;
#[cfg(unix)]
mod winfocus;
#[cfg(unix)]
pub mod winlink;
#[cfg(not(unix))]
#[path = "winlink/none.rs"]
pub mod winlink;
pub mod users;
pub mod wallpaper;
pub mod wifi;
