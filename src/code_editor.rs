use std::{collections::HashMap, fmt::Write as _, rc::Rc, time::Duration};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, IndexPath, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{
        CompletionProvider, Editor, EditorState, InputEvent, Rope, RopeExt as _, ShowCompletions,
        TabSize,
    },
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    tab::{Tab as KitTab, TabBar},
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px, relative,
};
use lsp_types::{CompletionContext, CompletionResponse, CompletionTriggerKind, Range, TextEdit};
use tokio::{runtime::Handle, sync::oneshot};

use crate::{
    aoc::{SubmissionKind, SubmissionReply},
    backend::{Backend, finish},
    runner::{self, RunCase, RunReport, autocomplete::Autocomplete},
    storage::{Day, Language, Part},
    submission::normalize_answer,
};

gpui_kit::actions!(solution_editor, [SaveSolution]);

const KEY_CONTEXT: &str = "SolutionEditor";
const AUTOSAVE_DELAY: Duration = Duration::from_millis(500);
const COMPLETION_DELAY: Duration = Duration::from_millis(130);

pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-s", SaveSolution, Some(KEY_CONTEXT)),
        KeyBinding::new("ctrl-s", SaveSolution, Some(KEY_CONTEXT)),
        KeyBinding::new(
            "ctrl-space",
            ShowCompletions,
            Some("SolutionEditor > (Input && mode == editor)"),
        ),
    ]);
}

struct SolutionCompletions {
    autocomplete: Autocomplete,
    runtime: Handle,
    language: Language,
}

impl CompletionProvider for SolutionCompletions {
    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        match new_text {
            "." => true,
            ":" | "::" => self.language == Language::Rust,
            _ => {
                !new_text.is_empty()
                    && new_text
                        .chars()
                        .all(|ch| is_identifier_character(self.language, ch))
            }
        }
    }

    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        mut trigger: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let automatic = trigger.trigger_kind == CompletionTriggerKind::TRIGGER_CHARACTER;
        if automatic {
            // GPUI supplies its whole menu query, not the LSP trigger character.
            let mut before_cursor = text.chars_at(offset).reversed();
            let character = match before_cursor.next() {
                Some('.') => Some("."),
                Some(':') if before_cursor.next() == Some(':') => Some(":"),
                Some(':') => return Task::ready(Ok(CompletionResponse::Array(Vec::new()))),
                _ => None,
            };
            if character.is_none() {
                trigger.trigger_kind = CompletionTriggerKind::INVOKED;
            }
            trigger.trigger_character = character.map(str::to_owned);
        }

        let delay = automatic.then(|| cx.background_executor().timer(COMPLETION_DELAY));
        let snapshot = text.clone();
        let autocomplete = self.autocomplete.clone();
        let runtime = self.runtime.clone();
        let language = self.language;
        cx.spawn(async move |_| {
            if let Some(delay) = delay {
                delay.await;
            }
            // When GPUI drops its completion task, the closed receiver marks this job stale.
            let (sender, receiver) = oneshot::channel();
            runtime.spawn(async move {
                if sender.is_closed() {
                    return;
                }
                let Ok(mut response) = autocomplete
                    .complete(language, snapshot.to_string(), offset, trigger, || {
                        sender.is_closed()
                    })
                    .await
                else {
                    return;
                };
                if !sender.is_closed() {
                    fill_implicit_completion_edits(&mut response, language, &snapshot, offset);
                    let _ = sender.send(response);
                }
            });
            Ok(receiver
                .await
                .unwrap_or_else(|_| CompletionResponse::Array(Vec::new())))
        })
    }
}

fn is_identifier_character(language: Language, ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || (language == Language::JavaScript && ch == '$')
}

fn fill_implicit_completion_edits(
    response: &mut CompletionResponse,
    language: Language,
    text: &Rope,
    offset: usize,
) {
    let items = match response {
        CompletionResponse::Array(items) => items,
        CompletionResponse::List(list) => &mut list.items,
    };
    let mut range = None;
    for item in items.iter_mut().filter(|item| item.text_edit.is_none()) {
        // GPUI's fallback starts at the trigger punctuation, or appends insert_text.
        // Replace only the identifier prefix when the server omits an explicit edit.
        let range = *range.get_or_insert_with(|| {
            let prefix_len: usize = text
                .chars_at(offset)
                .reversed()
                .take_while(|&ch| is_identifier_character(language, ch))
                .map(char::len_utf8)
                .sum();
            Range::new(
                text.offset_to_position(offset - prefix_len),
                text.offset_to_position(offset),
            )
        });
        let new_text = item
            .insert_text
            .take()
            .unwrap_or_else(|| item.label.clone());
        item.text_edit = Some(TextEdit { range, new_text }.into());
    }
}

