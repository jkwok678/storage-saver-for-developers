use std::sync::Arc;

use gpui_kit::component::input::TextareaState;
use gpui_kit::test::{ClickOptions, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, ElementId, Entity, EntityInputHandler as _, ScrollDelta, TestAppContext,
    VisualTestContext, point, px, size,
};
use storage_saver_core::ai::{AiModel, AiProviderStatus, AiQuery, AiQueryEvent, AiRecommendation};
use storage_saver_core::scan::{DiskSummary, TrashOutcome};

use super::chat::{Author, Outcome};
use super::panel::AiAdvisorPanel;
use super::providers::{AiProviders, ProviderId};
use super::trash::CardId;
use crate::paths::Os;
use crate::state::{AppEvent, AppState};
use crate::test_support::{FakeBackend, open_view};

pub fn provider(id: &str, connected: bool) -> AiProviderStatus {
    AiProviderStatus {
        id: id.into(),
        name: id.into(),
        installed: true,
        connected,
        account: connected.then(|| "me@example.com".into()),
        detail: None,
    }
}

/// Nothing here exists, so revealing it only reports an error.
const CACHE: &str = "/no-such-folder/cache";
const FILM: &str = "/no-such-folder/film.mov";

fn rec(path: &str) -> AiRecommendation {
    AiRecommendation {
        path: path.into(),
        name: path.rsplit('/').next().unwrap().into(),
        is_dir: false,
        bytes: Some(2048),
        safety: "safe".into(),
        reason: "Rebuilt on demand".into(),
        exists: true,
    }
}

fn done(answer: &str, recommendations: Vec<AiRecommendation>) -> AiQueryEvent {
    AiQueryEvent::Done {
        answer: answer.into(),
        recommendations,
    }
}

fn trashed_ok() -> TrashOutcome {
    TrashOutcome {
        original_path: CACHE.into(),
        trash_path: "/.Trash/cache".into(),
        freed_bytes: 2048,
        put_back: true,
    }
}

/// Signed in to Claude Code, which recommends two items.
fn sample() -> FakeBackend {
    FakeBackend {
        summary: Some(DiskSummary {
            total: 1000,
            available: 250,
            used: 750,
        }),
        providers: vec![provider("claude", true), provider("cursor", false)],
        models: vec![AiModel {
            id: "opus".into(),
            label: "Opus".into(),
        }],
        answer: vec![done("Answer", vec![rec(CACHE), rec(FILM)])],
        trash: Some(trashed_ok()),
        ..Default::default()
    }
}

struct Fixture<'a> {
    backend: Arc<FakeBackend>,
    panel: Entity<AiAdvisorPanel>,
    state: Entity<AppState>,
    providers: Entity<AiProviders>,
    cx: &'a mut VisualTestContext,
}

fn open(backend: FakeBackend, cx: &mut TestAppContext) -> Fixture<'_> {
    let backend = Arc::new(backend);
    let (mut app, mut accounts) = (None, None);
    let (panel, cx) = open_view(
        backend.clone(),
        "/no-such-folder",
        cx,
        |state, window, cx| {
            let backend = state.read(cx).backend();
            let providers = cx.new(|_| AiProviders::new(backend));
            (app, accounts) = (Some(state.clone()), Some(providers.clone()));
            AiAdvisorPanel::new(state, providers, window, cx)
        },
    );
    cx.simulate_resize(size(px(1200.0), px(1000.0)));
    cx.run_until_parked();
    Fixture {
        backend,
        panel,
        state: app.unwrap(),
        providers: accounts.unwrap(),
        cx,
    }
}

