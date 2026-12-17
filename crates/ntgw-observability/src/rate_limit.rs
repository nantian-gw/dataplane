use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::{Mutex, RwLock};
use serde::Serialize;

mod bucket;
mod stats;

use self::{
    bucket::{
        KeyedScopeController, ScopeOptions, SharedBucket, new_shared_bucket, refund_bucket,
        snapshot_bucket, try_consume_bucket,
    },
    stats::HttpRateLimitStats,
};

pub type SharedHttpRateLimitController = Arc<HttpRateLimitController>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpRateLimitOptions {
    pub global_requests_per_second: u32,
    pub global_burst: u32,
    pub listener_requests_per_second: u32,
    pub listener_burst: u32,
    pub route_requests_per_second: u32,
    pub route_burst: u32,
    pub backend_requests_per_second: u32,
    pub backend_burst: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpRateLimitRejection {
    Global,
    Listener,
    Route,
    Backend,
}

impl HttpRateLimitRejection {
    pub fn scope_label(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Listener => "listener",
            Self::Route => "route",
            Self::Backend => "backend",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitScopeSnapshot {
    pub enabled: bool,
    pub requests_per_second: u32,
    pub burst: u32,
    pub available_tokens: u64,
    pub available_milli_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedRateLimitScopeSnapshot {
    pub enabled: bool,
    pub requests_per_second: u32,
    pub burst: u32,
    pub available_tokens_by_name: BTreeMap<String, u64>,
    pub available_milli_tokens_by_name: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRateLimitSnapshot {
    pub global: RateLimitScopeSnapshot,
    pub listener: NamedRateLimitScopeSnapshot,
    pub route: NamedRateLimitScopeSnapshot,
    pub backend: NamedRateLimitScopeSnapshot,
    pub allowed_total: u64,
    pub rejected_total: u64,
    pub rejected_global_total: u64,
    pub rejected_listener_total: u64,
    pub rejected_route_total: u64,
    pub rejected_backend_total: u64,
    pub rejected_listener_by_name: BTreeMap<String, u64>,
    pub rejected_route_by_name: BTreeMap<String, u64>,
    pub rejected_backend_by_name: BTreeMap<String, u64>,
}

const POLICY_RATE_LIMIT_MAX_BUCKETS_PER_GROUP: usize = 4_096;
const POLICY_RATE_LIMIT_IDLE_TTL: Duration = Duration::from_secs(300);
const POLICY_RATE_LIMIT_PRUNE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
pub struct HttpPolicyRateLimitRule<'a> {
    pub group: &'a str,
    pub key: &'a str,
    pub requests_per_second: u32,
    pub burst: u32,
}

#[derive(Debug, Clone)]
struct PolicyRateLimitBucket {
    tokens: f64,
    last_refill: Instant,
}

#[derive(Debug, Clone, Default)]
struct PolicyRateLimitState {
    groups: HashMap<String, HashMap<String, PolicyRateLimitBucket>>,
    last_prune: Option<Instant>,
}

impl PolicyRateLimitState {
    fn prune_expired(&mut self, now: Instant) {
        self.groups.retain(|_, buckets| {
            buckets.retain(|_, bucket| {
                now.saturating_duration_since(bucket.last_refill) < POLICY_RATE_LIMIT_IDLE_TTL
            });
            !buckets.is_empty()
        });
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.groups.values().map(HashMap::len).sum()
    }
}

#[derive(Debug, Clone, Default)]
struct PolicyRateLimitController {
    state: Arc<Mutex<PolicyRateLimitState>>,
}

impl PolicyRateLimitController {
    fn try_acquire(&self, rules: &[HttpPolicyRateLimitRule<'_>], now: Instant) -> bool {
        if rules.is_empty() {
            return true;
        }
        let mut state = self.state.lock();
        let prune = state.last_prune.is_none_or(|last| {
            now.saturating_duration_since(last) >= POLICY_RATE_LIMIT_PRUNE_INTERVAL
        });
        if prune {
            state.prune_expired(now);
            state.last_prune = Some(now);
        }

        let mut pending = Vec::with_capacity(rules.len());
        for rule in rules {
            let burst = if rule.burst == 0 {
                rule.requests_per_second
            } else {
                rule.burst
            };
            if rule.requests_per_second == 0 || burst == 0 {
                continue;
            }
            let (mut tokens, last_refill) = state
                .groups
                .get(rule.group)
                .and_then(|buckets| buckets.get(rule.key))
                .map(|bucket| (bucket.tokens, bucket.last_refill))
                .unwrap_or((f64::from(burst), now));
            let elapsed = now.saturating_duration_since(last_refill).as_secs_f64();
            tokens = (tokens + elapsed * f64::from(rule.requests_per_second)).min(f64::from(burst));
            if tokens < 1.0 {
                return false;
            }
            pending.push((rule.group, rule.key, tokens - 1.0, now));
        }

        // A full group first drops only its own expired buckets; when it is
        // still full the request is rejected rather than evicting active
        // buckets (which would reset rate-limit state).
        let full_groups = pending
            .iter()
            .filter(|(group, key, _, _)| {
                state.groups.get(*group).is_some_and(|buckets| {
                    buckets.len() >= POLICY_RATE_LIMIT_MAX_BUCKETS_PER_GROUP
                        && !buckets.contains_key(*key)
                })
            })
            .map(|(group, _, _, _)| *group)
            .collect::<Vec<_>>();
        for group in full_groups {
            if let Some(buckets) = state.groups.get_mut(group) {
                buckets.retain(|_, bucket| {
                    now.saturating_duration_since(bucket.last_refill) < POLICY_RATE_LIMIT_IDLE_TTL
                });
            }
        }

        let mut additions: HashMap<&str, usize> = HashMap::new();
        for (group, key, _, _) in &pending {
            let exists = state
                .groups
                .get(*group)
                .is_some_and(|buckets| buckets.contains_key(*key));
            if exists {
                continue;
            }
            let added = additions.entry(*group).or_insert(0);
            let count = state.groups.get(*group).map_or(0, HashMap::len);
            if count + *added >= POLICY_RATE_LIMIT_MAX_BUCKETS_PER_GROUP {
                return false;
            }
            *added += 1;
        }

        for (group, key, tokens, last_refill) in pending {
            state.groups.entry(group.to_string()).or_default().insert(
                key.to_string(),
                PolicyRateLimitBucket {
                    tokens,
                    last_refill,
                },
            );
        }
        true
    }
}

#[derive(Debug, Clone)]
pub struct HttpRateLimitController {
    global_options: ScopeOptions,
    global: Option<SharedBucket>,
    listener: KeyedScopeController,
    route: KeyedScopeController,
    backend: KeyedScopeController,
    policy: PolicyRateLimitController,
    stats: Arc<RwLock<HttpRateLimitStats>>,
}

impl HttpRateLimitController {
    pub fn new(options: HttpRateLimitOptions) -> Self {
        let global_options =
            ScopeOptions::new(options.global_requests_per_second, options.global_burst);
        Self {
            global_options,
            global: global_options
                .enabled()
                .then(|| new_shared_bucket(global_options)),
            listener: KeyedScopeController::new(
                options.listener_requests_per_second,
                options.listener_burst,
            ),
            route: KeyedScopeController::new(
                options.route_requests_per_second,
                options.route_burst,
            ),
            backend: KeyedScopeController::new(
                options.backend_requests_per_second,
                options.backend_burst,
            ),
            policy: PolicyRateLimitController::default(),
            stats: Arc::new(RwLock::new(HttpRateLimitStats::default())),
        }
    }

    pub fn shared(options: HttpRateLimitOptions) -> SharedHttpRateLimitController {
        Arc::new(Self::new(options))
    }

    pub fn try_acquire_listener(&self, listener: &str) -> Result<bool, HttpRateLimitRejection> {
        let now = Instant::now();
        let global = self.global.clone();
        if let Some(bucket) = global.as_ref()
            && !try_consume_bucket(bucket, self.global_options, now)
        {
            self.observe_reject(HttpRateLimitRejection::Global, None);
            return Err(HttpRateLimitRejection::Global);
        }

        let listener_bucket = self.listener.bucket(listener);
        if let Some(bucket) = listener_bucket.as_ref()
            && !try_consume_bucket(bucket, self.listener.options, now)
        {
            if let Some(global_bucket) = global.as_ref() {
                refund_bucket(global_bucket, self.global_options, now);
            }
            self.observe_reject(HttpRateLimitRejection::Listener, Some(listener));
            return Err(HttpRateLimitRejection::Listener);
        }

        Ok(global.is_some() || listener_bucket.is_some())
    }

    pub fn try_acquire_route(&self, route: &str) -> Result<bool, HttpRateLimitRejection> {
        let now = Instant::now();
        let route_bucket = self.route.bucket(route);
        if let Some(bucket) = route_bucket.as_ref()
            && !try_consume_bucket(bucket, self.route.options, now)
        {
            self.observe_reject(HttpRateLimitRejection::Route, Some(route));
            return Err(HttpRateLimitRejection::Route);
        }

        Ok(route_bucket.is_some())
    }

    pub fn route_scope_enabled(&self) -> bool {
        self.route.options.enabled()
    }

    pub fn backend_scope_enabled(&self) -> bool {
        self.backend.options.enabled()
    }

    pub fn try_acquire_backend(&self, backend: &str) -> Result<bool, HttpRateLimitRejection> {
        let now = Instant::now();
        let backend_bucket = self.backend.bucket(backend);
        if let Some(bucket) = backend_bucket.as_ref()
            && !try_consume_bucket(bucket, self.backend.options, now)
        {
            self.observe_reject(HttpRateLimitRejection::Backend, Some(backend));
            return Err(HttpRateLimitRejection::Backend);
        }

        Ok(backend_bucket.is_some())
    }

    pub fn try_acquire(&self, listener: &str, route: &str) -> Result<bool, HttpRateLimitRejection> {
        let now = Instant::now();
        let global = self.global.clone();
        if let Some(bucket) = global.as_ref()
            && !try_consume_bucket(bucket, self.global_options, now)
        {
            self.observe_reject(HttpRateLimitRejection::Global, None);
            return Err(HttpRateLimitRejection::Global);
        }

        let listener_bucket = self.listener.bucket(listener);
        if let Some(bucket) = listener_bucket.as_ref()
            && !try_consume_bucket(bucket, self.listener.options, now)
        {
            if let Some(global_bucket) = global.as_ref() {
                refund_bucket(global_bucket, self.global_options, now);
            }
            self.observe_reject(HttpRateLimitRejection::Listener, Some(listener));
            return Err(HttpRateLimitRejection::Listener);
        }

        let route_bucket = self.route.bucket(route);
        if let Some(bucket) = route_bucket.as_ref()
            && !try_consume_bucket(bucket, self.route.options, now)
        {
            if let Some(listener_bucket) = listener_bucket.as_ref() {
                refund_bucket(listener_bucket, self.listener.options, now);
            }
            if let Some(global_bucket) = global.as_ref() {
                refund_bucket(global_bucket, self.global_options, now);
            }
            self.observe_reject(HttpRateLimitRejection::Route, Some(route));
            return Err(HttpRateLimitRejection::Route);
        }

        Ok(global.is_some() || listener_bucket.is_some() || route_bucket.is_some())
    }

    pub fn try_acquire_policy(&self, rules: &[HttpPolicyRateLimitRule<'_>]) -> bool {
        self.try_acquire_policy_at(rules, Instant::now())
    }

    fn try_acquire_policy_at(&self, rules: &[HttpPolicyRateLimitRule<'_>], now: Instant) -> bool {
        self.policy.try_acquire(rules, now)
    }

    pub fn snapshot(&self) -> HttpRateLimitSnapshot {
        let now = Instant::now();
        let global = self
            .global
            .as_ref()
            .map(|bucket| snapshot_bucket(bucket, self.global_options, now))
            .unwrap_or_else(|| self.global_options.snapshot(0));
        let stats = self.stats.read();

        HttpRateLimitSnapshot {
            global,
            listener: self.listener.snapshot(now),
            route: self.route.snapshot(now),
            backend: self.backend.snapshot(now),
            allowed_total: stats.allowed_total,
            rejected_total: stats.rejected_total,
            rejected_global_total: stats.rejected_global_total,
            rejected_listener_total: stats.rejected_listener_total,
            rejected_route_total: stats.rejected_route_total,
            rejected_backend_total: stats.rejected_backend_total,
            rejected_listener_by_name: stats.rejected_listener_by_name.clone(),
            rejected_route_by_name: stats.rejected_route_by_name.clone(),
            rejected_backend_by_name: stats.rejected_backend_by_name.clone(),
        }
    }

    pub fn observe_allow(&self) {
        if !self.global_options.enabled()
            && !self.listener.options.enabled()
            && !self.route.options.enabled()
            && !self.backend.options.enabled()
        {
            return;
        }

        let mut stats = self.stats.write();
        stats.observe_allow();
    }

    fn observe_reject(&self, rejection: HttpRateLimitRejection, key: Option<&str>) {
        let mut stats = self.stats.write();
        stats.observe_reject(rejection, key);
    }
}

#[cfg(test)]
mod tests;
