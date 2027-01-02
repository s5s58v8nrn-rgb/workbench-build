//! Subscription usage, ported from rateLimits.ts and src-tauri/rate_limits.rs.
//! Blocking probes belong on a worker. Credentials are read only, never rotated.
mod antigravity;
pub(crate) mod claude;
mod codex;
mod devin;
mod opencode;
mod pi;
pub mod pi_route;

use crate::{catalog, provider::Kind};
use serde_json::Value;
use std::{
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub minutes: u64,
    pub resets_at: Option<i64>,
}
impl Window {
    pub fn is_gemini(&self) -> bool {
        self.group
            .as_deref()
            .is_some_and(|g| g.to_ascii_lowercase().contains("gemini"))
    }

    pub fn used_at(&self, now: i64) -> f64 {
        if self.resets_at.is_some_and(|at| at <= now) {
            0.
        } else {
            self.used_percent.clamp(0., 100.)
        }
    }

    pub fn label(&self) -> String {
        match self.minutes {
            300 => "5h".into(),
            1_440 => "1d".into(),
            10_080 => "wk".into(),
            43_200 => "mo".into(),
            n if n % 60 == 0 => format!("{}h", n / 60),
            n => format!("{n}m"),
        }
    }
    pub fn countdown(&self, now: i64) -> String {
        self.resets_at
            .map(|at| duration(at.saturating_sub(now)))
            .unwrap_or_else(|| self.label())
    }
    pub fn reset_label(&self, now: i64) -> String {
        match self.resets_at {
            Some(at) if at <= now => "Resets now".into(),
            Some(at) => format!("Resets in {}", duration(at - now)),
            None => format!("{} window", self.label()),
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CodexUsageMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    /// In-memory account ID from usage response for conflict detection only.
    #[serde(skip)]
    pub account_id: Option<String>,
}

impl std::fmt::Debug for CodexUsageMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexUsageMeta")
            .field("plan_type", &self.plan_type)
            .field("account_id", &self.account_id.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub windows: Vec<Window>,
    pub updated_at: i64,
    #[serde(default)]
    pub reset_credits: Option<ResetCredits>,
    #[serde(default)]
    pub extra_usage_balance: Option<f64>,
    #[serde(default)]
    pub identity: Option<crate::accounts::Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_meta: Option<CodexUsageMeta>,
    /// Non-secret credential fingerprint used to prevent keeping a previous
    /// account's cached snapshot when external credentials change.
    #[serde(skip)]
    pub account_tag: Option<String>,
}
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ResetCredits {
    pub available_count: u64,
    pub credits: Vec<ResetCredit>,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ResetCredit {
    pub id: String,
    pub status: String,
    pub reset_type: String,
    pub granted_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub title: Option<String>,
    pub description: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AutoResume {
    // Settings can be copied when creating a different conversation.
    pub session_id: i64,
    pub attempts: u8,
    pub retry_after: Option<i64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Limit {
    pub resets_at: Option<i64>,
    pub resume_at_reset: bool,
}
impl Limit {
    /// Small safety margin after `resets_at` to absorb client/server clock skew
    /// without making auto-resume feel stalled.
    pub const RESUME_GRACE_MS: i64 = 5_000;

    /// Manual continuation becomes available when the reported reset passes.
    pub fn waiting(&self, now: i64) -> bool {
        self.resets_at.is_some_and(|at| at > now)
    }
    /// Whether a turn would still be refused: the reset is ahead, or was never
    /// reported. A passed limit only waits for someone to continue the chat.
    pub fn in_force(&self, now: i64) -> bool {
        self.resets_at.is_none_or(|at| at > now)
    }
    /// Armed auto-resume whose reset time has passed and is waiting the brief
    /// grace or backoff interval before starting.
    pub fn resume_pending(&self, now: i64) -> bool {
        self.resume_at_reset && !self.waiting(now)
    }
    /// Wall-clock timestamp (ms) when an armed limit becomes eligible to resume.
    pub fn resume_at_ms(&self) -> Option<i64> {
        self.resume_at_reset
            .then_some(self.resets_at?)
            .map(|at| at.saturating_add(Self::RESUME_GRACE_MS))
    }
    pub fn from_error(message: &str) -> Option<Self> {
        // Claude's synthetic assistant errors use this code before the result
        // frame arrives. Ordinary transient HTTP 429s must remain retryable.
        if message.trim().eq_ignore_ascii_case("rate_limit") {
            return Some(Self::default());
        }
        static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let pattern=PATTERN.get_or_init(||regex::Regex::new(r"(?i)(?:usage|spending|monthly|weekly|daily)[ _]limit[ _](?:reached|exceeded)|(?:quota|credits?) (?:exceeded|exhausted|depleted)|insufficient[_ ](?:quota|credits)|hit your (?:(?:usage|session) )?limit|credit balance is too low|reached (?:its|your) usage limit").unwrap());
        pattern.is_match(message).then(Self::default)
    }
    /// Extra-usage refusals fall back to the subscription and do not stop a turn.
    pub fn from_claude_info(info: &Value) -> Option<Self> {
        (info["status"] == "rejected"
            && info["isUsingOverage"] != true
            && info["rateLimitType"] != "overage")
            .then(|| Self {
                resets_at: timestamp(&info["resetsAt"]),
                resume_at_reset: false,
            })
    }
    pub fn resume_due(&self, now: i64, busy: bool) -> bool {
        self.resume_due_with_floor(now, busy, None)
    }
    /// Like `resume_due`, also honoring an optional backoff floor `retry_after`
    /// (ms) when a prior auto-resume hit a limit again.
    pub fn resume_due_with_floor(&self, now: i64, busy: bool, retry_after: Option<i64>) -> bool {
        if busy || !self.resume_at_reset {
            return false;
        }
        match (self.resume_at_ms(), retry_after) {
            (Some(target), Some(floor)) => now >= target.max(floor),
            (Some(target), None) => now >= target,
            (None, Some(floor)) => now >= floor,
            (None, None) => false,
        }
    }
    /// Exact delay until the next wall-clock resume attempt, or `None` when no
    /// target timestamp is known or auto-resume is disarmed.
    pub fn resume_delay_with_floor(&self, now: i64, retry_after: Option<i64>) -> Option<Duration> {
        if !self.resume_at_reset {
            return None;
        }
        let target = match (self.resume_at_ms(), retry_after) {
            (Some(target), Some(floor)) => target.max(floor),
            (Some(target), None) => target,
            (None, Some(floor)) => floor,
            (None, None) => return None,
        };
        Some(Duration::from_millis(
            target.saturating_sub(now).max(0) as u64
        ))
    }
}
#[derive(Clone, Debug)]
pub struct FetchError {
    pub message: String,
    pub unavailable: bool,
    /// The model runs, but on nothing that maps to a known subscription: an
    /// API key, a custom endpoint or an account that cannot be identified.
    pub unmatched: bool,
    pub backoff_secs: Option<u64>,
    /// The provider CLI renews its token on its next run: the backoff may be
    /// cleared as soon as a turn with that provider finishes.
    pub after_turn: bool,
    /// Non-secret fingerprint of the credential observed when the error occurred.
    pub account_tag: Option<String>,
}
impl FetchError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unavailable: true,
            unmatched: false,
            backoff_secs: None,
            after_turn: false,
            account_tag: None,
        }
    }
    pub fn unmatched(message: impl Into<String>) -> Self {
        Self {
            unmatched: true,
            ..Self::unavailable(message)
        }
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unavailable: false,
            unmatched: false,
            backoff_secs: None,
            after_turn: false,
            account_tag: None,
        }
    }
    pub fn with_backoff(mut self, secs: u64) -> Self {
        self.backoff_secs = Some(secs);
        self
    }
    /// Marks an error that clears once the provider CLI ran again.
    pub fn after_turn(mut self) -> Self {
        self.after_turn = true;
        self
    }
    pub fn with_account_tag(mut self, tag: Option<String>) -> Self {
        self.account_tag = tag;
        self
    }
}

const AGY_AUTO_REFRESH_SECS: u64 = 5 * 60;

/// The shortest time between two checks nobody asked for, including those
/// after a turn or on opening the usage card. Zero leaves it to the caller.
pub fn min_auto_refresh_secs(kind: Kind) -> u64 {
    if kind == Kind::Antigravity {
        AGY_AUTO_REFRESH_SECS
    } else {
        0
    }
}

/// Per-provider refresh cadence matching AgentWidget:
/// - Antigravity: 300s, as each check starts its CLI
/// - Claude / Codex: 120s (60s when a window reset just passed)
/// - Other providers: conservative 900s (300s after reset)
pub fn refresh_interval_secs(kind: Kind, reset_due: bool) -> u64 {
    match kind {
        Kind::Antigravity => AGY_AUTO_REFRESH_SECS,
        Kind::Claude | Kind::Codex => if reset_due { 60 } else { 120 },
        _ => if reset_due { 300 } else { 900 },
    }
}

pub(crate) const RATE_LIMIT_BACKOFF_SECS: u64 = 600;
/// Backoff for a token already known to be expired: the CLI renews it on its
/// next run, and a finished turn clears this early.
pub(crate) const EXPIRED_TOKEN_BACKOFF_SECS: u64 = 60;

fn usage_agent_builder() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .redirects(0)
}

