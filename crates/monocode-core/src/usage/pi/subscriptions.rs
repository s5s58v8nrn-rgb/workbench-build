//! Opt-in Pi logins. Grants live outside the checkout. A directory name
//! alone never authorizes sending a project to a newly signed-in workspace.
use super::*;
use crate::usage::Snapshot;
use std::sync::atomic::{AtomicBool, Ordering};

const CODEX: PiUsageProvider = PiUsageProvider::OpenaiCodex;
const INVALID: &str = "Check ~/.pi/monocode/routes.json and the Pi OAuth sign-in. No prompt sent.";
const UNKNOWN: &str = "Pi subscription usage is unknown or stale. No prompt sent.";
pub const LAST: &str = "monocode.pi.subscription";
pub const AUTO: &str = "MONOCODE_PI_AUTO_SWITCH";

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Grant {
    name: String,
    #[serde(default)]
    tag: String,
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Policy {
    primary: Grant,
    alternate: Option<Grant>,
    #[serde(default)]
    auto: bool,
}

fn root() -> Option<PathBuf> {
    crate::accounts::home().map(|p| p.join(".pi/monocode"))
}

fn policy(root: &Path, cwd: &Path, provider: &str) -> Result<Option<Policy>, String> {
    let file = root.join("routes.json");
    if root.is_symlink() || file.is_symlink() {
        return Err(INVALID.into());
    }
    let Some(routes) = read_json(&file).map_err(|_| INVALID)? else {
        return Ok(None);
    };
    let project = cwd.canonicalize().map_err(|_| INVALID)?;
    let Some(entry) = routes
        .as_object()
        .ok_or(INVALID)?
        .get(project.to_str().ok_or(INVALID)?)
    else {
        return Ok(None);
    };
    if !matches!(provider, "openai" | "openai-codex") {
        return Err(
            "Select an explicit Pi provider/model for this project. No prompt sent.".into(),
        );
    }
    let route = entry.as_object().ok_or(INVALID)?.get(provider).ok_or(
        "This project has Pi subscription bindings but none for this provider. No prompt sent.",
    )?;
    serde_json::from_value(route.clone())
        .map(Some)
        .map_err(|_| INVALID.into())
}

struct Identity {
    subject: Option<String>,
    plan: String,
    tag: String,
}

fn identity(dir: &Path, provider: &str) -> Result<Identity, String> {
    if dir.is_symlink()
        || dir.join("auth.json").is_symlink()
        || dir.join("models.json").try_exists().map_err(|_| INVALID)?
    {
        return Err(INVALID.into());
    }
    let (subject, plan, key) = match provider {
        "openai-codex" => {
            let login = credential(dir, CODEX).map_err(|e| e.into_error().message)?;
            if !login.has_refresh {
                return Err(INVALID.into());
            }
            let id = login.account_id.ok_or(INVALID)?;
            let (subject, plan) =
                crate::accounts::pi_codex_subject(&login.access, &id).ok_or(INVALID)?;
            (Some(subject), plan, id)
        }
        "openai" => {
            // Pin Pi's issued client ID, not a claimed Codex identity.
            // This cannot prove membership or authorize an automatic switch.
            let auth = read_json(&dir.join("auth.json"))
                .map_err(|_| INVALID)?
                .ok_or(INVALID)?;
            let entry = &auth["openai"];
            if entry["type"] != "oauth"
                || !entry["expires"].as_u64().is_some_and(|t| t > now_ms())
                || !entry["access"].as_str().is_some_and(valid_header)
                || !entry["refresh"].as_str().is_some_and(valid_header)
                || !entry["scopes"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "chatgpt.tokens.use.direct"))
            {
                return Err(INVALID.into());
            }
            let id = entry["clientId"]
                .as_str()
                .filter(|id| valid_header(id) && *id != "dynamic_agent_client")
                .ok_or(INVALID)?;
            (None, "ChatGPT plan · usage unknown".into(), id.to_owned())
        }
        _ => return Err(INVALID.into()),
    };
    let bytes = serde_json::to_vec(&(provider, &subject, key)).map_err(|_| INVALID)?;
    let tag = format!("{:x}", Sha256::digest(bytes));
    Ok(Identity { subject, plan, tag })
}