impl Fixture<'_> {
    /// Sends without letting any background work run yet.
    fn start(&mut self, prompt: &str) {
        self.panel
            .update_in(self.cx, |panel, window, cx| panel.send(prompt, window, cx));
    }

    fn send(&mut self, prompt: &str) {
        self.start(prompt);
        self.cx.run_until_parked();
    }

    /// Asks as another part of the app does.
    fn ask(&mut self, prompt: &str) {
        self.panel
            .update_in(self.cx, |panel, window, cx| panel.ask(prompt, window, cx));
        self.cx.run_until_parked();
    }

    /// What is in the box.
    fn draft(&self) -> String {
        self.input()
            .read_with(self.cx, |input, _| input.value().to_string())
    }

    /// Clicks without letting any background work run yet.
    fn click(&mut self, id: impl Into<ElementId>) {
        let id = id.into();
        self.cx.update(|window, cx| window.click(id, cx));
    }

    fn click_card(&mut self, card: usize, id: &'static str, clicks: usize) {
        self.cx.update(|window, cx| {
            window.render_frame(cx);
            window.within(("card", card)).click_with_options(
                id,
                ClickOptions::new().with_count(clicks),
                cx,
            );
        });
    }

    fn on_card(&mut self, card: usize, id: &'static str) -> bool {
        self.cx.update(|window, cx| {
            window.render_frame(cx);
            window.within(("card", card)).try_find(id).is_some()
        })
    }

    /// Whether `path`'s card shows an error.
    fn failed(&self, path: &str) -> bool {
        self.panel.read_with(self.cx, |panel, cx| {
            panel.trash.read(cx).error(path).is_some()
        })
    }

    /// Whether `path`'s card shows it as moved, and how to restore it.
    fn moved(&self, path: &str) -> (bool, bool) {
        self.panel.read_with(self.cx, |panel, cx| {
            let trash = panel.trash.read(cx);
            (trash.is_moved(path), trash.outcome(path).is_some())
        })
    }

    fn press(&mut self, keys: &str) {
        for key in keys.split(' ') {
            self.cx.update(|window, cx| window.press(key, cx));
        }
    }

    fn shows(&mut self, label: &str) -> bool {
        self.cx.update(|window, cx| {
            window.render_frame(cx);
            !window.find_all_by_label(label).is_empty()
        })
    }

    fn trashed(&self) -> Vec<String> {
        self.backend.trashed.lock().unwrap().clone()
    }

    fn last_query(&self) -> AiQuery {
        self.backend.queries.lock().unwrap().last().unwrap().clone()
    }

    fn input(&self) -> Entity<TextareaState> {
        self.panel
            .read_with(self.cx, |panel, cx| panel.composer.read(cx).input.clone())
    }

    /// Focuses the box and writes `text` in it.
    fn write(&mut self, text: &str) {
        self.input().update_in(self.cx, |input, window, cx| {
            input.focus(window, cx);
        });
        self.cx.update(|window, cx| {
            window.render_frame(cx);
            window.input(text, cx);
        });
    }

    fn written(&self) -> String {
        self.input()
            .read_with(self.cx, |input, _| input.value().to_string())
    }

    /// The content of each message, and how it ended.
    fn messages(&self) -> Vec<(String, Option<Outcome>)> {
        self.panel.read_with(self.cx, |panel, cx| {
            let messages = &panel.chat.read(cx).messages;
            messages
                .iter()
                .map(|message| {
                    let outcome = match &message.author {
                        Author::User => None,
                        Author::Assistant { outcome, .. } => *outcome,
                    };
                    (message.content.clone(), outcome)
                })
                .collect()
        })
    }
}

mod trash_flow {
    use super::*;

    #[gpui_kit::test]
    fn a_reply_alone_moves_nothing(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("What can go?");
        assert!(test.on_card(0, "ask") && test.on_card(1, "ask"));
        assert!(!test.on_card(0, "confirm") && !test.on_card(1, "confirm"));
        assert!(test.trashed().is_empty());
    }

    #[gpui_kit::test]
    fn an_item_moves_once_it_is_confirmed(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = events.clone();
        let state = test.state.clone();
        test.cx.update(|_, cx| {
            cx.subscribe(&state, move |_, event, _| {
                seen.lock().unwrap().push(event.clone())
            })
            .detach();
        });
        test.send("What can go?");

        test.click_card(0, "ask", 1);
        test.cx.run_until_parked();
        assert!(test.trashed().is_empty(), "asking is not moving");
        assert!(!test.on_card(1, "confirm"), "only one card asks");
        assert!(test.on_card(0, "reminder"));

        test.click_card(0, "confirm", 1);
        test.cx.run_until_parked();
        assert_eq!(test.trashed(), [CACHE]);
        assert!(!test.on_card(0, "ask") && !test.on_card(0, "confirm"));
        assert_eq!(test.moved(CACHE), (true, true));
        assert!(test.on_card(1, "ask"), "the other item is untouched");
        assert_eq!(
            *events.lock().unwrap(),
            [AppEvent::Trashed(CACHE.into()), AppEvent::FolderChanged]
        );
    }

