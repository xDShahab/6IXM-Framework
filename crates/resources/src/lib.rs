//! 6M resource system (phase 2).
//!
//! A resource is a folder under `resources/` with a FiveM-style `fxmanifest.lua`
//! and Lua 5.4 scripts. [`core::Runtime`] runs server scripts in one sandboxed
//! Lua state per resource with FiveM-compatible events, exports, statebags and
//! timers; [`host::ResourceHost`] runs that runtime on a dedicated thread for
//! the async UDP server.

pub mod codec;
pub mod core;
pub mod host;
pub mod javascript;
pub mod manifest;

pub use codec::Value;
pub use core::{
    EventTarget, Outbound, ResourceAction, ResourceStatus, ResourceSummary, Runtime, StateTarget,
    RESOURCE_EVENT_RESTART, RESOURCE_EVENT_START, RESOURCE_EVENT_STOP,
};
pub use host::{Command, ResourceHost, ResourceSender};
pub use manifest::{Manifest, ScriptSet};