pub(crate) struct CodeEditor {
    day: Day,
    backend: Backend,
    active: Script,
    language_select: Entity<SelectState<SearchableVec<LanguageChoice>>>,
    _language_events: Subscription,
    tabs: HashMap<Script, Tab>,
    run: RunState,
    run_scroll: ScrollHandle,
    submission_revision: u64,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Script {
    language: Language,
    part: Part,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunTarget {
    Tests,
    Input,
}

impl RunTarget {
    fn label(self) -> &'static str {
        match self {
            Self::Tests => "Tests",
            Self::Input => "Puzzle input",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RunRequested {
    pub(crate) part: Part,
    pub(crate) target: RunTarget,
}

impl EventEmitter<RunRequested> for CodeEditor {}

#[derive(Debug)]
pub(crate) struct SubmissionRequested {
    pub(crate) part: Part,
    pub(crate) answer: String,
}

impl EventEmitter<SubmissionRequested> for CodeEditor {}

struct QueuedRun {
    script: Script,
    target: RunTarget,
    source: Rope,
    title: SharedString,
}

#[derive(Default)]
enum RunState {
    #[default]
    Idle,
    Queued(QueuedRun),
    Running {
        title: SharedString,
        _abort: AbortRun,
    },
    Finished {
        title: SharedString,
        detail: SharedString,
        failed: bool,
        review: Option<AnswerReview>,
    },
}

impl RunState {
    fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Queued(_)
                | Self::Running { .. }
                | Self::Finished {
                    review: Some(AnswerReview {
                        state: SubmissionState::Pending,
                        ..
                    }),
                    ..
                }
        )
    }
}

struct SourceSnapshot {
    script: Script,
    text: Rope,
}

struct ReviewOutput {
    answer: SharedString,
    stdout: Option<SharedString>,
}

struct AnswerReview {
    source: SourceSnapshot,
    output: ReviewOutput,
    state: SubmissionState,
}

impl AnswerReview {
    fn block_reason(&self, active: Script, tab: Option<&Tab>, cx: &App) -> Option<&'static str> {
        if self.source.script != active {
            return Some("Switch to the part and language from this run to submit.");
        }
        if matches!(tab, Some(Tab::Ready(tab)) if tab.editor.read(cx).text() == &self.source.text) {
            return None;
        }
        Some("Run Input again after changing the solution.")
    }
}

enum SubmissionState {
    Ready,
    Pending,
    Replied {
        kind: SubmissionKind,
        message: SharedString,
    },
    Failed(SharedString),
}

impl SubmissionState {
    fn can_submit(&self) -> bool {
        matches!(
            self,
            Self::Ready
                | Self::Failed(_)
                | Self::Replied {
                    kind: SubmissionKind::Cooldown | SubmissionKind::Unavailable,
                    ..
                }
        )
    }