    #[gpui_kit::test]
    fn clicking_again_while_it_moves_does_nothing(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("What can go?");
        test.click_card(0, "ask", 1);
        // The move does not start until the background work runs.
        for _ in 0..3 {
            test.click_card(0, "confirm", 1);
        }
        assert!(test.shows("Moving…"));
        test.click_card(0, "cancel", 1);
        test.click_card(1, "ask", 1);
        assert!(!test.on_card(1, "confirm"), "one item at a time");
        assert!(test.shows("Moving…"), "too late to cancel");
        // Not only because the buttons are disabled.
        test.panel.update(test.cx, |panel, cx| {
            let card = CardId {
                message: 1,
                path: CACHE.into(),
            };
            panel.trash.update(cx, |trash, cx| {
                assert!(trash.is_prompting(&card));
                trash.confirm(&card, cx);
            });
        });
        test.cx.run_until_parked();
        assert_eq!(test.trashed(), [CACHE]);
    }

    #[gpui_kit::test]
    fn a_double_click_never_confirms(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("What can go?");
        // Its second click may land on the prompt that the first one opened.
        test.cx.update(|window, cx| {
            window.render_frame(cx);
            let ask = window.within(("card", 0usize)).find("ask").bounds();
            for x in 0..=20 {
                let at = point(
                    ask.left() + ask.size.width * (x as f32 / 20.0),
                    ask.center().y,
                );
                for count in 1..=2 {
                    for event in [
                        gpui_kit::PlatformInput::MouseDown(gpui_kit::MouseDownEvent {
                            position: at,
                            click_count: count,
                            ..Default::default()
                        }),
                        gpui_kit::PlatformInput::MouseUp(gpui_kit::MouseUpEvent {
                            position: at,
                            click_count: count,
                            ..Default::default()
                        }),
                    ] {
                        window.dispatch_event(event, cx);
                        window.render_frame(cx);
                    }
                }
                let trash = window.within(("card", 0usize)).try_find("cancel");
                if trash.is_some() {
                    window.within(("card", 0usize)).click("cancel", cx);
                }
            }
        });
        test.cx.run_until_parked();
        assert!(test.trashed().is_empty());

        // On the prompt itself, only its first click counts.
        test.click_card(0, "ask", 1);
        test.click_card(0, "confirm", 2);
        test.cx.run_until_parked();
        assert_eq!(test.trashed(), [CACHE]);
    }

    #[gpui_kit::test]
    fn the_keyboard_lands_on_cancel_first(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("What can go?");
        let trash = test
            .panel
            .read_with(test.cx, |panel, _| panel.trash.clone());
        // Opens and closes once, so the button has the handle that gets focus back.
        test.click_card(0, "ask", 1);
        test.click_card(0, "cancel", 1);
        trash.update_in(test.cx, |trash, window, cx| {
            trash.ask_focus.focus(window, cx)
        });

        test.press("enter");
        assert!(test.on_card(0, "confirm"));
        // Pressing the same key again gives up instead of confirming.
        test.press("enter");
        assert!(!test.on_card(0, "confirm") && test.on_card(0, "ask"));
        test.cx.run_until_parked();
        assert!(test.trashed().is_empty());

        // The button that moves it comes just before Cancel.
        test.press("enter shift-tab enter enter space");
        test.cx.run_until_parked();
        assert_eq!(test.trashed(), [CACHE]);
        assert_eq!(test.moved(CACHE), (true, true));
    }

    #[gpui_kit::test]
    fn an_answer_counts_only_for_the_open_prompt(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("What can go?");
        let trash = test
            .panel
            .read_with(test.cx, |panel, _| panel.trash.clone());
        let card = |message, path: &str| CardId {
            message,
            path: path.into(),
        };
        trash.update(test.cx, |trash, cx| {
            trash.confirm(&card(1, CACHE), cx);
            trash.ask(card(1, CACHE), cx);
            // Another path, and the same path in another reply.
            trash.confirm(&card(1, FILM), cx);
            trash.confirm(&card(3, CACHE), cx);
            trash.cancel(cx);
            trash.confirm(&card(1, CACHE), cx);
            // Asking about another item withdraws the first question.
            trash.ask(card(1, CACHE), cx);
            trash.ask(card(1, FILM), cx);
            trash.confirm(&card(1, CACHE), cx);
        });
        test.cx.run_until_parked();
        assert!(test.trashed().is_empty());
    }

