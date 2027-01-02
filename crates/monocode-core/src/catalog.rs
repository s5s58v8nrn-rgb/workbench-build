//! The same live model catalogs the React model picker queries. No inference.
mod claude;
use crate::{
    process,
    provider::{self, Kind},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{mpsc, Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

const CATALOG_BYTES: usize = 2 * 1024 * 1024;
const FAILURE_TTL: Duration = Duration::from_secs(30);
const CODEX_IDLE_TTL: Duration = Duration::from_secs(45);

/// Installed providers and their project-specific catalogs on a remote host.
/// The host owns discovery, credentials, catalog caching, and model defaults.
pub struct RemoteCatalog {
    pub providers: Vec<Kind>,
    pub models: std::collections::HashMap<Kind, Vec<Model>>,
    pub errors: std::collections::HashMap<Kind, String>,
}

pub fn remote_catalog(cwd: &str) -> Result<RemoteCatalog, String> {
    let remote = crate::remote::parse_remote_path(cwd).ok_or("Invalid remote project")?;
    let connections = crate::remote::default_connections()?;
    let machine = connections.machine_for_environment(&remote.environment_id)?;
    let descriptor = connections.request(&machine.id, "environment.describe", json!({"supportedProviders":Kind::ALL.into_iter().map(|kind|kind.id()).collect::<Vec<_>>()}))?;
    let providers: Vec<Kind> = descriptor["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().and_then(Kind::parse))
        .collect();
    let projects = connections.request(&machine.id, "projects.list", json!({}))?;
    let projects = projects
        .as_array()
        .ok_or("Invalid remote projects response")?;
    let mut project = projects.iter().find(|project| {
        project["cwd"].as_str().is_some_and(|path| {
            crate::files::path_key(path) == crate::files::path_key(&remote.host_path)
        })
    });
    if project.is_none() {
        for candidate in projects {
            let listed = connections.request(
                &machine.id,
                "git.worktrees",
                json!({"projectId":candidate["id"]}),
            );
            if listed
                .ok()
                .as_ref()
                .and_then(|value| value["worktrees"].as_array())
                .is_some_and(|trees| {
                    trees.iter().any(|tree| {
                        tree["missing"] != true
                            && tree["path"].as_str().is_some_and(|path| {
                                crate::files::path_key(path)
                                    == crate::files::path_key(&remote.host_path)
                            })
                    })
                })
            {
                project = Some(candidate);
                break;
            }
        }
    }
    let project = project.ok_or("Remote project is unavailable")?;
    let response = connections.request(
        &machine.id,
        "models.list",
        json!({"projectId":project["id"]}),
    )?;
    remote_catalog_response(&response, providers)
}

pub fn remote_models(cwd: &str, provider: &str) -> Result<Vec<Model>, String> {
    let kind = Kind::parse(provider).ok_or("Unknown remote provider")?;
    let mut catalog = remote_catalog(cwd)?;
    if !catalog.providers.contains(&kind) {
        return Err(format!(
            "{} CLI is not installed on this machine",
            kind.label()
        ));
    }
    if let Some(error) = catalog.errors.remove(&kind) {
        return Err(error);
    }
    catalog
        .models
        .remove(&kind)
        .filter(|models| !models.is_empty())
        .ok_or_else(|| format!("{} returned an empty model catalog", kind.label()))
}

fn remote_catalog_response(value: &Value, providers: Vec<Kind>) -> Result<RemoteCatalog, String> {
    if !value["models"].is_object() || !value["errors"].is_object() {
        return Err("Invalid remote model catalog".into());
    }
    let mut models = std::collections::HashMap::new();
    let mut errors = std::collections::HashMap::new();
    for kind in &providers {
        if let Some(error) = value["errors"][kind.id()].as_str() {
            errors.insert(*kind, error.into());
        }
        if let Some(rows) = value["models"][kind.id()].as_array() {
            let mut seen = std::collections::HashSet::new();
            let entries = rows
                .iter()
                .filter_map(|row| {
                    let id = row["id"].as_str()?;
                    if row["hidden"] == true || !seen.insert(id) {
                        return None;
                    }
                    let mut model = model(id, row["name"].as_str().unwrap_or(id));
                    model.default = row["isDefault"] == true || rows.first() == Some(row);
                    for setting in row["settings"].as_array().into_iter().flatten() {
                        let Some(id) = setting["id"].as_str() else {
                            continue;
                        };
                        let choices: Vec<(String, String)> = setting["options"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|choice| {
                                let value = choice["value"].as_str()?;
                                Some((
                                    value.into(),
                                    choice["label"].as_str().unwrap_or(value).into(),
                                ))
                            })
                            .collect();
                        let current = setting["value"].as_str().unwrap_or("");
                        match id {
                            "effort" | "reasoningEffort" => {
                                model.efforts =
                                    choices.iter().map(|(value, _)| value.clone()).collect();
                                model.default_effort =
                                    (!current.is_empty()).then(|| current.into());
                            }
                            "serviceTier" => {
                                model.tiers = choices
                                    .into_iter()
                                    .filter(|(value, _)| value != "default")
                                    .collect()
                            }
                            "fast" => model.fast = true,
                            "thinking" if setting["kind"] == "toggle" => model.thinking = true,
                            _ if !choices.is_empty() => model.controls.push(ModelControl {
                                id: id.into(),
                                name: setting["label"].as_str().unwrap_or(id).into(),
                                current: current.into(),
                                choices,
                            }),
                            _ => {}
                        }
                    }
                    Some(model)
                })
                .collect();
            models.insert(*kind, entries);
        }
    }
    Ok(RemoteCatalog {
        providers,
        models,
        errors,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    /// Concrete id behind a moving provider alias, retained for comparisons.
    #[serde(default)]
    pub alias_target: Option<String>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub default: bool,
    pub tiers: Vec<(String, String)>,
    #[serde(default)]
    pub controls: Vec<ModelControl>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelControl {
    pub id: String,
    pub name: String,
    pub current: String,
    pub choices: Vec<(String, String)>,
}
struct InFlight<T> {
    result: Mutex<Option<T>>,
    ready: Condvar,
}
impl<T: Clone> InFlight<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
        })
    }
    fn finish(&self, value: T) {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(value);
            self.ready.notify_all();
        }
    }
    fn wait(&self) -> T {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = self.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.as_ref().unwrap().clone()
    }
}

#[derive(Default)]
struct CatalogCache {
    entries: Vec<(Kind, crate::accounts::Profile, Vec<Model>, Instant)>,
    failures: HashMap<(Kind, crate::accounts::Profile), (String, Instant)>,
    in_flight:
        HashMap<(Kind, crate::accounts::Profile), (u64, Arc<InFlight<Result<Vec<Model>, String>>>)>,
    generation: HashMap<(Kind, crate::accounts::Profile), u64>,
}
fn cache() -> &'static Mutex<CatalogCache> {
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}
/// Each Claude probe is a cold CLI start that may refresh the account's OAuth
/// token, so its catalog is kept until a CLI update or sign-in invalidates it.
fn fresh_for(kind: Kind) -> Duration {
    if kind == Kind::Claude {
        Duration::from_secs(6 * 60 * 60)
    } else {
        Duration::from_secs(300)
    }
}
/// A CLI update changes every account's catalog for that provider.
pub fn invalidate_all(kind: Kind) {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    // Bump fetches still in flight too, so none stores a pre-update catalog.
    let accounts: Vec<_> = cache
        .entries
        .iter()
        .map(|(k, profile, ..)| (*k, profile))
        .chain(cache.failures.keys().map(|(k, profile)| (*k, profile)))
        .chain(cache.in_flight.keys().map(|(k, profile)| (*k, profile)))
        .chain(cache.generation.keys().map(|(k, profile)| (*k, profile)))
        .filter(|(k, _)| *k == kind)
        .map(|(_, profile)| profile.clone())
        .collect();
    for account in accounts {
        *cache.generation.entry((kind, account)).or_default() += 1;
    }
    cache.entries.retain(|(k, ..)| *k != kind);
    cache.failures.retain(|(k, _), _| *k != kind);
    cache.in_flight.retain(|(k, _), _| *k != kind);
    drop(cache);
    if kind == Kind::Codex {
        codex_pool().evict_all();
    }
}
pub fn invalidate(kind: Kind, account: &crate::accounts::Profile) {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    let key = (kind, account.clone());
    *cache.generation.entry(key.clone()).or_default() += 1;
    cache
        .entries
        .retain(|(k, p, _, _)| *k != kind || p != account);
    cache.failures.remove(&key);
    cache.in_flight.remove(&key);
    drop(cache);
    if kind == Kind::Codex {
        codex_pool().evict_account(account);
    }
}
/// A model's catalog name from any account's cached catalog, without querying.
pub fn cached_name(kind: Kind, id: &str) -> Option<String> {
    let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entries
        .iter()
        .filter(|(k, ..)| *k == kind)
        .find_map(|(_, _, rows, _)| rows.iter().find(|m| m.id == id).map(|m| m.name.clone()))
}
/// Account-scoped catalog for immediate display while a refresh runs.
pub fn cached_models_for(kind: Kind, account: &crate::accounts::Profile) -> Option<Vec<Model>> {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .iter()
        .find(|(k, profile, _, _)| *k == kind && profile == account)
        .map(|(_, _, models, _)| models.clone())
}
pub fn models(kind: Kind) -> Result<Vec<Model>, String> {
    models_for(kind, &crate::accounts::Profile::default())
}
pub fn models_for(kind: Kind, account: &crate::accounts::Profile) -> Result<Vec<Model>, String> {
    models_for_with(cache(), kind, account, || probe_models(kind, account))
}

