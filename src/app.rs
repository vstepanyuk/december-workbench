use std::collections::HashMap;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, Theme, ThemeMode,
    button::{Button, ButtonVariants as _},
    input::{Input, InputContentType, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    sidebar::{Sidebar, SidebarHeader, SidebarMenu, SidebarMenuItem},
    status_bar::StatusBar,
};
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, FontWeight, IntoElement,
    ParentElement as _, PromptLevel, Render, Styled as _, Subscription, Window, WindowAppearance,
    div, px,
};
use jiff::Timestamp;

use crate::{
    aoc::{CalendarDay, Session, Stars, latest_event_year},
    backend::{Backend, Fetch, finish},
    storage::{Appearance, Day},
    ui::{Phase, Resource, column, row},
    workspace::{DayWorkspace, DescriptionRefreshed},
};

const AOC_SITE: &str = "https://adventofcode.com/";

struct SessionForm {
    previous: Option<Session>,
    phase: Phase,
}

enum Connection {
    Restoring,
    Form(SessionForm),
    Connected(Session),
}

pub(crate) struct Workbench {
    backend: Backend,
    connection: Connection,
    token: Entity<InputState>,
    _token_events: Subscription,
    years: Resource<Vec<u16>>,
    appearance: Appearance,
    saving_appearance: bool,
    _appearance_events: Subscription,
    latest_event: u16,
    calendars: HashMap<u16, Resource<Vec<CalendarDay>>>,
    active: Option<Day>,
    days: HashMap<Day, Entity<DayWorkspace>>,
    close_prompt: bool,
}

