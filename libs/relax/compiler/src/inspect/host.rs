//! What relax-inspect reads of the runtime that is not public otherwise: one forwarding fn per
//! item, grouped by the runtime module it stands for (relax-inspect mounts each group under that
//! module's name).

pub mod harness {
    pub mod live {
        pub fn cmd_results(req: &crate::inspect::Req, out: &mut crate::inspect::Out) {
            crate::harness::live::cmd_results(req, out)
        }
    }
}

pub mod jit {
    use crate::jit::Unit;

    pub fn in_jit_code(pc: u64) -> bool {
        crate::jit::in_jit_code(pc)
    }
    pub fn host_boundary<R>(entry: &'static str, f: impl FnOnce() -> R) -> R {
        crate::jit::host_boundary(entry, f)
    }
    pub unsafe fn compile_tier1_inspect(up: *mut Unit, id: u32, edit: Option<&mut dyn FnMut(&mut relax_backend::rir::Func, &Unit)>) -> bool {
        crate::jit::compile_tier1_inspect(up, id, edit)
    }
    pub fn queue_pool_line() -> String {
        crate::jit::queue_pool_line()
    }
    pub fn queue_held_line() -> String {
        crate::jit::queue_held_line()
    }
    pub fn queue_spent(n: usize) -> Vec<String> {
        crate::jit::queue_spent(n)
    }
    pub fn profiled_left_counts() -> (u64, usize, usize) {
        crate::jit::profiled_left_counts()
    }
    pub fn tier_parked(now: u64) -> Vec<(u32, u64, u64, u64)> {
        crate::jit::tier_parked(now)
    }
    /// the front end's read holders: (thread, site, since)
    pub fn front_holders() -> Vec<(u64, &'static str, u64)> {
        crate::jit::front_holders::snapshot()
    }
    /// front reads past the holders' table
    pub fn front_reads_unlisted() -> u64 {
        crate::jit::front_holders::UNLISTED.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn pgo_counts(u: &Unit, id: u32) -> Option<Vec<(u64, u64)>> {
        u.pgo_counts(id)
    }
    /// the branch veneers in the code area: (veneer, target)
    pub fn veneers(u: &Unit) -> Vec<(u64, u64)> {
        u.veneers.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(t, v)| (*v, *t)).collect()
    }
    pub fn lazy_entry(u: &Unit) -> u64 {
        u.lazy_entry
    }
    pub fn hot_entry(u: &Unit) -> u64 {
        u.hot_entry
    }
}

pub mod lifeline {
    pub fn snapshot_with_ended() -> (Vec<crate::lifeline::Row>, std::collections::BTreeMap<String, crate::lifeline::Ended>) {
        crate::lifeline::snapshot_with_ended()
    }
}

pub mod modules {
    use crate::jit::Unit;
    use crate::program::DefId;

    /// Why `load_in_module` loaded nothing (the runtime's `modules::InModuleErr`).
    pub enum InModuleErr {
        FrontBusy,
        Errors(Vec<String>),
    }
    pub unsafe fn load_in_module(up: *mut Unit, parent: u32, name: &str, v: crate::program::FileVersion) -> Result<(u32, Vec<DefId>), InModuleErr> {
        crate::modules::load_in_module(up, parent, name, v).map_err(|e| match e {
            crate::modules::InModuleErr::FrontBusy => InModuleErr::FrontBusy,
            crate::modules::InModuleErr::Errors(e) => InModuleErr::Errors(e),
        })
    }
    pub fn module_named(u: &Unit, path: &str) -> Option<u32> {
        crate::modules::module_named(u, path)
    }
    pub fn scope_of(u: &Unit, d: DefId) -> u32 {
        crate::modules::scope_of(u, d)
    }
}

pub mod reload {
    pub fn offer_restart(why: &str) {
        crate::reload::offer_restart(why);
    }
    pub fn set_pinned(on: bool) -> bool {
        crate::reload::set_pinned(on)
    }
    pub fn pinned() -> bool {
        crate::reload::pinned()
    }
    pub fn release_landing() -> usize {
        crate::reload::release_landing()
    }
    pub fn hold_landing(files: &[(String, Option<[u8; 20]>)]) -> Result<usize, String> {
        crate::reload::hold_landing(files)
    }
    pub fn take_landing(dir: &str, files: &[(String, Option<[u8; 20]>)]) -> Result<(usize, usize), String> {
        crate::reload::take_landing(dir, files)
    }
    pub fn landing_held() -> usize {
        crate::reload::landing_held()
    }
    pub fn input_paths(keep: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
        crate::reload::input_paths(keep)
    }
    pub fn outside_packages<'a>(asked: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        crate::reload::outside_packages(asked)
    }
    pub fn read_by_program<'a>(asked: impl Iterator<Item = &'a str>, at: &dyn Fn(&str, &str) -> bool) -> Vec<&'a str> {
        crate::reload::read_by_program(asked, at)
    }
    pub fn told_resources<'a>(asked: impl Iterator<Item = &'a str>, at: &dyn Fn(&str, &str) -> bool) -> Vec<(&'a str, u64, bool)> {
        crate::reload::told_resources(asked, at)
    }
    pub fn save_seen() -> bool {
        crate::reload::save_seen()
    }
    pub fn unverified_patches() -> usize {
        crate::reload::UNVERIFIED_PATCHES.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn unverified_why() -> String {
        crate::reload::unverified_why()
    }
}

pub mod restart_parent {
    pub fn parent_pid() -> Option<u32> {
        crate::restart_parent::parent_pid()
    }
}

pub mod run {
    pub fn root_package() -> Option<(String, String)> {
        crate::run::root_package()
    }
    pub fn host_held() -> bool {
        crate::run::host_held()
    }
    pub fn host_thread() -> u64 {
        crate::run::host_thread()
    }
}

pub mod syms {
    use crate::jit::Unit;
    use crate::program::DefId;

    pub fn static_span_containing(u: &Unit, addr: u64) -> Option<(u64, DefId, u64)> {
        u.syms.static_span_containing(addr)
    }
    pub fn object_of(u: &Unit, addr: u64) -> Option<(u64, u64, u64, bool)> {
        u.syms.object_of(addr)
    }
    pub fn rw_sym_at(u: &Unit, addr: u64) -> Option<relax_backend::rir::Sym> {
        u.syms.rw_sym_at(addr)
    }
}