    fn status(&self) -> Option<(&'static str, Option<&SharedString>, bool)> {
        Some(match self {
            Self::Ready => return None,
            Self::Pending => ("Submitting answer…", None, false),
            Self::Failed(error) => ("Couldn’t submit answer", Some(error), true),
            Self::Replied { kind, message } => {
                let (label, failed) = match kind {
                    SubmissionKind::Accepted => ("Answer accepted", false),
                    SubmissionKind::Incorrect => ("Incorrect answer", true),
                    SubmissionKind::Cooldown => ("Wait before submitting again", false),
                    SubmissionKind::Unavailable => ("Part not available for submission", true),
                    SubmissionKind::Unknown => ("Unrecognized Advent of Code response", true),
                };
                (label, Some(message), failed)
            }
        })
    }
}

struct AbortRun(tokio::task::AbortHandle);

impl Drop for AbortRun {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn template(language: Language) -> &'static str {
    match language {
        Language::JavaScript => "// INPUT is a const string. Print your answer with console.log.\n",
        Language::Python => "# INPUT is a str. Print your answer with print.\n",
        Language::Rust => "// INPUT is an &str. Print your answer with println!.\n",
    }
}

fn append_output(detail: &mut String, text: &str) {
    const DISPLAY_LIMIT: usize = 4096;
    if text.is_empty() {
        detail.push_str("(empty)");
    } else {
        let end = text.floor_char_boundary(DISPLAY_LIMIT);
        detail.push_str(&text[..end]);
        if end < text.len() {
            detail.push_str("\n[Output truncated]");
        }
    }
    detail.push('\n');
}

fn describe_report(report: RunReport, target: RunTarget) -> (String, Option<ReviewOutput>) {
    let mut detail = String::new();
    let mut review = None;
    let can_review = target == RunTarget::Input && report.cases.len() == 1;
    for (index, case) in report.cases.into_iter().enumerate() {
        if index != 0 {
            detail.push('\n');
        }
        let name = match target {
            RunTarget::Tests => format!("Test {}", index + 1),
            RunTarget::Input => String::from("Puzzle input"),
        };
        match case.answer {
            Ok(answer) if can_review => match normalize_answer(&answer) {
                Ok(normalized) => {
                    review = Some(if normalized == answer {
                        ReviewOutput {
                            answer: answer.into(),
                            stdout: None,
                        }
                    } else {
                        ReviewOutput {
                            answer: normalized.to_owned().into(),
                            stdout: Some(answer.into()),
                        }
                    });
                }
                Err(error) => {
                    let _ = writeln!(detail, "{name}");
                    detail.push_str("Answer: ");
                    append_output(&mut detail, &answer);
                    let _ = writeln!(detail, "Cannot submit: {error:#}");
                }
            },
            Ok(answer) => {
                let status = match case.expected.as_deref() {
                    Some(expected) if expected == answer => " — Pass",
                    Some(_) => " — Fail",
                    None if target == RunTarget::Tests => " — No expected answer",
                    None => "",
                };
                let _ = writeln!(detail, "{name}{status}");
                detail.push_str("Answer: ");
                append_output(&mut detail, &answer);
                if let Some(expected) = case.expected.as_deref()
                    && expected != answer
                {
                    detail.push_str("Expected: ");
                    append_output(&mut detail, expected);
                }
            }
            Err(error) => {
                let _ = writeln!(detail, "{name} — Error");
                append_output(&mut detail, &format!("{error:#}"));
            }
        }
        if !case.logs.is_empty() {
            detail.push_str("Stderr:\n");
            append_output(&mut detail, &case.logs);
        }
    }
    (detail, review)
}

#[derive(Clone)]
struct LanguageChoice {
    language: Language,
    title: SharedString,
}

impl SearchableListItem for LanguageChoice {
    type Value = Language;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &Language {
        &self.language
    }
}

fn dirty_title(label: &'static str, dirty: bool) -> SharedString {
    if dirty {
        format!("{label} •").into()
    } else {
        label.into()
    }
}

fn language_choices(tabs: &HashMap<Script, Tab>) -> SearchableVec<LanguageChoice> {
    Language::ALL
        .into_iter()
        .map(|language| {
            let dirty = Part::ALL.into_iter().any(|part| {
                tabs.get(&Script { language, part })
                    .is_some_and(Tab::is_dirty)
            });
            LanguageChoice {
                language,
                title: dirty_title(language.label(), dirty),
            }
        })
        .collect::<Vec<_>>()
        .into()
}

enum Tab {
    Loading,
    LoadFailed(SharedString),
    Ready(ReadyTab),
}

impl Tab {
    fn is_dirty(&self) -> bool {
        matches!(self, Self::Ready(tab) if tab.document.dirty)
    }
}

struct ReadyTab {
    editor: Entity<EditorState>,
    document: Document,
    autosave: Option<Task<()>>,
    format: FormatState,
    _subscription: Subscription,
}

enum FormatState {
    Idle,
    Running { _abort: AbortRun, stale: bool },
    Failed(SharedString),
}

impl ReadyTab {
    fn reschedule_autosave(&mut self, script: Script, window: &Window, cx: &Context<CodeEditor>) {
        self.autosave = self.document.can_autosave().then(|| {
            let timer = cx.background_executor().timer(AUTOSAVE_DELAY);
            cx.spawn_in(window, async move |pane, cx| {
                timer.await;
                let _ = pane.update_in(cx, |pane, window, cx| {
                    pane.save(script, SaveTrigger::Autosave, window, cx);
                });
            })
        });
    }
}

struct Document {
    baseline: Rope,
    exists: bool,
    dirty: bool,
    save: SaveState,
}

enum SaveState {
    Idle,
    Saving,
    Failed(SharedString),
}

enum SaveTrigger {
    Manual,
    Autosave,
}

impl Document {
    fn new(baseline: Rope, exists: bool) -> Self {
        Self {
            baseline,
            exists,
            dirty: false,
            save: SaveState::Idle,
        }
    }

    fn track_text(&mut self, text: &Rope) {
        self.dirty = text != &self.baseline;
        if !self.dirty && self.exists && matches!(self.save, SaveState::Failed(_)) {
            self.save = SaveState::Idle;
        }
    }

    fn saving(&self) -> bool {
        matches!(self.save, SaveState::Saving)
    }

    fn needs_close_guard(&self) -> bool {
        self.dirty || self.saving()
    }

