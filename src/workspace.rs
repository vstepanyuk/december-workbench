use anyhow::{Result, anyhow, ensure};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _,
    accordion::Accordion,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState},
    resizable::{h_resizable, resizable_panel, v_resizable},
    tab::{Tab as KitTab, TabBar},
    toolbar::Toolbar,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use crate::{
    aoc::{Puzzle, Session, SubmissionKind},
    backend::{Backend, Fetch, finish},
    code_editor::{CodeEditor, RunRequested, RunTarget, SubmissionRequested},
    puzzle_view::{Capture, PuzzleView},
    runner::RunCase,
    storage::{Day, Fixture, Part},
    submission,
    ui::{Phase, Resource, column, row},
};

const SIDE_BY_SIDE_MIN_WIDTH: Pixels = px(1020.);

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Description,
    Input,
    Fixtures,
}

impl Tab {
    const ALL: [Self; 3] = [Self::Description, Self::Input, Self::Fixtures];

    fn label(self, fixture_count: usize) -> SharedString {
        match self {
            Self::Description => "Description".into(),
            Self::Input => "Puzzle input".into(),
            Self::Fixtures => format!("Test cases ({fixture_count})").into(),
        }
    }
}

struct Description {
    title: SharedString,
    parts: usize,
    view: Entity<PuzzleView>,
    _captures: Subscription,
}

struct PuzzleInput {
    text: String,
    view: Entity<EditorState>,
}

enum FixtureWrite {
    Clean,
    Saving { queued: bool },
    Failed(SharedString),
}

pub(crate) struct DayWorkspace {
    backend: Backend,
    session: Session,
    day: Day,
    tab: Tab,
    stacked: bool,
    description: Resource<Description>,
    description_refresh_pending: bool,
    input: Resource<PuzzleInput>,
    fixtures: Resource<Vec<Fixture>>,
    open_fixture: Option<usize>,
    fixture_write: FixtureWrite,
    fixture_error: Option<SharedString>,
    editor: Entity<CodeEditor>,
    _run_requests: Subscription,
    _submission_requests: Subscription,
}

pub(crate) struct DescriptionRefreshed;

impl EventEmitter<DescriptionRefreshed> for DayWorkspace {}