    #[gpui_kit::test]
    fn clearing_the_conversation_withdraws_the_question(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("What can go?");
        test.click_card(0, "ask", 1);
        test.click("clear");
        test.send("Again?");
        assert!(test.on_card(0, "ask") && !test.on_card(0, "confirm"));
        assert!(test.trashed().is_empty());
    }

    #[gpui_kit::test]
    fn a_failure_is_shown_and_can_be_tried_again(cx: &mut TestAppContext) {
        let backend = FakeBackend {
            trash: None,
            ..sample()
        };
        let mut test = open(backend, cx);
        test.send("What can go?");
        test.click_card(0, "ask", 1);
        test.click_card(0, "confirm", 1);
        test.cx.run_until_parked();
        assert!(test.failed(CACHE) && !test.failed(FILM));
        assert!(test.on_card(0, "confirm"));
        assert_eq!(test.trashed().len(), 1, "not tried again by itself");

        test.click_card(0, "confirm", 1);
        test.cx.run_until_parked();
        assert_eq!(test.trashed(), [CACHE, CACHE]);

        // Asking again starts without the old error.
        test.click_card(0, "cancel", 1);
        test.click_card(0, "ask", 1);
        assert!(!test.failed(CACHE));
    }

    #[gpui_kit::test]
    fn a_trashed_folder_takes_what_is_inside_along(cx: &mut TestAppContext) {
        let backend = FakeBackend {
            answer: vec![done("", vec![rec("/no-such-folder"), rec(CACHE)])],
            ..sample()
        };
        let mut test = open(backend, cx);
        test.send("What can go?");
        test.click_card(0, "ask", 1);
        test.click_card(0, "confirm", 1);
        test.cx.run_until_parked();
        assert!(!test.on_card(1, "ask"));
        // Only the folder itself can be put back.
        assert_eq!(test.moved("/no-such-folder"), (true, true));
        assert_eq!(test.moved(CACHE), (true, false));
        // The folder being viewed went with it.
        test.state.read_with(test.cx, |state, _| {
            assert_eq!(state.path(), Os::current().parent_path("/no-such-folder"));
        });
    }

    #[gpui_kit::test]
    fn a_missing_item_offers_nothing(cx: &mut TestAppContext) {
        let missing = AiRecommendation {
            exists: false,
            ..rec(CACHE)
        };
        let backend = FakeBackend {
            answer: vec![done("", vec![missing])],
            ..sample()
        };
        let mut test = open(backend, cx);
        test.send("What can go?");
        assert!(!test.on_card(0, "ask") && !test.on_card(0, "reveal"));
    }

    #[gpui_kit::test]
    fn an_item_that_cannot_be_revealed_says_so(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        // The check reads the disk.
        test.cx.executor().allow_parking();
        test.send("What can go?");
        test.click_card(0, "reveal", 1);
        test.cx.run_until_parked();
        assert!(test.failed(CACHE));
        assert!(test.trashed().is_empty());
    }
}

mod conversation {
    use super::*;

    #[gpui_kit::test]
    fn a_question_goes_with_the_folder_and_model(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        let picker = test
            .panel
            .read_with(test.cx, |panel, _| panel.picker.clone());
        picker.update(test.cx, |picker, cx| {
            picker.pick_model("opus".into(), cx);
            picker.pick_effort("Medium".into(), cx);
        });
        test.start("  What can go?  ");
        let status = |test: &Fixture| {
            test.panel
                .read_with(test.cx, |panel, cx| panel.chat.read(cx).status.is_some())
        };
        assert!(status(&test));
        test.cx.run_until_parked();

        let query = test.last_query();
        assert_eq!(query.provider, "claude");
        assert_eq!(query.prompt, "What can go?");
        assert_eq!(query.current_path.as_deref(), Some("/no-such-folder"));
        assert_eq!(query.model.as_deref(), Some("opus"));
        assert_eq!(query.effort.as_deref(), Some("medium"));
        assert!(query.history.is_empty());
        assert_eq!(
            test.messages(),
            [("What can go?".into(), None), ("Answer".into(), None)]
        );
        assert!(!status(&test));
        assert!(test.shows("Claude Code · Opus · Medium"));
    }