fn models_for_with(
    cache: &Mutex<CatalogCache>,
    kind: Kind,
    account: &crate::accounts::Profile,
    probe: impl FnOnce() -> Result<Vec<Model>, String>,
) -> Result<Vec<Model>, String> {
    let key = (kind, account.clone());
    let (generation, flight) = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, rows, _)) = guard.entries.iter().find(|(k, profile, _, at)| {
            *k == kind && profile == account && at.elapsed() < fresh_for(kind)
        }) {
            return Ok(rows.clone());
        }
        if let Some((error, at)) = guard.failures.get(&key) {
            if at.elapsed() < FAILURE_TTL {
                return Err(error.clone());
            }
            guard.failures.remove(&key);
        }
        let generation = guard.generation.get(&key).copied().unwrap_or(0);
        if let Some((flight_gen, existing)) = guard.in_flight.get(&key) {
            if *flight_gen == generation {
                let waiter = Arc::clone(existing);
                drop(guard);
                return waiter.wait();
            }
        }
        let flight = InFlight::new();
        guard
            .in_flight
            .insert(key.clone(), (generation, Arc::clone(&flight)));
        (generation, flight)
    };

    struct ModelsFlightGuard<'a> {
        cache: &'a Mutex<CatalogCache>,
        key: (Kind, crate::accounts::Profile),
        flight: Arc<InFlight<Result<Vec<Model>, String>>>,
        active: bool,
    }
    impl Drop for ModelsFlightGuard<'_> {
        fn drop(&mut self) {
            if !self.active {
                return;
            }
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .in_flight
                .get(&self.key)
                .is_some_and(|(_, f)| Arc::ptr_eq(f, &self.flight))
            {
                guard.in_flight.remove(&self.key);
            }
            drop(guard);
            self.flight
                .finish(Err("Model discovery failed unexpectedly".into()));
        }
    }

    let mut flight_guard = ModelsFlightGuard {
        cache,
        key: key.clone(),
        flight: Arc::clone(&flight),
        active: true,
    };

    let outcome = probe();

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard
        .in_flight
        .get(&key)
        .is_some_and(|(_, f)| Arc::ptr_eq(f, &flight))
    {
        guard.in_flight.remove(&key);
    }
    if guard.generation.get(&key).copied().unwrap_or(0) == generation {
        match &outcome {
            Ok(models) => {
                guard.failures.remove(&key);
                guard
                    .entries
                    .retain(|(k, profile, _, _)| *k != kind || profile != account);
                guard
                    .entries
                    .push((kind, account.clone(), models.clone(), Instant::now()));
            }
            Err(error) => {
                guard.failures.insert(key, (error.clone(), Instant::now()));
            }
        }
    }
    drop(guard);
    flight.finish(outcome.clone());
    flight_guard.active = false;
    outcome
}