/// Shared HTTP agent for keep-alive connection pooling across usage probes.
/// Honors `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` and `NO_PROXY` from the app's
/// environment, or from the login shell when the app was started from Finder
/// (only if that shell already ran; it is never started here).
pub(crate) fn http_agent(url: &str) -> ureq::Agent {
    static DIRECT: OnceLock<ureq::Agent> = OnceLock::new();
    static PROXIED: std::sync::Mutex<Option<(String, ureq::Agent)>> =
        std::sync::Mutex::new(None);
    let direct = || {
        DIRECT
            .get_or_init(|| usage_agent_builder().build())
            .clone()
    };
    let lookup = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| crate::scm::shell::cached_login_shell_var(name))
    };
    let Some(proxy) = env_proxy(&lookup) else {
        return direct();
    };
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    let no_proxy = lookup("NO_PROXY").or_else(|| lookup("no_proxy"));
    if bypasses_proxy(&host, no_proxy.as_deref()) {
        return direct();
    }
    let Ok(mut cached) = PROXIED.lock() else {
        return direct();
    };
    if let Some((_, agent)) = cached.as_ref().filter(|(current, _)| *current == proxy) {
        return agent.clone();
    }
    let Ok(parsed) = ureq::Proxy::new(&proxy) else {
        return direct();
    };
    let agent = usage_agent_builder().proxy(parsed).build();
    *cached = Some((proxy, agent.clone()));
    agent
}

