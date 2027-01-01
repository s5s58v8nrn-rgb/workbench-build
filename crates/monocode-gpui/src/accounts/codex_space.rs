//! Codex multi-space display, duplicate-space detection, and auto-switch eligibility.
use super::Cached;
use crate::i18n::{t, tf};
use gpui::{Div, FontWeight, Hsla, div, prelude::*, px, rgb, rgba};
use monocode_core::{
    accounts::{Account, CodexSpace, CodexSpaceKind, Identity},
    provider::Kind,
    usage::{self, Snapshot},
};
use std::collections::HashMap;

/// Maximum age of cached usage data considered fresh enough for automatic space switching.
pub(crate) const AUTO_SWITCH_USAGE_MAX_AGE_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexDisplay {
    pub kind: CodexSpaceKind,
    pub badge: String,
    pub title: String,
    pub remark: Option<String>,
    pub mismatch_hint: Option<String>,
    pub conflict_hint: Option<String>,
    pub shared_hint: Option<String>,
}

impl CodexDisplay {
    pub(crate) fn menu_label(&self) -> String {
        match &self.remark {
            Some(remark) if !remark.is_empty() => format!(
                "{}（{}）",
                self.title,
                tf("accounts.space.remark", &[("name", remark)])
            ),
            _ => self.title.clone(),
        }
    }

    pub(crate) fn notice_label(&self) -> &str {
        &self.title
    }
}

pub(crate) fn badge_colors(kind: CodexSpaceKind) -> (Hsla, Hsla) {
    match kind {
        CodexSpaceKind::Business => (rgba(0xa78bfa26).into(), rgb(0xc4b5fd).into()),
        CodexSpaceKind::Personal => (rgba(0x38bdf822).into(), rgb(0x7dd3fc).into()),
        CodexSpaceKind::Enterprise => (rgba(0x34d39922).into(), rgb(0x6ee7b7).into()),
        CodexSpaceKind::Edu => (rgba(0x2dd4bf22).into(), rgb(0x5eead4).into()),
        CodexSpaceKind::Unconfirmed => (rgba(0xfbbf2422).into(), rgb(0xfcd34d).into()),
    }
}

pub(crate) fn space_badge_element(kind: CodexSpaceKind, label: String) -> Div {
    let (bg, fg) = badge_colors(kind);
    div()
        .flex_shrink_0()
        .px(px(5.))
        .py(px(1.))
        .rounded_sm()
        .bg(bg)
        .text_size(px(9.))
        .line_height(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(label)
}

fn kind_badge(space: &CodexSpace) -> String {
    match space.kind {
        CodexSpaceKind::Personal => t("accounts.space.personal").into(),
        CodexSpaceKind::Business => "Business".into(),
        CodexSpaceKind::Enterprise => "Enterprise".into(),
        CodexSpaceKind::Edu => "Edu".into(),
        CodexSpaceKind::Unconfirmed => t("accounts.space.unconfirmed").into(),
    }
}

fn actual_space_phrase(kind: CodexSpaceKind) -> &'static str {
    match kind {
        CodexSpaceKind::Personal => t("accounts.space.kind_personal"),
        CodexSpaceKind::Business => t("accounts.space.kind_business"),
        CodexSpaceKind::Enterprise => t("accounts.space.kind_enterprise"),
        CodexSpaceKind::Edu => t("accounts.space.kind_edu"),
        CodexSpaceKind::Unconfirmed => t("accounts.space.unconfirmed"),
    }
}