impl Workbench {
    pub(crate) fn new(backend: Backend, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let token = cx.new(|cx| InputState::new(window, cx).masked(true));
        let token_events = cx.subscribe_in(&token, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.connect(window, cx);
            }
        });
        sync_theme(window.appearance(), cx);
        let appearance_events = cx.observe_window_appearance(window, |this, window, cx| {
            if this.appearance == Appearance::System {
                sync_theme(window.appearance(), cx);
            }
        });
        let view = Self {
            backend,
            connection: Connection::Restoring,
            token,
            _token_events: token_events,
            years: Resource::default(),
            appearance: Appearance::System,
            saving_appearance: false,
            _appearance_events: appearance_events,
            latest_event: latest_event_year(Timestamp::now()),
            calendars: HashMap::new(),
            active: None,
            days: HashMap::new(),
            close_prompt: false,
        };
        let appearance_job = view.backend.disk(|store| store.appearance());
        let job = view.backend.disk(|store| store.load_session());
        cx.spawn_in(window, async move |this, cx| {
            match finish(appearance_job).await {
                Ok(Some(appearance)) if appearance != Appearance::System => {
                    _ = this.update_in(cx, |this, window, cx| {
                        this.apply_appearance(appearance, window, cx);
                    });
                }
                Ok(_) => {}
                Err(error) => eprintln!("Unable to load appearance: {error:#}"),
            }
            let result = finish(job).await;
            _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Some(session)) => this.connected(session, cx),
                Ok(None) => this.show_form(None, Phase::Idle, window, cx),
                Err(error) => {
                    this.show_form(None, Phase::Failed(format!("{error:#}").into()), window, cx)
                }
            });
        })
        .detach();
        view
    }

    fn apply_appearance(&mut self, appearance: Appearance, window: &Window, cx: &mut App) {
        self.appearance = appearance;
        let forced = match appearance {
            Appearance::System => None,
            Appearance::Light => Some(WindowAppearance::Light),
            Appearance::Dark => Some(WindowAppearance::Dark),
        };
        cx.set_window_appearance(forced);
        let effective = forced.unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                // After clearing the override, the window still caches the old appearance
                // until GPUI's deferred native callback updates it.
                cx.window_appearance()
            } else {
                window.appearance()
            }
        });
        sync_theme(effective, cx);
    }

    fn select_appearance(
        &mut self,
        appearance: Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saving_appearance || self.appearance == appearance {
            return;
        }
        let previous = self.appearance;
        self.saving_appearance = true;
        self.apply_appearance(appearance, window, cx);
        let job = self
            .backend
            .disk(move |store| store.save_appearance(appearance));
        cx.spawn_in(window, async move |this, cx| {
            let result = finish(job).await;
            _ = this.update_in(cx, |this, window, cx| {
                this.saving_appearance = false;
                if let Err(error) = result {
                    this.apply_appearance(previous, window, cx);
                    eprintln!("Unable to save appearance: {error:#}");
                    _ = window.prompt(
                        PromptLevel::Warning,
                        "Couldn’t save appearance",
                        Some("Choose an appearance to try again."),
                        &["Dismiss"],
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.has_unsaved_changes(cx) {
            return true;
        }
        if !self.close_prompt {
            self.close_prompt = true;
            let answer = window.prompt(
                PromptLevel::Warning,
                "Close with unsaved changes?",
                Some(
                    "Return to the workspace to finish saving, or close and discard unsaved edits.",
                ),
                &["Keep editing", "Close workspace"],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                let close = matches!(answer.await, Ok(1));
                _ = this.update_in(cx, |this, window, _| {
                    this.close_prompt = false;
                    if close {
                        window.remove_window();
                    }
                });
            })
            .detach();
        }
        false
    }

    fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.days
            .values()
            .any(|day| day.read(cx).has_unsaved_changes(cx))
    }

    fn show_form(
        &mut self,
        previous: Option<Session>,
        phase: Phase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connection = Connection::Form(SessionForm { previous, phase });
        self.token.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Connection::Form(form) = &mut self.connection else {
            return;
        };
        if matches!(form.phase, Phase::Loading) {
            return;
        }
        let raw = self.token.read(cx).value();
        if raw.trim().is_empty() {
            form.phase =
                Phase::Failed("Paste the value of your Advent of Code session cookie.".into());
            cx.notify();
            return;
        }
        form.phase = Phase::Loading;
        let aoc = self.backend.aoc.clone();
        let backend = self.backend.clone();
        let job = self.backend.spawn(async move {
            let session = aoc.authenticate(&raw).await?;
            finish(backend.disk(move |store| {
                store.save_session(&session)?;
                Ok(session)
            }))
            .await
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = finish(job).await;
            _ = this.update_in(cx, |this, window, cx| match result {
                Ok(session) => {
                    this.token
                        .update(cx, |state, cx| state.set_value("", window, cx));
                    this.days.clear();
                    if !this.has_calendar_session(&session) {
                        this.calendars.clear();
                    }
                    this.active = None;
                    this.connected(session, cx);
                }
                Err(error) => {
                    if let Connection::Form(form) = &mut this.connection {
                        form.phase = Phase::Failed(format!("{error:#}").into());
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn connected(&mut self, session: Session, cx: &mut Context<Self>) {
        self.connection = Connection::Connected(session);
        if self.years.value.is_none() {
            self.load_years(Fetch::CachedFirst, cx);
        }
        self.ensure_calendar(self.latest_event, cx);
        cx.notify();
    }

    fn change_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_unsaved_changes(cx) {
            _ = window.prompt(
                PromptLevel::Info,
                "Save changes before replacing the session",
                None,
                &["Keep editing"],
                cx,
            );
            return;
        }
        if let Connection::Connected(session) = &self.connection {
            self.show_form(Some(session.clone()), Phase::Idle, window, cx);
        }
    }

    fn cancel_change_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Connection::Form(form) = &mut self.connection
            && !matches!(form.phase, Phase::Loading)
            && let Some(previous) = form.previous.take()
        {
            self.token
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.connected(previous, cx);
        }
    }

    fn load_years(&mut self, mode: Fetch, cx: &mut Context<Self>) {
        if !self.years.begin() {
            return;
        }
        let aoc = self.backend.aoc.clone();
        let job = self.backend.cached(
            mode,
            |store| store.events(),
            async move { aoc.events().await },
            |store, years| store.save_events(years),
        );
        cx.spawn(async move |this, cx| {
            let result = finish(job).await;
            _ = this.update(cx, |this, cx| {
                this.years.finish(result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_events(&mut self, cx: &mut Context<Self>) {
        self.latest_event = latest_event_year(Timestamp::now());
        self.load_years(Fetch::Refresh, cx);
        self.load_calendar(self.latest_event, cx);
        if let Some(day) = self.active
            && day.year != self.latest_event
        {
            self.load_calendar(day.year, cx);
        }
    }

    fn calendar_session(&self) -> Option<&Session> {
        match &self.connection {
            Connection::Connected(session) => Some(session),
            Connection::Form(form) => form.previous.as_ref(),
            Connection::Restoring => None,
        }
    }

    fn has_calendar_session(&self, session: &Session) -> bool {
        self.calendar_session()
            .is_some_and(|active| active.cache_scope() == session.cache_scope())
    }

    fn prime_calendar(&mut self, year: u16, cx: &mut Context<Self>) {
        let Some(session) = self.calendar_session().cloned() else {
            return;
        };
        self.calendars.entry(year).or_default().begin();
        let read_session = session.clone();
        let job = self
            .backend
            .disk(move |store| store.calendar(&read_session, year));
        cx.spawn(async move |this, cx| {
            let cached_days = finish(job).await.ok().flatten();
            _ = this.update(cx, |this, cx| {
                if !this.has_calendar_session(&session) {
                    return;
                }
                let calendar = this.calendars.entry(year).or_default();
                calendar.value = cached_days;
                calendar.phase = Phase::Idle;
                this.load_calendar(year, cx);
            });
        })
        .detach();
    }

    fn ensure_calendar(&mut self, year: u16, cx: &mut Context<Self>) {
        if !self.calendars.contains_key(&year) {
            self.prime_calendar(year, cx);
        }
    }

    fn load_calendar(&mut self, year: u16, cx: &mut Context<Self>) {
        let Some(session) = self.calendar_session().cloned() else {
            return;
        };
        if !self.calendars.entry(year).or_default().begin() {
            return;
        }
        let backend = self.backend.clone();
        let request_session = session.clone();
        let job = self.backend.spawn(async move {
            let days = backend.aoc.days(&request_session, year).await?;
            finish(backend.disk(move |store| {
                store.save_calendar(&request_session, year, &days)?;
                Ok(days)
            }))
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = finish(job).await;
            _ = this.update(cx, |this, cx| {
                if this.has_calendar_session(&session) {
                    this.calendars.entry(year).or_default().finish(result);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn select_day(&mut self, day: Day, window: &mut Window, cx: &mut Context<Self>) {
        let Connection::Connected(session) = &self.connection else {
            return;
        };
        self.days.entry(day).or_insert_with(|| {
            let view = cx.new(|cx| {
                DayWorkspace::new(self.backend.clone(), session.clone(), day, window, cx)
            });
            cx.subscribe(&view, move |this, _, _: &DescriptionRefreshed, cx| {
                this.load_calendar(day.year, cx)
            })
            .detach();
            view
        });
        self.active = Some(day);
        cx.notify();
    }

    fn session_form(&self, form: &SessionForm, cx: &Context<Self>) -> AnyElement {
        let loading = matches!(form.phase, Phase::Loading);
        let theme = cx.theme();
        let heading = if form.previous.is_some() {
            "Replace the session"
        } else {
            "Connect Advent of Code"
        };
        let storage_hint = if cfg!(target_os = "macos") {
            "Your session is stored in this Mac’s Keychain."
        } else {
            "Your session is stored locally."
        };
        column().size_full().justify_center().items_center().p_6()
            .child(column().w_full().max_w(px(455.)).gap_6()
                .child(Icon::new(IconName::Calendar).size(px(32.)).text_color(theme.warning))
                .child(column().gap_2()
                    .child(div().text_size(px(30.)).font_weight(FontWeight::SEMIBOLD).child(heading))
                    .child(div().text_sm().text_color(theme.muted_foreground).child("Sign in on adventofcode.com, then copy the value of the session cookie from your browser’s developer tools."))
                    .child(Button::new("open-aoc").small().link().self_start().compact().label("Open adventofcode.com")
                        .on_click(|_, _, cx| cx.open_url(AOC_SITE))))
                .child(column().gap_2()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Session cookie"))
                    .child(Input::new(&self.token).aria_label("Session cookie").content_type(InputContentType::Password).disabled(loading))
                    .children(match &form.phase {
                        Phase::Failed(error) => Some(div().text_sm().text_color(theme.danger).child(error.clone())),
                        _ => None,
                    })
                    .child(div().text_xs().text_color(theme.muted_foreground).child(storage_hint)))
                .child(row().gap_3()
                    .child(Button::new("connect").primary().label(if loading { "Checking session" } else { "Connect" }).loading(loading).disabled(loading)
                        .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))))
                    .children(form.previous.as_ref().map(|_| {
                        Button::new("cancel-session").ghost().label("Cancel").disabled(loading)
                            .on_click(cx.listener(|this, _, window, cx| this.cancel_change_session(window, cx)))
                    }))))
            .into_any_element()
    }

    fn calendar_folder(&self, year: u16, cx: &Context<Self>) -> SidebarMenuItem {
        let latest = year == self.latest_event;
        let mut folder = SidebarMenuItem::new(year.to_string())
            .icon(IconName::Folder)
            .default_open(latest)
            .click_to_toggle(true)
            .on_click(cx.listener(move |this, _, _, cx| this.ensure_calendar(year, cx)));
        if latest {
            folder = folder
                .accessibility_label(format!("{year}, latest event"))
                .suffix(|_, cx| {
                    div()
                        .rounded_md()
                        .px_2()
                        .py_0p5()
                        .text_xs()
                        .bg(cx.theme().warning.opacity(0.17))
                        .child("Latest")
                });
        }

        let Some(calendar) = self.calendars.get(&year) else {
            let workbench = cx.weak_entity();
            return folder.children([SidebarMenuItem::new("Loading calendar…")
                .disable(true)
                .suffix(move |window, cx| {
                    let workbench = workbench.clone();
                    // The kit renders submenu children only after either its row or caret opens it.
                    window.defer(cx, move |_, cx| {
                        _ = workbench.update(cx, |this, cx| this.ensure_calendar(year, cx));
                    });
                    div()
                })]);
        };

        let mut children = Vec::new();
        if let Some(days) = &calendar.value {
            children.extend(days.iter().map(|&CalendarDay { day: number, stars }| {
                let day = Day { year, day: number };
                let selected = self.active == Some(day);
                let label = format!("Day {number:02}");
                let mut item = SidebarMenuItem::new(label.clone())
                    .icon(IconName::FileText)
                    .active(selected)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.select_day(day, window, cx)),
                    );
                if stars != Stars::None {
                    let completion = if stars == Stars::One {
                        "part 1 complete"
                    } else {
                        "both parts complete"
                    };
                    item = item.accessibility_label(format!("{label}, {completion}"));
                    item = item.suffix(move |_, cx| {
                        let count = if stars == Stars::One { 1 } else { 2 };
                        row()
                            .gap_0p5()
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .bg(cx.theme().warning.opacity(0.17))
                            .children((0..count).map(|_| Icon::new(IconName::Star).xsmall()))
                    });
                }
                item
            }));
        }
        if let Phase::Failed(error) = &calendar.phase {
            children.push(SidebarMenuItem::new(error.clone()).disable(true));
            children.push(
                SidebarMenuItem::new("Retry calendar")
                    .icon(IconName::RefreshCw)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_calendar(year, cx);
                    })),
            );
        } else if children.is_empty() {
            children.push(
                SidebarMenuItem::new(if matches!(calendar.phase, Phase::Loading) {
                    "Loading calendar…"
                } else {
                    "No days unlocked"
                })
                .disable(true),
            );
        }
        folder.children(children)
    }

    fn status_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let year = self.active.map_or(self.latest_event, |day| day.year);
        let stars = self
            .calendars
            .get(&year)
            .and_then(|calendar| calendar.value.as_deref())
            .into_iter()
            .flatten()
            .map(|day| match day.stars {
                Stars::None => 0,
                Stars::One => 1,
                Stars::Two => 2,
            })
            .sum::<usize>();
        let label = if stars == 0 {
            "Advent of Code".to_owned()
        } else {
            format!(
                "{year}: {stars} {}",
                if stars == 1 { "star" } else { "stars" }
            )
        };
        let selected = self.appearance;
        let workbench = cx.weak_entity();
        StatusBar::new().flex_shrink_0().left(label).right(
            Button::new("workspace-settings")
                .ghost()
                .xsmall()
                .icon(IconName::Settings)
                .accessibility_label("Workspace settings")
                .tooltip("Workspace settings")
                .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, window, cx| {
                    let account = workbench.clone();
                    let appearance = workbench.clone();
                    menu.accessibility_label("Workspace settings")
                        .item(PopupMenuItem::new("Replace session").on_click(
                            move |_, window, cx| {
                                _ = account.update(cx, |this, cx| this.change_session(window, cx));
                            },
                        ))
                        .separator()
                        .submenu("Appearance", window, cx, move |mut menu, _, _| {
                            for (choice, label) in [
                                (Appearance::System, "System"),
                                (Appearance::Light, "Light"),
                                (Appearance::Dark, "Dark"),
                            ] {
                                let appearance = appearance.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(label)
                                        .checked(choice == selected)
                                        .on_click(move |_, window, cx| {
                                            _ = appearance.update(cx, |this, cx| {
                                                this.select_appearance(choice, window, cx)
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                }),
        )
    }

    fn sidebar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let loading = matches!(self.years.phase, Phase::Loading);
        let header = SidebarHeader::new()
            .items_center()
            .child(
                row()
                    .gap_2()
                    .child(
                        row()
                            .size(px(30.))
                            .justify_center()
                            .rounded_md()
                            .bg(theme.warning.opacity(0.17))
                            .child(Icon::new(IconName::Calendar).small()),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Events"),
                    ),
            )
            .child(
                Button::new("reload-events")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .accessibility_label("Refresh events")
                    .tooltip("Refresh events")
                    .loading(loading)
                    .disabled(loading)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_events(cx))),
            );
        let years = std::iter::once(self.latest_event).chain(
            self.years
                .value
                .iter()
                .flatten()
                .copied()
                .filter(|&year| year < self.latest_event),
        );
        Sidebar::new(("events", usize::from(self.latest_event)))
            .collapsible(false)
            .w(px(224.))
            .header(
                column()
                    .w_full()
                    .child(header)
                    .children(match &self.years.phase {
                        Phase::Failed(error) => Some(
                            div()
                                .px_2()
                                .py_1()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(format!("Couldn’t load the archive. {error}")),
                        ),
                        _ => None,
                    }),
            )
            .children(years.map(|year| SidebarMenu::new().child(self.calendar_folder(year, cx))))
            .into_any_element()
    }
}

fn sync_theme(appearance: WindowAppearance, cx: &mut App) {
    let mode = ThemeMode::from(appearance);
    if cx.theme().mode != mode {
        Theme::change(mode, None, cx);
    }
}

impl Render for Workbench {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let content = match &self.connection {
            Connection::Restoring => column()
                .size_full()
                .justify_center()
                .items_center()
                .text_color(theme.muted_foreground)
                .child("Opening workspace…")
                .into_any_element(),
            Connection::Form(form) => self.session_form(form, cx),
            Connection::Connected(_) => {
                let day = self.active.and_then(|day| self.days.get(&day));
                let sidebar = self.sidebar(cx);
                let workspace = match day {
                    Some(day) => column().size_full().child(day.clone()),
                    None => column()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .p_6()
                        .child(
                            Icon::new(IconName::Calendar)
                                .size(px(30.))
                                .text_color(cx.theme().warning),
                        )
                        .child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Choose a puzzle"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("Expand an event and select an unlocked day."),
                        ),
                };
                column()
                    .size_full()
                    .child(
                        row()
                            .flex_1()
                            .min_h_0()
                            .child(sidebar)
                            .child(column().flex_1().h_full().child(workspace)),
                    )
                    .child(self.status_bar(cx))
                    .into_any_element()
            }
        };
        column()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(content)
    }
}