    fn can_save(&self) -> bool {
        !self.saving() && (self.dirty || !self.exists)
    }

    fn can_autosave(&self) -> bool {
        self.dirty && !self.saving()
    }

    fn begin_save(&mut self, text: &Rope, trigger: SaveTrigger) -> Option<Rope> {
        self.track_text(text);
        let allowed = match trigger {
            SaveTrigger::Manual => self.can_save(),
            SaveTrigger::Autosave => self.can_autosave(),
        };
        if !allowed {
            return None;
        }
        self.save = SaveState::Saving;
        Some(text.clone())
    }

    fn finish_save(&mut self, result: Result<Rope, SharedString>, text: &Rope) -> bool {
        let saved = result.is_ok();
        self.save = match result {
            Ok(snapshot) => {
                self.baseline = snapshot;
                self.exists = true;
                SaveState::Idle
            }
            Err(error) => SaveState::Failed(error),
        };
        self.track_text(text);
        saved && self.can_autosave()
    }
}

impl CodeEditor {
    pub(crate) fn new(
        day: Day,
        backend: Backend,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let active = Script {
            language: Language::default(),
            part: Part::One,
        };
        let tabs = HashMap::new();
        let selected = Language::ALL
            .iter()
            .position(|language| *language == active.language)
            .map(IndexPath::new);
        let language_select =
            cx.new(|cx| SelectState::new(language_choices(&tabs), selected, window, cx));
        let language_events =
            cx.subscribe_in(&language_select, window, |pane, _, event, window, cx| {
                if let SelectEvent::Confirm(Some(language)) = event {
                    pane.select(
                        Script {
                            language: *language,
                            ..pane.active
                        },
                        window,
                        cx,
                    );
                }
            });
        let mut pane = Self {
            day,
            backend,
            active,
            language_select,
            _language_events: language_events,
            tabs,
            run: RunState::Idle,
            run_scroll: ScrollHandle::new(),
            submission_revision: 0,
        };
        pane.load(active, window, cx);
        pane
    }

    pub(crate) fn has_unsaved_changes(&self) -> bool {
        self.tabs
            .values()
            .any(|tab| matches!(tab, Tab::Ready(tab) if tab.document.needs_close_guard()))
    }

    fn request_run(&mut self, target: RunTarget, cx: &mut Context<Self>) {
        if self.run.is_busy() {
            return;
        }
        let script @ Script { language, part } = self.active;
        let Some(Tab::Ready(tab)) = self.tabs.get(&self.active) else {
            return;
        };
        let source = tab.editor.read(cx).text().clone();
        let title = format!(
            "{} · {} · {}",
            part.label(),
            language.label(),
            target.label(),
        )
        .into();
        self.run_scroll = ScrollHandle::new();
        self.submission_revision += 1;
        self.run = RunState::Queued(QueuedRun {
            script,
            target,
            source,
            title,
        });
        cx.emit(RunRequested { part, target });
        cx.notify();
    }

    fn request_submission(&mut self, revision: u64, cx: &mut Context<Self>) {
        let RunState::Finished {
            review: Some(review),
            ..
        } = &mut self.run
        else {
            return;
        };
        if revision != self.submission_revision
            || !review.state.can_submit()
            || review
                .block_reason(self.active, self.tabs.get(&self.active), cx)
                .is_some()
        {
            return;
        }
        let request = SubmissionRequested {
            part: review.source.script.part,
            answer: review.output.answer.to_string(),
        };
        // A fast rejection may arrive before the next render replaces this button.
        self.submission_revision += 1;
        review.state = SubmissionState::Pending;
        cx.emit(request);
        cx.notify();
    }

    pub(crate) fn finish_submission(
        &mut self,
        result: anyhow::Result<SubmissionReply>,
        cx: &mut Context<Self>,
    ) {
        let RunState::Finished {
            review: Some(review),
            ..
        } = &mut self.run
        else {
            return;
        };
        if !matches!(review.state, SubmissionState::Pending) {
            return;
        }
        review.state = match result {
            Ok(reply) => SubmissionState::Replied {
                kind: reply.kind,
                message: reply.message.into(),
            },
            Err(error) => SubmissionState::Failed(format!("{error:#}").into()),
        };
        cx.notify();
    }

