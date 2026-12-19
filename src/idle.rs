use super::wl_client as wl_client;
use std::sync::Mutex;
use serde_json::{Map, Value};

use chrono::prelude::*;
use chrono::{DateTime, Duration};

use aw_client_rust::Event as AwEvent;

use wayland_client::protocol::wl_seat::WlSeat;

/* Time spent in suspend above this between two reports counts as a
 * suspend; below it, it is clock jitter. */
const SUSPEND_THRESHOLD_MS: i64 = 1000;

/// Total time this machine has spent suspended since boot.
///
/// CLOCK_BOOTTIME keeps counting during suspend and CLOCK_MONOTONIC does
/// not, so their difference grows by exactly the time spent suspended,
/// and not when this process stalls or the wall clock is stepped.
#[cfg(target_os = "linux")]
fn suspended_time() -> Duration {
    /* time_t and c_long are 32 bits on 32-bit targets */
    #[allow(clippy::unnecessary_cast)]
    fn read(clock: libc::clockid_t) -> Duration {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        /* both clocks always exist on Linux, so this cannot fail */
        unsafe { libc::clock_gettime(clock, &mut ts) };
        Duration::seconds(ts.tv_sec as i64) + Duration::nanoseconds(ts.tv_nsec as i64)
    }
    read(libc::CLOCK_BOOTTIME) - read(libc::CLOCK_MONOTONIC)
}

#[cfg(not(target_os = "linux"))]
fn suspended_time() -> Duration {
    Duration::zero()
}

struct AfkState {
    is_afk: bool,
    state_start: DateTime<Utc>,
    timeout_ms: u32,
    /* suspended_time() at the last report, to notice a suspend in between */
    last_suspended: Option<Duration>,
}

impl AfkState {
    /// Start of the event to report at `now`, given `suspended`, the
    /// time spent suspended since boot (see `suspended_time`).
    ///
    /// When not AFK, the user was active at most `timeout_ms` ago, so the
    /// event is backdated by that much (but never to before `state_start`).
    ///
    /// After a suspend, the idle timeout may not have fired before it,
    /// and nothing was observed during it, so the activity seen now starts
    /// at the resume: backdating across it would claim activity while the
    /// machine was asleep.
    fn event_timestamp(&mut self, now: DateTime<Utc>, suspended: Duration) -> DateTime<Utc> {
        if let Some(last_suspended) = self.last_suspended {
            if suspended - last_suspended > Duration::milliseconds(SUSPEND_THRESHOLD_MS) {
                self.state_start = now;
            }
        }
        self.last_suspended = Some(suspended);
        match self.is_afk {
            true => now,
            false => {
                let last_guaranteed_activity =
                    now - Duration::milliseconds(self.timeout_ms as i64);
                match last_guaranteed_activity > self.state_start {
                    true => last_guaranteed_activity,
                    false => self.state_start,
                }
            }
        }
    }
}

lazy_static! {
    static ref AFK_STATE_LOCKED: Mutex<AfkState> = Mutex::new(AfkState {
        is_afk: false,
        state_start: Utc::now(),
        timeout_ms: 0, /* gets set in start on assign_idle_timeout */
        last_suspended: None,
    });
}

fn init_afk_state(timeout_ms: u32) {
    let mut afk_state = AFK_STATE_LOCKED.lock().expect("Unable to lock");
    afk_state.state_start = Utc::now();
    afk_state.timeout_ms = timeout_ms;
}

fn set_afk_state(afk: bool) {
    let mut afk_state = AFK_STATE_LOCKED.lock().expect("Unable to lock");
    afk_state.is_afk = afk;
    afk_state.state_start = Utc::now();
}

pub fn get_current_afk_event() -> AwEvent {
    let mut afk_state = AFK_STATE_LOCKED.lock().expect("Unable to take lock");

    let timestamp = afk_state.event_timestamp(Utc::now(), suspended_time());

    let mut data = Map::new();
    let json_afk_state = match afk_state.is_afk {
        true => Value::String("afk".to_string()),
        false => Value::String("not-afk".to_string()),
    };
    data.insert("status".to_string(), json_afk_state);

    AwEvent {
        id: None,
        timestamp: timestamp,
        duration: Duration::milliseconds(0),
        data,
    }
}

pub fn assign_kde_idle_timeout(globals: &wayland_client::GlobalManager,
                           timeout_ms: u32) -> Result<(), String> {
    use wl_client::kde_idle::org_kde_kwin_idle::OrgKdeKwinIdle as KdeIdle;
    use wl_client::kde_idle::org_kde_kwin_idle_timeout::Event as KdeTimeoutEvent;

    init_afk_state(timeout_ms);
    let seat = globals.instantiate_exact::<WlSeat>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a WlSeat object, \
                         this window manager is most likely not supported")
        )?;
    let idle = globals.instantiate_exact::<KdeIdle>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a KdeIdle object, this \
                         window manager is most likely not supported")
        )?;
    let idle_timeout = idle.get_idle_timeout(&seat, timeout_ms);
    idle_timeout.assign_mono(|_idle_timeout, event| {
        match event {
            KdeTimeoutEvent::Idle => {
                println!("idle");
                set_afk_state(true);
            },
            KdeTimeoutEvent::Resumed => {
                println!("resumed");
                set_afk_state(false);
            },
            _ => panic!("Got unexpected timeout event"),
        }
    });
    Ok(())
}