pub(crate) fn describe_codex_account(
    account: &Account,
    display_alias: &str,
    has_custom_label: bool,
    identity: Option<&Identity>,
    shared_peers: Vec<String>,
) -> CodexDisplay {
    let fallback = CodexSpace::default();
    let space = identity
        .and_then(|i| i.codex_space.as_ref())
        .unwrap_or(&fallback);
    let badge = kind_badge(space);
    let title = match space.kind {
        CodexSpaceKind::Personal => match space.plan_label.as_deref() {
            Some(plan) => format!("{} · {plan}", t("accounts.space.personal")),
            None => t("accounts.space.personal").into(),
        },
        CodexSpaceKind::Business => match space.workspace_name.as_deref() {
            Some(ws) => format!("Business · {ws}"),
            None => "Business".into(),
        },
        CodexSpaceKind::Enterprise => match space.workspace_name.as_deref() {
            Some(ws) => format!("Enterprise · {ws}"),
            None => "Enterprise".into(),
        },
        CodexSpaceKind::Edu => {
            let base = space.plan_label.as_deref().unwrap_or("Edu");
            match space.workspace_name.as_deref() {
                Some(ws) => format!("{base} · {ws}"),
                None => base.into(),
            }
        }
        CodexSpaceKind::Unconfirmed => match space.plan_label.as_deref() {
            Some(raw) if !space.source_conflict => {
                format!("{raw} · {}", t("accounts.space.unconfirmed"))
            }
            _ => t("accounts.space.unconfirmed").into(),
        },
    };
    let remark = (!account.is_default() || has_custom_label).then(|| display_alias.to_owned());
    let mismatch_hint = (remark.is_some() && space.alias_contradicts(display_alias)).then(|| {
        tf(
            "accounts.space.alias_mismatch",
            &[
                ("alias", display_alias),
                ("actual", actual_space_phrase(space.kind)),
            ],
        )
    });
    let conflict_hint = space
        .source_conflict
        .then(|| t("accounts.space.conflict").to_owned());
    let shared_hint = (!shared_peers.is_empty()).then(|| {
        tf(
            "accounts.space.shared_quota",
            &[("other", &shared_peers.join("、"))],
        )
    });
    CodexDisplay {
        kind: space.kind,
        badge,
        title,
        remark,
        mismatch_hint,
        conflict_hint,
        shared_hint,
    }
}

pub(crate) fn shared_space_peer_names(
    current_id: &str,
    accounts: &[Account],
    identities: &HashMap<(Kind, String), Identity>,
    alias_of: impl Fn(&Account) -> String,
) -> Vec<String> {
    let Some(space_id) = identities
        .get(&(Kind::Codex, current_id.to_owned()))
        .and_then(|i| i.codex_space.as_ref())
        .and_then(CodexSpace::verified_space_id)
    else {
        return Vec::new();
    };
    accounts
        .iter()
        .filter(|a| a.id != current_id)
        .filter(|a| {
            identities
                .get(&(Kind::Codex, a.id.clone()))
                .and_then(|i| i.codex_space.as_ref())
                .and_then(CodexSpace::verified_space_id)
                == Some(space_id)
        })
        .map(alias_of)
        .collect()
}

pub(crate) fn is_fresh_usage(state: &Cached, now_ms: i64) -> Option<&Snapshot> {
    if state.error.is_some() {
        return None;
    }
    let snapshot = state.snapshot.as_ref()?;
    if snapshot.windows.is_empty() || snapshot.updated_at <= 0 {
        return None;
    }
    if now_ms.saturating_sub(snapshot.updated_at) > AUTO_SWITCH_USAGE_MAX_AGE_MS {
        return None;
    }
    if snapshot.updated_at > now_ms.saturating_add(60_000) {
        return None;
    }
    Some(snapshot)
}

