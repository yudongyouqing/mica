//! Terminal core: parser + screen state machine + pty + input encoding.
//! Pure logic; testable on any OS. Modules land in Tasks 2-4.

pub mod broadcast;
pub mod config;
pub mod input;
pub mod ipc;
pub mod keymap;
pub mod layout;
pub mod palette_cmd;
pub mod profile;
pub mod protocol;
pub mod pty;
pub mod surface;
pub mod update;
