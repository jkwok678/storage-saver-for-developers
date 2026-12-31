//! Settings: connecting the accounts the AI Advisor uses, updating the app, and the disclaimer.

mod updates;

use gpui_kit::component::button::Button;
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::{
    App, Context, Entity, FontWeight, Role, Subscription, TestSupportExt as _, Window, div,
    prelude::*, px, rgb,
};

use crate::ai::{AiProviders, ProviderId, error_banner, style};
use crate::disclaimer;
use crate::paths::Os;
use crate::theme::palette;
use crate::updates::Updates;

pub struct SettingsView {
    providers: Entity<AiProviders>,
    updates: Entity<Updates>,
    _providers_changed: Subscription,
    _updates_changed: Subscription,
}

impl SettingsView {
    pub fn new(
        providers: Entity<AiProviders>,
        updates: Entity<Updates>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        providers.update(cx, |providers, cx| providers.refresh(cx));
        Self {
            _providers_changed: cx.observe(&providers, |_, _, cx| cx.notify()),
            _updates_changed: cx.observe(&updates, |_, _, cx| cx.notify()),
            providers,
            updates,
        }
    }

    fn heading(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(16.0))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .id("title")
                            .role(Role::Heading)
                            .aria_label("AI accounts")
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("AI accounts"),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "The AI Advisor uses your own Claude Code or Cursor subscription \
                                 through its command-line tool on this {}.",
                                Os::current().machine()
                            )),
                    ),
            )
            .child(
                Button::new("refresh")
                    .outline()
                    .small()
                    .label("Refresh")
                    .tooltip("Check the sign-in status again")
                    .disabled(self.providers.read(cx).busy().is_some())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.providers
                            .update(cx, |providers, cx| providers.refresh(cx));
                    })),
            )
    }

    fn account(&self, id: ProviderId, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let providers = self.providers.read(cx);
        div()
            .id(id.id())
            .test_support()
            .role(Role::ListItem)
            .aria_label(id.name())
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .py(px(10.0))
            .child(providers.status_dot(id))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(id.name()),
                    )
                    .child(
                        LiveRegion::new("status", providers.status_text(id))
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(cx.theme().muted_foreground),
                    ),
            )
            .children(self.button(id, cx))
    }

    /// Nothing while checking, or without the CLI.
    fn button(&self, id: ProviderId, cx: &mut Context<Self>) -> Option<Button> {
        let providers = self.providers.read(cx);
        if !providers.installed(id) {
            return None;
        }
        let connected = providers.connected(id);
        let label = match (connected, providers.busy() == Some(id)) {
            (true, false) => "Sign out",
            (true, true) => "Signing out…",
            (false, false) => "Connect",
            (false, true) => "Connecting…",
        };
        let locked = providers.busy().is_some();
        let button = Button::new("account").small();
        let button = if connected {
            button.outline().tooltip(format!(
                "Signs {} out on this {}, including in the terminal",
                id.name(),
                Os::current().machine()
            ))
        } else {
            style::primary(button, cx)
        };
        Some(
            button
                .label(label)
                .disabled(locked)
                .when(locked, |this| this.opacity(0.55))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.providers.update(cx, |providers, cx| {
                        if connected {
                            providers.disconnect(id, cx);
                        } else {
                            providers.connect(id, cx);
                        }
                    });
                })),
        )
    }
}