fn probe_models(kind: Kind, account: &crate::accounts::Profile) -> Result<Vec<Model>, String> {
    let value = if kind == Kind::Fx {
        cli_json(kind, &["models", "--json"])?
    } else if kind.is_acp() || kind.is_pi() {
        provider::catalog_for(kind, account.clone())?
    } else {
        query_provider(kind, "model/list", json!({"limit":100}), account)?
    };
    let rows = if kind == Kind::Codex {
        &value["result"]["data"]
    } else {
        &value["response"]["response"]["models"]
    };
    let mut models: Vec<_> = if kind == Kind::Fx {
        fx_models(&value)
    } else if kind == Kind::Devin {
        provider::devin::catalog_models(&value)
    } else if kind.is_acp() {
        acp_models(&value)
    } else if kind.is_pi() {
        pi_models(kind, &value)
    } else if kind == Kind::Claude {
        claude::models(rows)
    } else {
        rows.as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                if row["hidden"] == true {
                    return None;
                }
                let id = if kind == Kind::Codex {
                    row["model"].as_str().or(row["id"].as_str())
                } else {
                    row["value"].as_str().or(row["id"].as_str())
                }?;
                let efforts: Vec<String> = if kind == Kind::Codex {
                    row["supportedReasoningEfforts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e["reasoningEffort"].as_str().map(str::to_owned))
                        .collect()
                } else {
                    row["supportedEffortLevels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e.as_str().map(str::to_owned))
                        .collect()
                };
                let tiers = row["serviceTiers"]
                    .as_array()
                    .filter(|v| !v.is_empty())
                    .or_else(|| row["additionalSpeedTiers"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        let id = t.as_str().or_else(|| t["id"].as_str())?;
                        if id == "default" {
                            return None;
                        }
                        Some((
                            id.to_owned(),
                            t["name"]
                                .as_str()
                                .unwrap_or(if id == "fast" { "Fast" } else { id })
                                .to_owned(),
                        ))
                    })
                    .collect();
                let thinking = row["supportsAdaptiveThinking"] == true;
                Some(Model {
                    id: id.into(),
                    name: row["displayName"].as_str().unwrap_or(id).into(),
                    alias_target: None,
                    default_effort: row["defaultReasoningEffort"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| efforts.iter().find(|e| *e == "high").cloned()),
                    efforts,
                    fast: row["supportsFastMode"] == true,
                    thinking,
                    default: row["isDefault"] == true,
                    tiers,
                    controls: Vec::new(),
                })
            })
            .collect()
    };
    if kind == Kind::Fx {
        if let Ok(status) = cli_json(kind, &["status", "--json"]) {
            if let Some(id) = status["model"].as_str() {
                if !models.iter().any(|m| m.id == id) {
                    models.insert(0, model(id, id));
                }
            }
        }
    }
    if models.is_empty() {
        return Err(format!("{} returned an empty model catalog", kind.label()));
    }
    Ok(models)
}

