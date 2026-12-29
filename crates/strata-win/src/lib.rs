//! Windows integrations isolated from the organizer and journal engines.
//! Cloud placeholder classification is portable; inspection uses metadata only and never opens
//! file contents. Lock inspection is available on Windows through Restart Manager.

pub mod cloud_guard;

#[cfg(windows)]
pub mod lockers;

#[cfg(windows)]
mod wide;
