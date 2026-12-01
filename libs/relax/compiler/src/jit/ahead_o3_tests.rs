use super::*;

#[test]
fn run_ahead_o3_waits_while_the_program_computes() {
    isolated_test!(run_ahead_o3_waits_while_the_program_computes);
    const MS: u64 = 1_000_000;
    let mut load = AheadLoad::new(0, 0, 0);
    assert!(load.sample(10 * MS, 0, 0), "nothing known yet");
    assert!(!load.sample(20 * MS, MS, 0), "an idle process");
    assert!(!load.sample(120 * MS, 121 * MS, 100 * MS), "only this thread computed, and its owner requests");
    assert!(load.sample(220 * MS, 321 * MS, 200 * MS), "a core beside it");
    assert!(load.sample(230 * MS, 321 * MS, 200 * MS), "until a whole span says otherwise");
    assert!(!load.sample(240 * MS, 322 * MS, 200 * MS), "and idle again");
}

#[test]
fn run_ahead_o3_threads_share_one_view_of_the_load() {
    isolated_test!(run_ahead_o3_threads_share_one_view_of_the_load);
    assert_eq!((ahead_o3_width(2, 0), ahead_o3_width(8, 0), ahead_o3_width(64, 0), ahead_o3_width(64, 1)), (2, 4, 6, 1), "half the cores, two to six, or as asked");
    const MS: u64 = 1_000_000;
    // four threads at work: their time together is theirs, whatever one of them used
    let mut load = AheadLoad::new(0, 0, 0);
    assert!(!load.sample(100 * MS, 410 * MS, 400 * MS), "all of it these threads' and the owner's");
    assert!(!load.sample(200 * MS, 870 * MS, 800 * MS), "0.6 of a core beside four builds");
    assert!(load.sample(300 * MS, 1331 * MS, 1200 * MS), "more than that: all give way");
}

#[test]
fn a_verdict_that_is_coming_keeps_the_first_o3_worker_polling() {
    isolated_test!(a_verdict_that_is_coming_keeps_the_first_o3_worker_polling);
    assert_eq!(tick_delay_for(false, true, || false), W0_IDLE, "idle with nothing to come");
    assert_eq!(tick_delay_for(false, true, || true), TIER1_POLL, "idle while the checker works: its verdicts are acted on within a poll");
    assert_eq!(tick_delay_for(false, false, || false), TIER1_POLL);
    assert_eq!(tick_delay_for(true, true, || false), PGO_POLL, "an open counting window");
    // a slot flagged unverified, or a build that waits for a verdict, ends the idle polls at once
    W0_IDLING.store(true, Ordering::SeqCst);
    await_verdict(0, Await::O2);
    assert!(!W0_IDLING.load(Ordering::SeqCst), "a waiting promotion wakes the idle worker");
}

#[test]
fn run_ahead_o3_stops_at_the_memory_the_machine_allows_and_is_off_unless_asked() {
    isolated_test!(run_ahead_o3_stops_at_the_memory_the_machine_allows_and_is_off_unless_asked);
    const G: u64 = 1 << 30;
    assert!(!ahead_o3_ram_full(G, G + compile_settle_growth(16 * G), 16 * G), "up to the bound");
    assert!(ahead_o3_ram_full(G, G + compile_settle_growth(16 * G) + 1, 16 * G), "past it");
    assert!(!ahead_o3_ram_full(4 * G, G, 16 * G), "a resident set that shrank");
    assert!(!crate::options::RuntimeOptions::default().ahead_o3, "off by default");
    assert_eq!(ahead_o3_line(), None, "and says nothing");
    unsafe { ahead_o3_tick(std::ptr::null_mut()) };
    assert!(AHEAD_O3.lock().unwrap().is_none(), "no unit: nothing");
    set_ahead_o3(true);
    assert!(ahead_o3_line().is_some_and(|l| l.starts_with("ahead_o3_queued=0 ahead_o3_compiled=0 ahead_o3_cached=0 ") && l.ends_with("ahead_o3_used=0")));
    set_ahead_o3(false);
}