    #[gpui_kit::test]
    fn failed_and_stopped_replies_are_not_history(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("first");
        test.start("second");
        test.click("stop");
        test.cx.run_until_parked();
        assert_eq!(*test.backend.ai_stops.lock().unwrap(), 1);
        assert_eq!(
            test.messages()[3],
            (String::new(), Some(Outcome::Stopped)),
            "nothing arrives after a stop"
        );

        *test.backend.ai_error.lock().unwrap() = Some("Rate limited".into());
        test.send("third");
        // What had arrived before the failure stays.
        assert_eq!(test.messages()[5], ("Answer".into(), Some(Outcome::Failed)));

        *test.backend.ai_error.lock().unwrap() = None;
        test.send("fourth");
        let history: Vec<_> = test
            .last_query()
            .history
            .into_iter()
            .map(|turn| (turn.role, turn.content))
            .collect();
        let turn = |role: &str, content: &str| (role.to_string(), content.to_string());
        assert_eq!(
            history,
            [
                turn("user", "first"),
                turn("assistant", "Answer"),
                turn("user", "second"),
                turn("user", "third"),
            ]
        );
    }

    #[gpui_kit::test]
    fn a_failure_says_who_could_not_be_asked(cx: &mut TestAppContext) {
        let backend = FakeBackend {
            answer: vec![],
            providers: vec![provider("claude", false)],
            ..sample()
        };
        *backend.ai_error.lock().unwrap() = Some("Not logged in".into());
        let mut test = open(backend, cx);
        test.send("Hi");
        assert_eq!(
            test.messages()[1].0,
            "Could not query Claude Code: Not logged in"
        );
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let panel = test.panel.clone();
        test.cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event, _| seen.lock().unwrap().push(*event))
                .detach();
        });
        test.click("sign-in");
        assert_eq!(
            *asked.lock().unwrap(),
            [crate::ai::AiPanelEvent::OpenSettings]
        );
    }

    #[gpui_kit::test]
    fn only_one_question_is_asked_at_a_time(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.send("   ");
        assert!(test.messages().is_empty());
        test.start("one");
        test.start("two");
        test.cx.run_until_parked();
        assert_eq!(test.backend.queries.lock().unwrap().len(), 1);
    }

    #[gpui_kit::test]
    fn dropping_the_chat_stops_a_running_reply(cx: &mut TestAppContext) {
        let backend = Arc::new(sample());
        let chat = cx.new(|cx| crate::ai::chat::Chat::new(backend.clone(), cx));
        let ask = crate::ai::chat::Ask {
            provider: "claude",
            provider_name: "Claude Code",
            model_label: None,
            model: None,
            effort: None,
            current_path: "/".into(),
        };
        chat.update(cx, |chat, cx| assert!(chat.send("Go", ask, cx)));
        drop(chat);
        // Entities are released at the end of an update.
        cx.update(|_| {});
        let stops = *backend.ai_stops.lock().unwrap();
        assert_eq!(stops, 1);
    }

    #[gpui_kit::test]
    fn a_suggested_question_is_sent_by_clicking_it(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.click(("prompt", 0usize));
        test.cx.run_until_parked();
        assert_eq!(
            test.last_query().prompt,
            "What developer or temp files can I clean up first?"
        );
        test.click("clear");
        assert!(test.messages().is_empty());
    }

    #[gpui_kit::test]
    fn enter_sends_and_shift_enter_adds_a_line(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.write("one");
        test.press("shift-enter");
        test.write("two");
        assert_eq!(test.written(), "one\ntwo");
        assert!(test.messages().is_empty());
        test.press("enter");
        assert_eq!(test.written(), "");
        test.cx.run_until_parked();
        assert_eq!(test.last_query().prompt, "one\ntwo");
    }

    #[gpui_kit::test]
    fn enter_does_not_send_while_composing(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        test.write("");
        let input = test.input();
        input.update_in(test.cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "かん", None, window, cx);
        });
        test.press("enter");
        test.cx.run_until_parked();
        assert!(test.messages().is_empty());

        input.update_in(test.cx, |input, window, cx| input.unmark_text(window, cx));
        test.press("enter");
        test.cx.run_until_parked();
        assert_eq!(test.last_query().prompt, "かん");
    }

    #[gpui_kit::test]
    fn new_messages_scroll_into_view(cx: &mut TestAppContext) {
        // Long enough to be parsed in the background, after it is first drawn.
        let long = "A line of the answer.\n\n".repeat(400);
        let backend = FakeBackend {
            answer: vec![done(&long, vec![])],
            ..sample()
        };
        let mut test = open(backend, cx);
        let at_end = |test: &mut Fixture| {
            for _ in 0..3 {
                test.cx.update(|window, cx| window.render_frame(cx));
                test.cx.run_until_parked();
            }
            test.panel.read_with(test.cx, |panel, _| {
                let (max, at) = (panel.scroll.max_offset().y, panel.scroll.offset().y);
                assert!(max > px(5000.0), "{max:?}");
                (max + at).abs() < px(2.0)
            })
        };
        test.send("one");
        assert!(at_end(&mut test));

        // Reading further up is left alone until something new arrives.
        test.cx.update(|window, cx| {
            let up = ScrollDelta::Pixels(point(px(0.0), px(500.0)));
            window.scroll("conversation", up, cx);
        });
        assert!(!at_end(&mut test));
        test.write("typing does not scroll");
        assert!(!at_end(&mut test));
        test.send("two");
        assert!(at_end(&mut test));
    }

    #[gpui_kit::test]
    fn only_web_links_in_a_reply_are_links(cx: &mut TestAppContext) {
        let backend = FakeBackend {
            answer: vec![done(
                "[web](https://example.com) and [app](file:///Applications/Calculator.app) \
                 ![secret](https://example.com/a.png?q=1)",
                vec![],
            )],
            ..sample()
        };
        let mut test = open(backend, cx);
        test.send("Hi");
        // Clicks all over the reply. The last link it would open is not the web one.
        test.cx.update(|window, cx| {
            window.render_frame(cx);
            let reply = window.find(("message", 1usize)).bounds();
            let mut y = reply.top();
            while y < reply.bottom() {
                let mut x = reply.left() + px(4.0);
                while x < reply.right() {
                    window.click_at(("message", 1usize), point(x, y) - reply.origin, cx);
                    x += px(12.0);
                }
                y += px(8.0);
            }
        });
        let opened = test.cx.opened_url();
        assert_eq!(opened.as_deref(), Some("https://example.com"));
    }
}