impl DayWorkspace {
    pub(crate) fn new(
        backend: Backend,
        session: Session,
        day: Day,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| CodeEditor::new(day, backend.clone(), window, cx));
        let run_requests = cx.subscribe_in(&editor, window, |view, _, request, window, cx| {
            view.request_run(request, window, cx);
        });
        let submission_requests = cx.subscribe_in(
            &editor,
            window,
            |view, _, request: &SubmissionRequested, window, cx| {
                view.submit_answer(request, window, cx);
            },
        );
        let mut view = Self {
            backend,
            session,
            day,
            tab: Tab::default(),
            stacked: false,
            description: Resource::default(),
            description_refresh_pending: false,
            input: Resource::default(),
            fixtures: Resource::default(),
            open_fixture: None,
            fixture_write: FixtureWrite::Clean,
            fixture_error: None,
            editor,
            _run_requests: run_requests,
            _submission_requests: submission_requests,
        };
        view.load_fixtures(cx);
        view.load_description(Fetch::CachedFirst, window, cx);
        view
    }

    pub(crate) fn has_unsaved_changes(&self, cx: &App) -> bool {
        !matches!(self.fixture_write, FixtureWrite::Clean)
            || self.editor.read(cx).has_unsaved_changes()
    }

    fn submit_answer(
        &mut self,
        request: &SubmissionRequested,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let backend = self.backend.clone();
        let session = self.session.clone();
        let day = self.day;
        let part = request.part;
        let answer = request.answer.clone();
        let job = self
            .backend
            .spawn(async move { submission::submit(backend, session, day, part, answer).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = finish(job).await;
            _ = this.update_in(cx, |this, window, cx| {
                let refresh = result.as_ref().is_ok_and(|reply| {
                    matches!(
                        reply.kind,
                        SubmissionKind::Accepted | SubmissionKind::Unavailable
                    )
                });
                this.editor
                    .update(cx, |editor, cx| editor.finish_submission(result, cx));
                if refresh {
                    this.load_description(Fetch::Refresh, window, cx);
                }
            });
        })
        .detach();
    }

    fn load_description(&mut self, mode: Fetch, window: &mut Window, cx: &mut Context<Self>) {
        if !self.description.begin() {
            self.description_refresh_pending |= mode == Fetch::Refresh;
            return;
        }
        let day = self.day;
        let session = self.session.clone();
        let save_session = session.clone();
        let read_session = session.clone();
        let aoc = self.backend.aoc.clone();
        let job = self.backend.cached(
            mode,
            move |store| store.puzzle(&read_session, day),
            async move { aoc.puzzle(&session, day.year, day.day).await },
            move |store, puzzle| store.save_puzzle(&save_session, day, puzzle),
        );
        cx.spawn_in(window, async move |this, cx| {
            let result = finish(job).await;
            _ = this.update_in(cx, |this, window, cx| {
                let refreshed = mode == Fetch::Refresh && result.is_ok();
                let result = result.map(|puzzle| this.describe(puzzle, window, cx));
                this.description.finish(result);
                if std::mem::take(&mut this.description_refresh_pending) {
                    this.load_description(Fetch::Refresh, window, cx);
                } else if refreshed {
                    cx.emit(DescriptionRefreshed);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn describe(&self, puzzle: Puzzle, window: &mut Window, cx: &mut Context<Self>) -> Description {
        let view = cx.new(|cx| {
            let mut view = PuzzleView::new(puzzle.html, window, cx);
            view.set_fixture_count(self.fixture_count(), cx);
            view
        });
        let captures = cx.subscribe(&view, |this, _, capture: &Capture, cx| {
            this.capture_fixture(capture, cx);
        });
        Description {
            title: puzzle.title.into(),
            parts: puzzle.parts,
            view,
            _captures: captures,
        }
    }

    fn load_input(&mut self, mode: Fetch, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.begin() {
            return;
        }
        let day = self.day;
        let session = self.session.clone();
        let save_session = session.clone();
        let read_session = session.clone();
        let aoc = self.backend.aoc.clone();
        let job = self.backend.cached(
            mode,
            move |store| store.input(&read_session, day),
            async move { aoc.input(&session, day.year, day.day).await },
            move |store, text| store.save_input(&save_session, day, text),
        );
        cx.spawn_in(window, async move |this, cx| {
            let result = finish(job).await;
            _ = this.update_in(cx, |this, window, cx| {
                this.input.finish(result.map(|text| {
                    let view = cx.new(|cx| {
                        EditorState::new(window, cx)
                            .line_number(true)
                            .soft_wrap(false)
                            .default_value(text.as_str())
                    });
                    PuzzleInput { text, view }
                }));
                if this.editor.read(cx).awaiting_puzzle_input() {
                    this.provide_run_cases(this.input_run_cases(), window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn request_run(&mut self, request: &RunRequested, window: &mut Window, cx: &mut Context<Self>) {
        let cases = match request.target {
            RunTarget::Tests => self.test_run_cases(request.part),
            RunTarget::Input if self.input.value.is_none() => {
                self.load_input(Fetch::CachedFirst, window, cx);
                return;
            }
            RunTarget::Input => self.input_run_cases(),
        };
        self.provide_run_cases(cases, window, cx);
    }

    fn provide_run_cases(
        &self,
        cases: Result<Vec<RunCase>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.provide_run_cases(cases, window, cx);
        });
    }

    fn input_run_cases(&self) -> Result<Vec<RunCase>> {
        let input = self
            .input
            .value
            .as_ref()
            .ok_or_else(|| match &self.input.phase {
                Phase::Failed(error) => anyhow!("Couldn’t load puzzle input: {error}"),
                _ => anyhow!("Puzzle input is unavailable."),
            })?;
        Ok(vec![RunCase {
            input: input.text.clone(),
            expected: None,
        }])
    }

    fn test_run_cases(&self, part: Part) -> Result<Vec<RunCase>> {
        let fixtures = self
            .fixtures
            .value
            .as_ref()
            .ok_or_else(|| match &self.fixtures.phase {
                Phase::Failed(_) => anyhow!("Open Test cases to retry loading your tests."),
                _ => anyhow!("Test cases are still loading. Try again in a moment."),
            })?;
        ensure!(
            !fixtures.is_empty(),
            "Save at least one test input from the description first."
        );
        Ok(fixtures
            .iter()
            .map(|fixture| RunCase {
                input: fixture.input.clone(),
                expected: fixture.expected(part).map(str::to_owned),
            })
            .collect())
    }

    fn select_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Input
            && self.input.value.is_none()
            && matches!(self.input.phase, Phase::Idle)
        {
            self.load_input(Fetch::CachedFirst, window, cx);
        }
        cx.notify();
    }

    fn fixture_count(&self) -> usize {
        self.fixtures.value.as_ref().map_or(0, Vec::len)
    }

    fn update_fixture_count(&self, cx: &mut Context<Self>) {
        if let Some(description) = &self.description.value {
            description.view.update(cx, |view, cx| {
                view.set_fixture_count(self.fixture_count(), cx);
            });
        }
    }

    fn load_fixtures(&mut self, cx: &mut Context<Self>) {
        if !self.fixtures.begin() {
            return;
        }
        let day = self.day;
        let job = self.backend.disk(move |store| store.fixtures(day));
        cx.spawn(async move |this, cx| {
            let result = finish(job).await;
            _ = this.update(cx, |this, cx| {
                this.fixtures.finish(result);
                if this.fixtures.value.is_some() {
                    this.fixture_error = None;
                }
                this.update_fixture_count(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn capture_fixture(&mut self, capture: &Capture, cx: &mut Context<Self>) {
        let Some(fixtures) = &mut self.fixtures.value else {
            self.fixture_error = Some("Test cases aren’t loaded. Open Test cases to retry.".into());
            cx.notify();
            return;
        };
        match capture {
            Capture::Input(input) => fixtures.push(Fixture {
                input: input.clone(),
                expected: None,
                expected_part2: None,
            }),
            Capture::Expected { index, part, text } => {
                let Some(fixture) = fixtures.get_mut(*index) else {
                    return;
                };
                fixture.set_expected(*part, text.clone());
            }
        }
        self.fixtures_changed(cx);
    }

    fn remove_fixture(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(fixtures) = &mut self.fixtures.value else {
            return;
        };
        if index >= fixtures.len() {
            return;
        }
        fixtures.remove(index);
        self.open_fixture = self
            .open_fixture
            .filter(|&open| open != index)
            .map(|open| if open > index { open - 1 } else { open });
        self.fixtures_changed(cx);
    }

    fn fixtures_changed(&mut self, cx: &mut Context<Self>) {
        self.update_fixture_count(cx);
        self.save_fixtures(cx);
        cx.notify();
    }

    fn save_fixtures(&mut self, cx: &mut Context<Self>) {
        if let FixtureWrite::Saving { queued } = &mut self.fixture_write {
            *queued = true;
            return;
        }
        let Some(fixtures) = self.fixtures.value.clone() else {
            return;
        };
        self.fixture_write = FixtureWrite::Saving { queued: false };
        let day = self.day;
        let job = self
            .backend
            .disk(move |store| store.save_fixtures(day, &fixtures));
        cx.spawn(async move |this, cx| {
            let result = finish(job).await;
            _ = this.update(cx, |this, cx| {
                let queued = matches!(this.fixture_write, FixtureWrite::Saving { queued: true });
                this.fixture_write = match result {
                    Ok(()) => FixtureWrite::Clean,
                    Err(error) => {
                        FixtureWrite::Failed(format!("Couldn’t save test cases: {error:#}").into())
                    }
                };
                if queued && matches!(this.fixture_write, FixtureWrite::Clean) {
                    this.save_fixtures(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn puzzle_panel(&self, cx: &Context<Self>) -> AnyElement {
        let fixture_count = self.fixture_count();
        let mut tabs = TabBar::new("puzzle-tabs")
            .flex_shrink_0()
            .px_3()
            .selected_index(self.tab as usize)
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                this.select_tab(Tab::ALL[*index], window, cx);
            }))
            .children(Tab::ALL.map(|tab| KitTab::new().label(tab.label(fixture_count))));
        tabs = match self.tab {
            Tab::Description => {
                let loading = matches!(self.description.phase, Phase::Loading);
                tabs.suffix(
                    Button::new("refresh-puzzle")
                        .xsmall()
                        .ghost()
                        .icon(IconName::RefreshCw)
                        .accessibility_label("Refresh description")
                        .tooltip("Refresh description")
                        .loading(loading)
                        .disabled(loading)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.load_description(Fetch::Refresh, window, cx);
                        })),
                )
            }
            Tab::Input => {
                let loading = matches!(self.input.phase, Phase::Loading);
                tabs.suffix(
                    row()
                        .gap_1()
                        .child(
                            Button::new("copy-input")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Copy)
                                .accessibility_label("Copy input")
                                .tooltip("Copy input")
                                .disabled(self.input.value.is_none())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(input) = &this.input.value {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            input.text.clone(),
                                        ));
                                    }
                                })),
                        )
                        .child(
                            Button::new("refresh-input")
                                .xsmall()
                                .ghost()
                                .icon(IconName::RefreshCw)
                                .accessibility_label("Refresh puzzle input")
                                .tooltip("Refresh puzzle input")
                                .loading(loading)
                                .disabled(loading)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.load_input(Fetch::Refresh, window, cx);
                                })),
                        ),
                )
            }
            Tab::Fixtures => tabs,
        };
        let content = match self.tab {
            Tab::Description => self.description_panel(cx),
            Tab::Input => self.input_panel(cx),
            Tab::Fixtures => self.fixtures_panel(cx),
        };
        column()
            .size_full()
            .child(tabs)
            .children(self.fixture_error.as_ref().map(|error| {
                div()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(error.clone())
            }))
            .children(match &self.fixture_write {
                FixtureWrite::Failed(error) => Some(
                    row()
                        .px_3()
                        .py_2()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(cx.theme().danger)
                                .child(error.clone()),
                        )
                        .child(
                            Button::new("retry-fixture-save")
                                .small()
                                .label("Retry save")
                                .on_click(cx.listener(|this, _, _, cx| this.save_fixtures(cx))),
                        ),
                ),
                _ => None,
            })
            .child(content)
            .into_any_element()
    }

    fn description_panel(&self, cx: &Context<Self>) -> AnyElement {
        column()
            .flex_1()
            .overflow_hidden()
            .children(match &self.description.phase {
                Phase::Failed(error) => Some(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(error.clone()),
                ),
                Phase::Loading if self.description.value.is_none() => Some(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Loading description…"),
                ),
                _ => None,
            })
            .children(
                self.description
                    .value
                    .as_ref()
                    .map(|description| column().flex_1().child(description.view.clone())),
            )
            .into_any_element()
    }

    fn input_panel(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        column()
            .flex_1()
            .overflow_hidden()
            .children(match &self.input.phase {
                Phase::Failed(error) => Some(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error.clone()),
                ),
                Phase::Loading if self.input.value.is_none() => Some(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Loading puzzle input…"),
                ),
                _ => None,
            })
            .children(self.input.value.as_ref().map(|input| {
                Editor::new(&input.view)
                    .readonly(true)
                    .bordered(false)
                    .size_full()
                    .flex_1()
            }))
            .into_any_element()
    }

    fn fixtures_panel(&self, cx: &Context<Self>) -> AnyElement {
        if let Phase::Failed(error) = &self.fixtures.phase {
            return column()
                .p_4()
                .gap_3()
                .items_start()
                .text_sm()
                .child(error.clone())
                .child(
                    Button::new("retry-fixtures")
                        .small()
                        .label("Reload test cases")
                        .on_click(cx.listener(|this, _, _, cx| this.load_fixtures(cx))),
                )
                .into_any_element();
        }
        let theme = cx.theme();
        let Some(fixtures) = &self.fixtures.value else {
            return div()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Loading test cases…")
                .into_any_element();
        };
        if fixtures.is_empty() {
            return column().p_4().gap_2().text_sm()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("No test cases yet"))
                .child(div().text_color(theme.muted_foreground).child("Select example text in the description to save test input, then select an expected output for each part."))
                .into_any_element();
        }
        let block = |id, text: &str| {
            div()
                .id(id)
                .overflow_x_scroll()
                .w_full()
                .rounded_md()
                .p_2()
                .bg(theme.muted)
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .whitespace_nowrap()
                .children(text.split('\n').map(|line| {
                    div()
                        .min_h(px(17.))
                        .child(SharedString::from(line.to_owned()))
                }))
        };
        let mut accordion = Accordion::new("fixture-accordion")
            .h_auto()
            .flex_shrink_0()
            .on_toggle_click(cx.listener(|this, open_indices: &[usize], _, cx| {
                let open = open_indices.first().copied();
                if this.open_fixture != open {
                    this.open_fixture = open;
                    cx.notify();
                }
            }));
        for (index, fixture) in fixtures.iter().enumerate() {
            let open = self.open_fixture == Some(index);
            let content = column()
                .gap_2()
                .child(
                    row()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Input"),
                        )
                        .child(
                            Button::new(("remove-fixture", index))
                                .small()
                                .danger()
                                .disabled(!open)
                                .label("Remove test case")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.remove_fixture(index, cx);
                                })),
                        ),
                )
                .child(block(("fixture-input", index), &fixture.input))
                .children(Part::ALL.map(|part| {
                    let id = match part {
                        Part::One => "fixture-expected-part-1",
                        Part::Two => "fixture-expected-part-2",
                    };
                    column()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("{} expected output", part.label())),
                        )
                        .child(match fixture.expected(part) {
                            Some(text) => block((id, index), text).into_any_element(),
                            None => div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Not set")
                                .into_any_element(),
                        })
                }));
            accordion = accordion.item(|item| {
                item.title(format!("Test {}", index + 1))
                    .open(open)
                    .child(content)
            });
        }
        column()
            .id("day-fixtures")
            .flex_1()
            .overflow_y_scroll()
            .p_4()
            .child(accordion)
            .into_any_element()
    }
}

