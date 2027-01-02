use super::Profile;
use crate::provider::Kind;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodexSpaceKind {
    Personal,
    Business,
    Enterprise,
    Edu,
    #[default]
    Unconfirmed,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexSpace {
    pub kind: CodexSpaceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    #[serde(default)]
    pub source_conflict: bool,
    /// In-memory ChatGPT account / space ID used strictly for equality checks.
    /// Never serialized, never logged, never displayed.
    #[serde(skip)]
    pub space_id: Option<String>,
    /// In-memory ChatGPT user ID used strictly for same-user verification.
    /// Never serialized, never logged, never displayed.
    #[serde(skip)]
    pub user_id: Option<String>,
}

impl std::fmt::Debug for CodexSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexSpace")
            .field("kind", &self.kind)
            .field("plan_raw", &self.plan_raw)
            .field("plan_label", &self.plan_label)
            .field("workspace_name", &self.workspace_name)
            .field("source_conflict", &self.source_conflict)
            .field("space_id", &self.space_id.as_ref().map(|_| "[redacted]"))
            .field("user_id", &self.user_id.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

impl CodexSpace {
    pub fn is_confirmed(&self) -> bool {
        self.kind != CodexSpaceKind::Unconfirmed && !self.source_conflict
    }

    pub fn verified_space_id(&self) -> Option<&str> {
        self.is_confirmed()
            .then_some(self.space_id.as_deref())
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Map a Codex `PlanType` wire value (from `openai/codex`) to space kind and plan label.
    /// Unknown values are preserved verbatim and marked unconfirmed.
    pub fn classify_plan(raw: Option<&str>) -> (CodexSpaceKind, Option<String>) {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return (CodexSpaceKind::Unconfirmed, None);
        };
        match trimmed.to_ascii_lowercase().as_str() {
            "free" => (CodexSpaceKind::Personal, Some("Free".into())),
            "go" => (CodexSpaceKind::Personal, Some("Go".into())),
            "plus" => (CodexSpaceKind::Personal, Some("Plus".into())),
            "pro" => (CodexSpaceKind::Personal, Some("Pro".into())),
            "prolite" | "pro_lite" | "pro-lite" => {
                (CodexSpaceKind::Personal, Some("Pro Lite".into()))
            }
            "promax" | "pro_max" | "pro-max" => (CodexSpaceKind::Personal, Some("Pro Max".into())),
            "team"
            | "business"
            | "self_serve_business_prolite"
            | "self_serve_business_usage_based" => {
                (CodexSpaceKind::Business, Some("Business".into()))
            }
            "enterprise"
            | "hc"
            | "ent26"
            | "hc_consumption"
            | "law"
            | "finserv"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_usage_based" => {
                (CodexSpaceKind::Enterprise, Some("Enterprise".into()))
            }
            "edu" | "education" => (CodexSpaceKind::Edu, Some("Edu".into())),
            "edu_plus" => (CodexSpaceKind::Edu, Some("Edu Plus".into())),
            "edu_pro" => (CodexSpaceKind::Edu, Some("Edu Pro".into())),
            "unknown" => (CodexSpaceKind::Unconfirmed, None),
            _ => (CodexSpaceKind::Unconfirmed, Some(trimmed.to_owned())),
        }
    }

    /// Infer what space kind a user-chosen remark name obviously refers to, if unambiguous.
    pub fn alias_implies_space(alias: &str) -> Option<CodexSpaceKind> {
        let trimmed = alias.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("default account")
            || trimmed.eq_ignore_ascii_case("default")
            || trimmed == "默认账户"
            || trimmed == "默认"
        {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let ascii_words: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let has_word = |words: &[&str]| ascii_words.iter().any(|w| words.contains(w));

        let implies_personal = has_word(&["personal", "plus", "pro", "prolite", "promax"])
            || trimmed.contains("个人")
            || trimmed.contains("私人");
        let implies_business =
            has_word(&["business", "team"]) || trimmed.contains("团队") || trimmed.contains("商业");
        let implies_enterprise = has_word(&["enterprise"]) || trimmed.contains("企业");
        let implies_edu =
            has_word(&["edu", "education"]) || trimmed.contains("教育") || trimmed.contains("校园");

        let mut matched = None;
        for (hit, kind) in [
            (implies_personal, CodexSpaceKind::Personal),
            (implies_business, CodexSpaceKind::Business),
            (implies_enterprise, CodexSpaceKind::Enterprise),
            (implies_edu, CodexSpaceKind::Edu),
        ] {
            if hit {
                if matched.is_some() {
                    return None;
                }
                matched = Some(kind);
            }
        }
        matched
    }

    pub fn alias_contradicts(&self, alias: &str) -> bool {
        self.is_confirmed()
            && Self::alias_implies_space(alias).is_some_and(|implied| implied != self.kind)
    }
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct Identity {
    pub email: Option<String>,
    pub name: Option<String>,
    pub plan: Option<String>,
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_space: Option<CodexSpace>,
}

impl Identity {
    pub fn same_codex_user(&self, other: &Self) -> bool {
        let a_uid = self
            .codex_space
            .as_ref()
            .and_then(|s| s.user_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let b_uid = other
            .codex_space
            .as_ref()
            .and_then(|s| s.user_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(a), Some(b)) = (a_uid, b_uid) {
            return a == b;
        }
        let a_email = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let b_email = other
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(a), Some(b)) = (a_email, b_email) {
            return a.eq_ignore_ascii_case(b);
        }
        false
    }

    /// Synchronize plan and space info from a fresh Codex usage response (`wham/usage` or
    /// `account/rateLimits/read`), flagging a conflict if the space ID disagrees.
    pub fn apply_codex_usage_update(&mut self, plan_type: Option<&str>, account_id: Option<&str>) {
        let space = self.codex_space.get_or_insert_with(CodexSpace::default);
        let incoming_id = account_id.map(str::trim).filter(|s| !s.is_empty());
        if let (Some(existing), Some(incoming)) = (space.space_id.as_deref(), incoming_id) {
            if existing != incoming {
                space.source_conflict = true;
                space.kind = CodexSpaceKind::Unconfirmed;
                space.space_id = None;
                space.plan_raw = None;
                space.plan_label = None;
                space.workspace_name = None;
                self.plan = None;
                return;
            }
        }
        if space.source_conflict {
            return;
        }
        if space.space_id.is_none() {
            if let Some(incoming) = incoming_id {
                space.space_id = Some(incoming.to_owned());
            }
        }
        if let Some(raw) = plan_type.map(str::trim).filter(|s| !s.is_empty()) {
            let (kind, plan_label) = CodexSpace::classify_plan(Some(raw));
            if kind == CodexSpaceKind::Personal {
                space.workspace_name = None;
            }
            space.kind = kind;
            space.plan_raw = Some(raw.to_ascii_lowercase());
            space.plan_label = plan_label.clone();
            self.plan = plan_label;
        }
    }

    pub fn from_codex_usage_meta(
        plan_type: Option<&str>,
        account_id: Option<&str>,
    ) -> Option<Self> {
        let has_plan = plan_type.map(str::trim).is_some_and(|s| !s.is_empty());
        let has_id = account_id.map(str::trim).is_some_and(|s| !s.is_empty());
        if !has_plan && !has_id {
            return None;
        }
        let mut identity = Self::default();
        identity.apply_codex_usage_update(plan_type, account_id);
        Some(identity)
    }
}

pub(super) fn read(profile: &Profile, kind: Kind) -> Option<Identity> {
    let dir = profile.directory(kind).ok()?;
    match kind {
        Kind::Claude => claude_identity(dir),
        Kind::Codex => codex_identity(profile, dir),
        _ => None,
    }
}
fn home() -> Option<PathBuf> {
    super::home()
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn claude_identity(dir: Option<PathBuf>) -> Option<Identity> {
    let path = match dir {
        Some(dir) => dir.join(".claude.json"),
        None => home()?.join(".claude.json"),
    };
    parse_claude_identity(&read_json(&path)?)
}

/// Parse the `oauthAccount` block Claude Code writes to `.claude.json`.
fn parse_claude_identity(config: &Value) -> Option<Identity> {
    let account = config.get("oauthAccount")?;
    // organizationType is e.g. "claude_max", "claude_pro", "claude_team".
    let plan = text(account, "organizationType")
        .map(|kind| capitalize(kind.strip_prefix("claude_").unwrap_or(&kind)));
    Some(Identity {
        email: text(account, "emailAddress"),
        name: text(account, "displayName").or_else(|| text(account, "fullName")),
        plan,
        organization: text(account, "organizationName"),
        codex_space: None,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct JwtClaims {
    email: Option<String>,
    name: Option<String>,
    plan_raw: Option<String>,
    space_id: Option<String>,
    chatgpt_user_id: Option<String>,
    sub: Option<String>,
    exp: Option<i64>,
}

impl JwtClaims {
    fn is_expired(&self, now_secs: i64) -> bool {
        self.exp.is_some_and(|exp| exp <= now_secs)
    }
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map_or(0, |d| d.as_secs() as i64)
}

/// Match the identity Pi derives from its Codex access grant. Never use
/// display names, email or an uncorroborated accountId for routing.
pub(crate) fn pi_codex_subject(access: &str, account: &str) -> Option<(String, String)> {
    let claims = decode_jwt_claims(access)?;
    if claims.exp? <= now_unix_secs() || claims.space_id.as_deref()? != account {
        return None;
    }
    let plan = match claims.plan_raw.as_deref()? {
        "team" => "Team".to_owned(),
        value @ ("plus" | "pro" | "business" | "enterprise" | "edu" | "pro_lite" | "pro_max") => {
            CodexSpace::classify_plan(Some(value)).1?
        }
        _ => return None,
    };
    Some((claims.sub.filter(|id| !id.trim().is_empty())?, plan))
}

fn decode_jwt_claims(jwt: &str) -> Option<JwtClaims> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let openai = claims.get("https://api.openai.com/auth");
    let exp = claims.get("exp").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
    });
    Some(JwtClaims {
        email: text(&claims, "email").or_else(|| {
            claims
                .get("https://api.openai.com/profile")
                .and_then(|profile| text(profile, "email"))
        }),
        name: text(&claims, "name").or_else(|| {
            claims
                .get("https://api.openai.com/profile")
                .and_then(|profile| text(profile, "name"))
        }),
        plan_raw: openai.and_then(|auth| text(auth, "chatgpt_plan_type")),
        space_id: openai.and_then(|auth| text(auth, "chatgpt_account_id")),
        chatgpt_user_id: openai
            .and_then(|auth| text(auth, "chatgpt_user_id").or_else(|| text(auth, "user_id"))),
        sub: text(&claims, "sub"),
        exp,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CodexTokenClaims {
    email: Option<String>,
    name: Option<String>,
    plan_raw: Option<String>,
    space_id: Option<String>,
    user_id: Option<String>,
    source_conflict: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CodexRpcAccount {
    email: Option<String>,
    plan_raw: Option<String>,
    workspace_name: Option<String>,
    space_id: Option<String>,
    user_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CodexRpcResult {
    SignedOut,
    Unavailable,
    Chatgpt(CodexRpcAccount),
}

fn codex_identity(profile: &Profile, dir: Option<PathBuf>) -> Option<Identity> {
    let auth_dir = match dir {
        Some(dir) => Some(dir),
        None => std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| profile.home(Kind::Codex).ok())
            .or_else(|| home().map(|home| home.join(".codex"))),
    };
    let token = auth_dir
        .as_deref()
        .and_then(|dir| read_json(&dir.join("auth.json")))
        .and_then(|auth| parse_codex_token_claims(&auth));
    let rpc = match crate::catalog::codex_request(
        profile,
        "account/read",
        json!({"refreshToken": false}),
    ) {
        Ok(result) => parse_codex_account_read(&result),
        Err(_) => CodexRpcResult::Unavailable,
    };
    merge_codex_identity(rpc, token)
}

fn parse_codex_account_read(result: &Value) -> CodexRpcResult {
    if !result.is_object() {
        return CodexRpcResult::Unavailable;
    }
    let Some(account) = result.get("account") else {
        return CodexRpcResult::Unavailable;
    };
    if account.is_null() {
        return CodexRpcResult::SignedOut;
    }
    if !account.is_object() {
        return CodexRpcResult::Unavailable;
    }
    if let Some(kind) = text(account, "type") {
        if !kind.eq_ignore_ascii_case("chatgpt") {
            return CodexRpcResult::SignedOut;
        }
    }
    let space_id = result
        .get("workspaceRouting")
        .or_else(|| result.get("workspace_routing"))
        .and_then(|routing| {
            text(routing, "chatgptAccountId")
                .or_else(|| text(routing, "chatgpt_account_id"))
                .or_else(|| text(routing, "accountId"))
                .or_else(|| text(routing, "account_id"))
        })
        .or_else(|| text(account, "chatgptAccountId"))
        .or_else(|| text(account, "chatgpt_account_id"))
        .or_else(|| text(account, "accountId"))
        .or_else(|| text(account, "account_id"));
    let user_id = text(result, "userId")
        .or_else(|| text(result, "user_id"))
        .or_else(|| text(account, "userId"))
        .or_else(|| text(account, "user_id"));
    CodexRpcResult::Chatgpt(CodexRpcAccount {
        email: text(account, "email"),
        plan_raw: text(account, "planType").or_else(|| text(account, "plan_type")),
        workspace_name: text(account, "workspaceName").or_else(|| text(account, "workspace_name")),
        space_id,
        user_id,
    })
}

/// Parse Codex's `auth.json` tokens.
/// Active session workspace routing (`tokens.account_id` and `tokens.access_token` claims)
/// takes precedence over `tokens.id_token`, whose OIDC claims can remain on an earlier or
/// personal space after workspace switching or access-token refresh.
/// Expired `id_token` space/plan claims are never trusted to authorize space identity or switching.
/// Never uses `organizations`, which are OpenAI API platform organizations unrelated to ChatGPT spaces.
fn parse_codex_token_claims(auth: &Value) -> Option<CodexTokenClaims> {
    parse_codex_token_claims_at(auth, now_unix_secs())
}

fn parse_codex_token_claims_at(auth: &Value, now_secs: i64) -> Option<CodexTokenClaims> {
    let tokens = auth.get("tokens")?;
    if !tokens.is_object() {
        return None;
    }
    let explicit_space_id = text(tokens, "account_id").or_else(|| text(tokens, "accountId"));
    let access_raw = text(tokens, "access_token").or_else(|| text(tokens, "accessToken"));
    let access = access_raw.as_deref().and_then(decode_jwt_claims);
    let id = tokens
        .get("id_token")
        .or_else(|| tokens.get("idToken"))
        .and_then(Value::as_str)
        .and_then(decode_jwt_claims);
    if explicit_space_id.is_none() && access.is_none() && id.is_none() {
        return None;
    }
    let access_space_id = access.as_ref().and_then(|c| c.space_id.clone());
    let fresh_id = id.as_ref().filter(|c| !c.is_expired(now_secs));
    let source_conflict = matches!(
        (explicit_space_id.as_deref(), access_space_id.as_deref()),
        (Some(a), Some(b)) if a != b
    );
    let active_space_id = explicit_space_id.or(access_space_id);
    let (space_id, plan_raw) = if source_conflict {
        (None, None)
    } else if let Some(active) = active_space_id {
        let access_plan = access.as_ref().and_then(|c| c.plan_raw.clone());
        let id_plan = fresh_id
            .filter(|c| c.space_id.as_deref() == Some(active.as_str()))
            .and_then(|c| c.plan_raw.clone());
        (Some(active), access_plan.or(id_plan))
    } else if access_raw.is_some() {
        // An active access_token exists without an explicit account_id or access_token space claim:
        // do not let a potentially stale id_token alone claim a verified space ID.
        let access_plan = access.as_ref().and_then(|c| c.plan_raw.clone());
        (None, access_plan)
    } else {
        let id_space_id = fresh_id.and_then(|c| c.space_id.clone());
        let id_plan = fresh_id.and_then(|c| c.plan_raw.clone());
        (id_space_id, id_plan)
    };
    let email = fresh_id
        .and_then(|c| c.email.clone())
        .or_else(|| access.as_ref().and_then(|c| c.email.clone()))
        .or_else(|| id.as_ref().and_then(|c| c.email.clone()));
    let name = fresh_id
        .and_then(|c| c.name.clone())
        .or_else(|| access.as_ref().and_then(|c| c.name.clone()))
        .or_else(|| id.as_ref().and_then(|c| c.name.clone()));
    let user_id = access
        .as_ref()
        .and_then(|c| c.chatgpt_user_id.clone())
        .or_else(|| id.as_ref().and_then(|c| c.chatgpt_user_id.clone()))
        .or_else(|| id.as_ref().and_then(|c| c.sub.clone()))
        .or_else(|| access.as_ref().and_then(|c| c.sub.clone()));
    Some(CodexTokenClaims {
        email,
        name,
        plan_raw,
        space_id,
        user_id,
        source_conflict,
    })
}

fn merge_codex_identity(rpc: CodexRpcResult, token: Option<CodexTokenClaims>) -> Option<Identity> {
    let rpc = match rpc {
        CodexRpcResult::SignedOut => return None,
        CodexRpcResult::Unavailable => None,
        CodexRpcResult::Chatgpt(account) => Some(account),
    };
    if rpc.is_none() && token.is_none() {
        return None;
    }
    let email = rpc
        .as_ref()
        .and_then(|r| r.email.clone())
        .or_else(|| token.as_ref().and_then(|t| t.email.clone()));
    let name = token.as_ref().and_then(|t| t.name.clone());
    let user_id = rpc
        .as_ref()
        .and_then(|r| r.user_id.clone())
        .or_else(|| token.as_ref().and_then(|t| t.user_id.clone()));
    let token_conflict = token.as_ref().is_some_and(|t| t.source_conflict);
    let rpc_space_id = rpc.as_ref().and_then(|r| r.space_id.clone());
    let token_space_id = token.as_ref().and_then(|t| t.space_id.clone());
    let conflict = token_conflict
        || matches!(
            (rpc_space_id.as_deref(), token_space_id.as_deref()),
            (Some(a), Some(b)) if a != b
        );
    if conflict {
        return Some(Identity {
            email,
            name,
            plan: None,
            organization: None,
            codex_space: Some(CodexSpace {
                kind: CodexSpaceKind::Unconfirmed,
                plan_raw: None,
                plan_label: None,
                workspace_name: None,
                source_conflict: true,
                space_id: None,
                user_id,
            }),
        });
    }
    let space_id = rpc_space_id.or(token_space_id);
    let plan_raw = rpc
        .as_ref()
        .and_then(|r| r.plan_raw.clone())
        .or_else(|| token.as_ref().and_then(|t| t.plan_raw.clone()));
    let (kind, plan_label) = CodexSpace::classify_plan(plan_raw.as_deref());
    let workspace_name = if kind == CodexSpaceKind::Personal {
        None
    } else {
        rpc.as_ref().and_then(|r| r.workspace_name.clone())
    };
    Some(Identity {
        email,
        name,
        plan: plan_label.clone(),
        organization: None,
        codex_space: Some(CodexSpace {
            kind,
            plan_raw: plan_raw.map(|s| s.to_ascii_lowercase()),
            plan_label,
            workspace_name,
            source_conflict: false,
            space_id,
            user_id,
        }),
    })
}

/// Parse Codex identity from `auth.json` alone (fallback path when `account/read` is unavailable).
#[cfg(test)]
fn parse_codex_identity(auth: &Value) -> Option<Identity> {
    merge_codex_identity(CodexRpcResult::Unavailable, parse_codex_token_claims(auth))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claude_fixture(
        email: Option<&str>,
        name: Option<&str>,
        plan: Option<&str>,
        organization: Option<&str>,
    ) -> Option<Identity> {
        Some(Identity {
            email: email.map(String::from),
            name: name.map(String::from),
            plan: plan.map(String::from),
            organization: organization.map(String::from),
            codex_space: None,
        })
    }

    fn codex_auth(claims: Value) -> Value {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        json!({ "tokens": { "id_token": format!("header.{payload}.signature") } })
    }

    #[test]
    fn claude_reads_oauth_account() {
        let config = json!({
            "oauthAccount": {
                "emailAddress": "ada@example.com",
                "displayName": "Ada",
                "fullName": "Ada Lovelace",
                "organizationType": "claude_team",
                "organizationName": "Acme"
            }
        });
        assert_eq!(
            parse_claude_identity(&config),
            claude_fixture(
                Some("ada@example.com"),
                Some("Ada"),
                Some("Team"),
                Some("Acme")
            )
        );
    }

    #[test]
    fn claude_falls_back_to_full_name_and_keeps_missing_email_optional() {
        let config = json!({
            "oauthAccount": { "fullName": "Ada Lovelace", "organizationType": "claude_max" }
        });
        assert_eq!(
            parse_claude_identity(&config),
            claude_fixture(None, Some("Ada Lovelace"), Some("Max"), None)
        );
    }

    #[test]
    fn claude_without_oauth_account_is_signed_out() {
        assert_eq!(parse_claude_identity(&json!({ "numStartups": 3 })), None);
    }

    #[test]
    fn codex_ignores_organizations_and_distinguishes_team_and_plus_spaces() {
        let team_token = codex_auth(json!({
            "email": "user@example.test",
            "name": "Example User",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "team",
                "chatgpt_account_id": "space-team-001",
                "chatgpt_user_id": "user-001",
                "organizations": [
                    { "title": "Personal", "is_default": true }
                ]
            }
        }));
        let plus_token = codex_auth(json!({
            "email": "user@example.test",
            "name": "Example User",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus",
                "chatgpt_account_id": "space-plus-002",
                "chatgpt_user_id": "user-001",
                "organizations": [
                    { "title": "Personal", "is_default": true }
                ]
            }
        }));
        let team_id = parse_codex_identity(&team_token).unwrap();
        let plus_id = parse_codex_identity(&plus_token).unwrap();
        assert_eq!(team_id.organization, None);
        assert_eq!(plus_id.organization, None);
        assert_eq!(team_id.plan.as_deref(), Some("Business"));
        assert_eq!(plus_id.plan.as_deref(), Some("Plus"));
        let team_space = team_id.codex_space.as_ref().unwrap();
        let plus_space = plus_id.codex_space.as_ref().unwrap();
        assert_eq!(team_space.kind, CodexSpaceKind::Business);
        assert_eq!(plus_space.kind, CodexSpaceKind::Personal);
        assert_eq!(team_space.verified_space_id(), Some("space-team-001"));
        assert_eq!(plus_space.verified_space_id(), Some("space-plus-002"));
        assert!(team_id.same_codex_user(&plus_id));
        // Debug and serialization never expose raw space or user IDs.
        let debug = format!("{team_space:?}");
        assert!(!debug.contains("space-team-001"));
        assert!(!debug.contains("user-001"));
        let serialized = serde_json::to_string(&team_id).unwrap();
        assert!(!serialized.contains("space-team-001"));
        assert!(!serialized.contains("user-001"));
    }

    #[test]
    fn codex_prefers_account_read_and_handles_missing_fields_from_older_cli() {
        let rpc = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "team",
                "workspaceName": "Acme Studio"
            },
            "workspaceRouting": {
                "chatgptAccountId": "space-team-001"
            },
            "userId": "user-001"
        }));
        let merged = merge_codex_identity(rpc, None).unwrap();
        let space = merged.codex_space.as_ref().unwrap();
        assert_eq!(space.kind, CodexSpaceKind::Business);
        assert_eq!(space.plan_label.as_deref(), Some("Business"));
        assert_eq!(space.workspace_name.as_deref(), Some("Acme Studio"));
        assert_eq!(space.verified_space_id(), Some("space-team-001"));

        // Older CLI omits workspaceRouting and workspaceName: no error, still classifies plan.
        let old_rpc = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "prolite"
            }
        }));
        let old_merged = merge_codex_identity(old_rpc, None).unwrap();
        let old_space = old_merged.codex_space.as_ref().unwrap();
        assert_eq!(old_space.kind, CodexSpaceKind::Personal);
        assert_eq!(old_space.plan_label.as_deref(), Some("Pro Lite"));
        assert_eq!(old_space.verified_space_id(), None);

        // Empty object from legacy CLI / mock falls back to token claims.
        assert_eq!(
            parse_codex_account_read(&json!({})),
            CodexRpcResult::Unavailable
        );
        // Explicit null account means signed out.
        assert_eq!(
            parse_codex_account_read(&json!({ "account": null })),
            CodexRpcResult::SignedOut
        );
        assert_eq!(
            merge_codex_identity(
                CodexRpcResult::SignedOut,
                parse_codex_token_claims(&codex_auth(json!({"email": "user@example.test"})))
            ),
            None
        );
    }

    #[test]
    fn codex_marks_conflicting_space_ids_as_unconfirmed() {
        let rpc = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "team",
                "workspaceName": "Acme Studio"
            },
            "workspaceRouting": {
                "chatgptAccountId": "space-from-rpc"
            }
        }));
        let token = parse_codex_token_claims(&codex_auth(json!({
            "email": "user@example.test",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus",
                "chatgpt_account_id": "space-from-token"
            }
        })));
        let merged = merge_codex_identity(rpc, token).unwrap();
        let space = merged.codex_space.as_ref().unwrap();
        assert!(space.source_conflict);
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert!(!space.is_confirmed());
        assert_eq!(space.verified_space_id(), None);
        assert_eq!(space.workspace_name, None);
        assert_eq!(merged.plan, None);
    }

    #[test]
    fn codex_classifies_all_known_and_unknown_plan_types_and_updates_dynamically() {
        for (raw, expected_kind, expected_label) in [
            ("free", CodexSpaceKind::Personal, Some("Free")),
            ("go", CodexSpaceKind::Personal, Some("Go")),
            ("plus", CodexSpaceKind::Personal, Some("Plus")),
            ("pro", CodexSpaceKind::Personal, Some("Pro")),
            ("prolite", CodexSpaceKind::Personal, Some("Pro Lite")),
            ("promax", CodexSpaceKind::Personal, Some("Pro Max")),
            ("team", CodexSpaceKind::Business, Some("Business")),
            ("business", CodexSpaceKind::Business, Some("Business")),
            (
                "self_serve_business_prolite",
                CodexSpaceKind::Business,
                Some("Business"),
            ),
            (
                "self_serve_business_usage_based",
                CodexSpaceKind::Business,
                Some("Business"),
            ),
            ("enterprise", CodexSpaceKind::Enterprise, Some("Enterprise")),
            ("hc", CodexSpaceKind::Enterprise, Some("Enterprise")),
            ("ent26", CodexSpaceKind::Enterprise, Some("Enterprise")),
            (
                "hc_consumption",
                CodexSpaceKind::Enterprise,
                Some("Enterprise"),
            ),
            ("law", CodexSpaceKind::Enterprise, Some("Enterprise")),
            ("finserv", CodexSpaceKind::Enterprise, Some("Enterprise")),
            (
                "enterprise_cbp_automation",
                CodexSpaceKind::Enterprise,
                Some("Enterprise"),
            ),
            (
                "enterprise_cbp_usage_based",
                CodexSpaceKind::Enterprise,
                Some("Enterprise"),
            ),
            ("edu", CodexSpaceKind::Edu, Some("Edu")),
            ("education", CodexSpaceKind::Edu, Some("Edu")),
            ("edu_plus", CodexSpaceKind::Edu, Some("Edu Plus")),
            ("edu_pro", CodexSpaceKind::Edu, Some("Edu Pro")),
            ("unknown", CodexSpaceKind::Unconfirmed, None),
            (
                "future_tier_x",
                CodexSpaceKind::Unconfirmed,
                Some("future_tier_x"),
            ),
        ] {
            let (kind, label) = CodexSpace::classify_plan(Some(raw));
            assert_eq!(kind, expected_kind, "plan {raw}");
            assert_eq!(label.as_deref(), expected_label, "plan {raw}");
        }
        assert_eq!(
            CodexSpace::classify_plan(None),
            (CodexSpaceKind::Unconfirmed, None)
        );

        // Plan changes from team to plus when usage refreshes: workspace name clears too.
        let mut identity = merge_codex_identity(
            parse_codex_account_read(&json!({
                "account": {
                    "type": "chatgpt",
                    "email": "user@example.test",
                    "planType": "team",
                    "workspaceName": "Acme Studio"
                },
                "workspaceRouting": { "chatgptAccountId": "space-001" }
            })),
            None,
        )
        .unwrap();
        identity.apply_codex_usage_update(Some("plus"), Some("space-001"));
        let space = identity.codex_space.as_ref().unwrap();
        assert_eq!(space.kind, CodexSpaceKind::Personal);
        assert_eq!(space.plan_label.as_deref(), Some("Plus"));
        assert_eq!(space.workspace_name, None);
        assert_eq!(identity.plan.as_deref(), Some("Plus"));

        // Usage refresh with a conflicting accountId turns it unconfirmed.
        identity.apply_codex_usage_update(Some("team"), Some("space-different"));
        let space = identity.codex_space.as_ref().unwrap();
        assert!(space.source_conflict);
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.verified_space_id(), None);
    }

    #[test]
    fn codex_detects_alias_contradictions_without_flagging_ambiguous_or_default_names() {
        let personal = CodexSpace {
            kind: CodexSpaceKind::Personal,
            plan_label: Some("Plus".into()),
            ..Default::default()
        };
        let business = CodexSpace {
            kind: CodexSpaceKind::Business,
            plan_label: Some("Business".into()),
            ..Default::default()
        };
        let unconfirmed = CodexSpace::default();

        assert!(personal.alias_contradicts("Business"));
        assert!(personal.alias_contradicts("团队账号"));
        assert!(!personal.alias_contradicts("Personal"));
        assert!(!personal.alias_contradicts("个人"));
        assert!(!personal.alias_contradicts("Default account"));
        assert!(!personal.alias_contradicts("默认账户"));
        assert!(!personal.alias_contradicts("Personal / Business"));

        assert!(business.alias_contradicts("个人空间"));
        assert!(business.alias_contradicts("Plus"));
        assert!(!business.alias_contradicts("Business"));
        assert!(!business.alias_contradicts("My Work"));

        assert!(!unconfirmed.alias_contradicts("Business"));
    }

    #[test]
    fn codex_falls_back_to_namespaced_profile_email() {
        let auth = codex_auth(json!({
            "https://api.openai.com/profile": { "email": "ada@example.com" }
        }));
        let id = parse_codex_identity(&auth).unwrap();
        assert_eq!(id.email.as_deref(), Some("ada@example.com"));
        assert_eq!(id.name, None);
        assert_eq!(id.plan, None);
        assert_eq!(id.organization, None);
        assert_eq!(
            id.codex_space.as_ref().map(|s| s.kind),
            Some(CodexSpaceKind::Unconfirmed)
        );
    }

    #[test]
    fn codex_rejects_malformed_tokens() {
        let token = |id_token: &str| json!({ "tokens": { "id_token": id_token } });
        assert_eq!(parse_codex_identity(&token("no-dots")), None);
        assert_eq!(parse_codex_identity(&token("header.!!!.signature")), None);
        let not_json = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("not json");
        assert_eq!(
            parse_codex_identity(&token(&format!("h.{not_json}.s"))),
            None
        );
        assert_eq!(
            parse_codex_identity(&json!({ "OPENAI_API_KEY": "sk-x" })),
            None
        );
    }

    fn jwt_with(claims: Value) -> String {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        format!("header.{payload}.signature")
    }

    #[test]
    fn codex_active_access_token_and_account_id_supersede_stale_id_token_for_same_email_spaces() {
        // Reproduces real Codex CLI auth.json after workspace routing / access-token refresh:
        // id_token still carries an older personal Plus space while tokens.account_id,
        // access_token, and account/read all agree on the active Business workspace.
        let biz_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": "space-biz-001",
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "name": "Example User",
                    "sub": "auth0|legacy-sub",
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_account_id": "space-plus-002",
                        "chatgpt_user_id": "user-001"
                    }
                })),
                "access_token": jwt_with(json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "team",
                        "chatgpt_account_id": "space-biz-001",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let biz_rpc = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "team",
                "workspaceName": "Studio Team"
            },
            "userId": "user-001",
            "workspaceRouting": {
                "chatgptAccountId": "space-biz-001"
            }
        }));
        let plus_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": "space-plus-002",
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "name": "Example User",
                    "sub": "auth0|legacy-sub",
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_account_id": "space-plus-002",
                        "chatgpt_user_id": "user-001"
                    }
                })),
                "access_token": jwt_with(json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_account_id": "space-plus-002",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let plus_rpc = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "plus",
                "workspaceName": null
            },
            "userId": "user-001",
            "workspaceRouting": {
                "chatgptAccountId": "space-plus-002"
            }
        }));

        let biz = merge_codex_identity(biz_rpc, parse_codex_token_claims(&biz_auth)).unwrap();
        let plus = merge_codex_identity(plus_rpc, parse_codex_token_claims(&plus_auth)).unwrap();

        let biz_space = biz.codex_space.as_ref().unwrap();
        assert!(!biz_space.source_conflict);
        assert!(biz_space.is_confirmed());
        assert_eq!(biz_space.kind, CodexSpaceKind::Business);
        assert_eq!(biz_space.plan_label.as_deref(), Some("Business"));
        assert_eq!(biz_space.workspace_name.as_deref(), Some("Studio Team"));
        assert_eq!(biz_space.verified_space_id(), Some("space-biz-001"));

        let plus_space = plus.codex_space.as_ref().unwrap();
        assert!(!plus_space.source_conflict);
        assert!(plus_space.is_confirmed());
        assert_eq!(plus_space.kind, CodexSpaceKind::Personal);
        assert_eq!(plus_space.plan_label.as_deref(), Some("Plus"));
        assert_eq!(plus_space.workspace_name, None);
        assert_eq!(plus_space.verified_space_id(), Some("space-plus-002"));

        assert!(biz.same_codex_user(&plus));
        assert_ne!(
            biz_space.verified_space_id(),
            plus_space.verified_space_id()
        );

        // Fallback when account/read is unavailable still uses active access_token + account_id,
        // never falling back to the stale personal id_token space.
        let fallback = parse_codex_identity(&biz_auth).unwrap();
        let fb_space = fallback.codex_space.as_ref().unwrap();
        assert!(!fb_space.source_conflict);
        assert_eq!(fb_space.kind, CodexSpaceKind::Business);
        assert_eq!(fb_space.verified_space_id(), Some("space-biz-001"));
    }

    #[test]
    fn codex_does_not_leak_stale_id_token_plan_onto_different_explicit_account_id() {
        let auth = json!({
            "tokens": {
                "account_id": "space-biz-001",
                "access_token": "opaque-non-jwt-token",
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_account_id": "space-plus-002",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let mut fallback = parse_codex_identity(&auth).unwrap();
        let space = fallback.codex_space.as_ref().unwrap();
        assert!(!space.source_conflict);
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.plan_label, None);
        assert_eq!(space.space_id.as_deref(), Some("space-biz-001"));
        assert_eq!(space.verified_space_id(), None);

        // Once usage confirms the plan for that same space ID, it becomes confirmed.
        fallback.apply_codex_usage_update(Some("team"), Some("space-biz-001"));
        let space = fallback.codex_space.as_ref().unwrap();
        assert!(space.is_confirmed());
        assert_eq!(space.kind, CodexSpaceKind::Business);
        assert_eq!(space.verified_space_id(), Some("space-biz-001"));
    }

    #[test]
    fn codex_still_flags_genuine_conflicts_between_active_tokens_and_rpc() {
        // Conflict 1: tokens.account_id disagrees with access_token's chatgpt_account_id.
        let internal_mismatch = json!({
            "tokens": {
                "account_id": "space-a",
                "access_token": jwt_with(json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "team",
                        "chatgpt_account_id": "space-b",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let rpc_a = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "team"
            },
            "workspaceRouting": { "chatgptAccountId": "space-a" }
        }));
        let merged =
            merge_codex_identity(rpc_a, parse_codex_token_claims(&internal_mismatch)).unwrap();
        let space = merged.codex_space.as_ref().unwrap();
        assert!(space.source_conflict);
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.verified_space_id(), None);

        // Conflict 2: active tokens agree on space-a, but live account/read reports space-b.
        let active_a = json!({
            "tokens": {
                "account_id": "space-a",
                "access_token": jwt_with(json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "team",
                        "chatgpt_account_id": "space-a",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let rpc_b = parse_codex_account_read(&json!({
            "account": {
                "type": "chatgpt",
                "email": "user@example.test",
                "planType": "plus"
            },
            "workspaceRouting": { "chatgptAccountId": "space-b" }
        }));
        let merged = merge_codex_identity(rpc_b, parse_codex_token_claims(&active_a)).unwrap();
        let space = merged.codex_space.as_ref().unwrap();
        assert!(space.source_conflict);
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.verified_space_id(), None);
    }

    #[test]
    fn codex_expired_or_uncorroborated_id_token_cannot_authorize_space_switching_alone() {
        let now_secs = 1_750_000_000_i64;

        // 1. Expired id_token alone (no account_id / access_token / RPC): retains email/user_id,
        //    but space remains Unconfirmed with no verified_space_id().
        let expired_only = json!({
            "tokens": {
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "exp": now_secs - 60,
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_account_id": "space-expired-001",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let expired_id = merge_codex_identity(
            CodexRpcResult::Unavailable,
            parse_codex_token_claims_at(&expired_only, now_secs),
        )
        .unwrap();
        assert_eq!(expired_id.email.as_deref(), Some("user@example.test"));
        let space = expired_id.codex_space.as_ref().unwrap();
        assert!(!space.source_conflict);
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.space_id, None);
        assert_eq!(space.verified_space_id(), None);

        // 2. Expired id_token even with matching explicit account_id cannot confirm plan_raw
        //    without an active access_token, RPC, or usage confirmation.
        let expired_with_account_id = json!({
            "tokens": {
                "account_id": "space-biz-001",
                "access_token": "opaque-non-jwt-token",
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "exp": now_secs - 1,
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "team",
                        "chatgpt_account_id": "space-biz-001",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let id_with_explicit = merge_codex_identity(
            CodexRpcResult::Unavailable,
            parse_codex_token_claims_at(&expired_with_account_id, now_secs),
        )
        .unwrap();
        let space = id_with_explicit.codex_space.as_ref().unwrap();
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.space_id.as_deref(), Some("space-biz-001"));
        assert_eq!(space.verified_space_id(), None);

        // 3. Opaque access_token with no account_id: even a non-expired id_token cannot alone
        //    supply a verified space_id because the refreshed access_token may point elsewhere.
        let opaque_access_with_id = json!({
            "tokens": {
                "access_token": "opaque-non-jwt-token",
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "exp": now_secs + 3600,
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_account_id": "space-old-plus",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let uncorroborated = merge_codex_identity(
            CodexRpcResult::Unavailable,
            parse_codex_token_claims_at(&opaque_access_with_id, now_secs),
        )
        .unwrap();
        let space = uncorroborated.codex_space.as_ref().unwrap();
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.space_id, None);
        assert_eq!(space.verified_space_id(), None);

        // 4. Explicit account_id with an id_token lacking chatgpt_account_id must not leak
        //    id_token's plan_raw onto the active space.
        let id_missing_space = json!({
            "tokens": {
                "account_id": "space-biz-001",
                "access_token": "opaque-non-jwt-token",
                "id_token": jwt_with(json!({
                    "email": "user@example.test",
                    "exp": now_secs + 3600,
                    "https://api.openai.com/auth": {
                        "chatgpt_plan_type": "plus",
                        "chatgpt_user_id": "user-001"
                    }
                }))
            }
        });
        let no_leak = merge_codex_identity(
            CodexRpcResult::Unavailable,
            parse_codex_token_claims_at(&id_missing_space, now_secs),
        )
        .unwrap();
        let space = no_leak.codex_space.as_ref().unwrap();
        assert_eq!(space.kind, CodexSpaceKind::Unconfirmed);
        assert_eq!(space.plan_label, None);
        assert_eq!(space.verified_space_id(), None);
    }
}