impl Grant {
    fn check(&self, root: &Path, provider: &str) -> Result<Identity, String> {
        crate::accounts::validate_id(&self.name)?;
        let login = identity(&root.join(&self.name), provider)?;
        if self.tag != login.tag {
            return Err(format!("Pi · {} · {} · confirm this project's binding in ~/.pi/monocode/routes.json with tag {}. No prompt sent.", self.name, login.plan, login.tag));
        }
        Ok(login)
    }
}

#[derive(PartialEq, Debug)]
enum Capacity {
    Available,
    Full,
    Unknown,
}

fn capacity(snapshot: &Snapshot, now: i64) -> Capacity {
    if !(0..=60_000).contains(&now.saturating_sub(snapshot.updated_at)) {
        return Capacity::Unknown;
    }
    let mut session = false;
    let mut week = false;
    for w in &snapshot.windows {
        if w.resets_at.is_none_or(|at| at <= now) || !(0.0..=100.0).contains(&w.used_percent) {
            return Capacity::Unknown;
        }
        if w.used_percent >= 100.0 {
            return Capacity::Full;
        }
        session |= w.minutes == 300;
        week |= w.minutes == 10080;
    }
    if session && week {
        Capacity::Available
    } else {
        Capacity::Unknown
    }
}

pub(crate) struct Route {
    root: PathBuf,
    provider: String,
    grant: Grant,
    project: PathBuf,
    approved: Policy,
    pub(crate) notice: String,
}

impl Route {
    pub(crate) fn tag(&self) -> &str {
        &self.grant.tag
    }
    pub(crate) fn verify(&self) -> Result<(), String> {
        if policy(&self.root, &self.project, &self.provider)?.as_ref() != Some(&self.approved) {
            return Err("Pi project authorization changed. No prompt sent.".into());
        }
        self.grant.check(&self.root, &self.provider).map(|_| ())
    }
    pub(crate) fn apply(&self, command: &mut std::process::Command, sessions: &Path) {
        let dir = self.root.join(&self.grant.name);
        command
            .arg("--agent-dir")
            .arg(&dir)
            .arg("--session-dir")
            .arg(sessions)
            .arg("--no-extensions")
            .env("PI_CODING_AGENT_DIR", dir);
        for key in [
            AUTO,
            "CODEX_HOME",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "OPENAI_BASE_URL",
            "OPENAI_API_BASE",
            "OPENAI_ORG_ID",
            "OPENAI_PROJECT_ID",
            "OPENAI_ACCESS_TOKEN",
            "OPENAI_CODEX_API_KEY",
            "PI_CODING_AGENT_SESSION_DIR",
        ] {
            command.env_remove(key);
        }
    }
}

fn report(dir: &Path) -> Result<Snapshot, String> {
    super::super::pi_snapshot(read_usage(dir, CODEX, |login| {
        request_usage(CODEX, login, CODEX.endpoint())
    }))
    .map_err(|e| e.message)
}

