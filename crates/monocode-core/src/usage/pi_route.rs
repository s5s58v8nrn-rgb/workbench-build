//! Pi providers whose id alone does not say what they bill.
//!
//! `antigravity` is not a Pi provider: `models.json` points the id at some
//! OpenAI-compatible server. `openai` is either an API key or a ChatGPT
//! sign-in. Neither may borrow a subscription's numbers on its name.
use super::{pi, FetchError, Snapshot};
#[cfg(test)]
pub(crate) use pi::subscriptions::tests::manual as manual_fixture;
pub use pi::subscriptions::{fetch_bound, AUTO, LAST};
pub(crate) use pi::subscriptions::{prepare, session_dir, Route};
use serde_json::Value;
use std::path::Path;

const BRIDGE_UNCONFIRMED: &str =
    "Could not confirm that Pi's Antigravity provider uses this computer's agy sign-in.";
const CHATGPT_SIGN_IN: &str =
    "Pi uses a ChatGPT sign-in for OpenAI. Check ChatGPT settings for app usage. Codex limits do not apply.";
const OPENAI_UNCONFIRMED: &str = "Could not confirm which account Pi's OpenAI provider uses.";

/// The local bridge, under the home directory. It answers every request by
/// running the signed-in `agy`, the same CLI `antigravity::fetch` asks.
#[cfg(unix)]
const BRIDGE: &str = ".local/share/agy-bridge/agy_openai_bridge.py";

pub(super) fn antigravity() -> Result<Snapshot, FetchError> {
    let dir = pi::config_dir().map_err(pi::PiUsageResult::into_error)?;
    read_antigravity(&dir, serves_bridge, super::antigravity::fetch)
}

fn read_antigravity(
    dir: &Path,
    is_bridge: impl FnOnce(u16) -> bool,
    fetch: impl FnOnce() -> Result<Snapshot, FetchError>,
) -> Result<Snapshot, FetchError> {
    let unconfirmed = || FetchError::unmatched(BRIDGE_UNCONFIRMED);
    let port = bridge_port(dir)?.ok_or_else(unconfirmed)?;
    if !is_bridge(port) {
        return Err(unconfirmed());
    }
    let result = fetch();
    // Pi was pointed elsewhere meanwhile: this report is no longer its own.
    if bridge_port(dir)? != Some(port) {
        return Err(unconfirmed());
    }
    result
}

