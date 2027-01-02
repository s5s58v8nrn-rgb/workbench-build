//! Subscription usage for Antigravity from its CLI's official report,
//! `agy usage --json`: no conversation, no model call, no tokens. Nothing here
//! looks for a running language server or reads its port or access token.
use super::{now_ms, timestamp, FetchError, Snapshot, Window};
use serde_json::Value;

const MISSING: &str =
    "Antigravity CLI (agy) was not found. Install version 1.5.22 or newer, then refresh.";
const OLD: &str = "Antigravity CLI is too old. Upgrade to version 1.5.22 or newer, then refresh.";
const LOGIN: &str = "Antigravity is not signed in. Run agy in a terminal to sign in, then refresh.";
const FAILED: &str = "Could not fetch Antigravity usage. Try refreshing again.";
const INVALID: &str = "Antigravity returned an invalid usage report.";
const EMPTY: &str = "No Antigravity subscription usage available for this account.";
const TIMEOUT: &str = "Antigravity usage request timed out or exited";

#[cfg(unix)]
fn verified_cli_cache(
) -> &'static std::sync::Mutex<Option<(std::path::PathBuf, Option<std::time::SystemTime>)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::path::PathBuf, Option<std::time::SystemTime>)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

#[cfg(not(unix))]
pub(super) fn fetch() -> Result<Snapshot, FetchError> {
    Err(FetchError::unavailable(
        "No subscription usage is available for Antigravity.",
    ))
}

#[cfg(unix)]
fn resolve_agy_binary() -> Option<std::path::PathBuf> {
    if let Some(path) = crate::scm::resolve_gui_binary("agy") {
        return Some(path);
    }
    let mut candidates = Vec::new();
    if let Some(home) = crate::accounts::home() {
        candidates.push(home.join(".local/bin/agy"));
    }
    candidates.push(std::path::PathBuf::from(
        "/Applications/Gemini.app/Contents/Helpers/agy",
    ));
    candidates.push(std::path::PathBuf::from("/opt/homebrew/bin/agy"));
    candidates.push(std::path::PathBuf::from("/usr/local/bin/agy"));
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(unix)]
pub(super) fn fetch() -> Result<Snapshot, FetchError> {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command, time::Duration};

    // agy is a separate executable from the Antigravity ACP server.
    let binary = require_cli(resolve_agy_binary())?;
    let dir = tempfile::tempdir().map_err(|_| FetchError::failed(FAILED))?;
    for name in ["open", "xdg-open"] {
        let path = dir.path().join(name);
        fs::write(&path, "#!/bin/sh\nexit 1\n")
            .and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o700)))
            .map_err(|_| FetchError::failed(FAILED))?;
    }
    let path = std::env::join_paths([
        dir.path(),
        "/usr/bin".as_ref(),
        "/bin".as_ref(),
        "/usr/sbin".as_ref(),
        "/sbin".as_ref(),
    ])
    .map_err(|_| FetchError::failed(FAILED))?;
    let command = || {
        let mut command = Command::new(&binary);
        command.env_clear();
        for key in ["HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "LC_ALL"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .current_dir(dir.path())
            .env("PATH", &path)
            .env("BROWSER", dir.path().join("open"))
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb");
        command
    };

    let mtime = fs::metadata(&binary).ok().and_then(|m| m.modified().ok());
    let already_verified = verified_cli_cache()
        .lock()
        .ok()
        .is_some_and(|guard| guard.as_ref() == Some(&(binary.clone(), mtime)));
    if !already_verified {
        let mut version = command();
        version.arg("--version");
        let (status, version, _) = crate::cli::command_output(version, Duration::from_secs(5))
            .map_err(|_| FetchError::failed(FAILED))?;
        if !status.success() {
            return Err(FetchError::failed(FAILED));
        }
        check_version(&version)?;
        if let Ok(mut guard) = verified_cli_cache().lock() {
            *guard = Some((binary.clone(), mtime));
        }
    }

    let mut query = command();
    query.args(["usage", "--json"]);
    let (status, out, err) = crate::cli::command_output(query, Duration::from_secs(15))
        .map_err(|_| FetchError::failed(TIMEOUT))?;
    parse(status.success(), &out, &err)
}

