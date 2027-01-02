use super::*;
use crate::accounts::{AccountEvent, AccountTarget};
impl Shell {
    pub(super) fn observe_accounts(&mut self, cx: &mut Context<Self>) {
        let Some(center) = crate::accounts::get(cx) else {
            return;
        };
        self.observations.push(cx.subscribe(
            &center,
            |this, _, event: &AccountEvent, cx| match event {
                AccountEvent::Choose(target, id) | AccountEvent::Selected(target, id) => {
                    if target.footer == this.usage_footer.entity_id() {
                        this.select_provider_account(
                            target,
                            id,
                            matches!(event, AccountEvent::Selected(..)),
                            cx,
                        );
                    }
                }
                AccountEvent::SelectionFailed(owner, message) => {
                    if *owner == this.usage_footer.entity_id() || this.owns_account_view(*owner, cx)
                    {
                        this.error = Some(crate::i18n::t(message).into());
                        cx.notify();
                    }
                }
                AccountEvent::Removing(kind, id) => {
                    for view in this.sessions.values() {
                        if view.read(cx).summary.provider == kind.id()
                            && view.read(cx).settings.account.id == *id
                        {
                            view.update(cx, |v, cx| v.account_unavailable(cx));
                        }
                    }
                    if let Some(monos) = &this.monos {
                        monos.update(cx, |m, cx| m.account_changed(*kind, id, true, cx));
                    }
                }
                AccountEvent::Authenticated(kind, id) => {
                    for view in this.sessions.values() {
                        if view.read(cx).summary.provider == kind.id()
                            && view.read(cx).settings.account.id == *id
                        {
                            view.update(cx, |v, cx| v.account_authenticated(cx));
                        }
                    }
                    if let Some(monos) = &this.monos {
                        monos.update(cx, |m, cx| m.account_changed(*kind, id, false, cx));
                    }
                    this.update_usage_provider(cx);
                }
                AccountEvent::Updated => this.update_usage_provider(cx),
                AccountEvent::PickerDismiss(_) | AccountEvent::AuthStarted => {}
                AccountEvent::Manage => {
                    cx.spawn(async move |this, cx| {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.open_settings(crate::settings::Section::Providers, window, cx)
                        });
                    })
                    .detach();
                }
            },
        ));
    }
    /// A failure is reported where its chat lives, even after the user moved
    /// to another pane while it was being saved. Mono chats are not in
    /// `sessions`, so they are looked up on their own.
    fn owns_account_view(&self, owner: gpui::EntityId, cx: &App) -> bool {
        self.sessions.values().any(|v| v.entity_id() == owner)
            || self
                .monos
                .as_ref()
                .is_some_and(|monos| monos.read(cx).owns_chat(owner))
    }
    fn select_provider_account(
        &mut self,
        target: &AccountTarget,
        id: &str,
        saved: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(center) = crate::accounts::get(cx) else {
            return;
        };
        let kind = target.kind;
        let reject = |this: &mut Self, key, cx: &mut Context<Self>| {
            this.error = Some(crate::i18n::t(key).into());
            cx.notify();
        };
        if !center.read(cx).book.exists(kind, id) {
            return reject(self, "error.account_missing", cx);
        }
        if target.project.starts_with("remote://") {
            return reject(self, "accounts.switch_stale", cx);
        }
        let save = |cx: &mut Context<Self>| {
            center.update(cx, |center, cx| {
                center.save_selection(target.clone(), id.into(), cx)
            });
        };
        let Some(session) = target.session else {
            if !saved {
                save(cx);
            }
            return;
        };
        // Check the displayed owner both before the write and on completion.
        // Never apply an old click to another tab, another provider or a hidden chat.
        let Some(view) = self.usage_chat(cx) else {
            return reject(self, "accounts.switch_stale", cx);
        };
        let current = view.read(cx);
        if current.summary.id != session
            || current.summary.provider != kind.id()
            || current.summary.cwd != target.project
        {
            return reject(self, "accounts.switch_stale", cx);
        }
        if current.account_selection_blocked() {
            return reject(self, "accounts.switch_busy", cx);
        }
        // The footer can be used while a restored/evicted conversation is
        // loading. Resolve its actual account and terminal error before
        // deciding whether the selection needs a new conversation.
        if current.needs_history_restore() {
            let owner = cx.weak_entity();
            let id = id.to_owned();
            let target = target.clone();
            view.update(cx, |view, cx| {
                view.defer_history_action(
                    move |_, cx| {
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |shell, cx| {
                                shell.select_provider_account(&target, &id, saved, cx)
                            });
                        });
                    },
                    cx,
                );
            });
            return;
        }
        if !saved {
            return save(cx);
        }
        let profile = center.read(cx).profile(id);
        if current.settings.account.id == id {
            view.update(cx, |v, _| v.pin_manual_account());
            return;
        }
        // An idle conversation moves to the account in place, limited or not.
        // Only a running turn falls through to a fresh session.
        if !current.busy {
            if current.summary.has_messages || current.account_recovery_limit(cx).is_some() {
                view.update(cx, |v, cx| v.switch_account(profile, cx));
            } else {
                view.update(cx, |v, cx| v.set_blank_account(profile, cx));
                self.update_usage_provider(cx);
            }
            return;
        }
        let mut settings = current.settings.clone();
        settings.account = profile;
        settings.mono = None;
        settings.usage_limit = None;
        settings.handoff = None;
        settings.pending_provider_switch = None;
        settings.turns.clear();
        settings.operator_enabled = false;
        settings.revision = 0;
        let cwd = current.summary.cwd.clone();
        let store = self.store.clone();
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            let store = locked(&store)?;
            let summary = store.create(kind.id(), &cwd)?;
            store.save_agent_settings(summary.id, &settings)?;
            Ok::<_, String>((summary, settings))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, settings)) => {
                    let id = summary.id;
                    this.add(summary, cx);
                    this.sessions[&id].update(cx, |v, cx| {
                        v.install_transfer(settings, None, cx);
                        v.pin_manual_account();
                    });
                    if this.navigation_revision == revision {
                        this.activate_session(id, window, cx);
                    } else {
                        this.invalidate_chrome(cx);
                        cx.notify();
                    }
                }
                Err(error) => {
                    this.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "/work/another-project";
    const PERSONAL: &str = monocode_core::accounts::DEFAULT;
    const WORK: &str = "account-work";

    fn codex_window(cx: &mut gpui::TestAppContext) -> (gpui::WindowHandle<Shell>, i64) {
        use monocode_core::{
            accounts::{Account, Identity},
            usage,
        };
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, id, _) = crate::shell::tests::window(cx);
        window
            .update(cx, |shell, window, cx| shell.open(id, window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let center = crate::accounts::get(cx).unwrap();
                let work = center.update(cx, |accounts, cx| {
                    accounts.mask_emails = true;
                    accounts.book.accounts.push(Account {
                        provider: "codex".into(),
                        id: WORK.into(),
                        label: "Business".into(),
                    });
                    accounts.book.select(Kind::Codex, PROJECT, WORK).unwrap();
                    for (id, plan) in [(PERSONAL, "plus"), (WORK, "business")] {
                        let mut identity =
                            Identity::from_codex_usage_meta(Some(plan), Some(id)).unwrap();
                        identity.email = Some("fixture@example.invalid".into());
                        accounts
                            .identities
                            .insert((Kind::Codex, id.into()), identity);
                        let key =
                            crate::accounts::Key::new(Kind::Codex, accounts.profile(id), None);
                        accounts
                            .usage
                            .entry(key)
                            .or_default()
                            .complete(Ok(usage::Snapshot {
                                windows: vec![usage::Window {
                                    used_percent: 10.,
                                    minutes: 300,
                                    group: None,
                                    resets_at: None,
                                }],
                                updated_at: usage::now_ms(),
                                ..Default::default()
                            }));
                        assert!(
                            accounts.status(Kind::Codex, id).tone == crate::accounts::Tone::Ready
                        );
                    }
                    cx.notify();
                    accounts.profile(WORK)
                });
                shell.sessions[&id].update(cx, |view, cx| {
                    // History but no native thread: never resolve or copy a real Codex home.
                    assert!(view.summary.provider_id.is_none());
                    view.settings.account = work;
                    cx.emit(SessionChanged);
                });
                let store = locked(&shell.store).unwrap();
                store.save_provider_accounts(&center.read(cx).book).unwrap();
                store
                    .save_agent_settings(id, &shell.sessions[&id].read(cx).settings)
                    .unwrap();
            })
            .unwrap();
        cx.run_until_parked();
        (window, id)
    }

    fn click(visual: &mut gpui::VisualTestContext, selector: &'static str) {
        visual.refresh().unwrap();
        let target = visual
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"));
        visual.simulate_click(target.center(), Default::default());
        visual.refresh().unwrap();
    }

    #[gpui::test]
    fn codex_footer_clicks_through_subtitle_but_not_the_reveal_button(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = codex_window(cx);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1200.), px(800.)));
        click(visual, "usage-provider-chip");
        click(visual, "usage-switch-account");
        assert!(visual.debug_bounds("picked-account-account-work").is_some());
        click(visual, "account-email-toggle-default");
        assert!(visual.debug_bounds("picked-account-account-work").is_some());
        let email = visual
            .debug_bounds("account-subtitle-default")
            .unwrap()
            .center();
        visual.simulate_mouse_down(email, gpui::MouseButton::Left, Default::default());
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("pick-account-default").is_some());
        visual.simulate_mouse_up(email, gpui::MouseButton::Left, Default::default());
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("pick-account-default").is_none());
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.active, Some(id));
                let view = shell.sessions[&id].read(cx);
                assert_eq!(view.settings.account.id, PERSONAL);
                assert!(view.settings.pending_provider_switch.is_some());
                let store = locked(&shell.store).unwrap();
                assert_eq!(
                    store
                        .provider_accounts()
                        .unwrap()
                        .selected(Kind::Codex, PROJECT),
                    PERSONAL
                );
                assert_eq!(
                    store.agent_settings(id).unwrap().unwrap().account.id,
                    PERSONAL
                );
            })
            .unwrap();
        click(visual, "usage-provider-chip");
        click(visual, "usage-switch-account");
        assert!(visual.debug_bounds("picked-account-default").is_some());
        // Not the row's centre: at this width the reveal button sits there.
        click(visual, "account-subtitle-account-work");
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.sessions[&id].read(cx).settings.account.id, WORK);
            })
            .unwrap();
    }

    #[gpui::test]
    fn codex_selection_rejects_stale_targets_and_isolates_project_defaults(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = codex_window(cx);
        let (center, target) = window
            .update(cx, |shell, _, cx| {
                (
                    crate::accounts::get(cx).unwrap(),
                    AccountTarget {
                        footer: shell.usage_footer.entity_id(),
                        kind: Kind::Codex,
                        project: PROJECT.into(),
                        session: Some(id),
                    },
                )
            })
            .unwrap();
        for invalid in [
            AccountTarget {
                session: Some(id + 1),
                ..target.clone()
            },
            AccountTarget {
                project: "/elsewhere".into(),
                ..target.clone()
            },
            AccountTarget {
                kind: Kind::Claude,
                ..target.clone()
            },
        ] {
            center.update(cx, |accounts, cx| {
                accounts.choose(invalid, PERSONAL.into(), cx)
            });
            cx.run_until_parked();
            window
                .update(cx, |shell, _, cx| {
                    assert!(shell.error.take().is_some());
                    assert_eq!(center.read(cx).book.selected(Kind::Codex, PROJECT), WORK);
                })
                .unwrap();
        }
        center.update(cx, |accounts, cx| {
            accounts.choose(
                AccountTarget {
                    session: None,
                    ..target
                },
                PERSONAL.into(),
                cx,
            );
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(
                    center.read(cx).book.selected(Kind::Codex, PROJECT),
                    PERSONAL
                );
                assert_eq!(shell.sessions[&id].read(cx).settings.account.id, WORK);
            })
            .unwrap();
    }

    #[gpui::test]
    fn codex_picker_ignores_other_footers_and_reports_competing_writes(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = codex_window(cx);
        let (center, target) = window
            .update(cx, |shell, _, cx| {
                let center = crate::accounts::get(cx).unwrap();
                let target = AccountTarget {
                    footer: shell.usage_footer.entity_id(),
                    kind: Kind::Codex,
                    project: PROJECT.into(),
                    session: Some(id),
                };
                let other = AccountTarget {
                    footer: center.entity_id(),
                    ..target.clone()
                };
                center.update(cx, |accounts, cx| {
                    accounts.choose(other, PERSONAL.into(), cx)
                });
                (center, target)
            })
            .unwrap();
        cx.run_until_parked();
        center.update(cx, |accounts, cx| {
            assert_eq!(accounts.book.selected(Kind::Codex, PROJECT), WORK);
            // Both writes are submitted in a single GPUI update, before the
            // worker can publish its result. Only the first may commit.
            accounts.save_selection(target.clone(), WORK.into(), cx);
            accounts.save_selection(target, PERSONAL.into(), cx);
        });
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(
                    shell.error.as_deref(),
                    Some(crate::i18n::t("accounts.switch_busy"))
                );
                assert_eq!(shell.sessions[&id].read(cx).settings.account.id, WORK);
            })
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        click(visual, "usage-provider-chip");
        click(visual, "usage-switch-account");
        visual.simulate_keystrokes("home enter");
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.sessions[&id].read(cx).settings.account.id, PERSONAL);
            })
            .unwrap();
    }

    #[gpui::test]
    fn codex_selection_keeps_running_turn_on_original_account(cx: &mut gpui::TestAppContext) {
        let (window, id) = codex_window(cx);
        window
            .update(cx, |shell, _, cx| {
                shell.sessions[&id].update(cx, |view, _| view.busy = true);
                crate::accounts::get(cx).unwrap().update(cx, |center, cx| {
                    center.choose(
                        AccountTarget {
                            footer: shell.usage_footer.entity_id(),
                            kind: Kind::Codex,
                            project: PROJECT.into(),
                            session: Some(id),
                        },
                        PERSONAL.into(),
                        cx,
                    );
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let active = shell.workspace.active.unwrap();
                assert_ne!(active, id);
                assert_eq!(
                    shell.sessions[&active].read(cx).settings.account.id,
                    PERSONAL
                );
                assert_eq!(shell.sessions[&id].read(cx).settings.account.id, WORK);
                assert!(shell.sessions[&id].read(cx).busy);
            })
            .unwrap();
    }

    fn account_switch(cx: &mut gpui::TestAppContext, carry: bool, cold: bool, limited: bool) {
        use monocode_core::{accounts::Profile, transcript::Row};
        let (window, _, id) = crate::shell::tests::window(cx);
        let (target, destination, original_count, active, tab_count) = window
            .update(cx, |shell, _, cx| {
                let center = crate::accounts::get(cx).unwrap();
                let (source, target) = center.update(cx, |center, _| {
                    (
                        center.book.add(Kind::Claude, "Limited").unwrap(),
                        center.book.add(Kind::Claude, "Available").unwrap(),
                    )
                });
                let root = center.read(cx).root.clone();
                let source = Profile::new(&source.id, &root);
                let destination = Profile::new(&target.id, &root)
                    .home(Kind::Claude)
                    .unwrap()
                    .join("projects/-fixture/saved-thread.jsonl");
                if carry {
                    let transcript = source
                        .home(Kind::Claude)
                        .unwrap()
                        .join("projects/-fixture/saved-thread.jsonl");
                    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                    std::fs::write(transcript, "{\"conversation\":\"original\"}\n").unwrap();
                }
                let mut rows = vec![
                    Row {
                        role: "user".into(),
                        text: "Finish the integration".into(),
                        first: true,
                        sent_at: None,
                    },
                    Row {
                        role: "assistant".into(),
                        text: "The integration is partly implemented".into(),
                        first: true,
                        sent_at: None,
                    },
                ];
                if limited {
                    // Older native saves persisted this as a system notice and
                    // have no structured usage_limit setting.
                    rows.push(Row {
                        role: "system".into(),
                        text: "rate_limit".into(),
                        first: true,
                        sent_at: None,
                    });
                }
                {
                    let mut store = locked(&shell.store).unwrap();
                    store.save_provider_accounts(&center.read(cx).book).unwrap();
                    store.provider_id(id, "saved-thread").unwrap();
                    store.write_rows(id, 0, &rows).unwrap();
                }
                shell.sessions[&id].update(cx, |view, cx| {
                    let mut settings = view.settings.clone();
                    settings.account = source;
                    // Block provider launch at preflight: these tests exercise the
                    // account transfer and routing without making a live request.
                    settings.worktree_removed = true;
                    view.install_transfer(settings, None, cx);
                    view.summary.has_messages = true;
                    view.summary.provider_id = Some("saved-thread".into());
                    view.transcript.update(cx, |v, cx| {
                        if cold {
                            v.visible(false, cx);
                        }
                        v.patch(0, rows, cx);
                    });
                    assert!(view.settings.usage_limit.is_none());
                    if cold {
                        assert!(view.unload_history(cx));
                    }
                });
                let state = (
                    target.id.clone(),
                    destination,
                    shell.sessions.len(),
                    shell.workspace.active,
                    shell.workspace.tabs.len(),
                );
                center.update(cx, |center, cx| {
                    center.choose(
                        AccountTarget {
                            footer: shell.usage_footer.entity_id(),
                            kind: Kind::Claude,
                            project: "/work/monocode".into(),
                            session: Some(id),
                        },
                        target.id,
                        cx,
                    );
                });
                state
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                assert_eq!(shell.sessions.len(), original_count);
                assert_eq!(
                    locked(&shell.store).unwrap().sessions().unwrap().len(),
                    original_count
                );
                assert_eq!(shell.workspace.active, active);
                assert_eq!(shell.workspace.tabs.len(), tab_count);
                let view = shell.sessions[&id].read(cx);
                assert_eq!(view.summary.id, id);
                assert_eq!(view.settings.account.id, target);
                assert!(
                    view.transcript
                        .read(cx)
                        .source_rows()
                        .iter()
                        .any(|row| row.text == "The integration is partly implemented")
                );
                if carry {
                    assert_eq!(view.summary.provider_id.as_deref(), Some("saved-thread"));
                    assert!(view.settings.pending_provider_switch.is_none());
                    assert!(view.settings.handoff.is_none());
                    assert_eq!(
                        std::fs::read_to_string(&destination).unwrap(),
                        "{\"conversation\":\"original\"}\n"
                    );
                } else {
                    assert!(view.summary.provider_id.is_none());
                    let pending = view.settings.pending_provider_switch.as_ref().unwrap();
                    assert_eq!(pending.skip_outgoing_recap, limited);
                    assert_eq!(pending.provider_id.as_deref(), Some("saved-thread"));
                    assert_ne!(pending.account.id, target);
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn footer_account_switch_carries_a_limited_session_in_place(cx: &mut gpui::TestAppContext) {
        account_switch(cx, true, false, true);
    }

    #[gpui::test]
    fn footer_account_switch_restores_a_saved_limit_before_choosing_a_session(
        cx: &mut gpui::TestAppContext,
    ) {
        account_switch(cx, true, true, true);
    }

    #[gpui::test]
    fn footer_account_switch_keeps_the_local_session_when_native_history_is_missing(
        cx: &mut gpui::TestAppContext,
    ) {
        account_switch(cx, false, false, true);
    }

    #[gpui::test]
    fn footer_account_switch_carries_an_unlimited_session_in_place(cx: &mut gpui::TestAppContext) {
        account_switch(cx, true, false, false);
    }

    #[gpui::test]
    fn footer_account_switch_hands_off_an_unlimited_session_without_native_history(
        cx: &mut gpui::TestAppContext,
    ) {
        account_switch(cx, false, false, false);
    }

    #[gpui::test]
    fn switching_accounts_reuses_the_session_with_or_without_messages(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, _, id) = crate::shell::tests::window(cx);
        let count = window
            .update(cx, |shell, _, cx| {
                let center = crate::accounts::get(cx).unwrap();
                let account = center.update(cx, |center, _| {
                    center.book.add(Kind::Claude, "Work").unwrap()
                });
                locked(&shell.store)
                    .unwrap()
                    .save_provider_accounts(&center.read(cx).book)
                    .unwrap();
                let count = shell.sessions.len();
                let target = AccountTarget {
                    footer: shell.usage_footer.entity_id(),
                    kind: Kind::Claude,
                    project: "/work/monocode".into(),
                    session: Some(id),
                };
                shell.select_provider_account(&target, &account.id, true, cx);
                assert_eq!(shell.sessions.len(), count);
                assert_eq!(shell.sessions[&id].read(cx).settings.account.id, account.id);
                shell.sessions[&id].update(cx, |v, _| v.summary.has_messages = true);
                shell.select_provider_account(&target, monocode_core::accounts::DEFAULT, true, cx);
                count
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, cx| {
                let view = shell.sessions[&id].read(cx);
                assert_eq!(view.settings.account.id, monocode_core::accounts::DEFAULT);
                assert!(view.settings.usage_limit.is_none());
                assert_eq!(shell.sessions.len(), count);
            })
            .unwrap();
    }

    #[gpui::test]
    fn cross_provider_codex_usage_switches_account_without_interrupting_active_chat(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::{
            accounts::{Account, Identity},
            usage,
        };
        cx.update(|cx| cx.set_reduce_motion(true));
        let (window, _, claude_id) = crate::shell::tests::window(cx);
        let project = window
            .update(cx, |shell, window, cx| {
                shell.open(claude_id, window, cx);
                let project = shell.sessions[&claude_id].read(cx).summary.cwd.clone();
                // Simulate an active streaming Claude (non-Codex) conversation.
                shell.sessions[&claude_id].update(cx, |view, _| view.busy = true);
                let center = crate::accounts::get(cx).unwrap();
                center.update(cx, |accounts, cx| {
                    accounts.mask_emails = true;
                    accounts.book.accounts.push(Account {
                        provider: "codex".into(),
                        id: WORK.into(),
                        label: "Business".into(),
                    });
                    accounts.book.select(Kind::Codex, &project, WORK).unwrap();
                    for (id, plan, used) in [(PERSONAL, "plus", 92.), (WORK, "business", 21.)] {
                        let mut identity =
                            Identity::from_codex_usage_meta(Some(plan), Some(id)).unwrap();
                        identity.email = Some("fixture@example.invalid".into());
                        accounts
                            .identities
                            .insert((Kind::Codex, id.into()), identity);
                        let key =
                            crate::accounts::Key::new(Kind::Codex, accounts.profile(id), None);
                        accounts
                            .usage
                            .entry(key)
                            .or_default()
                            .complete(Ok(usage::Snapshot {
                                windows: vec![usage::Window {
                                    used_percent: used,
                                    minutes: 300,
                                    group: None,
                                    resets_at: None,
                                }],
                                updated_at: usage::now_ms(),
                                ..Default::default()
                            }));
                    }
                    cx.notify();
                });
                locked(&shell.store)
                    .unwrap()
                    .save_provider_accounts(&center.read(cx).book)
                    .unwrap();
                project
            })
            .unwrap();
        cx.run_until_parked();

        let (initial_sessions, initial_tabs) = window
            .update(cx, |shell, _, _| {
                (shell.sessions.len(), shell.workspace.tabs.len())
            })
            .unwrap();

        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1200.), px(800.)));

        // Manually view Codex usage while active chat is Claude.
        click(visual, "usage-provider-chip");
        click(visual, "usage-source-toggle");
        click(visual, "usage-source-1");
        visual.run_until_parked();
        visual.refresh().unwrap();

        // 1. Clicking the account row inside the usage panel opens the Codex account picker directly.
        click(visual, "usage-switch-account");
        assert!(visual.debug_bounds("picked-account-account-work").is_some());
        window
            .update(visual, |shell, _, _| {
                assert!(shell.settings.is_none(), "must not jump to Settings");
            })
            .unwrap();

        // Back arrow returns to usage details; dismissing via right edge of chip closes the popover.
        click(visual, "back-to-usage");
        assert!(visual.debug_bounds("usage-switch-account").is_some());
        window
            .update(visual, |shell, _, cx| {
                let footer = shell.usage_footer.read(cx);
                assert_eq!(footer.displayed_account_id(), Some(WORK));
                assert_eq!(footer.displayed_used_percent(), Some(21.));
            })
            .unwrap();
        let chip = visual.debug_bounds("usage-provider-chip").unwrap();
        visual.simulate_click(
            gpui::point(chip.right() - px(8.), chip.center().y),
            Default::default(),
        );
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("usage-switch-account").is_none());

        // 2. Clicking the purple Business badge in the bottom footer opens the Codex picker directly.
        click(visual, "usage-footer-codex-badge");
        assert!(visual.debug_bounds("picked-account-account-work").is_some());
        window
            .update(visual, |shell, _, _| {
                assert!(shell.settings.is_none(), "must not jump to Settings");
            })
            .unwrap();

        // 3. Selecting the Personal account actually switches the Codex project default & quota,
        // without changing, interrupting, or creating a new session for the active Claude chat.
        click(visual, "account-subtitle-default");
        visual.run_until_parked();
        visual.refresh().unwrap();
        window
            .update(visual, |shell, _, cx| {
                assert_eq!(shell.workspace.active, Some(claude_id));
                assert_eq!(shell.sessions.len(), initial_sessions);
                assert_eq!(shell.workspace.tabs.len(), initial_tabs);
                let active_view = shell.sessions[&claude_id].read(cx);
                assert_eq!(active_view.summary.provider, "claude");
                assert!(active_view.busy, "active non-Codex turn must not be interrupted");
                assert!(shell.settings.is_none());

                let center = crate::accounts::get(cx).unwrap();
                assert_eq!(
                    center.read(cx).book.selected(Kind::Codex, &project),
                    PERSONAL
                );
                let store = locked(&shell.store).unwrap();
                assert_eq!(
                    store
                        .provider_accounts()
                        .unwrap()
                        .selected(Kind::Codex, &project),
                    PERSONAL
                );
                let footer = shell.usage_footer.read(cx);
                assert_eq!(footer.kind(), Some(Kind::Codex));
                assert_eq!(footer.displayed_account_id(), Some(PERSONAL));
                assert_eq!(footer.displayed_used_percent(), Some(92.));
            })
            .unwrap();

        // Reopening via footer badge shows Personal selected and Manage still routes to Settings.
        click(visual, "usage-footer-codex-badge");
        assert!(visual.debug_bounds("picked-account-default").is_some());
        click(visual, "manage-provider-accounts");
        visual.run_until_parked();
        window
            .update(visual, |shell, _, _| {
                assert!(shell.settings.is_some());
            })
            .unwrap();
    }
}