/// Choose a Codex space to switch to automatically when quota is exhausted.
/// Requires verified same-user identity, distinct space IDs, and fresh non-errored
/// usage data with remaining headroom on the target.
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_auto_switch_target<'a>(
    enabled: bool,
    kind: Kind,
    current_id: &str,
    accounts: &[Account],
    identities: &HashMap<(Kind, String), Identity>,
    usage_for: impl Fn(&str) -> Option<&'a Cached>,
    now_ms: i64,
    require_current_exhausted: bool,
) -> Option<Account> {
    if !enabled || kind != Kind::Codex {
        return None;
    }
    let source_identity = identities.get(&(Kind::Codex, current_id.to_owned()))?;
    let source_space = source_identity.codex_space.as_ref()?;
    let source_space_id = source_space.verified_space_id()?;

    if require_current_exhausted {
        let current_usage = usage_for(current_id)?;
        let current_snap = is_fresh_usage(current_usage, now_ms)?;
        if current_snap.headroom(now_ms).is_none_or(|h| h > 0.) {
            return None;
        }
    }

    accounts
        .iter()
        .filter(|candidate| candidate.id != current_id)
        .filter_map(|candidate| {
            let cand_identity = identities.get(&(Kind::Codex, candidate.id.clone()))?;
            let cand_space = cand_identity.codex_space.as_ref()?;
            let cand_space_id = cand_space.verified_space_id()?;
            if cand_space_id == source_space_id {
                return None;
            }
            if !source_identity.same_codex_user(cand_identity) {
                return None;
            }
            let cand_usage = usage_for(&candidate.id)?;
            let cand_snap = is_fresh_usage(cand_usage, now_ms)?;
            let headroom = cand_snap.headroom(now_ms)?;
            (headroom > 0.).then_some((candidate.clone(), headroom))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(account, _)| account)
}

/// Only explicit Codex quota-exhausted failures trigger auto-switch.
/// Ordinary network errors, transient 429 rate limits, timeouts, and auth failures never do.
pub(crate) fn is_codex_quota_exhausted_error(status: &str, explicit_limit: bool) -> bool {
    if explicit_limit {
        return true;
    }
    let trimmed = status.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("rate_limit") {
        return false;
    }
    usage::Limit::from_error(trimmed).is_some()
}

/// Collect exhausted verified Codex spaces belonging to the same user, deduplicated by space ID,
/// so the limit banner can display each space's reset time when all spaces are exhausted.
pub(crate) fn exhausted_space_resets<'a>(
    current_id: &str,
    current_reset: Option<i64>,
    accounts: &[Account],
    identities: &HashMap<(Kind, String), Identity>,
    usage_for: impl Fn(&str) -> Option<&'a Cached>,
    describe: impl Fn(&Account) -> CodexDisplay,
    now_ms: i64,
) -> Vec<(String, Option<i64>)> {
    let Some(source_identity) = identities.get(&(Kind::Codex, current_id.to_owned())) else {
        return Vec::new();
    };
    let Some(source_space_id) = source_identity
        .codex_space
        .as_ref()
        .and_then(CodexSpace::verified_space_id)
    else {
        return Vec::new();
    };
    let mut seen_spaces = vec![source_space_id.to_owned()];
    let mut results = Vec::new();
    if let Some(current_account) = accounts.iter().find(|a| a.id == current_id) {
        let reset = usage_for(current_id)
            .and_then(|u| u.snapshot.as_ref())
            .and_then(Snapshot::exhausted_reset)
            .or(current_reset);
        results.push((describe(current_account).title, reset));
    }
    for candidate in accounts.iter().filter(|a| a.id != current_id) {
        let Some(cand_identity) = identities.get(&(Kind::Codex, candidate.id.clone())) else {
            continue;
        };
        let Some(cand_space_id) = cand_identity
            .codex_space
            .as_ref()
            .and_then(CodexSpace::verified_space_id)
        else {
            continue;
        };
        if seen_spaces.iter().any(|id| id == cand_space_id)
            || !source_identity.same_codex_user(cand_identity)
        {
            continue;
        }
        let Some(snap) = usage_for(&candidate.id).and_then(|u| is_fresh_usage(u, now_ms)) else {
            continue;
        };
        if snap.headroom(now_ms).is_some_and(|h| h <= 0.) {
            seen_spaces.push(cand_space_id.to_owned());
            results.push((describe(candidate).title, snap.exhausted_reset()));
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use monocode_core::usage::{FetchError, Window};

    fn account(id: &str, label: &str) -> Account {
        Account {
            id: id.into(),
            provider: "codex".into(),
            label: label.into(),
        }
    }

    fn codex_identity(
        email: Option<&str>,
        user_id: Option<&str>,
        plan: Option<&str>,
        workspace_name: Option<&str>,
        space_id: Option<&str>,
        conflict: bool,
    ) -> Identity {
        let (kind, plan_label) = if conflict {
            (CodexSpaceKind::Unconfirmed, None)
        } else {
            CodexSpace::classify_plan(plan)
        };
        Identity {
            email: email.map(String::from),
            name: None,
            plan: plan_label.clone(),
            organization: None,
            codex_space: Some(CodexSpace {
                kind,
                plan_raw: (!conflict)
                    .then(|| plan.map(|s| s.to_ascii_lowercase()))
                    .flatten(),
                plan_label,
                workspace_name: (!conflict)
                    .then(|| workspace_name.map(String::from))
                    .flatten(),
                source_conflict: conflict,
                space_id: (!conflict).then(|| space_id.map(String::from)).flatten(),
                user_id: user_id.map(String::from),
            }),
        }
    }

    fn fresh_cached(used_percent: f64, now_ms: i64, resets_at: Option<i64>) -> Cached {
        Cached {
            snapshot: Some(Snapshot {
                windows: vec![Window {
                    used_percent,
                    group: None,
                    minutes: 300,
                    resets_at,
                }],
                updated_at: now_ms - 10_000,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn describes_swapped_aliases_unknown_and_shared_spaces() {
        let default_acc = account("default", "Default account");
        let reversed_acc = account("acc-personal", "Business");

        let business_id = codex_identity(
            Some("user@example.test"),
            Some("u-1"),
            Some("team"),
            Some("Studio"),
            Some("sp-biz"),
            false,
        );
        let personal_id = codex_identity(
            Some("user@example.test"),
            Some("u-1"),
            Some("plus"),
            None,
            Some("sp-per"),
            false,
        );

        let d_biz =
            describe_codex_account(&default_acc, "默认账户", false, Some(&business_id), vec![]);
        assert_eq!(d_biz.badge, "Business");
        assert_eq!(d_biz.title, "Business · Studio");
        assert_eq!(d_biz.remark, None);
        assert_eq!(d_biz.mismatch_hint, None);

        let d_per =
            describe_codex_account(&reversed_acc, "Business", true, Some(&personal_id), vec![]);
        assert_eq!(d_per.badge, "个人");
        assert_eq!(d_per.title, "个人 · Plus");
        assert_eq!(d_per.remark.as_deref(), Some("Business"));
        assert_eq!(
            d_per.mismatch_hint.as_deref(),
            Some("备注名为 Business，实际是个人空间")
        );

        let unknown_id = codex_identity(
            Some("user@example.test"),
            Some("u-1"),
            Some("custom_beta"),
            None,
            Some("sp-u"),
            false,
        );
        let d_unk =
            describe_codex_account(&reversed_acc, "Custom", true, Some(&unknown_id), vec![]);
        assert_eq!(d_unk.badge, "空间未确认");
        assert_eq!(d_unk.title, "custom_beta · 空间未确认");
        assert_eq!(d_unk.mismatch_hint, None);

        let d_missing = describe_codex_account(&default_acc, "默认账户", false, None, vec![]);
        assert_eq!(d_missing.badge, "空间未确认");
        assert_eq!(d_missing.title, "空间未确认");

        let accounts = vec![default_acc.clone(), reversed_acc.clone()];
        let mut identities = HashMap::new();
        identities.insert(
            (Kind::Codex, "default".into()),
            codex_identity(
                Some("user@example.test"),
                Some("u-1"),
                Some("team"),
                Some("Studio"),
                Some("sp-same"),
                false,
            ),
        );
        identities.insert(
            (Kind::Codex, "acc-personal".into()),
            codex_identity(
                Some("user@example.test"),
                Some("u-1"),
                Some("team"),
                Some("Studio"),
                Some("sp-same"),
                false,
            ),
        );
        let peers = shared_space_peer_names("default", &accounts, &identities, |a| a.label.clone());
        assert_eq!(peers, vec!["Business".to_string()]);
        let d_shared = describe_codex_account(
            &default_acc,
            "默认账户",
            false,
            identities.get(&(Kind::Codex, "default".into())),
            peers,
        );
        assert_eq!(
            d_shared.shared_hint.as_deref(),
            Some("与 Business 为同一空间，额度共用")
        );
    }

    #[test]
    fn auto_switch_enforces_user_space_freshness_setting_and_provider_rules() {
        let now = 1_700_000_000_000;
        let accounts = vec![account("default", "Default"), account("alt", "Business")];
        let mut identities = HashMap::new();
        identities.insert(
            (Kind::Codex, "default".into()),
            codex_identity(
                Some("user@example.test"),
                Some("u-1"),
                Some("team"),
                Some("Studio"),
                Some("sp-1"),
                false,
            ),
        );
        identities.insert(
            (Kind::Codex, "alt".into()),
            codex_identity(
                Some("user@example.test"),
                Some("u-1"),
                Some("plus"),
                None,
                Some("sp-2"),
                false,
            ),
        );
        let mut usage = HashMap::new();
        usage.insert(
            "default".to_string(),
            fresh_cached(100., now, Some(now + 600_000)),
        );
        usage.insert(
            "alt".to_string(),
            fresh_cached(25., now, Some(now + 600_000)),
        );

        // Allowed when enabled, Codex, same user, different space, fresh target with headroom.
        let picked = select_auto_switch_target(
            true,
            Kind::Codex,
            "default",
            &accounts,
            &identities,
            |id| usage.get(id),
            now,
            true,
        );
        assert_eq!(picked.as_ref().map(|a| a.id.as_str()), Some("alt"));

        // Denied when setting disabled.
        assert!(
            select_auto_switch_target(
                false,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                true,
            )
            .is_none()
        );

        // Denied for Claude.
        assert!(
            select_auto_switch_target(
                true,
                Kind::Claude,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );

        // Denied pre-send when current space still has headroom.
        usage.insert(
            "default".to_string(),
            fresh_cached(40., now, Some(now + 600_000)),
        );
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                true,
            )
            .is_none()
        );
        usage.insert(
            "default".to_string(),
            fresh_cached(100., now, Some(now + 600_000)),
        );

        // Denied when target usage is stale.
        let mut stale = fresh_cached(10., now, Some(now + 600_000));
        stale.snapshot.as_mut().unwrap().updated_at = now - AUTO_SWITCH_USAGE_MAX_AGE_MS - 1;
        usage.insert("alt".to_string(), stale);
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );

        // Denied when target has an error or signed out.
        let mut errored = fresh_cached(10., now, Some(now + 600_000));
        errored.error = Some(FetchError::failed("Offline"));
        usage.insert("alt".to_string(), errored);
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );

        // Denied when both spaces are exhausted.
        usage.insert(
            "alt".to_string(),
            fresh_cached(100., now, Some(now + 900_000)),
        );
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );
        let resets = exhausted_space_resets(
            "default",
            Some(now + 600_000),
            &accounts,
            &identities,
            |id| usage.get(id),
            |a| {
                describe_codex_account(
                    a,
                    &a.label,
                    !a.is_default(),
                    identities.get(&(Kind::Codex, a.id.clone())),
                    vec![],
                )
            },
            now,
        );
        assert_eq!(resets.len(), 2);
        assert_eq!(resets[0].1, Some(now + 600_000));
        assert_eq!(resets[1].1, Some(now + 900_000));

        // Restore fresh headroom on alt, then test identity rejections.
        usage.insert(
            "alt".to_string(),
            fresh_cached(10., now, Some(now + 600_000)),
        );

        // Same space ID → denied.
        identities.insert(
            (Kind::Codex, "alt".into()),
            codex_identity(
                Some("user@example.test"),
                Some("u-1"),
                Some("team"),
                Some("Studio"),
                Some("sp-1"),
                false,
            ),
        );
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );

        // Different user → denied.
        identities.insert(
            (Kind::Codex, "alt".into()),
            codex_identity(
                Some("other@example.test"),
                Some("u-2"),
                Some("plus"),
                None,
                Some("sp-2"),
                false,
            ),
        );
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );

        // Conflicting / unconfirmed target → denied.
        identities.insert(
            (Kind::Codex, "alt".into()),
            codex_identity(
                Some("user@example.test"),
                Some("u-1"),
                Some("plus"),
                None,
                Some("sp-2"),
                true,
            ),
        );
        assert!(
            select_auto_switch_target(
                true,
                Kind::Codex,
                "default",
                &accounts,
                &identities,
                |id| usage.get(id),
                now,
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn quota_error_classifier_excludes_network_timeout_and_generic_rate_limits() {
        assert!(is_codex_quota_exhausted_error(
            "Usage limit reached: try later",
            false
        ));
        assert!(is_codex_quota_exhausted_error("usage_limit_reached", false));
        assert!(is_codex_quota_exhausted_error("insufficient_quota", false));
        assert!(is_codex_quota_exhausted_error("anything", true));

        assert!(!is_codex_quota_exhausted_error(
            "HTTP 429 Too Many Requests",
            false
        ));
        assert!(!is_codex_quota_exhausted_error(
            "Rate limit exceeded, retry in 10s",
            false
        ));
        assert!(!is_codex_quota_exhausted_error("Network timeout", false));
        assert!(!is_codex_quota_exhausted_error(
            "Connection reset by peer",
            false
        ));
        assert!(!is_codex_quota_exhausted_error("rate_limit", false));
        assert!(!is_codex_quota_exhausted_error("Unauthorized", false));
    }
}
