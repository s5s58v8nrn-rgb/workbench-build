use super::*;
use monocode_core::accounts::Profile;

/// A billing source, not a model choice. Pi's OAuth accounts are independent
/// of the native CLIs, even when their model names are identical.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Native(Kind),
    PiCodex,
    PiAnthropic,
    /// Pi's local bridge to `agy`. A refresh confirms the route first.
    PiAntigravity,
    /// An API key or a ChatGPT sign-in. Neither has a usage report, so this
    /// source only explains itself and is never offered for viewing.
    PiOpenai,
}

impl Source {
    const ALL: [Self; 7] = [
        Self::Native(Kind::Codex),
        Self::Native(Kind::Claude),
        Self::Native(Kind::Antigravity),
        Self::PiCodex,
        Self::PiAnthropic,
        Self::Native(Kind::OpenCode),
        Self::Native(Kind::Devin),
    ];

    pub(super) fn for_model(kind: Kind, model: Option<&str>) -> Option<Self> {
        let model = model.unwrap_or_default().trim();
        match kind {
            Kind::Pi => {
                let (provider, id) = model.strip_prefix("pi:").unwrap_or(model).split_once('/')?;
                if id.trim().is_empty() {
                    return None;
                }
                match provider.trim().to_ascii_lowercase().as_str() {
                    "anthropic" => Some(Self::PiAnthropic),
                    "openai-codex" => Some(Self::PiCodex),
                    "antigravity" => Some(Self::PiAntigravity),
                    "openai" => Some(Self::PiOpenai),
                    // This bridge invokes the Claude Code CLI. It does not use
                    // Pi's Anthropic OAuth or MonoCode's project profile.
                    "claude-code" => Some(Self::Native(Kind::Claude)),
                    _ => None,
                }
            }
            Kind::OpenCode => {
                let model = model.strip_prefix("opencode:").unwrap_or(model);
                // The only usage endpoint available here is OpenCode Go, not
                // arbitrary third-party accounts behind the OpenCode harness.
                model
                    .strip_prefix("opencode-go/")
                    .filter(|id| !id.trim().is_empty())
                    .map(|_| Self::Native(kind))
            }
            Kind::Claude | Kind::Codex | Kind::Antigravity | Kind::Devin => {
                Some(Self::Native(kind))
            }
            _ => None,
        }
    }

    fn kind(self) -> Kind {
        match self {
            Self::Native(kind) => kind,
            Self::PiCodex | Self::PiAnthropic | Self::PiAntigravity | Self::PiOpenai => Kind::Pi,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::PiCodex => "Pi · OpenAI Codex",
            Self::PiAnthropic => "Pi · Anthropic",
            Self::PiAntigravity => "Pi · Antigravity",
            Self::PiOpenai => "Pi · OpenAI",
            Self::Native(Kind::OpenCode) => "OpenCode Go",
            Self::Native(kind) => kind.label(),
        }
    }

    pub(super) fn key(self, harness: Kind, profile: Profile) -> Key {
        let kind = self.kind();
        let profile = if kind == harness && monocode_core::accounts::supports_profiles(kind) {
            profile
        } else {
            Profile::default()
        };
        let model = match self {
            Self::PiCodex => Some("openai-codex/"),
            Self::PiAnthropic => Some("anthropic/"),
            Self::PiAntigravity => Some("antigravity/"),
            Self::PiOpenai => Some("openai/"),
            Self::Native(_) => None,
        };
        Key::new(kind, profile, model)
    }
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Follow {
    pub harness: Option<Kind>,
    pub key: Option<Key>,
    pub group: Option<AgyGroup>,
    pub pending: bool,
}

impl Follow {
    pub(super) fn new(
        harness: Option<Kind>,
        profile: Profile,
        model: Option<&str>,
        name: Option<&str>,
    ) -> Self {
        let key = harness.and_then(|kind| usage_key(kind, &profile, model));
        Self {
            group: key
                .as_ref()
                .filter(|key| key.meter() == Kind::Antigravity)
                .and_then(|_| AgyGroup::for_model(model, name)),
            harness,
            key,
            pending: false,
        }
    }
}

impl UsageFooter {
    pub(super) fn displayed_key(&self, cx: &App) -> Option<Key> {
        if self.is_remote() {
            return None;
        }
        let Some(source) = self.manual else {
            return self.follow.key.clone();
        };
        let kind = source.kind();
        if self.follow.pending && self.follow.harness == Some(kind) {
            return None;
        }
        // A pinned provider still follows that provider's actual session
        // account, or its project selection while a different agent is active.
        let profile = self
            .follow
            .key
            .as_ref()
            .filter(|key| self.follow.harness == Some(kind) && key.kind == kind)
            .map(|key| key.profile.clone())
            .or_else(|| crate::accounts::get(cx).map(|c| c.read(cx).selected(kind, &self.project)))
            .unwrap_or_default();
        let mut key = source.key(kind, profile);
        if kind == Kind::Pi {
            if let Some(active) = &self.follow.key
                && active.kind == kind
                && active.billing == key.billing
            {
                return Some(active.clone());
            }
            key.bind_pi(&self.project, None);
        }
        Some(key)
    }

