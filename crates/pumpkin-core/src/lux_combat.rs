use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAX_COMBAT_TAGS: usize = 16_384;
const MAX_DEPARTURES: usize = 4_096;
const STALL_THRESHOLD: Duration = Duration::from_millis(1_000);
const PRUNE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RESOLUTION_LAG: Duration = Duration::from_secs(1);

const MIN_DURATION_SECS: u32 = 1;
const MAX_DURATION_SECS: u32 = 600;
const MIN_WINDOW_MS: u32 = 1_000;
const MAX_WINDOW_MS: u32 = 10_000;
const MIN_THRESHOLD: u32 = 2;
const MAX_THRESHOLD: u32 = 100;
const MIN_MIN_TPS: f64 = 1.0;
const MAX_MIN_TPS: f64 = 20.0;
const MIN_RECOVERY_SECS: u32 = 1;
const MAX_RECOVERY_SECS: u32 = 300;

#[derive(Clone, Copy)]
struct Policy {
    enabled: bool,
    duration: Duration,
    window: Duration,
    threshold: usize,
    min_tps: f64,
    recovery: Duration,
}

impl Policy {
    const DISABLED: Self = Self {
        enabled: false,
        duration: Duration::ZERO,
        window: Duration::from_millis(3_000),
        threshold: 3,
        min_tps: 15.0,
        recovery: Duration::from_secs(30),
    };
}

fn deadline(now: Instant, duration: Duration) -> Instant {
    now.checked_add(duration).unwrap_or(now)
}

struct HealthMonitor {
    ticks: VecDeque<Instant>,
    last_tick_at: Option<Instant>,
    last_tps: f64,
    unstable_until: Option<Instant>,
    epoch: u64,
}

impl HealthMonitor {
    const fn new() -> Self {
        Self {
            ticks: VecDeque::new(),
            last_tick_at: None,
            last_tps: 0.0,
            unstable_until: None,
            epoch: 0,
        }
    }
}

struct State {
    policy: Policy,
    generation: u64,
    tags: HashMap<Uuid, Instant>,
    deaths: HashMap<Uuid, Instant>,
    departures: HashMap<Uuid, Instant>,
    burst_until: Option<Instant>,
    health: HealthMonitor,
    last_prune: Instant,
}

impl State {
    fn new() -> Self {
        Self {
            policy: Policy::DISABLED,
            generation: 0,
            tags: HashMap::new(),
            deaths: HashMap::new(),
            departures: HashMap::new(),
            burst_until: None,
            health: HealthMonitor::new(),
            last_prune: Instant::now(),
        }
    }

    const fn departure_retention(&self) -> Duration {
        self.policy
            .window
            .saturating_mul(2)
            .saturating_add(MAX_RESOLUTION_LAG.saturating_mul(2))
    }

    fn prune(&mut self, now: Instant) {
        self.tags.retain(|_, expiry| *expiry > now);
        let keep_for = self.departure_retention();
        self.deaths
            .retain(|_, at| now.saturating_duration_since(*at) <= keep_for);
        self.departures
            .retain(|_, at| now.saturating_duration_since(*at) <= self.policy.window);
        if self.burst_until.is_some_and(|until| until <= now) {
            self.burst_until = None;
        }
        if self.health.unstable_until.is_some_and(|until| until <= now) {
            self.health.unstable_until = None;
        }
        self.last_prune = now;
    }

    fn prune_if_due(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_prune) >= PRUNE_INTERVAL {
            self.prune(now);
        }
    }

    fn record_departure(&mut self, uuid: Uuid, at: Instant) {
        self.departures
            .retain(|_, previous| at.saturating_duration_since(*previous) <= self.policy.window);
        self.departures.insert(uuid, at);
        // Invalidate earlier candidates immediately; recovery cannot revive them.
        if self.departures.len() >= self.policy.threshold
            || self.burst_until.is_some_and(|until| at <= until)
        {
            self.generation = self.generation.wrapping_add(1);
            self.burst_until = Some(deadline(at, self.policy.window));
            self.departures.clear();
        }
    }

    fn is_healthy(&self, now: Instant) -> bool {
        if !self.policy.enabled {
            return false;
        }
        let Some(last_tick_at) = self.health.last_tick_at else {
            return false;
        };
        if now.saturating_duration_since(last_tick_at) >= STALL_THRESHOLD {
            return false;
        }
        if self.health.unstable_until.is_some_and(|until| now < until) {
            return false;
        }
        if !self.health.last_tps.is_finite() {
            return false;
        }
        if self.health.last_tps < self.policy.min_tps {
            return false;
        }
        true
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::new()));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn disconnect_window() -> Duration {
    let policy = state().policy;
    if policy.enabled {
        policy.window
    } else {
        Duration::ZERO
    }
}

pub(crate) struct DeparturePlan {
    uuid: Uuid,
    at: Instant,
    generation: u64,
    window: Duration,
    stability_epoch: u64,
}

impl DeparturePlan {
    #[must_use]
    pub(crate) const fn delay(&self) -> Duration {
        self.window
    }
}

