use super::*;
use base64::Engine;
use serde_json::json;
use std::fs;

fn sign_in(root: &Path, name: &str, user: &str) -> Grant {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let payload = json!({"exp": 9999999999_i64, "sub": user,
        "https://api.openai.com/auth": {"chatgpt_account_id": name, "chatgpt_plan_type": name}});
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
    let auth = json!({"openai-codex":{"type":"oauth", "access":format!("test.{encoded}.fixture"),
        "expires":9999999999999_u64, "refresh":"fixture", "accountId":name}});
    fs::write(dir.join("auth.json"), auth.to_string()).unwrap();
    Grant {
        name: name.into(),
        tag: identity(&dir, "openai-codex").unwrap().tag,
    }
}

fn spaces(root: &Path) -> Policy {
    Policy {
        primary: sign_in(root, "plus", "same"),
        alternate: Some(sign_in(root, "team", "same")),
        auto: true,
    }
}

fn usage(full: bool) -> Snapshot {
    let now = crate::usage::now_ms();
    Snapshot {
        updated_at: now,
        windows: [300, 10080]
            .into_iter()
            .map(|minutes| crate::usage::Window {
                minutes,
                used_percent: if full && minutes == 10080 {
                    100.0
                } else {
                    12.0
                },
                resets_at: Some(now + 300_000),
                group: None,
            })
            .collect(),
        ..Default::default()
    }
}

fn choose(root: &Path, policy: Policy, full: &str) -> Route {
    select(root, root, "openai-codex", policy, true, |dir| {
        Ok(usage(dir.ends_with(full)))
    })
    .unwrap()
}

#[test]
fn plus_and_team_switch_only_when_the_primary_is_exhausted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut policy = spaces(root);
    assert_eq!(choose(root, policy.clone(), "plus").grant.name, "team");
    assert_eq!(choose(root, policy.clone(), "team").grant.name, "plus");
    std::mem::swap(&mut policy.primary, policy.alternate.as_mut().unwrap());
    assert_eq!(choose(root, policy, "team").grant.name, "plus");
}

#[test]
fn pin_disabled_switch_foreign_user_and_exhausted_pair_never_fall_back() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for (auto, enabled, user, expected) in [
        (false, true, "same", 1),
        (true, false, "same", 1),
        (true, true, "other", 1),
        (true, true, "same", 2),
    ] {
        let mut p = spaces(root);
        p.auto = auto;
        p.alternate = Some(sign_in(root, "team", user));
        let mut calls = 0;
        assert!(select(root, root, "openai-codex", p, enabled, |_| {
            calls += 1;
            Ok(usage(true))
        })
        .is_err());
        assert_eq!(calls, expected);
    }
}

#[test]
fn unknown_stale_expired_or_wrong_identity_blocks_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let p = spaces(root);
    let mut stale = usage(false);
    stale.updated_at -= 61_000;
    let mut expired = usage(false);
    expired.windows[0].resets_at = Some(0);
    for snapshot in [Snapshot::default(), stale, expired] {
        assert!(select(root, root, "openai-codex", p.clone(), true, |_| Ok(
            snapshot.clone()
        ))
        .is_err());
    }
    sign_in(root, "plus", "changed");
    assert!(select(root, root, "openai-codex", p, true, |_| panic!(
        "wrong identity"
    ))
    .is_err());
}

pub(crate) fn manual(root: &Path) -> Route {
    let dir = root.join("personal");
    fs::create_dir_all(&dir).unwrap();
    let login = json!({"openai":{"type":"oauth", "access":"synthetic", "refresh":"fixture",
        "scopes":["chatgpt.tokens.use.direct"], "clientId":"test-client", "expires":9999999999999_u64}});
    fs::write(dir.join("auth.json"), login.to_string()).unwrap();
    let tag = identity(&dir, "openai").unwrap().tag;
    let project = root.canonicalize().unwrap();
    let routes = json!({(project.to_str().unwrap()):{"openai":{"primary":{"name":"personal","tag":tag}, "auto":true}}});
    fs::write(root.join("routes.json"), routes.to_string()).unwrap();
    let p = policy(root, root, "openai").unwrap().unwrap();
    select(root, root, "openai", p, true, |_| {
        panic!("never use Codex usage for OpenAI")
    })
    .unwrap()
}

#[test]
fn sharing_is_manual_and_api_keys_or_unapproved_projects_cannot_replace_the_grant() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let route = manual(root);
    route.verify().unwrap();
    assert!(route.notice.contains("manual only"));
    assert!(policy(root, &root.join("personal"), "openai")
        .unwrap()
        .is_none());
    assert!(policy(root, root, "openai-codex").is_err());
    assert!(policy(root, root, "").is_err());
    fs::write(
        root.join("personal/auth.json"),
        r#"{"openai":{"type":"api_key"}}"#,
    )
    .unwrap();
    assert!(route.verify().is_err());
    let route = manual(root);
    fs::write(root.join("routes.json"), "{}").unwrap();
    assert!(route.verify().is_err());
}

#[cfg(unix)]
#[test]
fn concurrent_mock_pi_requests_use_selected_agent_not_global_keys() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let p = spaces(root);
    let mut children = Vec::new();
    for exhausted in ["plus", "team"] {
        let route = choose(root, p.clone(), exhausted);
        let mut command = std::process::Command::new("/bin/sh");
        command
            .env_clear()
            .env("OPENAI_API_KEY", "not-allowed")
            .env("CODEX_HOME", "unrelated")
            .arg("-c")
            .arg(
                r#"set -eu
                test -z "${OPENAI_API_KEY+x}${CODEX_HOME+x}"
                test "$1" = --agent-dir && test "$2" = "$PI_CODING_AGENT_DIR" || exit 1
                test "$3" = --session-dir && test "$5" = --no-extensions || exit 2
                IFS= read -r prompt
                test "$prompt" = synthetic
                grep -q "\"accountId\":\"${2##*/}\"" "$2/auth.json"
                printf %s "${2##*/}""#,
            )
            .arg("pi-fixture")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        route.apply(&mut command, root);
        children.push(command.spawn().unwrap());
    }
    for (mut child, expected) in children.into_iter().zip(["team", "plus"]) {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"synthetic\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, expected.as_bytes());
    }
}