fn model(id: &str, name: &str) -> Model {
    Model {
        id: id.into(),
        name: name.into(),
        alias_target: None,
        efforts: Vec::new(),
        default_effort: None,
        fast: false,
        thinking: false,
        default: false,
        tiers: Vec::new(),
        controls: Vec::new(),
    }
}
fn leaves<'a>(values: &'a Value, out: &mut Vec<&'a Value>) {
    for value in values.as_array().into_iter().flatten() {
        if value["options"].is_array() {
            leaves(&value["options"], out);
        } else {
            out.push(value);
        }
    }
}
fn acp_models(value: &Value) -> Vec<Model> {
    let configs: Vec<_> = value["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let option = configs.iter().find(|o| o["id"] == "model").or_else(|| {
        configs
            .iter()
            .find(|o| o["category"] == "model" && o["id"] != "provider")
    });
    let mut rows = Vec::new();
    if let Some(option) = option {
        leaves(&option["options"], &mut rows);
    }
    if rows.is_empty() {
        leaves(&value["models"]["availableModels"], &mut rows);
    }
    if rows.is_empty() {
        leaves(&value["models"], &mut rows);
    }
    if rows.is_empty() {
        leaves(&value["availableModels"], &mut rows);
    }
    let effort = configs.iter().find(|o| {
        o["id"] != "thinking"
            && o["type"] != "boolean"
            && (o["category"] == "thought_level"
                || matches!(
                    o["id"].as_str(),
                    Some(
                        "thought_level"
                            | "effort"
                            | "reasoning"
                            | "reasoning_effort"
                            | "thinking_level"
                    )
                ))
    });
    let mut choices = Vec::new();
    if let Some(effort) = effort {
        leaves(&effort["options"], &mut choices);
    }
    let efforts: Vec<String> = choices
        .iter()
        .filter_map(|o| o.as_str().or_else(|| o["value"].as_str()))
        .map(str::to_owned)
        .collect();
    let current = option
        .and_then(|o| o["currentValue"].as_str())
        .or_else(|| value["models"]["currentModelId"].as_str());
    let mut seen = std::collections::HashSet::new();
    rows.into_iter()
        .filter_map(|row| {
            let id = row
                .as_str()
                .or_else(|| row["value"].as_str())
                .or_else(|| row["modelId"].as_str())
                .or_else(|| row["id"].as_str())?;
            if !seen.insert(id.to_owned()) || row["hidden"] == true {
                return None;
            }
            let mut model = model(
                id,
                row["name"]
                    .as_str()
                    .or_else(|| row["label"].as_str())
                    .unwrap_or(id),
            );
            let row_config: Vec<_> = row["configOptions"]
                .as_array()
                .into_iter()
                .flatten()
                .collect();
            let row_effort = row_config.iter().find(|o| {
                o["id"] != "thinking"
                    && o["type"] != "boolean"
                    && (o["category"] == "thought_level"
                        || matches!(
                            o["id"].as_str(),
                            Some("reasoning" | "effort" | "reasoning_effort")
                        ))
            });
            let mut row_choices = Vec::new();
            if let Some(option) = row_effort {
                leaves(&option["options"], &mut row_choices);
            }
            model.efforts = if row_choices.is_empty() {
                efforts.clone()
            } else {
                row_choices
                    .iter()
                    .filter_map(|o| o.as_str().or_else(|| o["value"].as_str()))
                    .map(str::to_owned)
                    .collect()
            };
            model.default_effort = effort
                .and_then(|o| o["currentValue"].as_str())
                .map(str::to_owned);
            model.default_effort = row_effort
                .and_then(|o| o["currentValue"].as_str())
                .map(str::to_owned)
                .or(model.default_effort);
            model.fast = configs
                .iter()
                .chain(row_config.iter())
                .any(|o| o["id"] == "fast" || o["category"] == "fast");
            let options = if row_config.is_empty() {
                &configs
            } else {
                &row_config
            };
            model.controls = options
                .iter()
                .filter_map(|option| {
                    let id = option["id"].as_str()?;
                    if matches!(
                        id,
                        "model"
                            | "provider"
                            | "mode"
                            | "fast"
                            | "effort"
                            | "reasoning"
                            | "reasoning_effort"
                            | "thought_level"
                            | "thinking_level"
                    ) || matches!(option["category"].as_str(), Some("model" | "mode"))
                        || (option["category"] == "thought_level" && id != "thinking")
                    {
                        return None;
                    }
                    let mut choices = Vec::new();
                    leaves(&option["options"], &mut choices);
                    let choices: Vec<_> = if option["type"] == "boolean" {
                        vec![("false".into(), "Off".into()), ("true".into(), "On".into())]
                    } else {
                        choices
                            .into_iter()
                            .filter_map(|choice| {
                                let value = choice.as_str().or_else(|| choice["value"].as_str())?;
                                Some((
                                    value.into(),
                                    choice["name"]
                                        .as_str()
                                        .or_else(|| choice["label"].as_str())
                                        .unwrap_or(value)
                                        .into(),
                                ))
                            })
                            .collect()
                    };
                    if choices.is_empty() {
                        return None;
                    }
                    Some(ModelControl {
                        id: id.into(),
                        name: option["name"]
                            .as_str()
                            .or_else(|| option["label"].as_str())
                            .unwrap_or(id)
                            .into(),
                        current: option["currentValue"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| option["currentValue"].to_string()),
                        choices,
                    })
                })
                .collect();
            model.default = current == Some(id);
            Some(model)
        })
        .collect()
}
fn fx_models(value: &Value) -> Vec<Model> {
    value
        .as_array()
        .or_else(|| value["models"].as_array())
        .or_else(|| value["ids"].as_array())
        .or_else(|| value["data"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row
                .as_str()
                .or_else(|| row["id"].as_str())
                .or_else(|| row["model"].as_str())?;
            Some(model(
                id,
                row["name"]
                    .as_str()
                    .or_else(|| row["displayName"].as_str())
                    .unwrap_or(id),
            ))
        })
        .collect()
}
/// Read-only CLI catalog probes bound output and clean up their processes,
/// with an absolute deadline even for noisy children.
fn cli_json(kind: Kind, args: &[&str]) -> Result<Value, String> {
    let binary =
        provider::resolve(kind).ok_or_else(|| format!("{} CLI not installed", kind.label()))?;
    let mut command = Command::new(binary);
    crate::scm::shell::apply_gui_env(&mut command);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    process::isolate_background(&mut command);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let _registration = process::register(child.id());
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout
            .take((CATALOG_BYTES + 1) as u64)
            .read_to_end(&mut bytes);
        let _ = tx.send(result.map(|_| bytes));
    });
    let result = (|| {
        let bytes = rx
            .recv_timeout(Duration::from_secs(20))
            .map_err(|_| "Model discovery timed out".to_string())?
            .map_err(|e| e.to_string())?;
        if bytes.len() > CATALOG_BYTES {
            return Err("Model catalog exceeded 2 MiB".into());
        }
        let text = String::from_utf8_lossy(&bytes);
        let start = text
            .find(['{', '['])
            .ok_or("Provider returned no JSON model catalog")?;
        serde_json::from_str(&text[start..]).map_err(|e| format!("Invalid model catalog: {e}"))
    })();
    process::terminate(&mut child);
    drop(rx);
    let _ = reader.join();
    result
}
fn pi_models(kind: Kind, value: &Value) -> Vec<Model> {
    let mut seen = std::collections::HashSet::new();
    let mut models: Vec<_> = value
        .get("models")
        .unwrap_or(value)
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            let provider = row["provider"].as_str()?;
            let id = format!("{provider}/{id}");
            if !seen.insert(id.clone()) {
                return None;
            }
            let mut model = model(&id, row["name"].as_str().unwrap_or(&id));
            if row["reasoning"] == true {
                model.efforts = ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                    .map(str::to_owned)
                    .to_vec();
                model.default_effort = Some("medium".into());
            }
            model.fast = kind == Kind::Omp;
            Some(model)
        })
        .collect();
    models.sort_by(|a, b| a.name.cmp(&b.name));
    models
}