/// The proxy for HTTPS usage requests, from the conventional variables.
/// Only HTTP CONNECT proxies are used; SOCKS support is not compiled in.
fn env_proxy(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ]
    .into_iter()
    .filter_map(lookup)
    .map(|value| value.trim().to_owned())
    .find(|value| {
        let lower = value.to_ascii_lowercase();
        !value.is_empty() && (lower.starts_with("http://") || !lower.contains("://"))
    })
}

/// Loopback is never proxied; `NO_PROXY` entries match the host or any
/// subdomain (`example.com`, `.example.com`), and `*` disables the proxy.
fn bypasses_proxy(host: &str, no_proxy: Option<&str>) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty()
        || host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return true;
    }
    no_proxy.into_iter().flat_map(|list| list.split([',', ' '])).any(|entry| {
        let entry = entry.trim().trim_start_matches('*').trim_start_matches('.');
        let entry = entry.split(':').next().unwrap_or("").to_ascii_lowercase();
        if entry.is_empty() {
            return false;
        }
        host == entry || host.ends_with(&format!(".{entry}"))
    }) || no_proxy.is_some_and(|list| list.trim() == "*")
}

pub(crate) fn retry_after_secs(response: &ureq::Response) -> u64 {
    response
        .header("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|secs| secs.clamp(60, 1_800))
        .unwrap_or(RATE_LIMIT_BACKOFF_SECS)
}

pub fn fetch(kind: Kind) -> Result<Snapshot, FetchError> {
    fetch_for(kind, &Default::default(), None)
}
pub fn fetch_for(
    kind: Kind,
    profile: &crate::accounts::Profile,
    model: Option<&str>,
) -> Result<Snapshot, FetchError> {
    if kind == Kind::Antigravity {
        return antigravity::fetch();
    }
    if kind == Kind::Devin {
        return fetch_devin();
    }
    if kind == Kind::OpenCode {
        return fetch_opencode();
    }
    if kind == Kind::Pi {
        return fetch_pi(model);
    }
    if !kind.subscription_usage() {
        return Err(FetchError::unavailable(format!(
            "No subscription usage is available for {}.",
            kind.label()
        )));
    }
    if kind == Kind::Claude {
        return claude::fetch_for(profile);
    }
    codex::fetch_for(profile)
}

fn fetch_devin() -> Result<Snapshot, FetchError> {
    let version =
        crate::accounts::login::cli_output(Kind::Devin, &["--version"], &Default::default())
            .map_err(FetchError::unavailable)?;
    static VERSION_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\d+(?:\.\d+)+").unwrap());
    let version = VERSION_RE
        .find(&version)
        .ok_or_else(|| FetchError::failed("Devin CLI version unknown"))?
        .as_str();
    let result =
        devin::fetch_sync(env!("CARGO_PKG_VERSION"), version).map_err(FetchError::failed)?;
    let Some(usage) = result.usage else {
        let message = result
            .error
            .unwrap_or_else(|| "Devin usage unavailable".into());
        return Err(if result.status == "unavailable" {
            FetchError::unavailable(message)
        } else {
            FetchError::failed(message)
        });
    };
    let mut windows = Vec::new();
    for (remaining, resets_at, minutes) in [
        (usage.daily_remaining_percent, usage.daily_resets_at, 1440),
        (
            usage.weekly_remaining_percent,
            usage.weekly_resets_at,
            10080,
        ),
    ] {
        if let Some(remaining) = remaining.filter(|n| n.is_finite()) {
            windows.push(Window {
                used_percent: (100. - remaining).clamp(0., 100.),
                group: None,
                minutes,
                resets_at,
            });
        }
    }
    Ok(Snapshot {
        windows,
        updated_at: now_ms(),
        extra_usage_balance: usage
            .extra_usage_balance_micros
            .map(|n| n as f64 / 1_000_000.),
        identity: Some(crate::accounts::Identity {
            name: usage.name,
            email: usage.email,
            plan: usage.plan,
            organization: None,
            codex_space: None,
        }),
        ..Default::default()
    })
}
fn fetch_opencode() -> Result<Snapshot, FetchError> {
    let result = opencode::fetch().map_err(FetchError::failed)?;
    if result.status != "ok" {
        let message = result
            .error
            .unwrap_or_else(|| "OpenCode Go usage unavailable".into());
        return Err(if result.status == "unavailable" {
            FetchError::unavailable(message)
        } else {
            FetchError::failed(message)
        });
    }
    let value: Value = serde_json::from_str(result.body.as_deref().unwrap_or(""))
        .map_err(|_| FetchError::failed("OpenCode Go response was not JSON"))?;
    let snapshot = parse_opencode(&value);
    if snapshot.windows.is_empty() {
        return Err(FetchError::failed(
            "OpenCode Go usage response was unexpected",
        ));
    }
    Ok(snapshot)
}
fn parse_opencode(value: &Value) -> Snapshot {
    let value = value.get("usage").unwrap_or(value);
    Snapshot {
        windows: [("rolling", 300), ("weekly", 10080), ("monthly", 43200)]
            .into_iter()
            .filter_map(|(key, minutes)| {
                let raw = &value[key];
                if !matches!(raw["status"].as_str(), Some("ok" | "rate-limited")) {
                    return None;
                }
                window(raw, minutes, &["percent", "usedPercent"])
            })
            .collect(),
        updated_at: now_ms(),
        ..Default::default()
    }
}
fn fetch_pi(model: Option<&str>) -> Result<Snapshot, FetchError> {
    let model = model.unwrap_or("").trim();
    let model = model.strip_prefix("pi:").unwrap_or(model);
    let provider = model
        .split_once('/')
        .map(|(provider, _)| provider.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let billing = match provider.as_str() {
        "anthropic" => pi::PiUsageProvider::Anthropic,
        "openai-codex" => pi::PiUsageProvider::OpenaiCodex,
        "antigravity" => return pi_route::antigravity(),
        "openai" => return Err(pi_route::openai()),
        _ => {
            return Err(FetchError::unmatched(
                "Subscription usage is unavailable for this Pi model",
            ));
        }
    };
    pi_snapshot(pi::fetch_pi_usage(billing))
}

fn pi_snapshot(result: pi::PiUsageResult) -> Result<Snapshot, FetchError> {
    match result {
        pi::PiUsageResult::Ok {
            windows,
            account_tag,
        } => Ok(Snapshot {
            windows: [windows.session, windows.weekly]
                .into_iter()
                .flatten()
                .map(|w| Window {
                    used_percent: w.used_percent,
                    group: None,
                    minutes: w.window_minutes,
                    resets_at: w.resets_at.map(|n| n as i64),
                })
                .collect(),
            updated_at: now_ms(),
            account_tag,
            ..Default::default()
        }),
        result => Err(result.into_error()),
    }
}
pub fn consume_reset(
    profile: &crate::accounts::Profile,
    credit: Option<&str>,
) -> Result<String, String> {
    let mut params = serde_json::json!({"idempotencyKey": crate::accounts::request_id()});
    if let Some(credit) = credit {
        params["creditId"] = credit.into();
    }
    let result = catalog::codex_request(profile, "account/rateLimitResetCredit/consume", params)?;
    match result["outcome"].as_str() {
        Some(outcome @ ("reset" | "nothingToReset" | "noCredit" | "alreadyRedeemed")) => {
            Ok(outcome.into())
        }
        _ => Err("Codex returned an unknown reset result".into()),
    }
}
/// Compact displays prefer Gemini. Preserve source order when it is absent.
pub fn compact_windows(windows: &[Window]) -> Vec<&Window> {
    let mut selected: Vec<_> = windows.iter().filter(|w| w.is_gemini()).collect();
    if selected.is_empty() {
        return windows.iter().collect();
    }
    selected.sort_by_key(|w| match w.minutes {
        300 => 0,
        10_080 => 1,
        _ => 2,
    });
    selected
}

impl Snapshot {
    // Limits within a group all apply. Independent groups are alternatives
    // unless Gemini is present, in which case it defines account status.
    fn status_groups(&self) -> Vec<Vec<&Window>> {
        if self.windows.iter().any(Window::is_gemini) {
            return vec![self.windows.iter().filter(|w| w.is_gemini()).collect()];
        }
        let mut groups = std::collections::BTreeMap::new();
        for w in &self.windows {
            groups
                .entry(w.group.as_deref())
                .or_insert_with(Vec::new)
                .push(w);
        }
        groups.into_values().collect()
    }

    pub fn headroom(&self, now: i64) -> Option<f64> {
        self.status_groups()
            .into_iter()
            .filter_map(|group| {
                group
                    .into_iter()
                    .map(|w| 100. - w.used_at(now))
                    .reduce(f64::min)
            })
            .reduce(f64::max)
    }

    pub fn exhausted_reset(&self) -> Option<i64> {
        let mut earliest: Option<i64> = None;
        for group in self.status_groups() {
            let mut exhausted = group
                .into_iter()
                .filter(|w| w.used_percent >= 100.)
                .peekable();
            exhausted.peek()?;
            // An unknown reset blocks only this group.
            if let Some(times) = exhausted.map(|w| w.resets_at).collect::<Option<Vec<_>>>() {
                let ready = times.into_iter().max()?;
                earliest = Some(earliest.map_or(ready, |at| at.min(ready)));
            }
        }
        earliest
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
pub fn duration(ms: i64) -> String {
    if ms <= 0 {
        return "now".into();
    }
    let minutes = ms / 60_000;
    let hours = minutes / 60;
    if hours >= 24 {
        let days = hours / 24;
        let rest = hours % 24;
        if rest > 0 {
            format!("{days}d {rest}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        let rest = minutes % 60;
        if rest > 0 {
            format!("{hours}h {rest}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{minutes}m")
    }
}
fn number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| value[*key].as_f64().filter(|v| v.is_finite()))
}
fn timestamp(value: &Value) -> Option<i64> {
    let numeric = value
        .as_f64()
        .or_else(|| value.as_str()?.parse::<f64>().ok());
    if let Some(n) = numeric.filter(|n| n.is_finite() && *n > 0.) {
        return Some(if n > 10_000_000_000. { n } else { n * 1000. } as i64);
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|d| d.timestamp_millis())
}
fn window(value: &Value, minutes: u64, percent_keys: &[&str]) -> Option<Window> {
    Some(Window {
        used_percent: number(value, percent_keys)?.clamp(0., 100.),
        group: None,
        minutes,
        resets_at: timestamp(&value["resetsAt"]).or_else(|| timestamp(&value["resets_at"])),
    })
}
fn text_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
fn parse_codex(value: &Value) -> Snapshot {
    let wrapper = value.get("rateLimits").unwrap_or(value);
    let mut windows: Vec<Window> = Vec::new();
    // An explicitly identified window always wins over a positional fallback.
    for fallback_pass in [false, true] {
        for (key, fallback) in [("primary", 300), ("secondary", 10_080)] {
            let raw = &wrapper[key];
            let classified =
                number(raw, &["windowDurationMins", "window_duration_mins"]).and_then(|n| {
                    [300_u64, 10_080, 43_200]
                        .into_iter()
                        .find(|m| (n - *m as f64).abs() <= 1.)
                });
            if classified.is_none() != fallback_pass {
                continue;
            }
            let minutes = classified.unwrap_or(fallback);
            if !windows.iter().any(|w| w.minutes == minutes) {
                if let Some(w) = window(
                    raw,
                    minutes,
                    &["usedPercent", "used_percent", "used_percentage"],
                ) {
                    windows.push(w);
                }
            }
        }
    }
    windows.sort_by_key(|w| w.minutes);
    let plan_type = text_field(wrapper, &["planType", "plan_type"])
        .or_else(|| text_field(value, &["planType", "plan_type"]));
    let account_id = text_field(value, &["accountId", "account_id"])
        .or_else(|| text_field(wrapper, &["accountId", "account_id"]));
    let codex_meta = (plan_type.is_some() || account_id.is_some()).then_some(CodexUsageMeta {
        plan_type,
        account_id,
    });
    Snapshot {
        windows,
        updated_at: now_ms(),
        reset_credits: parse_reset_credits(value),
        codex_meta,
        ..Default::default()
    }
}
fn parse_claude(value: &Value) -> Result<Snapshot, FetchError> {
    if !value.is_object() {
        return Err(FetchError::failed("Claude usage response was unexpected."));
    }
    let windows = [("five_hour", 300), ("seven_day", 10_080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            window(
                &value[key],
                minutes,
                &["utilization", "used_percentage", "usedPercent"],
            )
        })
        .collect::<Vec<_>>();
    if windows.is_empty() {
        return Err(FetchError::unavailable(
            "No Claude subscription usage available for this account.",
        ));
    }
    Ok(Snapshot {
        windows,
        updated_at: now_ms(),
        ..Default::default()
    })
}

fn parse_reset_credits(value: &Value) -> Option<ResetCredits> {
    let raw = value
        .get("rateLimitResetCredits")
        .or_else(|| value.get("rate_limit_reset_credits"))?;
    let count = number(raw, &["availableCount", "available_count"])?;
    let credits = raw["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str().filter(|s| !s.trim().is_empty())?;
            Some(ResetCredit {
                id: id.into(),
                status: row["status"]
                    .as_str()
                    .filter(|s| matches!(*s, "available" | "redeeming" | "redeemed"))
                    .unwrap_or("unknown")
                    .into(),
                reset_type: if row["resetType"] == "codexRateLimits" {
                    "codexRateLimits"
                } else {
                    "unknown"
                }
                .into(),
                granted_at: timestamp(
                    row.get("grantedAt")
                        .or_else(|| row.get("granted_at"))
                        .unwrap_or(&Value::Null),
                ),
                expires_at: timestamp(
                    row.get("expiresAt")
                        .or_else(|| row.get("expires_at"))
                        .unwrap_or(&Value::Null),
                ),
                title: row["title"].as_str().map(str::to_owned),
                description: row["description"].as_str().map(str::to_owned),
            })
        })
        .collect();
    Some(ResetCredits {
        available_count: count.max(0.).floor() as u64,
        credits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn antigravity_is_never_checked_automatically_within_five_minutes() {
        for reset_due in [false, true] {
            assert!(refresh_interval_secs(Kind::Antigravity, reset_due) >= 300);
        }
        assert!(min_auto_refresh_secs(Kind::Antigravity) >= 300);
        assert_eq!(min_auto_refresh_secs(Kind::Claude), 0);
    }

    #[test]
    fn grouped_status_prefers_gemini_or_first_available_group() {
        let limit = |group: &str, minutes, used_percent, resets_at| Window {
            group: Some(group.into()),
            minutes,
            used_percent,
            resets_at: Some(resets_at),
        };
        let mut s = Snapshot {
            windows: vec![
                limit("Claude and GPT models", 10_080, 100., 90),
                limit("GeMiNi Models", 300, 2., 20),
                limit("GeMiNi Models", 10_080, 15., 60),
            ],
            ..Default::default()
        };
        assert_eq!(s.headroom(0), Some(85.));
        assert_eq!(s.exhausted_reset(), None);
        s.windows[1].used_percent = 100.;
        assert_eq!(s.exhausted_reset(), Some(20));
        assert_eq!(s.headroom(20), Some(85.));
        for w in &mut s.windows[1..] {
            w.group = Some("Other".into());
        }
        assert_eq!(s.headroom(20), Some(85.));
        s.windows[2].used_percent = 100.;
        assert_eq!(s.headroom(0), Some(0.));
        assert_eq!(s.exhausted_reset(), Some(60));
        s.windows[2].resets_at = None;
        assert_eq!(s.exhausted_reset(), Some(90));
        s.windows[0].used_percent = 5.;
        assert_eq!(s.exhausted_reset(), None);
    }

    #[test]
    fn explicit_codex_windows_win_before_positional_fallbacks() {
        let snapshot = parse_codex(
            &json!({"primary":{"usedPercent":99},"secondary":{"usedPercent":12,"windowDurationMins":300}}),
        );
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].used_percent, 12.);
        let snapshot = parse_codex(
            &json!({"primary":{"usedPercent":44,"windowDurationMins":10080},"secondary":{"usedPercent":88}}),
        );
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].used_percent, 44.);
    }
    #[test]
    fn reset_credit_details_keep_aliases_and_unknown_statuses() {
        let credits = parse_reset_credits(&json!({"rate_limit_reset_credits":{"available_count":2.9,"credits":[
            {"id":"a","status":"available","resetType":"codexRateLimits","expires_at":1800000000},
            {"id":"b","status":"future-status","resetType":"future-type","grantedAt":"2026-10-18T12:30:00Z"},
            {"id":""}
        ]}})).unwrap();
        assert_eq!(credits.available_count, 2);
        assert_eq!(credits.credits.len(), 2);
        assert_eq!(credits.credits[0].expires_at, Some(1_800_000_000_000));
        assert_eq!(credits.credits[1].status, "unknown");
        assert_eq!(credits.credits[1].reset_type, "unknown");
        assert!(parse_reset_credits(&json!({"rateLimitResetCredits":{"credits":[]}})).is_none());
    }
    #[test]
    fn exhausted_accounts_wait_for_all_windows_and_resume_only_when_armed() {
        let mut snapshot = Snapshot {
            windows: vec![
                Window {
                    used_percent: 100.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(100_000),
                },
                Window {
                    used_percent: 100.,
                    group: None,
                    minutes: 10080,
                    resets_at: Some(200_000),
                },
            ],
            ..Default::default()
        };
        assert_eq!(snapshot.headroom(99_000), Some(0.));
        assert_eq!(snapshot.headroom(150_000), Some(0.));
        assert_eq!(snapshot.headroom(200_000), Some(100.));
        assert_eq!(snapshot.exhausted_reset(), Some(200_000));
        snapshot.windows[1].resets_at = None;
        assert_eq!(snapshot.exhausted_reset(), None);
        let mut limit = Limit {
            resets_at: Some(200_000),
            resume_at_reset: false,
        };
        assert!(!limit.resume_due(205_000, false));
        assert!(!limit.resume_pending(200_000));
        limit.resume_at_reset = true;
        assert!(!limit.resume_pending(199_999));
        assert!(limit.resume_pending(200_000));
        assert!(!limit.resume_due(204_999, false));
        assert!(!limit.resume_due(205_000, true));
        assert!(limit.resume_due(205_000, false));
        assert_eq!(
            limit.resume_delay_with_floor(200_000, None),
            Some(Duration::from_millis(5_000))
        );
        assert_eq!(
            limit.resume_delay_with_floor(200_000, Some(230_000)),
            Some(Duration::from_millis(30_000))
        );
        assert!(!limit.resume_due_with_floor(205_000, false, Some(230_000)));
        assert!(limit.resume_due_with_floor(230_000, false, Some(230_000)));
        let unknown_armed = Limit {
            resets_at: None,
            resume_at_reset: true,
        };
        assert!(!unknown_armed.resume_due_with_floor(200_000, false, None));
        assert!(unknown_armed.resume_due_with_floor(230_000, false, Some(230_000)));
        assert!(Limit::from_error("usage_limit_reached").is_some());
        assert!(Limit::from_error("insufficient_quota").is_some());
        assert!(Limit::from_error("rate_limit").is_some());
        assert!(Limit::from_error("You've hit your session limit · resets 5:30pm").is_some());
        assert!(Limit::from_error("429: rate limit exceeded, retry in 3 seconds").is_none());
        assert!(Limit::from_error("Network timeout").is_none());
    }
    #[test]
    fn opencode_go_requires_known_window_statuses() {
        let snapshot = parse_opencode(
            &json!({"usage":{"rolling":{"status":"ok","percent":15,"resetsAt":"1800000000"},"weekly":{"status":"rate-limited","percent":100},"monthly":{"status":"future","percent":20}}}),
        );
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].resets_at, Some(1_800_000_000_000));
        assert_eq!(snapshot.windows[1].minutes, 10080);
    }

    #[test]
    fn codex_classifies_swapped_and_monthly_windows() {
        let snapshot = parse_codex(&json!({"rateLimits": {
            "primary": {"usedPercent": 35, "windowDurationMins": 10080, "resetsAt": 1800000000},
            "secondary": {"used_percent": 105, "window_duration_mins": 300, "resets_at": 1800000000000_i64}
        }}));
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].minutes, 300);
        assert_eq!(snapshot.windows[0].used_percent, 100.);
        assert_eq!(snapshot.windows[1].minutes, 10_080);
        assert_eq!(snapshot.windows[0].resets_at, snapshot.windows[1].resets_at);
        let monthly =
            parse_codex(&json!({"primary": {"usedPercent": 12, "windowDurationMins": 43200}}));
        assert_eq!(monthly.windows[0].label(), "mo");
        assert!(parse_codex(&json!({"primary": {"usedPercent": "bad"}}))
            .windows
            .is_empty());

        let meta_snap = parse_codex(&json!({
            "accountId": "space-rpc-999",
            "rateLimits": {
                "planType": "team",
                "primary": {"usedPercent": 50, "windowDurationMins": 300}
            }
        }));
        let meta = meta_snap.codex_meta.as_ref().unwrap();
        assert_eq!(meta.plan_type.as_deref(), Some("team"));
        assert_eq!(meta.account_id.as_deref(), Some("space-rpc-999"));
        assert!(!format!("{meta:?}").contains("space-rpc-999"));
        assert!(!serde_json::to_string(&meta_snap).unwrap().contains("space-rpc-999"));
    }
    #[test]
    fn claude_parses_iso_resets_and_rejects_empty_responses() {
        let snapshot = parse_claude(&json!({
            "five_hour": {"utilization": 23.4, "resets_at": "2026-10-18T12:30:00Z"},
            "seven_day": {"utilization": -2, "resets_at": null}
        }))
        .unwrap();
        assert_eq!(snapshot.windows[0].used_percent, 23.4);
        assert_eq!(snapshot.windows[0].resets_at, Some(1792326600000));
        assert_eq!(snapshot.windows[1].used_percent, 0.);
        assert!(parse_claude(&json!({})).unwrap_err().unavailable);
        assert!(!parse_claude(&json!(null)).unwrap_err().unavailable);
    }
    #[test]
    fn reset_countdowns_match_the_footer() {
        for (ms, expected) in [
            (0, "now"),
            (-1, "now"),
            (47 * 60_000, "47m"),
            (234 * 60_000, "3h 54m"),
            (9060 * 60_000, "6d 7h"),
        ] {
            assert_eq!(duration(ms), expected);
        }
        let w = Window {
            used_percent: 4.,
            group: None,
            minutes: 300,
            resets_at: None,
        };
        assert_eq!(w.countdown(0), "5h");
    }

    #[test]
    fn usage_requests_use_an_environment_http_proxy_except_for_no_proxy_hosts() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert_eq!(env_proxy(&env(&[])), None);
        assert_eq!(
            env_proxy(&env(&[("https_proxy", "http://127.0.0.1:7890")])).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        // HTTPS_PROXY wins over HTTP_PROXY; schemeless means HTTP.
        assert_eq!(
            env_proxy(&env(&[
                ("HTTP_PROXY", "http://b:1"),
                ("HTTPS_PROXY", "proxy.local:3128")
            ]))
            .as_deref(),
            Some("proxy.local:3128")
        );
        // SOCKS is skipped in favour of a usable HTTP proxy, or ignored.
        assert_eq!(
            env_proxy(&env(&[
                ("ALL_PROXY", "socks5://127.0.0.1:1080"),
                ("HTTP_PROXY", "http://c:8080")
            ]))
            .as_deref(),
            Some("http://c:8080")
        );
        assert_eq!(env_proxy(&env(&[("ALL_PROXY", "socks5://h:1")])), None);

        assert!(bypasses_proxy("127.0.0.1", None));
        assert!(bypasses_proxy("localhost", None));
        assert!(bypasses_proxy("[::1]", None));
        assert!(!bypasses_proxy("api.anthropic.com", None));
        assert!(bypasses_proxy("api.anthropic.com", Some("example.org, anthropic.com")));
        assert!(bypasses_proxy("chatgpt.com", Some(".chatgpt.com")));
        assert!(!bypasses_proxy("notchatgpt.com", Some("chatgpt.com")));
        assert!(bypasses_proxy("chatgpt.com", Some("*")));
        // A loopback test server is reached directly even with a proxy set.
        let _ = http_agent("http://127.0.0.1:1/usage");
    }
}