fn select(
    root: &Path,
    project: &Path,
    provider: &str,
    policy: Policy,
    auto: bool,
    mut fetch: impl FnMut(&Path) -> Result<Snapshot, String>,
) -> Result<Route, String> {
    let approved = policy.clone();
    let first = policy.primary.check(root, provider)?;
    let mut grant = policy.primary;
    let mut plan = first.plan;
    let mut detail = String::new();
    if provider == "openai-codex" {
        let mut snapshot = fetch(&root.join(&grant.name))?;
        grant.check(root, provider)?;
        match capacity(&snapshot, crate::usage::now_ms()) {
            Capacity::Unknown => return Err(UNKNOWN.into()),
            Capacity::Available => {}
            Capacity::Full => {
                if !auto || !policy.auto {
                    return Err(format!(
                        "Pi · {} · {plan} exhausted. Automatic switching is off or pinned.",
                        grant.name
                    ));
                }
                let next = policy
                    .alternate
                    .ok_or("Pi subscription exhausted. No approved alternate.")?;
                let other = next.check(root, provider)?;
                if first.subject.is_none()
                    || first.subject != other.subject
                    || grant.tag == next.tag
                {
                    return Err(
                        "Pi cannot verify two distinct spaces of the same user. No prompt sent."
                            .into(),
                    );
                }
                snapshot = fetch(&root.join(&next.name))?;
                next.check(root, provider)?;
                match capacity(&snapshot, crate::usage::now_ms()) {
                    Capacity::Full => {
                        return Err(
                            "Both approved Pi subscriptions are exhausted. No prompt sent.".into(),
                        )
                    }
                    Capacity::Unknown => return Err(UNKNOWN.into()),
                    Capacity::Available => {}
                }
                detail = format!(" · switched from {} (exhausted)", grant.name);
                grant = next;
                plan = other.plan;
            }
        }
        for w in snapshot.windows {
            detail.push_str(&format!(
                " · {} {:.1}% left",
                w.label(),
                100.0 - w.used_percent
            ));
        }
    } else {
        detail.push_str(" · manual only · manage usage in ChatGPT settings");
    }
    let notice = format!("Pi · {provider} · {} · {plan}{detail}", grant.name);
    Ok(Route {
        root: root.to_owned(),
        provider: provider.into(),
        grant,
        notice,
        project: project.to_owned(),
        approved,
    })
}

pub(crate) fn prepare(
    cwd: &Path,
    provider: &str,
    auto: bool,
    cancel: &AtomicBool,
) -> Result<Option<Route>, String> {
    let Some(root) = root() else { return Ok(None) };
    let Some(policy) = policy(&root, cwd, provider)? else {
        return Ok(None);
    };
    let provider = provider.to_owned();
    let project = cwd.to_owned();
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(select(&root, &project, &provider, policy, auto, report));
    });
    while !cancel.load(Ordering::Relaxed) {
        match recv.recv_timeout(std::time::Duration::from_millis(40)) {
            Ok(route) => return route.map(Some),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err(UNKNOWN.into()),
        }
    }
    Err("Stopped".into())
}

pub(crate) fn session_dir(cwd: &Path) -> Result<PathBuf, String> {
    let agent = config_dir().map_err(|e| e.into_error().message)?;
    let cwd = cwd.canonicalize().map_err(|_| INVALID)?;
    let path = cwd.to_str().ok_or(INVALID)?;
    let encoded = path
        .strip_prefix(['/', '\\'])
        .unwrap_or(path)
        .replace(['/', '\\', ':'], "-");
    Ok(agent.join("sessions").join(format!("--{encoded}--")))
}

pub fn fetch_bound(
    cwd: &Path,
    provider: &str,
    tag: &str,
) -> Result<Snapshot, super::super::FetchError> {
    let root = root().ok_or_else(|| super::super::FetchError::unmatched(INVALID))?;
    let binding = policy(&root, cwd, provider).map_err(super::super::FetchError::unmatched)?;
    // Prior to a first turn, only a project with no binding may use the
    // ordinary Pi meter. A removed binding must never show global usage.
    if binding.is_none() && tag.is_empty() {
        return super::super::fetch_pi(Some(&format!("{provider}/")));
    }
    let fetch = || -> Result<Snapshot, String> {
        let policy = binding.ok_or(INVALID)?;
        let grant = std::iter::once(policy.primary)
            .chain(policy.alternate)
            .find(|g| tag.is_empty() || g.tag == tag)
            .ok_or(INVALID)?;
        let login = grant.check(&root, provider)?;
        if provider != "openai-codex" {
            return Err(format!(
                "Pi · {} · {}. Manage usage in ChatGPT settings.",
                grant.name, login.plan
            ));
        }
        let mut snapshot = report(&root.join(&grant.name))?;
        grant.check(&root, provider)?;
        snapshot.identity = Some(crate::accounts::Identity {
            name: Some(grant.name),
            plan: Some(login.plan),
            ..Default::default()
        });
        Ok(snapshot)
    };
    fetch().map_err(super::super::FetchError::unmatched)
}

#[cfg(test)]
pub(crate) mod tests;