    fn format_solution(&mut self, window: &Window, cx: &mut Context<Self>) {
        let script = self.active;
        if script.language != Language::Rust {
            return;
        }
        let Some(Tab::Ready(tab)) = self.tabs.get_mut(&script) else {
            return;
        };
        if matches!(tab.format, FormatState::Running { .. }) {
            return;
        }

        let snapshot = tab.editor.read(cx).text().clone();
        let source = snapshot.to_string();
        let job = self.backend.spawn(runner::format_rust(source));
        tab.format = FormatState::Running {
            _abort: AbortRun(job.abort_handle()),
            stale: false,
        };
        cx.notify();
        cx.spawn_in(window, async move |pane, cx| {
            let result = finish(job).await;
            let _ = pane.update_in(cx, |pane, window, cx| {
                let Some(Tab::Ready(tab)) = pane.tabs.get_mut(&script) else {
                    return;
                };
                let state = std::mem::replace(&mut tab.format, FormatState::Idle);
                if matches!(state, FormatState::Running { stale: false, .. })
                    && tab.editor.read(cx).text() == &snapshot
                {
                    match result {
                        Ok(formatted) => {
                            if !snapshot.chars().eq(formatted.chars()) {
                                tab.editor.update(cx, |editor, cx| {
                                    editor.replace_all(formatted, window, cx);
                                });
                            }
                        }
                        Err(error) => {
                            tab.format = FormatState::Failed(
                                format!("Couldn’t format solution: {error:#}").into(),
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn awaiting_puzzle_input(&self) -> bool {
        matches!(&self.run, RunState::Queued(run) if run.target == RunTarget::Input)
    }

    pub(crate) fn provide_run_cases(
        &mut self,
        cases: anyhow::Result<Vec<RunCase>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let QueuedRun {
            script,
            target,
            source,
            title,
        } = match std::mem::take(&mut self.run) {
            RunState::Queued(run) => run,
            state => {
                self.run = state;
                return;
            }
        };
        match cases {
            Ok(cases) => {
                let review_source = (target == RunTarget::Input).then(|| SourceSnapshot {
                    script,
                    text: source.clone(),
                });
                let job = self.backend.spawn(async move {
                    runner::run(script.language, script.part, source.to_string(), cases).await
                });
                self.run = RunState::Running {
                    title: title.clone(),
                    _abort: AbortRun(job.abort_handle()),
                };
                cx.spawn_in(window, async move |pane, cx| {
                    let result = finish(job).await;
                    let _ = pane.update_in(cx, |pane, _, cx| {
                        pane.finish_run(title, target, review_source, result, cx);
                    });
                })
                .detach();
            }
            Err(error) => {
                self.finish_run(title, target, None, Err(error), cx);
                return;
            }
        }
        cx.notify();
    }

    fn finish_run(
        &mut self,
        title: SharedString,
        target: RunTarget,
        review_source: Option<SourceSnapshot>,
        result: anyhow::Result<RunReport>,
        cx: &mut Context<Self>,
    ) {
        self.run = match result {
            Ok(report) => {
                let title = format!("{title} · {}", report.runtime).into();
                let (detail, output) = describe_report(report, target);
                RunState::Finished {
                    title,
                    detail: detail.into(),
                    failed: false,
                    review: review_source
                        .zip(output)
                        .map(|(source, output)| AnswerReview {
                            source,
                            output,
                            state: SubmissionState::Ready,
                        }),
                }
            }
            Err(error) => {
                let mut detail = String::from("Could not run:\n");
                append_output(&mut detail, &format!("{error:#}"));
                RunState::Finished {
                    title,
                    detail: detail.into(),
                    failed: true,
                    review: None,
                }
            }
        };
        cx.notify();
    }

    fn select(&mut self, script: Script, window: &Window, cx: &mut Context<Self>) {
        if script == self.active {
            return;
        }
        self.active = script;
        if !self.tabs.contains_key(&script) {
            self.load(script, window, cx);
        }
        cx.notify();
    }

    fn update_language_choices(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.language_select.update(cx, |select, cx| {
            select.set_items(language_choices(&self.tabs), window, cx);
        });
    }

    fn load(&mut self, script: Script, window: &Window, cx: &mut Context<Self>) {
        if matches!(self.tabs.get(&script), Some(Tab::Loading | Tab::Ready(_))) {
            return;
        }
        self.tabs.insert(script, Tab::Loading);
        let day = self.day;
        let Script { language, part } = script;
        let job = self
            .backend
            .disk(move |store| store.code(day, language, part));
        cx.spawn_in(window, async move |pane, cx| {
            let result = finish(job).await;
            let _ = pane.update_in(cx, |pane, window, cx| {
                let tab = match result {
                    Ok(source) => pane.open_tab(script, source, window, cx),
                    Err(error) => Tab::LoadFailed(
                        format!(
                            "Couldn’t open {} {}: {error:#}. Check the file, then try again.",
                            part.label(),
                            language.filename(),
                        )
                        .into(),
                    ),
                };
                pane.tabs.insert(script, tab);
                cx.notify();
            });
        })
        .detach();
    }

    fn open_tab(
        &self,
        script: Script,
        source: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Tab {
        let exists = source.is_some();
        let language = script.language;
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(language.grammar())
                .line_number(true)
                .tab_size(TabSize {
                    tab_size: match language {
                        Language::JavaScript => 2,
                        Language::Python | Language::Rust => 4,
                    },
                    hard_tabs: false,
                })
                .default_value(source.as_deref().unwrap_or_else(|| template(language)));
            state.lsp_mut().completion_provider = Some(Rc::new(SolutionCompletions {
                autocomplete: self.backend.autocomplete.clone(),
                runtime: self.backend.runtime.clone(),
                language,
            }));
            state
        });
        let document = Document::new(editor.read(cx).text().clone(), exists);
        let subscription = cx.subscribe_in(
            &editor,
            window,
            move |pane, editor, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event
                    && let Some(Tab::Ready(tab)) = pane.tabs.get_mut(&script)
                {
                    let was_dirty = tab.document.dirty;
                    tab.document.track_text(editor.read(cx).text());
                    tab.reschedule_autosave(script, window, cx);
                    match &mut tab.format {
                        FormatState::Running { stale, .. } => *stale = true,
                        FormatState::Failed(_) => {
                            tab.format = FormatState::Idle;
                            cx.notify();
                        }
                        FormatState::Idle => {}
                    }
                    let dirty_changed = tab.document.dirty != was_dirty;
                    if dirty_changed {
                        pane.update_language_choices(window, cx);
                    }
                    if dirty_changed
                        || (script == pane.active
                            && matches!(&pane.run, RunState::Finished { review: Some(review), .. }
                                if review.source.script == script && review.state.can_submit()))
                    {
                        cx.notify();
                    }
                }
            },
        );
        Tab::Ready(ReadyTab {
            editor,
            document,
            autosave: None,
            format: FormatState::Idle,
            _subscription: subscription,
        })
    }

    fn save(
        &mut self,
        script: Script,
        trigger: SaveTrigger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Tab::Ready(tab)) = self.tabs.get_mut(&script) else {
            return;
        };
        tab.autosave = None;
        let was_dirty = tab.document.dirty;
        let snapshot = tab.document.begin_save(tab.editor.read(cx).text(), trigger);
        if tab.document.dirty != was_dirty {
            self.update_language_choices(window, cx);
            cx.notify();
        }
        let Some(snapshot) = snapshot else {
            return;
        };
        let day = self.day;
        let Script { language, part } = script;
        let job = self.backend.disk(move |store| {
            store.save_code(day, language, part, &snapshot.to_string())?;
            Ok(snapshot)
        });
        cx.notify();
        cx.spawn_in(window, async move |pane, cx| {
            let result = finish(job).await.map_err(|error| {
                format!(
                    "Couldn’t save {} {}: {error:#}. Check local storage, then try Save again.",
                    part.label(),
                    language.filename(),
                )
                .into()
            });
            let _ = pane.update_in(cx, |pane, window, cx| {
                if let Some(Tab::Ready(tab)) = pane.tabs.get_mut(&script) {
                    let was_dirty = tab.document.dirty;
                    if tab.document.finish_save(result, tab.editor.read(cx).text()) {
                        tab.reschedule_autosave(script, window, cx);
                    }
                    if tab.document.dirty != was_dirty {
                        pane.update_language_choices(window, cx);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for CodeEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let active = self.active;
        let tab = self.tabs.get(&active);
        let ready = match tab {
            Some(Tab::Ready(tab)) => Some(tab),
            _ => None,
        };
        let document = ready.map(|tab| &tab.document);
        let run_available = ready.is_some() && !self.run.is_busy();
        let formatting = ready.is_some_and(|tab| matches!(tab.format, FormatState::Running { .. }));
        let file = format!("{} {}", active.part.label(), active.language.filename());
        let toolbar = TabBar::new("solution-tabs")
            .flex_shrink_0()
            .px_3()
            .selected_index(usize::from(active.part == Part::Two))
            .on_click(cx.listener(|pane, index, window, cx| {
                pane.select(
                    Script {
                        part: Part::ALL[*index],
                        ..pane.active
                    },
                    window,
                    cx,
                );
            }))
            .children(Part::ALL.into_iter().map(|part| {
                let dirty = self
                    .tabs
                    .get(&Script { part, ..active })
                    .is_some_and(Tab::is_dirty);
                KitTab::new().label(dirty_title(part.label(), dirty))
            }))
            .suffix(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .children(
                        [
                            ("run-tests", "Run Tests", IconName::Check, RunTarget::Tests),
                            ("run-input", "Run Input", IconName::Play, RunTarget::Input),
                        ]
                        .into_iter()
                        .map(|(id, label, icon, target)| {
                            Button::new(id)
                                .xsmall()
                                .ghost()
                                .icon(icon)
                                .accessibility_label(label)
                                .tooltip(label)
                                .disabled(!run_available)
                                .on_click(cx.listener(move |pane, _, _, cx| {
                                    pane.request_run(target, cx);
                                }))
                        }),
                    )
                    .when(active.language == Language::Rust, |rail| {
                        rail.child(
                            Button::new("format-solution")
                                .xsmall()
                                .ghost()
                                .icon(IconName::FileText)
                                .accessibility_label("Format solution")
                                .tooltip("Format solution")
                                .loading(formatting)
                                .disabled(ready.is_none() || formatting)
                                .on_click(cx.listener(|pane, _, window, cx| {
                                    pane.format_solution(window, cx);
                                })),
                        )
                    })
                    .child(
                        Select::new(&self.language_select)
                            .id("solution-language")
                            .accessibility_label("Solution language")
                            .small()
                            .w(px(104.)),
                    )
                    .child(
                        Button::new("save-solution")
                            .xsmall()
                            .ghost()
                            .icon(IconName::HardDrive)
                            .accessibility_label("Save solution")
                            .tooltip("Save solution")
                            .loading(document.is_some_and(Document::saving))
                            .disabled(!document.is_some_and(Document::can_save))
                            .on_click(cx.listener(|pane, _, window, cx| {
                                pane.save(pane.active, SaveTrigger::Manual, window, cx);
                            })),
                    ),
            );

        let run_detail = match &self.run {
            RunState::Idle => None,
            RunState::Queued(run) => Some((
                run.title.clone(),
                match run.target {
                    RunTarget::Tests => "Loading test cases…",
                    RunTarget::Input => "Loading puzzle input…",
                }
                .into(),
                false,
                None,
            )),
            RunState::Running { title, .. } => {
                Some((title.clone(), "Running locally…".into(), false, None))
            }
            RunState::Finished {
                title,
                detail,
                failed,
                review,
            } => Some((title.clone(), detail.clone(), *failed, review.as_ref())),
        };

        let body = match tab {
            Some(Tab::Ready(tab)) => div()
                .flex()
                .flex_col()
                .size_full()
                .when_some(
                    match &tab.document.save {
                        SaveState::Failed(error) => Some(error.clone()),
                        _ => None,
                    },
                    |body, error| {
                        body.child(
                            div()
                                .flex_none()
                                .px(px(12.))
                                .py(px(8.))
                                .text_sm()
                                .text_color(theme.danger)
                                .child(error),
                        )
                    },
                )
                .when_some(
                    match &tab.format {
                        FormatState::Failed(error) => Some(error.clone()),
                        _ => None,
                    },
                    |body, error| {
                        body.child(
                            div()
                                .id("solution-format-error")
                                .flex_none()
                                .max_h(px(96.))
                                .overflow_y_scroll()
                                .px(px(12.))
                                .py(px(8.))
                                .text_sm()
                                .text_color(theme.danger)
                                .child(error),
                        )
                    },
                )
                .child(
                    div().flex_1().min_h_0().child(
                        Editor::new(&tab.editor)
                            .h(relative(1.))
                            .appearance(false)
                            .aria_label(file),
                    ),
                ),
            Some(Tab::LoadFailed(error)) => div()
                .flex()
                .flex_col()
                .items_start()
                .gap_y(px(8.))
                .p(px(12.))
                .text_sm()
                .child(div().text_color(theme.danger).child(error.clone()))
                .child(
                    Button::new("retry-solution-load")
                        .small()
                        .label("Retry opening file")
                        .on_click(cx.listener(move |pane, _, window, cx| {
                            pane.load(active, window, cx);
                            cx.notify();
                        })),
                ),
            Some(Tab::Loading) | None => div()
                .p(px(12.))
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Opening file…"),
        };

        div()
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|pane, _: &SaveSolution, window, cx| {
                pane.save(pane.active, SaveTrigger::Manual, window, cx);
            }))
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(toolbar)
            .child(div().flex_1().min_h_0().overflow_hidden().child(body))
            .when_some(run_detail, |root, (title, detail, failed, review)| {
                root.child(
                    div()
                        .id("solution-run-results")
                        .track_scroll(&self.run_scroll)
                        .overflow_y_scroll()
                        .max_h(px(144.))
                        .min_h_0()
                        .border_t_1()
                        .border_color(theme.border)
                        .px_3()
                        .py_2()
                        .text_sm()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                        .when_some(review, |result, review| {
                            let answer_line = |id, text: SharedString| {
                                div()
                                    .id(id)
                                    .overflow_x_scroll()
                                    .w_full()
                                    .px_2()
                                    .py_1()
                                    .bg(theme.muted)
                                    .font_family(theme.mono_font_family.clone())
                                    .whitespace_nowrap()
                                    .child(div().child(text))
                            };
                            let status = review.state.status().map(|(label, message, failed)| {
                                div()
                                    .when(failed, |text| text.text_color(theme.danger))
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                                    .when_some(message, |status, message| {
                                        status.child(div().child(message.clone()))
                                    })
                            });
                            let action = review.state.can_submit().then(|| {
                                let revision = self.submission_revision;
                                let blocked = review.block_reason(active, tab, cx);
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_start()
                                    .gap_1()
                                    .when_some(blocked, |action, reason| {
                                        action.child(
                                            div().text_color(theme.muted_foreground).child(reason),
                                        )
                                    })
                                    .child(
                                        Button::new("submit-answer")
                                            .small()
                                            .label("Submit Answer")
                                            .disabled(blocked.is_some())
                                            .on_click(cx.listener(move |pane, _, _, cx| {
                                                pane.request_submission(revision, cx);
                                            })),
                                    )
                            });
                            result.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_start()
                                    .gap_1()
                                    .py_2()
                                    .child("Answer")
                                    .child(answer_line(
                                        "answer-preview",
                                        review.output.answer.clone(),
                                    ))
                                    .children(status)
                                    .children(action)
                                    .when_some(review.output.stdout.as_ref(), |answer, stdout| {
                                        answer
                                            .child("Stdout (before trimming)")
                                            .child(answer_line("answer-stdout", stdout.clone()))
                                    }),
                            )
                        })
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .when(failed, |text| text.text_color(theme.danger))
                                .child(detail),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_during_save_still_need_saving() {
        let mut document = Document::new(Rope::from("old"), true);
        let submitted = Rope::from("first edit");
        let later_edit = Rope::from("second edit");
        let snapshot = document
            .begin_save(&submitted, SaveTrigger::Autosave)
            .unwrap();
        document.track_text(&later_edit);
        assert!(!document.can_autosave());
        assert!(
            document
                .begin_save(&later_edit, SaveTrigger::Manual)
                .is_none()
        );
        assert!(document.finish_save(Ok(snapshot), &later_edit));

        assert!(document.needs_close_guard());
        let latest = document
            .begin_save(&later_edit, SaveTrigger::Autosave)
            .unwrap();
        assert_eq!(latest, "second edit");
        assert!(!document.finish_save(Ok(latest), &later_edit));
        assert!(!document.needs_close_guard());
    }

    #[test]
    fn undo_during_save_is_dirty_against_the_new_file() {
        let original = Rope::from("original");
        let mut document = Document::new(original.clone(), true);
        let snapshot = document
            .begin_save(&Rope::from("edited"), SaveTrigger::Autosave)
            .unwrap();
        document.track_text(&original);
        assert!(document.needs_close_guard());
        assert!(!document.can_autosave());
        assert!(document.finish_save(Ok(snapshot), &original));
        assert!(document.needs_close_guard());
        assert!(document.can_autosave());
    }

    #[test]
    fn undo_to_unsaved_template_needs_no_close_prompt_but_can_be_saved() {
        let initial = Rope::from(template(Language::Python));
        let mut document = Document::new(initial.clone(), false);
        assert!(
            document
                .begin_save(&initial, SaveTrigger::Autosave)
                .is_none()
        );
        document.track_text(&Rope::from(""));
        assert!(document.needs_close_guard());
        assert!(document.can_autosave());

        document.track_text(&initial);
        assert!(!document.needs_close_guard());
        assert!(
            document
                .begin_save(&initial, SaveTrigger::Autosave)
                .is_none()
        );
        let snapshot = document.begin_save(&initial, SaveTrigger::Manual).unwrap();
        assert!(!document.finish_save(Ok(snapshot), &initial));
        assert!(!document.can_save());
    }

    #[test]
    fn failed_autosave_leaves_the_edit_unsaved_without_a_follow_up() {
        let mut document = Document::new(Rope::from("saved"), true);
        let edit = Rope::from("unsaved");
        document.begin_save(&edit, SaveTrigger::Autosave).unwrap();

        assert!(!document.finish_save(Err("disk error".into()), &edit));
        assert!(document.needs_close_guard());
        assert!(matches!(&document.save, SaveState::Failed(_)));
        assert!(document.can_save());

        document.track_text(&Rope::from("saved"));
        assert!(!document.can_autosave());
    }
}