/// The loopback port every model of Pi's `antigravity` provider is sent to.
fn bridge_port(dir: &Path) -> Result<Option<u16>, FetchError> {
    let config = read(dir, "models.json")?;
    let provider = &config["providers"]["antigravity"];
    // One model can carry its own endpoint or credentials.
    let rerouted = provider["models"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(
            provider["modelOverrides"]
                .as_object()
                .into_iter()
                .flat_map(|models| models.values()),
        )
        .any(pi::has_auth_override);
    let url = provider["baseUrl"]
        .as_str()
        .filter(|_| !rerouted)
        .and_then(|url| url::Url::parse(url).ok())
        .filter(|url| {
            url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
        });
    Ok(url.and_then(|url| url.port()))
}

/// Whether the process listening on `port` is the bridge itself. Its model
/// list is no proof: account rotators on loopback report the same owner.
#[cfg(unix)]
fn serves_bridge(port: u16) -> bool {
    let Some(script) = crate::accounts::home().map(|home| home.join(BRIDGE)) else {
        return false;
    };
    let run = |program: &str, args: &[&str]| {
        let mut command = std::process::Command::new(program);
        command.args(args);
        crate::cli::command_output(command, std::time::Duration::from_secs(5))
            .ok()
            .filter(|(status, _, _)| status.success())
            .map(|(_, out, _)| out)
    };
    let lsof = if cfg!(target_os = "macos") {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    let address = format!("-iTCP:{port}");
    let listeners = run(lsof, &["-nP", "-t", address.as_str(), "-sTCP:LISTEN"]).unwrap_or_default();
    let uid = unsafe { libc::getuid() };
    let mut pids = listeners.split_whitespace().peekable();
    pids.peek().is_some()
        && pids.all(|pid| {
            run("ps", &["-ww", "-o", "uid=", "-o", "args=", "-p", pid])
                .is_some_and(|line| runs_script(&line, uid, &script))
        })
}
#[cfg(not(unix))]
fn serves_bridge(_: u16) -> bool {
    false
}

/// `line` is a process's user id and command line.
#[cfg(unix)]
fn runs_script(line: &str, uid: u32, script: &Path) -> bool {
    line.trim()
        .split_once(char::is_whitespace)
        .is_some_and(|(owner, command)| {
            owner == uid.to_string() && command.ends_with(&format!(" {}", script.display()))
        })
}

/// Why Pi's `openai` provider has no usage to show. OpenAI reports a ChatGPT
/// sign-in's usage only on chatgpt.com, and Pi saves no Codex account id with it, so
/// it cannot be matched to a Codex account either.
pub(super) fn openai() -> FetchError {
    match pi::config_dir() {
        Ok(dir) => openai_status(&dir).unwrap_or_else(|error| error),
        Err(error) => error.into_error(),
    }
}

fn openai_status(dir: &Path) -> Result<FetchError, FetchError> {
    if pi::has_auth_override(&read(dir, "models.json")?["providers"]["openai"]) {
        return Ok(FetchError::unmatched(pi::CUSTOM_AUTH));
    }
    // Only the kind of credential matters here, never the credential.
    let message = match read(dir, "auth.json")?["openai"]["type"].as_str() {
        Some("oauth") => CHATGPT_SIGN_IN,
        Some("api_key") => pi::API_KEY,
        _ => OPENAI_UNCONFIRMED,
    };
    Ok(FetchError::unmatched(message))
}

fn read(dir: &Path, file: &str) -> Result<Value, FetchError> {
    pi::read_json(&dir.join(file))
        .map(Option::unwrap_or_default)
        .map_err(pi::PiUsageResult::into_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn config(file: &str, value: Value) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(file), value.to_string()).unwrap();
        dir
    }
    fn models(provider: &str, value: Value) -> tempfile::TempDir {
        config("models.json", json!({ "providers": { provider: value } }))
    }
    fn bridge() -> Value {
        json!({"baseUrl": "http://127.0.0.1:47400/v1", "api": "openai-completions",
            "apiKey": "local", "models": [{"id": "gemini-4-neon"}]})
    }

    #[test]
    fn a_confirmed_bridge_reads_the_agy_report() {
        let dir = models("antigravity", bridge());
        let result = read_antigravity(
            dir.path(),
            |port| {
                assert_eq!(port, 47400);
                true
            },
            || Ok(Snapshot::default()),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn an_unconfirmed_antigravity_route_never_borrows_the_agy_report() {
        let mut routed_model = bridge();
        routed_model["models"][0]["baseUrl"] = json!("https://proxy.example/v1");
        let mut overridden = bridge();
        overridden["modelOverrides"] = json!({"gemini-4-neon": {"headers": {"X-Account": "b"}}});
        let mut providers = vec![Value::Null, json!({}), routed_model, overridden];
        for url in [
            "https://127.0.0.1:47400/v1",
            "http://127.0.0.1/v1",
            "http://127.0.0.1@proxy.example:47400/v1",
            "http://proxy.example:47400/v1",
            "http://192.168.1.9:47400/v1",
            "$ANTIGRAVITY_URL",
        ] {
            let mut provider = bridge();
            provider["baseUrl"] = json!(url);
            providers.push(provider);
        }
        for provider in providers {
            let dir = models("antigravity", provider.clone());
            let result = read_antigravity(dir.path(), |_| true, || panic!("must not fetch"));
            assert!(result.unwrap_err().unmatched, "{provider}");
        }
        // A loopback server that is not the bridge, such as an account rotator.
        let dir = models("antigravity", bridge());
        let result = read_antigravity(dir.path(), |_| false, || panic!("must not fetch"));
        assert!(result.unwrap_err().unmatched);
    }

    #[test]
    fn a_route_changed_during_the_read_discards_the_report() {
        let dir = models("antigravity", bridge());
        let result = read_antigravity(
            dir.path(),
            |_| true,
            || {
                let mut moved = bridge();
                moved["baseUrl"] = json!("http://127.0.0.1:51200/v1");
                let moved = json!({"providers": {"antigravity": moved}});
                fs::write(dir.path().join("models.json"), moved.to_string()).unwrap();
                Ok(Snapshot::default())
            },
        );
        assert!(result.unwrap_err().unmatched);
    }

    #[cfg(unix)]
    #[test]
    fn only_this_users_bridge_process_is_trusted() {
        let script = Path::new("/Homes/me/.local/share/agy-bridge/agy_openai_bridge.py");
        let runs = |line| runs_script(line, 501, script);
        assert!(runs(
            "  501 /usr/bin/python3 -I /Homes/me/.local/share/agy-bridge/agy_openai_bridge.py\n"
        ));
        for line in [
            "",
            "501",
            "502 /usr/bin/python3 /Homes/me/.local/share/agy-bridge/agy_openai_bridge.py",
            "501 /usr/bin/python3 /tmp/agy_openai_bridge.py",
            "501 node /opt/tuxevil-rotator/dist/index.js",
        ] {
            assert!(!runs(line), "{line}");
        }
    }

    #[test]
    fn openai_states_what_it_bills_without_claiming_a_subscription() {
        for (auth, expected) in [
            (
                json!({"openai": {"type": "oauth", "access": "t"}}),
                CHATGPT_SIGN_IN,
            ),
            (
                json!({"openai": {"type": "api_key", "key": "k"}}),
                pi::API_KEY,
            ),
            // A Codex sign-in says nothing about the separate OpenAI provider.
            (
                json!({"openai-codex": {"type": "oauth", "accountId": "a"}}),
                OPENAI_UNCONFIRMED,
            ),
        ] {
            let dir = config("auth.json", auth);
            let error = openai_status(dir.path()).unwrap();
            assert_eq!(error.message, expected);
            assert!(error.unmatched && error.unavailable);
        }
        let dir = models("openai", json!({"baseUrl": "https://proxy.example/v1"}));
        let error = openai_status(dir.path()).unwrap();
        assert_eq!(error.message, pi::CUSTOM_AUTH);
    }
}