fn require_cli<T>(binary: Option<T>) -> Result<T, FetchError> {
    binary.ok_or_else(|| FetchError::unavailable(MISSING))
}

fn check_version(output: &str) -> Result<(), FetchError> {
    let version = output
        .split_whitespace()
        .find_map(|word| word.trim_start_matches('v').parse::<semver::Version>().ok())
        .ok_or_else(|| FetchError::failed(OLD))?;
    if version < semver::Version::new(1, 5, 22) {
        return Err(FetchError::unavailable(OLD));
    }
    Ok(())
}

fn parse(success: bool, out: &str, err: &str) -> Result<Snapshot, FetchError> {
    let report = serde_json::from_str::<Value>(out).unwrap_or_default();
    let command = &report["command"];
    if !success
        || report["status"] != "SUCCESS"
        || report["num_turns"].as_u64() != Some(0)
        || command["name"] != "usage"
    {
        let auth_required = [out, err].into_iter().any(|text| {
            let text = text.to_ascii_lowercase();
            [
                "authentication required",
                "authentication_required",
                "not authenticated",
                "not signed in",
                "login required",
                "login_required",
                "please sign in",
                "please log in",
                "invalid_grant",
                "user interaction is not allowed",
            ]
            .iter()
            .any(|phrase| text.contains(phrase))
        });
        return Err(if auth_required {
            FetchError::unavailable(LOGIN)
        } else if !success {
            FetchError::failed(FAILED)
        } else {
            FetchError::failed(INVALID)
        });
    }

    let groups = command["data"]["groups"]
        .as_array()
        .ok_or_else(|| FetchError::failed(INVALID))?;
    let mut windows = Vec::new();
    for group in groups {
        let name = group["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| FetchError::failed(INVALID))?;
        let buckets = group["buckets"]
            .as_array()
            .ok_or_else(|| FetchError::failed(INVALID))?;
        for (period, minutes) in [
            ("5h", 300),
            ("daily", 1_440),
            ("weekly", 10_080),
            ("monthly", 43_200),
        ] {
            let Some(bucket) = buckets.iter().find(|bucket| bucket["window"] == period) else {
                continue;
            };
            if bucket["disabled"] == true {
                continue;
            }
            // Zero may be left out of the report: a missing fraction means
            // nothing remains; a present but malformed one is still an invalid report.
            let remaining = match bucket
                .get("remaining_fraction")
                .or_else(|| bucket.get("remainingFraction"))
            {
                None | Some(Value::Null) => 0.0,
                Some(value) => value
                    .as_f64()
                    .filter(|fraction| (0. ..=1.).contains(fraction))
                    .ok_or_else(|| FetchError::failed(INVALID))?,
            };
            windows.push(Window {
                used_percent: (1. - remaining) * 100.,
                group: Some(name.into()),
                minutes,
                resets_at: timestamp(&bucket["reset_time"]),
            });
        }
    }
    if windows.is_empty() {
        return Err(FetchError::unavailable(EMPTY));
    }
    Ok(Snapshot {
        windows,
        updated_at: now_ms(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_both_groups_in_window_order_and_skips_disabled_quota() {
        let report = json!({
            "status": "SUCCESS", "num_turns": 0, "command": {"name": "usage", "data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.25},
                    {"window": "5h", "remaining_fraction": 0.75, "reset_time": "2026-12-12T17:54:56Z"}
                ]},
                {"name": "Claude and GPT models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.0},
                    {"window": "5h", "remaining_fraction": 0.0, "disabled": true}
                ]}
            ]}}
        });
        let snapshot = parse(true, &report.to_string(), "").unwrap();
        assert_eq!(snapshot.windows.len(), 3);
        assert_eq!(snapshot.windows[0].group.as_deref(), Some("Gemini Models"));
        assert_eq!(snapshot.windows[0].minutes, 300);
        assert_eq!(snapshot.windows[0].used_percent, 25.);
        assert_eq!(snapshot.windows[0].resets_at, Some(1_797_098_096_000));
        assert_eq!(snapshot.windows[1].minutes, 10_080);
        assert_eq!(snapshot.windows[1].used_percent, 75.);
        assert_eq!(
            snapshot.windows[2].group.as_deref(),
            Some("Claude and GPT models")
        );
        assert_eq!(snapshot.windows[2].used_percent, 100.);
    }

    // The report of agy 1.6, with its account details left out.
    #[test]
    fn shows_every_window_of_the_official_report() {
        let bucket = |window: &str, remaining: f64| json!({"id": format!("x-{window}"), "name": "Limit", "window": window, "remaining_fraction": remaining});
        let report = json!({
            "conversation_id": "", "status": "SUCCESS", "response": "text", "duration_seconds": 0,
            "num_turns": 0, "usage": {"total_tokens": 0},
            "command": {"name": "usage", "data": {"description": "Shared limits", "groups": [
                {"name": "Gemini Models", "description": "Models", "buckets": [
                    bucket("weekly", 0.75), bucket("5h", 0.5), bucket("monthly", 1.), bucket("daily", 0.25)
                ]},
                {"name": "Claude and GPT models", "buckets": [bucket("weekly", 1.), bucket("5h", 1.)]}
            ]}}
        });
        let snapshot = parse(true, &report.to_string(), "").unwrap();
        let shown: Vec<_> = snapshot
            .windows
            .iter()
            .map(|w| (w.group.as_deref().unwrap(), w.minutes, w.used_percent))
            .collect();
        assert_eq!(
            shown,
            [
                ("Gemini Models", 300, 50.),
                ("Gemini Models", 1_440, 75.),
                ("Gemini Models", 10_080, 25.),
                ("Gemini Models", 43_200, 0.),
                ("Claude and GPT models", 300, 0.),
                ("Claude and GPT models", 10_080, 0.),
            ]
        );
    }

    #[test]
    fn rejects_failed_or_non_usage_reports() {
        for report in [
            json!({"status": "FAILURE", "num_turns": 0, "command": {"name": "usage"}}),
            json!({"status": "SUCCESS", "num_turns": 1, "command": {"name": "usage"}}),
            json!({"status": "SUCCESS", "num_turns": 0, "command": {"name": "models"}}),
        ] {
            let error = parse(true, &report.to_string(), "").unwrap_err();
            assert_eq!(error.message, INVALID);
            assert!(!error.unavailable);
        }
        assert_eq!(
            parse(false, "", "network error").unwrap_err().message,
            FAILED
        );
    }

    #[test]
    fn reports_missing_login_without_exposing_cli_output() {
        for (success, out, err) in [
            (false, "", "Authentication required"),
            (true, r#"{"status":"FAILURE","error":"LOGIN_REQUIRED"}"#, ""),
        ] {
            let error = parse(success, out, err).unwrap_err();
            assert_eq!(error.message, LOGIN);
            assert!(error.unavailable);
        }
    }

    #[test]
    fn reports_missing_or_old_cli() {
        assert_eq!(require_cli::<()>(None).unwrap_err().message, MISSING);
        assert_eq!(check_version("1.5.21").unwrap_err().message, OLD);
        assert!(check_version("agy v1.5.22").is_ok());
        assert!(check_version("1.5.30").is_ok());
    }

    #[test]
    fn a_report_without_remaining_fraction_is_exhausted() {
        let out = r#"{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[
            {"name":"Gemini","buckets":[
                {"window":"5h","reset_time":"2026-12-12T17:54:56Z"},
                {"window":"weekly","remaining_fraction":0.5}
            ]}
        ]}}}"#;
        let snapshot = parse(true, out, "").unwrap();
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].minutes, 300);
        assert_eq!(snapshot.windows[0].used_percent, 100.);
        assert_eq!(snapshot.windows[1].used_percent, 50.);
        // Present but malformed is still rejected.
        let bad = out.replace(
            r#""remaining_fraction":0.5"#,
            r#""remaining_fraction":"half""#,
        );
        assert_eq!(parse(true, &bad, "").unwrap_err().message, INVALID);
    }
}