pub fn assign_ext_idle_notify(globals: &wayland_client::GlobalManager,
                           timeout_ms: u32) -> Result<(), String> {
    use wl_client::ext_idle::ext_idle_notifier_v1::ExtIdleNotifierV1 as IdleNotifier;
    use wl_client::ext_idle::ext_idle_notification_v1::Event as Event;

    init_afk_state(timeout_ms);
    let seat = globals.instantiate_exact::<WlSeat>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a WlSeat object, \
                         this window manager is most likely not supported")
        )?;
    let idle = globals.instantiate_exact::<IdleNotifier>(1)
        .map_err(|_|
            String::from("Wayland session does not expose a ExtIdleNotifier object, this \
                         window manager is most likely not supported")
        )?;
    let idle_timeout = idle.get_idle_notification(timeout_ms, &seat);
    idle_timeout.assign_mono(|_idle_timeout, event| {
        match event {
            Event::Idled => {
                println!("idle");
                set_afk_state(true);
            },
            Event::Resumed => {
                println!("resumed");
                set_afk_state(false);
            },
            _ => panic!("Got unexpected timeout event"),
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.ymd(2026, 12, 19).and_hms(h, m, s)
    }

    fn secs(s: i64) -> Duration {
        Duration::seconds(s)
    }

    fn active_since(start: DateTime<Utc>) -> AfkState {
        AfkState { is_afk: false, state_start: start, timeout_ms: 120000, last_suspended: None }
    }

    #[test]
    fn not_afk_is_backdated_by_the_idle_timeout() {
        let mut state = active_since(at(0, 0, 0));
        assert_eq!(state.event_timestamp(at(1, 0, 0), secs(0)), at(0, 58, 0));
    }

    #[test]
    fn not_afk_is_not_backdated_before_the_state_started() {
        let mut state = active_since(at(0, 59, 30));
        assert_eq!(state.event_timestamp(at(1, 0, 0), secs(0)), at(0, 59, 30));
    }

    #[test]
    fn steady_heartbeats_keep_the_backdating() {
        let mut state = active_since(at(0, 0, 0));
        state.event_timestamp(at(0, 59, 55), secs(0));
        assert_eq!(state.event_timestamp(at(1, 0, 0), secs(0)), at(0, 58, 0));
    }

    /* Suspended while still active (before the idle timeout fired): the
     * first event after resuming must not claim activity from before the
     * resume, when the machine was asleep. */
    #[test]
    fn not_afk_is_not_backdated_across_a_suspend() {
        let mut state = active_since(at(0, 0, 0));
        state.event_timestamp(at(2, 11, 14), secs(5));
        assert_eq!(state.event_timestamp(at(8, 32, 30), secs(5 + 22870)), at(8, 32, 30));
        /* and later heartbeats extend from the resume, not from before it */
        assert_eq!(state.event_timestamp(at(8, 32, 35), secs(5 + 22870)), at(8, 32, 30));
    }

    /* A stalled loop (a hung request to aw-server) or a wall-clock step
     * is not a suspend: no time passed in suspend, so keep backdating. */
    #[test]
    fn a_long_gap_without_suspend_keeps_the_backdating() {
        let mut state = active_since(at(0, 0, 0));
        state.event_timestamp(at(0, 58, 0), secs(5));
        assert_eq!(state.event_timestamp(at(1, 0, 0), secs(5)), at(0, 58, 0));
    }

    #[test]
    fn a_clock_going_backwards_keeps_the_backdating() {
        let mut state = active_since(at(0, 0, 0));
        state.event_timestamp(at(1, 0, 5), secs(5));
        assert_eq!(state.event_timestamp(at(1, 0, 0), secs(5)), at(0, 58, 0));
    }

    #[test]
    fn a_suspend_up_to_the_threshold_is_ignored() {
        let mut state = active_since(at(0, 0, 0));
        state.event_timestamp(at(0, 59, 55), secs(0));
        let gap = Duration::milliseconds(SUSPEND_THRESHOLD_MS);
        assert_eq!(state.event_timestamp(at(1, 0, 0), gap), at(0, 58, 0));
        let gap = gap + Duration::milliseconds(SUSPEND_THRESHOLD_MS + 1);
        assert_eq!(state.event_timestamp(at(1, 0, 5), gap), at(1, 0, 5));
    }

    /* AFK when suspended; the compositor's Resumed event may reach us
     * before the first report after the resume. */
    #[test]
    fn resumed_before_the_first_report_starts_at_the_resume() {
        let mut state = active_since(at(0, 0, 0));
        state.is_afk = true;
        state.event_timestamp(at(2, 11, 14), secs(0));
        state.is_afk = false;
        state.state_start = at(8, 32, 29);
        assert_eq!(state.event_timestamp(at(8, 32, 30), secs(22870)), at(8, 32, 30));
    }

    #[test]
    fn afk_is_reported_from_now() {
        let mut state = active_since(at(0, 0, 0));
        state.is_afk = true;
        assert_eq!(state.event_timestamp(at(1, 0, 0), secs(0)), at(1, 0, 0));
    }

    #[test]
    fn suspended_time_is_readable() {
        assert!(suspended_time() >= Duration::zero());
    }
}