mod accounts {
    use super::*;

    fn selected(test: &Fixture) -> ProviderId {
        test.panel
            .read_with(test.cx, |panel, cx| panel.picker.read(cx).provider())
    }

    #[gpui_kit::test]
    fn starts_on_a_signed_in_provider_and_keeps_the_users_choice(cx: &mut TestAppContext) {
        let backend = FakeBackend {
            providers: vec![provider("claude", false), provider("cursor", true)],
            ..sample()
        };
        let mut test = open(backend, cx);
        assert_eq!(selected(&test), ProviderId::Cursor);
        assert!(test.shows("Manage accounts"));

        test.click("claude");
        assert_eq!(selected(&test), ProviderId::Claude);
        assert!(test.shows("Connect in Settings"));
        test.providers
            .update(test.cx, |providers, cx| providers.refresh(cx));
        test.cx.run_until_parked();
        assert_eq!(selected(&test), ProviderId::Claude);
    }

    #[gpui_kit::test]
    fn models_are_listed_once_signed_in(cx: &mut TestAppContext) {
        let test = open(sample(), cx);
        let picker = test
            .panel
            .read_with(test.cx, |panel, _| panel.picker.clone());
        picker.update(test.cx, |picker, cx| {
            assert_eq!(picker.models().len(), 2);
            assert_eq!(picker.model(cx).unwrap().key, "default");
            assert_eq!(picker.reply_label(cx), None);
            picker.pick_effort("High".into(), cx);
            picker.pick_model("opus".into(), cx);
            assert_eq!(picker.effort(cx).unwrap().effort, Some("high"));
            assert_eq!(picker.reply_label(cx).as_deref(), Some("Opus · High"));

            // Each provider has its own pick, and Cursor is signed out.
            picker.set_provider(ProviderId::Cursor, cx);
            assert!(picker.models().is_empty());
            assert_eq!(picker.placeholder(cx), "Default");
            picker.set_provider(ProviderId::Claude, cx);
            assert_eq!(picker.model(cx).unwrap().key, "opus");
        });
    }