impl Render for DayWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let narrow = window.viewport_size().width < SIDE_BY_SIDE_MIN_WIDTH;
        let stacked = self.stacked || narrow;
        let split_label = if stacked {
            "Side by side"
        } else {
            "Stack panes"
        };
        let first = resizable_panel()
            .size(if stacked { px(340.) } else { px(490.) })
            .size_range(if stacked {
                px(150.)..Pixels::MAX
            } else {
                px(370.)..Pixels::MAX
            })
            .child(self.puzzle_panel(cx));
        let second = resizable_panel()
            .size_range(if stacked {
                px(200.)..Pixels::MAX
            } else {
                px(370.)..Pixels::MAX
            })
            .child(self.editor.clone());
        let panels = if stacked {
            v_resizable("day-stacked").child(first).child(second)
        } else {
            h_resizable("day-side-by-side").child(first).child(second)
        };
        let theme = cx.theme();
        column()
            .id((
                "day-workspace",
                u64::from(self.day.year) * 100 + u64::from(self.day.day),
            ))
            .size_full()
            .child(
                Toolbar::new("puzzle-header")
                    .small()
                    .px_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .flex_shrink_0()
                    .content(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} / Day {}", self.day.year, self.day.day)),
                    )
                    .content(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.description.value.as_ref().map_or_else(
                                || SharedString::from("Puzzle workspace"),
                                |description| description.title.clone(),
                            )),
                    )
                    .contents(self.description.value.as_ref().map(|description| {
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(if description.parts > 1 {
                                "Parts 1 & 2"
                            } else {
                                "Part 1"
                            })
                            .into_any_element()
                    }))
                    .child(
                        Button::new("toggle-split")
                            .icon(if stacked {
                                IconName::PanelLeft
                            } else {
                                IconName::PanelBottom
                            })
                            .accessibility_label(split_label)
                            .disabled(narrow)
                            .tooltip(split_label)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stacked = !this.stacked;
                                cx.notify();
                            })),
                    ),
            )
            .child(column().flex_1().overflow_hidden().child(panels))
    }
}