fn send(out: &mut impl Write, v: Value) -> Result<(), String> {
    writeln!(out, "{v}")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BinaryStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn binary_stamp(path: &PathBuf) -> Option<BinaryStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(BinaryStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(BinaryStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

struct CodexAppServer {
    child: Option<std::process::Child>,
    stdin: Option<std::process::ChildStdin>,
    rx: Option<mpsc::Receiver<Vec<u8>>>,
    next_id: u64,
    last_used: Instant,
    generation: (u64, u64),
    binary_stamp: Option<BinaryStamp>,
}
impl Drop for CodexAppServer {
    fn drop(&mut self) {
        drop(self.stdin.take());
        drop(self.rx.take());
        if let Some(child) = self.child.take() {
            process::retire(child);
        }
    }
}
impl CodexAppServer {
    fn is_alive(&mut self) -> bool {
        self.last_used.elapsed() < CODEX_IDLE_TTL
            && self
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok())
                .flatten()
                .is_none()
    }
}

#[derive(Default)]
struct CodexPoolState {
    global_generation: u64,
    account_generations: HashMap<crate::accounts::Profile, u64>,
    idle: HashMap<(crate::accounts::Profile, PathBuf), CodexAppServer>,
    reaper_running: bool,
}
impl CodexPoolState {
    fn generation(&self, account: &crate::accounts::Profile) -> (u64, u64) {
        (
            self.global_generation,
            self.account_generations.get(account).copied().unwrap_or(0),
        )
    }
}
struct CodexPool {
    state: Mutex<CodexPoolState>,
    wake: Condvar,
}
impl CodexPool {
    fn new() -> Self {
        Self {
            state: Mutex::new(CodexPoolState::default()),
            wake: Condvar::new(),
        }
    }
    fn generation(&self, account: &crate::accounts::Profile) -> (u64, u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation(account)
    }
    fn take(
        &self,
        account: &crate::accounts::Profile,
        binary: &PathBuf,
        current_stamp: Option<BinaryStamp>,
    ) -> ((u64, u64), Option<CodexAppServer>) {
        let key = (account.clone(), binary.clone());
        let (generation, server) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let generation = state.generation(account);
            let server = state.idle.remove(&key);
            (generation, server)
        };
        let Some(mut server) = server else {
            return (generation, None);
        };
        if server.generation == generation
            && current_stamp.is_some()
            && server.binary_stamp == current_stamp
            && server.is_alive()
        {
            (generation, Some(server))
        } else {
            drop(server);
            (generation, None)
        }
    }
    fn park(
        &self,
        account: crate::accounts::Profile,
        binary: PathBuf,
        generation: (u64, u64),
        mut server: CodexAppServer,
    ) {
        let current_stamp = binary_stamp(&binary);
        if current_stamp.is_none() || server.binary_stamp != current_stamp {
            drop(server);
            return;
        }
        if let Some(child) = server.child.as_ref() {
            process::mark_idle(child.id(), true);
        }
        server.last_used = Instant::now();
        let dropped = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation(&account) != generation {
                Some(server)
            } else {
                server.generation = generation;
                let prev = state.idle.insert((account, binary), server);
                if !state.reaper_running {
                    state.reaper_running = true;
                    let _ = thread::Builder::new()
                        .name("codex-catalog-reaper".into())
                        .spawn(reap_idle_codex_servers);
                }
                self.wake.notify_all();
                prev
            }
        };
        drop(dropped);
    }
    fn evict_account(&self, account: &crate::accounts::Profile) {
        let removed: Vec<_> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let entry = state
                .account_generations
                .entry(account.clone())
                .or_default();
            *entry = entry.wrapping_add(1);
            let keys: Vec<_> = state
                .idle
                .keys()
                .filter(|(profile, _)| profile == account)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| state.idle.remove(&key))
                .collect()
        };
        drop(removed);
    }
    fn evict_all(&self) {
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.global_generation = state.global_generation.wrapping_add(1);
            std::mem::take(&mut state.idle)
        };
        drop(removed);
    }
}
fn codex_pool() -> &'static CodexPool {
    static POOL: OnceLock<CodexPool> = OnceLock::new();
    POOL.get_or_init(CodexPool::new)
}
fn reap_idle_codex_servers() {
    let pool = codex_pool();
    loop {
        let mut expired = Vec::new();
        {
            let mut state = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let mut next_deadline: Option<Instant> = None;
            let keys: Vec<_> = state.idle.keys().cloned().collect();
            for key in keys {
                let Some(server) = state.idle.get(&key) else {
                    continue;
                };
                let deadline = server.last_used + CODEX_IDLE_TTL;
                if deadline <= now {
                    if let Some(removed) = state.idle.remove(&key) {
                        expired.push(removed);
                    }
                } else {
                    next_deadline = Some(match next_deadline {
                        Some(current) => current.min(deadline),
                        None => deadline,
                    });
                }
            }
            if state.idle.is_empty() {
                state.reaper_running = false;
                drop(state);
                drop(expired);
                return;
            }
            if expired.is_empty() {
                if let Some(deadline) = next_deadline {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        let _ = pool.wake.wait_timeout(state, wait);
                    }
                }
            }
        }
        drop(expired);
    }
}

type CodexRequestKey = ((u64, u64), crate::accounts::Profile, String, String);
type CodexRequestFlights = Mutex<HashMap<CodexRequestKey, Arc<InFlight<Result<Value, String>>>>>;
fn codex_request_flights() -> &'static CodexRequestFlights {
    static FLIGHTS: OnceLock<CodexRequestFlights> = OnceLock::new();
    FLIGHTS.get_or_init(Default::default)
}

fn single_flight_result<K, T>(
    flights: &Mutex<HashMap<K, Arc<InFlight<Result<T, String>>>>>,
    key: K,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String>
where
    K: Eq + std::hash::Hash + Clone,
    T: Clone,
{
    let flight = {
        let mut guard = flights.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&key) {
            let waiter = Arc::clone(existing);
            drop(guard);
            return waiter.wait();
        }
        let created = InFlight::new();
        guard.insert(key.clone(), Arc::clone(&created));
        created
    };
    struct FlightGuard<'a, K: Eq + std::hash::Hash, T: Clone> {
        flights: &'a Mutex<HashMap<K, Arc<InFlight<Result<T, String>>>>>,
        key: K,
        flight: Arc<InFlight<Result<T, String>>>,
        active: bool,
    }
    impl<K: Eq + std::hash::Hash, T: Clone> Drop for FlightGuard<'_, K, T> {
        fn drop(&mut self) {
            if !self.active {
                return;
            }
            let mut guard = self.flights.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.flight))
            {
                guard.remove(&self.key);
            }
            drop(guard);
            self.flight
                .finish(Err("Request failed unexpectedly".into()));
        }
    }
    let mut guard = FlightGuard {
        flights,
        key: key.clone(),
        flight: Arc::clone(&flight),
        active: true,
    };
    let outcome = run();
    {
        let mut map = flights.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &flight))
        {
            map.remove(&key);
        }
    }
    flight.finish(outcome.clone());
    guard.active = false;
    outcome
}

fn is_readonly_codex_method(method: &str) -> bool {
    matches!(
        method,
        "model/list" | "account/read" | "account/rateLimits/read"
    )
}

fn codex_request_with(
    pool: &CodexPool,
    flights: &CodexRequestFlights,
    account: &crate::accounts::Profile,
    method: &str,
    params: Value,
    run: impl FnOnce(Value) -> Result<Value, String>,
) -> Result<Value, String> {
    if is_readonly_codex_method(method) {
        let generation = pool.generation(account);
        let key = (
            generation,
            account.clone(),
            method.to_owned(),
            params.to_string(),
        );
        return single_flight_result(flights, key, || run(params));
    }
    run(params)
}

/// Read-only account probes use the same bounded, supervised app-server transport.
pub fn codex_request(
    account: &crate::accounts::Profile,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    codex_request_with(
        codex_pool(),
        codex_request_flights(),
        account,
        method,
        params,
        |params| {
            query_provider(Kind::Codex, method, params, account)
                .map(|value| value["result"].clone())
        },
    )
}