    #[gpui_kit::test]
    fn a_failed_model_list_is_tried_again_on_the_next_visit(cx: &mut TestAppContext) {
        let backend = sample();
        *backend.ai_error.lock().unwrap() = Some("Not signed in".into());
        let test = open(backend, cx);
        let picker = test
            .panel
            .read_with(test.cx, |panel, _| panel.picker.clone());
        picker.read_with(test.cx, |picker, cx| {
            assert_eq!(picker.error(), Some("Not signed in"));
            assert_eq!(picker.placeholder(cx), "Could not list models");
        });
        *test.backend.ai_error.lock().unwrap() = None;
        picker.update(test.cx, |picker, cx| {
            picker.set_provider(ProviderId::Cursor, cx);
            picker.set_provider(ProviderId::Claude, cx);
            assert_eq!(picker.placeholder(cx), "Loading…");
        });
        test.cx.run_until_parked();
        picker.read_with(test.cx, |picker, _| assert_eq!(picker.models().len(), 2));
    }

    #[gpui_kit::test]
    fn a_model_is_picked_from_the_keyboard(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        let models = test
            .panel
            .read_with(test.cx, |panel, cx| panel.composer.read(cx).models.clone());
        models.update_in(test.cx, |models, window, cx| models.focus(window, cx));
        test.press("enter");
        test.cx.run_until_parked();
        test.press("down enter");
        test.cx.run_until_parked();
        test.panel.read_with(test.cx, |panel, cx| {
            assert_eq!(panel.picker.read(cx).model(cx).unwrap().key, "opus");
        });
    }
}

mod width {
    use super::*;

    fn width(test: &mut Fixture) -> f32 {
        test.cx.update(|window, cx| {
            window.render_frame(cx);
            let panel = test.panel.read(cx);
            panel.width.read(cx).shown(window)
        })
    }

    fn drag(test: &mut Fixture, by: f32) {
        test.cx.update(|window, cx| {
            window.render_frame(cx);
            let from = window.find("resize").bounds().center();
            window.drag(from, point(from.x + px(by), from.y), cx);
        });
    }

    #[gpui_kit::test]
    fn drags_between_the_limits(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        assert_eq!(width(&mut test), 380.0);
        drag(&mut test, -100.0);
        assert_eq!(width(&mut test), 480.0);
        drag(&mut test, -2000.0);
        assert_eq!(width(&mut test), 778.0);
        drag(&mut test, 2000.0);
        assert_eq!(width(&mut test), 320.0);
        test.cx
            .update(|window, cx| window.double_click("resize", cx));
        assert_eq!(width(&mut test), 380.0);
    }

    #[gpui_kit::test]
    fn the_arrow_keys_resize(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        let handle = test
            .panel
            .read_with(test.cx, |panel, cx| panel.width.read(cx).focus.clone());
        test.cx.update(|window, cx| {
            handle.focus(window, cx);
            window.render_frame(cx);
        });
        test.press("left");
        assert_eq!(width(&mut test), 400.0);
        test.press("right right a");
        assert_eq!(width(&mut test), 360.0);
    }

    #[gpui_kit::test]
    fn a_small_window_shows_less_without_forgetting(cx: &mut TestAppContext) {
        let mut test = open(sample(), cx);
        drag(&mut test, -200.0);
        test.cx.simulate_resize(size(px(800.0), px(900.0)));
        assert_eq!(width(&mut test), 378.0);
        test.cx.simulate_resize(size(px(1200.0), px(900.0)));
        assert_eq!(width(&mut test), 580.0);
    }
}

#[gpui_kit::test]
fn a_question_asked_while_signed_out_is_left_in_the_box(cx: &mut TestAppContext) {
    let mut backend = sample();
    backend.providers = vec![provider("claude", false)];
    let mut f = open(backend, cx);
    f.ask("What is this?");
    assert!(f.backend.queries.lock().unwrap().is_empty());
    assert_eq!(f.draft(), "What is this?");
    // Asking twice does not write it twice.
    f.ask("What is this?");
    assert_eq!(f.draft(), "What is this?");
}

#[gpui_kit::test]
fn a_question_asked_during_a_reply_is_left_in_the_box(cx: &mut TestAppContext) {
    let mut f = open(sample(), cx);
    f.start("First");
    f.panel
        .update_in(f.cx, |panel, window, cx| panel.ask("Second", window, cx));
    assert_eq!(f.draft(), "Second");
    f.cx.run_until_parked();
    assert_eq!(f.backend.queries.lock().unwrap().len(), 1);
    assert_eq!(f.draft(), "Second");

    // Once it can be sent, it goes, and leaves the box.
    f.ask("Second");
    assert_eq!(f.last_query().prompt, "Second");
    assert_eq!(f.draft(), "");
}