    pub(super) fn display_name(&self) -> &'static str {
        match self.key.as_ref() {
            Some(key)
                if self.manual.is_none()
                    && self.follow.harness == Some(Kind::Pi)
                    && key.kind == Kind::Claude =>
            {
                "Pi · Claude Code"
            }
            Some(key) if key.kind == Kind::Pi && key.billing == "anthropic" => {
                Source::PiAnthropic.label()
            }
            Some(key) if key.kind == Kind::Pi && key.billing == "openai-codex" => {
                Source::PiCodex.label()
            }
            Some(key) if key.kind == Kind::Pi && key.billing == "antigravity" => {
                Source::PiAntigravity.label()
            }
            Some(key) if key.kind == Kind::Pi && key.billing == "openai" => {
                Source::PiOpenai.label()
            }
            Some(key) => Source::Native(key.kind).label(),
            None => self
                .follow
                .harness
                .map(Kind::label)
                .unwrap_or_else(|| t("usage.provider_usage")),
        }
    }

    pub(super) fn choose_source(&mut self, source: Option<Source>, cx: &mut Context<Self>) {
        self.manual = source;
        self.choosing = false;
        self.show_accounts = false;
        self.confirm_reset = None;
        self.rebind(cx);
        self.open_details(cx);
        cx.notify();
    }

    fn source_button(
        &self,
        index: usize,
        source: Option<Source>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.manual == source;
        let label = source
            .map(Source::label)
            .unwrap_or_else(|| t("usage.follow_model"));
        div()
            .id(("usage-source", index))
            .debug_selector(move || format!("usage-source-{index}"))
            .role(Role::Button)
            .aria_label(label)
            .focusable()
            .tab_index(0)
            .flex()
            .items_center()
            .gap_2()
            .h_7()
            .px_2()
            .rounded_md()
            .text_size(px(11.))
            .text_color(content(if selected { 1. } else { 0.75 }))
            .when(selected, |d| d.bg(content(0.08)))
            .cursor_pointer()
            .hover(|s| s.bg(content(0.12)))
            .when_some(source, |d, src| {
                d.child(provider_icon(src.kind().id(), 14.))
            })
            .child(div().flex_1().child(label))
            .when(selected, |d| d.child(icon("check", 12.)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.choose_source(source, cx);
                window.focus(&this.details, cx);
            }))
            .on_key_down(
                cx.listener(move |this, e: &gpui::KeyDownEvent, window, cx| {
                    if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        this.choose_source(source, cx);
                        window.focus(&this.details, cx);
                    }
                }),
            )
    }

    pub(super) fn selector(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mode = if self.manual.is_some() {
            t("usage.view_only")
        } else {
            t("usage.follow_model")
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pb_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("usage-source-toggle")
                            .flex_1()
                            .min_w_0()
                            .debug_selector(|| "usage-source-toggle".into())
                            .role(Role::Button)
                            .aria_label(t("usage.choose_source"))
                            .focusable()
                            .tab_index(0)
                            .flex()
                            .items_center()
                            .gap_2()
                            .h_7()
                            .px_2()
                            .rounded_md()
                            .bg(content(0.05))
                            .text_size(px(11.))
                            .text_color(content(0.7))
                            .cursor_pointer()
                            .hover(|s| s.bg(content(0.1)))
                            .child(mode)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .justify_end()
                                    .text_color(content(1.))
                                    .child(div().truncate().child(self.display_name())),
                            )
                            .child(icon(
                                if self.choosing {
                                    "chevron-up"
                                } else {
                                    "chevron-down"
                                },
                                12.,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_sources(cx)))
                            .on_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, _, cx| {
                                if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                                    cx.stop_propagation();
                                    this.toggle_sources(cx);
                                }
                            })),
                    )
                    .when(self.manual.is_some() && !self.choosing, |d| {
                        d.child(self.source_button(0, None, cx).w(px(88.)).bg(content(0.06)))
                    }),
            )
            .when(self.choosing, |d| {
                d.child(self.source_button(0, None, cx))
                    .children(
                        Source::ALL
                            .into_iter()
                            .enumerate()
                            .map(|(i, source)| self.source_button(i + 1, Some(source), cx)),
                    )
                    .child(
                        div()
                            .px_2()
                            .pt_1()
                            .text_size(px(10.))
                            .text_color(content(0.55))
                            .child(t("usage.view_hint")),
                    )
            })
    }

    pub(super) fn toggle_sources(&mut self, cx: &mut Context<Self>) {
        self.choosing = !self.choosing;
        self.confirm_reset = None;
        cx.notify();
    }
}
