//! Where relax-inspect plugs into the runtime. One table, installed once before a run starts.

use super::sample::{Ev, Run, XFrame};
use super::threads::Thread;
use super::{Out, Req};

/// What the downstream inspect crate does for the runtime.
pub struct Server {
    /// answers one request line (the command router)
    pub command: fn(&Req, &mut Out),
    /// the sampling profiler ([`super::sample::collect_ev`])
    pub collect_samples: fn(f64, u64, Ev, &dyn Fn(&Thread) -> bool, &dyn Fn() -> bool) -> Run,
    /// [`super::sample::expand`]
    pub expand_samples: fn(&Run, &mut Vec<String>) -> Vec<(u64, u64, Vec<XFrame>, u64)>,
    /// does a field watch wait for writers that have no code yet (asked at every install)
    pub watch_waiting: fn() -> bool,
    /// a slot got code
    pub watch_code_installed: fn(&crate::jit::Unit, u32),
    /// a watched fn's build: (watch index, slot, the (position, key) of its watched writes)
    pub watch_note_sites: fn(u64, u32, &[(u32, u64)]),
    /// what the crate holds of a run goes back to its start value (`run_end`)
    pub reset_statics: unsafe fn(),
}

static SERVER: std::sync::OnceLock<&'static Server> = std::sync::OnceLock::new();

/// Installs `server`; a later call changes nothing.
pub fn register_server(server: &'static Server) {
    let _ = SERVER.set(server);
}

pub fn server() -> Option<&'static Server> {
    SERVER.get().copied()
}

pub fn watch_waiting() -> bool {
    server().is_some_and(|s| (s.watch_waiting)())
}

pub fn watch_code_installed(u: &crate::jit::Unit, id: u32) {
    if let Some(s) = server() {
        (s.watch_code_installed)(u, id);
    }
}

pub fn watch_note_sites(idx: u64, slot: u32, watched: &[(u32, u64)]) {
    if let Some(s) = server() {
        (s.watch_note_sites)(idx, slot, watched);
    }
}