fn spawn_codex_server(
    binary: &PathBuf,
    account: &crate::accounts::Profile,
    generation: (u64, u64),
    stamp: Option<BinaryStamp>,
) -> Result<CodexAppServer, String> {
    let mut command = Command::new(binary);
    crate::scm::shell::apply_gui_env(&mut command);
    account.apply(Kind::Codex, &mut command)?;
    command
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    process::isolate_background(&mut command);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let registration = process::register(child.id());
    let account_process = crate::accounts::track(child.id(), Kind::Codex, account);
    let stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::sync_channel(8);
    let _reader = thread::spawn(move || {
        let _registration = registration;
        let _account_process = account_process;
        loop {
            let mut line = Vec::new();
            match stdout
                .by_ref()
                .take((CATALOG_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > CATALOG_BYTES => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut server = CodexAppServer {
        child: Some(child),
        stdin: Some(stdin),
        rx: Some(rx),
        next_id: 2,
        last_used: Instant::now(),
        generation,
        binary_stamp: stamp,
    };
    send(
        server.stdin.as_mut().unwrap(),
        json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"monocode_native_catalog","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}}),
    )?;
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let line = server
            .rx
            .as_ref()
            .unwrap()
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| "Codex initialization timed out or exited".to_string())?;
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if v.get("method").is_some() && v.get("id").is_some() {
            handle_codex_server_request(server.stdin.as_mut().unwrap(), &v)?;
            continue;
        }
        if v["id"].as_u64() == Some(1) {
            if v.get("error").is_some_and(|error| !error.is_null()) {
                return Err(v["error"]["message"]
                    .as_str()
                    .unwrap_or("Codex initialization failed")
                    .to_owned());
            }
            send(
                server.stdin.as_mut().unwrap(),
                json!({"method":"initialized"}),
            )?;
            server.last_used = Instant::now();
            return Ok(server);
        }
    }
}

fn handle_codex_server_request(stdin: &mut impl Write, v: &Value) -> Result<(), String> {
    if v["method"] == "currentTime/read" {
        send(
            stdin,
            json!({"id":v["id"],"result":{"currentTimeAt":crate::time::now_ms()/1000}}),
        )
    } else {
        send(
            stdin,
            json!({"id":v["id"],"error":{"code":-32601,"message":"Unsupported method"}}),
        )
    }
}

fn codex_server_call(
    server: &mut CodexAppServer,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    let request_id = server.next_id;
    server.next_id = server.next_id.saturating_add(1);
    let stdin = server.stdin.as_mut().ok_or("Codex stdin closed")?;
    send(
        stdin,
        json!({"id":request_id,"method":method,"params":params}),
    )?;
    let deadline =
        Instant::now() + Duration::from_secs(if method == "model/list" { 15 } else { 20 });
    let mut request_deadline = Instant::now() + Duration::from_secs(12);
    let operation = if method == "model/list" {
        "model discovery"
    } else {
        "usage request"
    };
    let mut catalog_rows = Vec::new();
    let mut cursors = std::collections::HashSet::new();
    loop {
        let receive_deadline = if method == "model/list" {
            deadline.min(request_deadline)
        } else {
            deadline
        };
        let line = server
            .rx
            .as_ref()
            .ok_or("Codex stdout closed")?
            .recv_timeout(receive_deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| format!("{} {operation} timed out or exited", Kind::Codex.label()))?;
        let Ok(mut v) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if v.get("method").is_some() && v.get("id").is_some() {
            handle_codex_server_request(server.stdin.as_mut().unwrap(), &v)?;
            continue;
        }
        if v["id"].as_u64() == Some(request_id) {
            if v.get("error").is_some_and(|error| !error.is_null()) {
                return Err(v["error"].to_string());
            }
            if method == "model/list" {
                catalog_rows.extend(
                    v["result"]["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
                if let Some(cursor) = v["result"]["nextCursor"].as_str().filter(|s| !s.is_empty()) {
                    if !cursors.insert(cursor.to_owned()) {
                        return Err("Codex model catalog repeated a page cursor".into());
                    }
                    let mut next = params.clone();
                    next["cursor"] = cursor.into();
                    send(
                        server.stdin.as_mut().unwrap(),
                        json!({"id":request_id,"method":method,"params":next}),
                    )?;
                    request_deadline = Instant::now() + Duration::from_secs(12);
                    continue;
                }
                v["result"]["data"] = catalog_rows.into();
            }
            return Ok(v);
        }
    }
}

fn query_codex(
    method: &str,
    params: Value,
    account: &crate::accounts::Profile,
) -> Result<Value, String> {
    let binary = provider::resolve(Kind::Codex)
        .ok_or_else(|| format!("{} CLI not installed", Kind::Codex.label()))?;
    let stamp = binary_stamp(&binary);
    let (generation, pooled) = codex_pool().take(account, &binary, stamp);
    if let Some(mut server) = pooled {
        match codex_server_call(&mut server, method, &params) {
            Ok(value) => {
                codex_pool().park(account.clone(), binary, generation, server);
                return Ok(value);
            }
            Err(err) => {
                drop(server);
                if !is_readonly_codex_method(method) {
                    return Err(err);
                }
            }
        }
    }
    let generation = codex_pool().generation(account);
    let stamp = binary_stamp(&binary);
    let mut server = spawn_codex_server(&binary, account, generation, stamp)?;
    let result = codex_server_call(&mut server, method, &params);
    if result.is_ok() {
        codex_pool().park(account.clone(), binary, generation, server);
    }
    result
}

fn query_provider(
    kind: Kind,
    method: &str,
    params: Value,
    account: &crate::accounts::Profile,
) -> Result<Value, String> {
    if kind == Kind::Codex {
        return query_codex(method, params, account);
    }
    let binary =
        provider::resolve(kind).ok_or_else(|| format!("{} CLI not installed", kind.label()))?;
    let mut command = Command::new(binary);
    crate::scm::shell::apply_gui_env(&mut command);
    account.apply(kind, &mut command)?;
    command.args([
        "--print",
        "--verbose",
        "--no-session-persistence",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--strict-mcp-config",
        "--mcp-config",
        "{\"mcpServers\":{}}",
        "--settings",
        "{\"disableAllHooks\":true}",
    ]);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    process::isolate_background(&mut command);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let _registration = process::register(child.id());
    let _account_process = crate::accounts::track(child.id(), kind, account);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::sync_channel(8);
    let reader = thread::spawn(move || loop {
        let mut line = Vec::new();
        match stdout
            .by_ref()
            .take((CATALOG_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => break,
            Ok(_) if line.len() > CATALOG_BYTES => break,
            Ok(_) => {
                if tx.send(line).is_err() {
                    break;
                }
            }
        }
    });
    let result = (|| {
        send(
            &mut stdin,
            json!({"type":"control_request","request_id":"init-models","request":{"subtype":"initialize"}}),
        )?;
        let deadline = Instant::now()
            + Duration::from_secs(match (kind, method) {
                (Kind::Claude, "model/list") => 35,
                (_, "model/list") => 15,
                _ => 20,
            });
        let operation = if method == "model/list" {
            "model discovery"
        } else {
            "usage request"
        };
        let mut claude_asked = false;
        loop {
            let line = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| format!("{} {operation} timed out or exited", kind.label()))?;
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let initialized = v["response"]["request_id"] == "init-models"
                && v["response"]["subtype"] == "success"
                || v["type"] == "system"
                    && matches!(v["subtype"].as_str(), Some("init" | "initialized"));
            if initialized && !claude_asked {
                claude_asked = true;
                send(
                    &mut stdin,
                    json!({"type":"control_request","request_id":"list-models","request":{"subtype":"list_models"}}),
                )?;
            }
            if v["response"]["request_id"] == "list-models" {
                if v["response"]["subtype"] != "success" {
                    return Err(v["response"]["error"]
                        .as_str()
                        .unwrap_or("Claude model discovery failed")
                        .into());
                }
                return Ok(v);
            }
        }
    })();
    // A cold Claude probe is often the first process to refresh an expired
    // OAuth token. Let it exit on stdin EOF instead of killing it mid-save;
    // the reader ends with the process, so it is detached rather than joined.
    drop(stdin);
    drop(rx);
    process::retire(child);
    drop(reader);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_catalogs_are_account_scoped_and_invalidated_together() {
        let account = crate::accounts::Profile {
            id: "catalog-cache-test".into(),
            root: None,
        };
        let other = crate::accounts::Profile {
            id: "catalog-cache-other".into(),
            root: None,
        };
        cache().lock().unwrap().entries.push((
            Kind::Claude,
            account.clone(),
            vec![model("opus", "Opus test")],
            Instant::now() - Duration::from_secs(301),
        ));
        assert_eq!(
            cached_models_for(Kind::Claude, &account).unwrap()[0].id,
            "opus"
        );
        assert!(cached_models_for(Kind::Claude, &other).is_none());
        assert!(cached_models_for(Kind::Codex, &account).is_none());
        invalidate(Kind::Claude, &account);
        assert!(cached_models_for(Kind::Claude, &account).is_none());
    }

    #[test]
    fn remote_catalog_keeps_host_ids_defaults_settings_and_provider_errors() {
        let catalog = remote_catalog_response(&json!({"models":{
            "codex":[{"id":"codex:gpt-test","nativeId":"gpt-test","harness":"codex","name":"Host model","settings":[
                {"id":"reasoningEffort","kind":"select","value":"high","options":[{"value":"low","label":"Low"},{"value":"high","label":"High"}]},
                {"id":"serviceTier","kind":"select","value":"default","options":[{"value":"default","label":"Standard"},{"value":"fast","label":"Fast"}]},
                {"id":"context","label":"Context window","kind":"select","value":"1m","options":[{"value":"1m","label":"1M"}]}]},
                {"id":"codex:gpt-test","name":"Duplicate"}],
            "claude":[{"id":"claude:opus","name":"Opus","settings":[{"id":"fast","kind":"toggle"},{"id":"thinking","kind":"toggle"}]}]
        },"errors":{"devin":"Sign in on the host"}}), vec![Kind::Codex,Kind::Claude,Kind::Devin]).unwrap();
        assert_eq!(catalog.models[&Kind::Codex].len(), 1);
        let model = &catalog.models[&Kind::Codex][0];
        assert_eq!(model.id, "codex:gpt-test");
        assert!(model.default);
        assert_eq!(model.efforts, ["low", "high"]);
        assert_eq!(model.default_effort.as_deref(), Some("high"));
        assert_eq!(model.tiers, [("fast".into(), "Fast".into())]);
        assert_eq!(model.controls[0].id, "context");
        assert_eq!(model.controls[0].current, "1m");
        assert!(catalog.models[&Kind::Claude][0].fast);
        assert!(catalog.models[&Kind::Claude][0].thinking);
        assert_eq!(catalog.errors[&Kind::Devin], "Sign in on the host");
        assert!(!catalog.models.contains_key(&Kind::Cursor));
    }
    #[test]
    fn acp_catalogs_accept_grouped_options_and_legacy_models() {
        let rows = acp_models(&json!({"configOptions":[
            {"id":"model","category":"model","currentValue":"a","options":[{"group":"Anthropic","options":[{"value":"a","name":"A"},{"value":"b","name":"B"}]}]},
            {"id":"thought_level","currentValue":"high","options":[{"value":"low"},{"value":"high"}]}
        ]}));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "A");
        assert!(rows[0].default);
        assert_eq!(rows[0].efforts, vec!["low", "high"]);
        let rows = acp_models(
            &json!({"models":{"currentModelId":"x","availableModels":[{"modelId":"x","name":"X"},{"modelId":"x","name":"Duplicate"}]}}),
        );
        assert_eq!(rows.len(), 1);
        assert!(rows[0].default);
    }
    #[test]
    fn pi_catalog_keeps_the_upstream_provider_in_model_ids() {
        let rows = pi_models(
            Kind::Omp,
            &json!({"models":[{"provider":"openai","id":"same","name":"A","reasoning":true},{"provider":"anthropic","id":"same","name":"B"}]}),
        );
        assert_eq!(rows[0].id, "openai/same");
        assert_eq!(rows[1].id, "anthropic/same");
        assert!(rows[0].efforts.contains(&"xhigh".into()));
        assert!(rows[1].efforts.is_empty());
        assert!(rows.iter().all(|m| m.fast));
    }
    #[test]
    fn parameterized_cursor_catalog_keeps_thinking_and_context_controls() {
        let rows = acp_models(
            &json!({"models":[{"value":"opus","name":"Opus","configOptions":[
                {"id":"thinking","category":"thought_level","name":"Thinking","currentValue":"false","options":[{"value":"false","name":"Off"},{"value":"true","name":"On"}]},
                {"id":"context","name":"Context window","currentValue":"300k","options":[{"value":"300k","name":"300K"},{"value":"1m","name":"1M"}]}
            ]}]}),
        );
        assert!(rows[0].efforts.is_empty());
        assert_eq!(rows[0].controls.len(), 2);
        assert_eq!(rows[0].controls[0].current, "false");
        assert_eq!(rows[0].controls[1].choices[1], ("1m".into(), "1M".into()));
    }

    #[test]
    fn concurrent_models_for_coalesces_into_single_probe() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        };
        let test_cache = Mutex::new(CatalogCache::default());
        let account = crate::accounts::Profile {
            id: "single-flight-test".into(),
            root: None,
        };
        let calls = AtomicUsize::new(0);
        let barrier = Barrier::new(10);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..10 {
                handles.push(scope.spawn(|| {
                    barrier.wait();
                    models_for_with(&test_cache, Kind::Codex, &account, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(25));
                        Ok(vec![model("gpt-5", "GPT-5")])
                    })
                }));
            }
            for handle in handles {
                let rows = handle.join().unwrap().unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].id, "gpt-5");
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_models_for_is_negatively_cached_and_cleared_on_invalidate() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let test_cache = Mutex::new(CatalogCache::default());
        let account = crate::accounts::Profile {
            id: "negative-cache-test".into(),
            root: None,
        };
        let calls = AtomicUsize::new(0);
        let first = models_for_with(&test_cache, Kind::Codex, &account, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err("probe failed".into())
        });
        assert_eq!(first.unwrap_err(), "probe failed");
        let second = models_for_with(&test_cache, Kind::Codex, &account, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![model("gpt-5", "GPT-5")])
        });
        assert_eq!(second.unwrap_err(), "probe failed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Clearing failures (as invalidate does) allows a fresh probe immediately.
        {
            let mut guard = test_cache.lock().unwrap();
            guard.failures.remove(&(Kind::Codex, account.clone()));
            *guard
                .generation
                .entry((Kind::Codex, account.clone()))
                .or_default() += 1;
        }
        let third = models_for_with(&test_cache, Kind::Codex, &account, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![model("gpt-5", "GPT-5")])
        })
        .unwrap();
        assert_eq!(third[0].id, "gpt-5");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    fn dummy_server(generation: (u64, u64), stamp: Option<BinaryStamp>) -> CodexAppServer {
        CodexAppServer {
            child: None,
            stdin: None,
            rx: None,
            next_id: 2,
            last_used: Instant::now(),
            generation,
            binary_stamp: stamp,
        }
    }

    #[test]
    fn codex_pool_rejects_parking_stale_generation_and_in_place_updated_binary() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("codex");
        std::fs::write(&binary, b"v1").unwrap();
        let stamp_v1 = binary_stamp(&binary);
        let account = crate::accounts::Profile::default();
        let pool = CodexPool::new();

        // In-flight server borrowed at generation (0, 0) cannot be parked after evict_all.
        let gen_before = pool.generation(&account);
        pool.evict_all();
        pool.park(
            account.clone(),
            binary.clone(),
            gen_before,
            dummy_server(gen_before, stamp_v1),
        );
        let (gen_after, taken) = pool.take(&account, &binary, stamp_v1);
        assert_ne!(gen_after, gen_before);
        assert!(
            taken.is_none(),
            "stale pre-invalidation server must not re-enter the pool"
        );

        // Same-generation server parks normally, then an in-place binary replacement
        // at the exact same path prevents reuse even without an explicit evict_all.
        pool.park(
            account.clone(),
            binary.clone(),
            gen_after,
            dummy_server(gen_after, stamp_v1),
        );
        let replacement = dir.path().join("codex.new");
        std::fs::write(&replacement, b"v2-longer-binary").unwrap();
        std::fs::rename(&replacement, &binary).unwrap();
        let stamp_v2 = binary_stamp(&binary);
        assert_ne!(stamp_v1, stamp_v2);
        let (_, taken_after_update) = pool.take(&account, &binary, stamp_v2);
        assert!(
            taken_after_update.is_none(),
            "in-place binary update at the same path must not reuse old app-server"
        );

        // An in-flight server from v1 also cannot park once v2 is on disk at that path.
        pool.park(
            account.clone(),
            binary.clone(),
            gen_after,
            dummy_server(gen_after, stamp_v1),
        );
        let (_, taken_after_park) = pool.take(&account, &binary, stamp_v2);
        assert!(taken_after_park.is_none());

        // Account-scoped invalidation also rejects returning old servers for that account.
        let gen_acct = pool.generation(&account);
        pool.evict_account(&account);
        pool.park(
            account.clone(),
            binary.clone(),
            gen_acct,
            dummy_server(gen_acct, stamp_v2),
        );
        let (_, taken_after_acct_evict) = pool.take(&account, &binary, stamp_v2);
        assert!(taken_after_acct_evict.is_none());
    }

    #[test]
    fn codex_request_coalescing_isolates_generations_across_invalidation() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        };
        let pool = CodexPool::new();
        let flights = CodexRequestFlights::default();
        let account = crate::accounts::Profile::default();
        let params = json!({"limit": 100});
        let started = Barrier::new(2);
        let release_old = Barrier::new(2);
        let calls = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            let old_handle = scope.spawn(|| {
                codex_request_with(
                    &pool,
                    &flights,
                    &account,
                    "model/list",
                    params.clone(),
                    |received| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        started.wait();
                        release_old.wait();
                        assert_eq!(received, params);
                        Ok(json!({"version": "old"}))
                    },
                )
            });

            // Wait until the pre-invalidation RPC is actively in flight, then invalidate.
            started.wait();
            pool.evict_all();

            // A post-invalidation caller must NOT coalesce onto the old-generation flight.
            let fresh = codex_request_with(
                &pool,
                &flights,
                &account,
                "model/list",
                params.clone(),
                |received| {
                    assert_eq!(received, params);
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"version": "new"}))
                },
            )
            .unwrap();
            assert_eq!(fresh["version"], "new");

            release_old.wait();
            let old = old_handle.join().unwrap().unwrap();
            assert_eq!(old["version"], "old");
        });

        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
