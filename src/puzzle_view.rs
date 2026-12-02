use std::fmt::Write as _;

use gpui_kit::base::{ElementExt as _, POPUP_PRIORITY, TextSelection};
use gpui_kit::component::{
    menu::{PopupMenu, PopupMenuItem},
    text::{TextView, TextViewState, TextViewStyle},
};
use gpui_kit::{
    AppContext as _, Context, DismissEvent, Entity, EventEmitter, Focusable as _,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseUpEvent,
    ParentElement as _, Pixels, Point, Render, Styled as _, Subscription, WeakEntity, Window,
    anchored, deferred, div, point, px, rems,
};
use scraper::{ElementRef, Html};

use crate::aoc::ANSWER_CLASS;
use crate::storage::Part;

pub(crate) enum Capture {
    Input(String),
    Expected {
        index: usize,
        part: Part,
        text: String,
    },
}

pub(crate) struct PuzzleView {
    document: Entity<TextViewState>,
    fixture_count: usize,
    popup: Option<CapturePopup>,
    mouse_down_in_text: bool,
}

struct CapturePopup {
    menu: Entity<PopupMenu>,
    position: Point<Pixels>,
    text: String,
    _dismiss: Subscription,
}

#[derive(Clone, Copy)]
enum CaptureTarget {
    Input,
    Expected { index: usize, part: Part },
}

impl EventEmitter<Capture> for PuzzleView {}

impl PuzzleView {
    pub(crate) fn new(html: String, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let source = puzzle_markdown(&html);
        Self {
            document: cx.new(|cx| TextViewState::markdown(&source, cx)),
            fixture_count: 0,
            popup: None,
            mouse_down_in_text: false,
        }
    }

    pub(crate) fn set_fixture_count(&mut self, count: usize, cx: &mut Context<Self>) {
        if count != self.fixture_count {
            self.fixture_count = count;
            if self.popup.take().is_some() {
                cx.notify();
            }
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let from_document = match event.button {
            MouseButton::Left => std::mem::take(&mut self.mouse_down_in_text),
            MouseButton::Right => true,
            _ => false,
        };
        if !from_document {
            return;
        }

        let position = event.position;
        let view = cx.weak_entity();
        // The window's selection layer finishes the gesture during this dispatch.
        window.defer(cx, move |window, cx| {
            _ = view.update(cx, |view, cx| {
                view.open_popup(position, window, cx);
            });
        });
    }

    fn open_popup(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focus = self.document.read(cx).focus_handle().clone();
        if self.popup.is_some()
            || !focus.is_focused(window)
            || !TextSelection::has_selection(window, cx)
        {
            return false;
        }

        // The copy callback projects the final drag onto retained layouts even
        // before the next paint. Its string includes block separators outside
        // the selection; the source mapping gives us the actual rendered bytes.
        let _ = TextSelection::selected_text(window, cx);
        let document = self.document.read(cx);
        let rendered = document.rendered_text();
        let Some(range) = document
            .selected_source_range()
            .and_then(|range| rendered.range_for_source(range))
        else {
            return false;
        };
        let text = rendered.as_str()[range].to_owned();
        let bounds = document.bounds();
        let position = point(
            position.x.clamp(bounds.left(), bounds.right()),
            position.y.clamp(bounds.top(), bounds.bottom()),
        );

        let view = cx.weak_entity();
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            let mut menu = menu
                .action_context(focus)
                .accessibility_label("Save selected text")
                .scrollable(true)
                .item(capture_item(
                    "Save as test input",
                    CaptureTarget::Input,
                    &view,
                ));
            if self.fixture_count > 0 {
                menu = menu.separator();
            }
            for index in 0..self.fixture_count {
                for part in Part::ALL {
                    menu = menu.item(capture_item(
                        format!(
                            "Set expected output for test {} · {}",
                            index + 1,
                            part.label()
                        ),
                        CaptureTarget::Expected { index, part },
                        &view,
                    ));
                }
            }
            menu
        });
        let dismiss = cx.subscribe(&menu, |view, _, _: &DismissEvent, cx| {
            view.popup = None;
            cx.notify();
        });
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.popup = Some(CapturePopup {
            menu,
            position,
            text,
            _dismiss: dismiss,
        });
        cx.notify();
        true
    }

    fn capture(&mut self, target: CaptureTarget, cx: &mut Context<Self>) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        cx.emit(match target {
            CaptureTarget::Input => Capture::Input(popup.text),
            CaptureTarget::Expected { index, part } => Capture::Expected {
                index,
                part,
                text: popup.text,
            },
        });
        cx.notify();
    }
}