fn disclaimer_section(cx: &App) -> impl IntoElement + use<> {
    let text = disclaimer::full(Os::current());
    div()
        .id("disclaimer")
        .test_support()
        .role(Role::Region)
        .aria_label("Disclaimer")
        .mt(px(12.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .id("disclaimer-title")
                .role(Role::Heading)
                .aria_label("Disclaimer")
                .font_weight(FontWeight::SEMIBOLD)
                .child("Disclaimer"),
        )
        .child(
            div()
                .id("disclaimer-text")
                .role(Role::Paragraph)
                .aria_label(text.clone())
                .text_size(px(12.5))
                .text_color(cx.theme().muted_foreground)
                .child(text),
        )
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let [first, second] = ProviderId::ALL.map(|id| self.account(id, cx));
        let error = self.providers.read(cx).error().map(ToString::to_string);
        div()
            .id("settings")
            .role(Role::Region)
            .aria_label("Settings")
            .size_full()
            .overflow_hidden()
            .rounded(px(10.0))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .child(
                div().size_full().overflow_y_scrollbar().child(
                    div()
                        .px(px(22.0))
                        .py(px(20.0))
                        .max_w(px(604.0))
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(self.heading(cx))
                        .child(
                            div()
                                .id("accounts")
                                .role(Role::List)
                                .aria_label("AI accounts")
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(cx.theme().border)
                                .child(first)
                                .child(div().h(px(1.0)).bg(rgb(palette(cx).bar_border)))
                                .child(second),
                        )
                        .children(error.map(|error| error_banner(error, cx)))
                        .child(self.updates_section(cx))
                        .child(disclaimer_section(cx)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{TestAppContext, VisualTestContext};
    use storage_saver_core::ai::AiProviderStatus;

    use super::*;
    use crate::ai::tests::provider;
    use crate::test_support::{FakeBackend, open_view};
    use crate::updates::tests::FakeUpdates;

    fn open(
        providers: Vec<AiProviderStatus>,
        cx: &mut TestAppContext,
    ) -> (Entity<SettingsView>, &mut VisualTestContext) {
        open_with(providers, FakeUpdates::default(), cx)
    }

    pub fn open_with(
        providers: Vec<AiProviderStatus>,
        updates: FakeUpdates,
        cx: &mut TestAppContext,
    ) -> (Entity<SettingsView>, &mut VisualTestContext) {
        let backend = FakeBackend {
            providers,
            ..Default::default()
        };
        open_view(backend, "/", cx, |state, window, cx| {
            let backend = state.read(cx).backend();
            let providers = cx.new(|_| AiProviders::new(backend));
            let updates = cx.new(|cx| Updates::new(Arc::new(updates), state, cx));
            SettingsView::new(providers, updates, window, cx)
        })
    }

    /// The button beside `account`, without letting any background work run yet.
    fn button(account: &'static str, cx: &mut VisualTestContext) -> Option<(String, bool)> {
        cx.update(|window, cx| {
            window.render_frame(cx);
            let button = window.within(account).try_find("account")?;
            Some((
                button.label()?.to_string(),
                button.disabled().unwrap_or(false),
            ))
        })
    }

    fn click(account: &'static str, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.within(account).click("account", cx);
        });
    }

    fn is(label: &str, disabled: bool) -> Option<(String, bool)> {
        Some((label.to_string(), disabled))
    }

    #[gpui_kit::test]
    fn the_disclaimer_is_shown(cx: &mut TestAppContext) {
        let (_, cx) = open(vec![], cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("disclaimer").is_some());
        });
    }

    #[gpui_kit::test]
    fn accounts_sign_in_and_out(cx: &mut TestAppContext) {
        let (_, cx) = open(
            vec![provider("claude", true), provider("cursor", false)],
            cx,
        );
        assert_eq!(button("claude", cx), is("Sign out", false));
        assert_eq!(button("cursor", cx), is("Connect", false));

        click("cursor", cx);
        assert_eq!(button("cursor", cx), is("Connecting…", true));
        assert_eq!(button("claude", cx), is("Sign out", true));
        cx.run_until_parked();
        assert_eq!(button("cursor", cx), is("Sign out", false));

        click("claude", cx);
        assert_eq!(button("claude", cx), is("Signing out…", true));
        cx.run_until_parked();
        assert_eq!(button("claude", cx), is("Connect", false));
    }

    #[gpui_kit::test]
    fn no_account_button_while_checking_or_without_the_cli(cx: &mut TestAppContext) {
        let missing = AiProviderStatus {
            installed: false,
            ..provider("cursor", false)
        };
        let (view, cx) = open(vec![provider("claude", false), missing], cx);
        assert_eq!(button("claude", cx), is("Connect", false));
        assert_eq!(button("cursor", cx), None);

        view.update(cx, |view, cx| {
            let backend = Arc::new(FakeBackend::default());
            view.providers
                .update(cx, |providers, _| *providers = AiProviders::new(backend));
            cx.notify();
        });
        assert_eq!(button("claude", cx), None);
    }

    #[gpui_kit::test]
    fn a_failed_sign_in_is_shown_until_refreshed(cx: &mut TestAppContext) {
        let (view, cx) = open(vec![], cx);
        // The backend knows no such provider.
        view.update(cx, |view, cx| {
            view.providers.update(cx, |providers, cx| {
                providers.connect(ProviderId::Claude, cx)
            });
        });
        cx.run_until_parked();
        let shown = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| view.providers.read(cx).error().is_some())
        };
        assert!(shown(cx));
        cx.update(|window, cx| window.click("refresh", cx));
        assert!(!shown(cx));
    }
}
