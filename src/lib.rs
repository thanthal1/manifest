//! Manifest OS — the install engine, shared by the `manifest` CLI, the Ratatui
//! TUI, and the GTK GUI front-ends. Each front-end collects a
//! [`probe::InstallPlan`] and calls [`installer::execute`]; everything else here
//! is the orchestration of standard Arch tools (pacman, paru, systemctl, …).

pub mod android;
pub mod boot;
pub mod conditions;
pub mod defaults;
pub mod desktop;
pub mod diff;
pub mod dotfiles;
pub mod exec;
pub mod export;
pub mod files;
pub mod flatpak;
pub mod gestures;
pub mod hardware;
pub mod history;
pub mod install;
pub mod installer;
pub mod keybindings;
pub mod kernel;
pub mod manifest;
pub mod pacman;
pub mod pkglock;
pub mod plugins;
pub mod probe;
pub mod scaling;
pub mod segment;
pub mod snippets;
pub mod strata;
pub mod survey;
pub mod system;
pub mod theming;
pub mod tui;
pub mod update;
pub mod winapps;
pub mod wincompat;
pub mod windows;
pub mod users;
pub mod wallpaper;