fn capture_item(
    label: impl Into<gpui_kit::SharedString>,
    target: CaptureTarget,
    view: &WeakEntity<PuzzleView>,
) -> PopupMenuItem {
    let view = view.clone();
    PopupMenuItem::new(label).on_click(move |_, _, cx| {
        _ = view.update(cx, |view, cx| view.capture(target, cx));
    })
}

impl Render for PuzzleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text_size = rems(0.875);
        let heading_size = text_size.to_pixels(window.rem_size());
        div()
            .id("puzzle-description")
            .size_full()
            .min_w_0()
            .min_h_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, event: &MouseDownEvent, window, cx| {
                    view.mouse_down_in_text =
                        TextSelection::is_selectable_at(event.position, window, cx);
                }),
            )
            .on_mouse_down_out(cx.listener(|view, event: &MouseDownEvent, _, _| {
                if event.button == MouseButton::Left {
                    view.mouse_down_in_text = false;
                }
            }))
            .capture_any_mouse_up(cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "f10" && event.keystroke.modifiers.shift {
                        let position = view.document.read(cx).bounds().origin;
                        if view.open_popup(position, window, cx) {
                            cx.stop_propagation();
                            window.prevent_default();
                        }
                    }
                }),
            )
            .child(
                TextView::new(&self.document)
                    .scrollable(true)
                    .p_4()
                    .text_size(text_size)
                    .style(TextViewStyle::default().heading_font_size(move |_, _| heading_size))
                    .selectable(true),
            )
            .children(self.popup.as_ref().map(|popup| {
                deferred(
                    anchored()
                        .position(popup.position + point(px(6.), px(6.)))
                        .snap_to_window_with_margin(px(8.))
                        .child(
                            div()
                                .relative()
                                .keep_text_selection("puzzle-capture-menu")
                                .child(popup.menu.clone()),
                        ),
                )
                .with_priority(POPUP_PRIORITY)
            }))
    }
}

// Kit 0.12 maps Markdown selections to exact rendered byte ranges, but does
// not map HTML selections. Transcribe the cached AoC fragment at this boundary
// so punctuation, spaces, and code line feeds never need to be trimmed on save.
fn puzzle_markdown(html: &str) -> String {
    let fragment = Html::parse_fragment(html);
    let mut writer = Markdown::default();
    writer.children(fragment.root_element());
    writer.source
}

#[derive(Default)]
struct Markdown {
    source: String,
    in_line: bool,
    pending_space: bool,
}

impl Markdown {
    fn children(&mut self, element: ElementRef<'_>) {
        for child in element.children() {
            if let Some(text) = child.value().as_text() {
                self.literal(&text.text);
            } else if let Some(element) = ElementRef::wrap(child) {
                self.element(element);
            }
        }
    }

    fn element(&mut self, element: ElementRef<'_>) {
        match element.value().name() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block_break();
                let level = usize::from(element.value().name().as_bytes()[1] - b'0');
                self.source.extend(std::iter::repeat_n('#', level));
                self.source.push(' ');
                self.children(element);
                self.block_break();
            }
            "p" if is_accepted_answer(element) => {
                self.block_break();
                self.source.push_str(r##"<mark color="#2da44e40">"##);
                self.children(element);
                self.source.push_str("</mark>");
                self.block_break();
            }
            "article" | "section" | "div" | "p" => {
                self.block_break();
                self.children(element);
                self.block_break();
            }
            "pre" => {
                self.block_break();
                let code = element.text().collect::<String>();
                let fence = backticks(&code, 3);
                // The fence's separator newline is not part of CommonMark's
                // code value. Keep it separate from the sample's final newline.
                let _ = write!(self.source, "{fence}\n{code}\n{fence}\n\n");
            }
            "code" => {
                self.flush_space();
                let code = element.text().collect::<String>();
                let fence = backticks(&code, 1);
                let pad = if code.bytes().all(|byte| byte == b' ') {
                    ""
                } else {
                    " "
                };
                // Match the mark to the exact code span so Kit combines it
                // with the code style instead of letting the gray fill win.
                let accepted = element
                    .parent()
                    .and_then(ElementRef::wrap)
                    .is_some_and(is_accepted_answer);
                if accepted {
                    self.source.push_str(r##"<mark color="#3fb950b3">"##);
                }
                let _ = write!(self.source, "{fence}{pad}{code}{pad}{fence}");
                if accepted {
                    self.source.push_str("</mark>");
                }
                self.in_line |= !code.is_empty();
            }
            "em" | "i" => self.mark("em", element),
            "strong" | "b" => self.mark("strong", element),
            "del" | "s" => self.mark("del", element),
            "u" => self.mark("u", element),
            "br" => {
                self.source.push_str("\\\n");
                self.in_line = false;
                self.pending_space = false;
            }
            "ul" | "ol" => self.list(element),
            "a" if let Some(href) = element.value().attr("href") => {
                self.flush_space();
                self.source.push('[');
                self.children(element);
                self.source.push_str("](");
                self.destination(href);
                self.source.push(')');
            }
            "img" if let Some(src) = element.value().attr("src") => {
                self.flush_space();
                self.source.push_str("![");
                self.literal(element.value().attr("alt").unwrap_or(""));
                self.source.push_str("](");
                self.destination(src);
                self.source.push(')');
                self.in_line = true;
            }
            "script" | "style" => {}
            _ => self.children(element),
        }
    }