/// Installs the Lux combat policy. A zero duration disables combat logout handling and clears
/// all native combat state.
pub fn configure(
    duration_secs: u32,
    window_ms: u32,
    threshold: u32,
    min_tps: f64,
    recovery_secs: u32,
) -> bool {
    let now = Instant::now();
    let mut state = state();
    state.generation = state.generation.wrapping_add(1);

    let valid = duration_secs != 0
        && (MIN_DURATION_SECS..=MAX_DURATION_SECS).contains(&duration_secs)
        && (MIN_WINDOW_MS..=MAX_WINDOW_MS).contains(&window_ms)
        && (MIN_THRESHOLD..=MAX_THRESHOLD).contains(&threshold)
        && min_tps.is_finite()
        && (MIN_MIN_TPS..=MAX_MIN_TPS).contains(&min_tps)
        && (MIN_RECOVERY_SECS..=MAX_RECOVERY_SECS).contains(&recovery_secs);

    if !valid {
        state.policy = Policy::DISABLED;
        state.tags.clear();
        state.deaths.clear();
        state.departures.clear();
        state.burst_until = None;
        state.health = HealthMonitor::new();
        state.last_prune = now;
        return duration_secs == 0;
    }

    state.policy = Policy {
        enabled: true,
        duration: Duration::from_secs(u64::from(duration_secs)),
        window: Duration::from_millis(u64::from(window_ms)),
        threshold: usize::try_from(threshold).unwrap_or(0),
        min_tps,
        recovery: Duration::from_secs(u64::from(recovery_secs)),
    };
    state.prune(now);
    true
}

/// Remaining combat logout protection in milliseconds, or zero when not tagged or disabled.
#[must_use]
pub fn remaining_ms(uuid: Uuid) -> u32 {
    let now = Instant::now();
    let mut state = state();
    if !state.policy.enabled {
        return 0;
    }
    let Some(expiry) = state.tags.get(&uuid).copied() else {
        return 0;
    };
    if expiry <= now {
        state.tags.remove(&uuid);
        return 0;
    }
    u32::try_from(expiry.saturating_duration_since(now).as_millis()).unwrap_or(u32::MAX)
}

pub(crate) fn record_pvp_hit(attacker: Uuid, victim: Uuid) {
    if attacker == victim {
        return;
    }
    let now = Instant::now();
    let mut state = state();
    if !state.policy.enabled {
        return;
    }
    let expiry = deadline(now, state.policy.duration);
    if state.tags.len() >= MAX_COMBAT_TAGS {
        state.prune(now);
        if state.tags.len() >= MAX_COMBAT_TAGS
            && let Some((oldest, _)) = state
                .tags
                .iter()
                .min_by_key(|(_, expiry)| **expiry)
                .map(|(uuid, expiry)| (*uuid, *expiry))
        {
            state.tags.remove(&oldest);
        }
    }
    state.tags.insert(attacker, expiry);
    state.tags.insert(victim, expiry);
}

pub(crate) fn record_death(uuid: Uuid) {
    let now = Instant::now();
    let mut state = state();
    state.tags.remove(&uuid);
    if !state.policy.enabled {
        return;
    }
    if state.deaths.len() >= MAX_DEPARTURES
        && let Some((oldest, _)) = state
            .deaths
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(uuid, at)| (*uuid, *at))
    {
        state.deaths.remove(&oldest);
    }
    state.deaths.insert(uuid, now);
}

pub(crate) fn observe_tick(tps: f64) {
    let now = Instant::now();
    let mut state = state();
    if !state.policy.enabled {
        return;
    }
    let elapsed = state
        .health
        .last_tick_at
        .map(|last| now.saturating_duration_since(last));
    // Server TPS reflects execution cost; sample tick starts too, including scheduling delays.
    let ticks = &mut state.health.ticks;
    ticks.push_back(now);
    if ticks.len() > 21 {
        ticks.pop_front();
    }
    let observed = if ticks.len() == 21 {
        20.0 / now.saturating_duration_since(ticks[0]).as_secs_f64()
    } else {
        0.0
    };
    let tps_unstable =
        !tps.is_finite() || tps < state.policy.min_tps || observed < state.policy.min_tps;
    let stalled = elapsed.is_some_and(|elapsed| elapsed >= STALL_THRESHOLD);
    if tps_unstable || stalled {
        state.health.epoch = state.health.epoch.wrapping_add(1);
        state.health.unstable_until = Some(deadline(now, state.policy.recovery));
    }
    state.health.last_tick_at = Some(now);
    state.health.last_tps = tps.min(observed);
    state.prune_if_due(now);
}

pub(crate) fn begin_departure(uuid: Uuid, exempt: bool) -> Option<DeparturePlan> {
    let now = Instant::now();
    let mut state = state();
    if !state.policy.enabled {
        return None;
    }
    let policy = state.policy;
    state.prune_if_due(now);
    state.record_departure(uuid, now);

    let expiry = state.tags.remove(&uuid)?;
    if exempt
        || expiry <= now
        || !state.is_healthy(now)
        || state.burst_until.is_some_and(|until| until > now)
    {
        return None;
    }
    Some(DeparturePlan {
        uuid,
        at: now,
        generation: state.generation,
        window: policy.window,
        stability_epoch: state.health.epoch,
    })
}

pub(crate) fn should_punish(plan: &DeparturePlan) -> bool {
    let now = Instant::now();
    let Some(expected) = plan.at.checked_add(plan.window) else {
        return false;
    };
    if now < expected {
        return false;
    }
    if expected
        .checked_add(MAX_RESOLUTION_LAG)
        .is_none_or(|deadline| now > deadline)
    {
        return false;
    }

    let state = state();
    if !state.policy.enabled || state.generation != plan.generation {
        return false;
    }
    if state.health.epoch != plan.stability_epoch || !state.is_healthy(now) {
        return false;
    }
    if state.burst_until.is_some_and(|until| until > plan.at) {
        return false;
    }
    if state
        .deaths
        .get(&plan.uuid)
        .is_some_and(|at| *at >= plan.at)
    {
        return false;
    }
    true
}