    fn mark(&mut self, tag: &str, element: ElementRef<'_>) {
        self.flush_space();
        let _ = write!(self.source, "<{tag}>");
        self.children(element);
        let _ = write!(self.source, "</{tag}>");
    }

    fn list(&mut self, list: ElementRef<'_>) {
        self.block_break();
        let marker = if list.value().name() == "ol" {
            let start = list
                .value()
                .attr("start")
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(1);
            format!("{start}. ")
        } else {
            "- ".to_owned()
        };
        let mut item_source = Self::default();
        for item in list
            .child_elements()
            .filter(|item| item.value().name() == "li")
        {
            item_source.children(item);
            let text = item_source.source.trim_end_matches('\n');
            self.source.push_str(&marker);
            for (index, line) in text.lines().enumerate() {
                if index > 0 && !line.is_empty() {
                    self.source.extend(std::iter::repeat_n(' ', marker.len()));
                }
                self.source.push_str(line);
                self.source.push('\n');
            }
            if text.is_empty() {
                self.source.push('\n');
            }
            item_source.source.clear();
            item_source.in_line = false;
            item_source.pending_space = false;
        }
        self.block_break();
    }

    fn literal(&mut self, text: &str) {
        for ch in text.chars() {
            if matches!(ch, ' ' | '\t' | '\r' | '\n' | '\x0c') {
                self.pending_space = self.in_line;
                continue;
            }
            self.flush_space();
            if ch.is_ascii_punctuation() {
                self.source.push('\\');
            }
            self.source.push(ch);
            self.in_line = true;
        }
    }

    fn destination(&mut self, url: &str) {
        self.source.push('<');
        if url.starts_with('/') && !url.starts_with("//") {
            self.source.push_str("https://adventofcode.com");
        }
        for ch in url.chars() {
            if matches!(ch, '<' | '>' | '\\' | ' ') || ch.is_ascii_control() {
                let _ = write!(self.source, "%{:02X}", u32::from(ch));
            } else {
                if ch == '&' {
                    self.source.push('\\');
                }
                self.source.push(ch);
            }
        }
        self.source.push('>');
    }

    fn flush_space(&mut self) {
        if std::mem::take(&mut self.pending_space) {
            self.source.push(' ');
        }
    }

    fn block_break(&mut self) {
        if !self.source.is_empty() && !self.source.ends_with("\n\n") {
            if !self.source.ends_with('\n') {
                self.source.push('\n');
            }
            self.source.push('\n');
        }
        self.in_line = false;
        self.pending_space = false;
    }
}

fn is_accepted_answer(element: ElementRef<'_>) -> bool {
    element
        .value()
        .has_class(ANSWER_CLASS, scraper::CaseSensitivity::CaseSensitive)
}

fn backticks(content: &str, minimum: usize) -> String {
    let longest = content
        .as_bytes()
        .split(|&byte| byte != b'`')
        .map(<[u8]>::len)
        .max()
        .unwrap_or_default();
    "`".repeat(minimum.max(longest + 1))
}

#[cfg(test)]
mod tests {
    use super::puzzle_markdown;

    #[test]
    fn accepted_answer_keeps_selectable_inline_code_inside_green_highlight() {
        let html = "<p class=\"puzzle-answer\">Your puzzle answer was <code>42</code>.</p>";
        assert_eq!(
            puzzle_markdown(html),
            concat!(
                "<mark color=\"#2da44e40\">Your puzzle answer was ",
                "<mark color=\"#3fb950b3\">` 42 `</mark>\\.</mark>\n\n",
            ),
        );
    }

    #[test]
    fn markdown_fence_keeps_sample_padding_and_blank_lines() {
        let html = "<pre><code>\n   a &lt; b  \n```\n  end\n\n</code></pre>";
        assert_eq!(
            puzzle_markdown(html),
            "````\n\n   a < b  \n```\n  end\n\n\n````\n\n"
        );
    }

    #[test]
    fn inline_expected_result_is_not_a_separate_block() {
        let html = "<p>The output is <em><code>42</code></em>.</p>";
        assert_eq!(
            puzzle_markdown(html),
            "The output is <em>` 42 `</em>\\.\n\n"
        );
    }
}
