//! Completion over installed local language servers. The editor owns insertion and undo.

mod project;
mod protocol;

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionResponse, CompletionTextEdit, InsertTextFormat,
    Position, Range,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    sync::{Mutex, OnceCell},
    time::{Instant, timeout},
};

use crate::storage::Language;
use project::{Available, Plan, Project};
use protocol::{Protocol, ServerError};

const START_TIMEOUT: Duration = Duration::from_secs(12);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const RESTART_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub(crate) struct Autocomplete(Arc<Shared>);

#[derive(Default)]
struct Shared {
    available: OnceCell<Available>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    active: Option<Session>,
    failed: Option<(Language, Instant)>,
}

impl Autocomplete {
    pub(crate) async fn complete(
        &self,
        language: Language,
        source: String,
        offset: usize,
        trigger: CompletionContext,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<CompletionResponse> {
        let empty = || CompletionResponse::Array(Vec::new());
        let available = self
            .0
            .available
            .get_or_try_init(|| async { tokio::task::spawn_blocking(Available::discover).await })
            .await
            .context("Could not find installed language servers")?;
        let Some(plan) = available.plan(language, &source)? else {
            return Ok(empty());
        };
        let position = wire_position(&source, offset, plan.prefix_lines())?;
        let mut state = self.0.state.lock().await;
        if cancelled()
            || state
                .failed
                .is_some_and(|(failed, deadline)| failed == language && Instant::now() < deadline)
        {
            return Ok(empty());
        }

        // Only one server is kept alive across the retained day and part editors.
        // Replacing a server or Cargo manifest discards its temporary project.
        let (mut session, change) = match state.active.take() {
            Some(session) if session.plan == plan => (session, Some(source)),
            previous => {
                drop(previous);
                let opened = timeout(START_TIMEOUT, Session::open(plan, source))
                    .await
                    .context("Language server startup timed out")
                    .and_then(|result| result);
                match opened {
                    Ok(session) => (session, None),
                    Err(error) => {
                        state.failed = Some((language, Instant::now() + RESTART_DELAY));
                        return Err(error);
                    }
                }
            }
        };
        if cancelled() {
            state.active = Some(session);
            return Ok(empty());
        }

        let result = timeout(REQUEST_TIMEOUT, async {
            if let Some(source) = change {
                session.sync(source).await?;
            }
            session.complete(position, trigger).await
        })
        .await
        .context("Language server completion timed out")
        .and_then(|result| result);
        match result {
            Ok(value) => {
                let result =
                    completion_response(value, &session.source, session.plan.prefix_lines());
                state.active = Some(session);
                result
            }
            Err(error) if error.is::<ServerError>() => {
                // A server can reject an individual request during re-indexing.
                state.active = Some(session);
                Ok(empty())
            }
            Err(error) => {
                state.failed = Some((language, Instant::now() + RESTART_DELAY));
                Err(error)
            }
        }
    }
}

struct Session {
    plan: Plan,
    protocol: Protocol,
    _dir: TempDir,
    uri: String,
    version: u64,
    source: String,
}

impl Session {
    async fn open(plan: Plan, source: String) -> Result<Self> {
        let (plan, source, project) = tokio::task::spawn_blocking(move || {
            let project = plan.start(&source)?;
            Ok::<_, anyhow::Error>((plan, source, project))
        })
        .await
        .context("Could not prepare the language-server project")??;
        let Project {
            _dir,
            root_uri,
            uri,
            language_id,
            command,
            settings,
        } = project;
        let mut protocol = Protocol::start(command, &root_uri, settings).await?;
        protocol.notify("textDocument/didOpen", json!({
            "textDocument": {"uri": uri, "languageId": language_id, "version": 1, "text": plan.wrap(&source)}
        })).await?;
        Ok(Self {
            plan,
            protocol,
            _dir,
            uri,
            version: 1,
            source,
        })
    }

    async fn sync(&mut self, source: String) -> Result<()> {
        if source != self.source {
            self.version += 1;
            self.protocol
                .notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {"uri": self.uri, "version": self.version},
                        // Full snapshots include edits not yet written by autosave.
                        "contentChanges": [{ "text": self.plan.wrap(&source) }]
                    }),
                )
                .await?;
            self.source = source;
        }
        Ok(())
    }

    async fn complete(&mut self, position: Position, trigger: CompletionContext) -> Result<Value> {
        self.protocol
            .request(
                "textDocument/completion",
                json!({
                    "textDocument": {"uri": self.uri}, "position": position, "context": trigger
                }),
            )
            .await
    }
}

fn wire_position(source: &str, offset: usize, prefix_lines: u32) -> Result<Position> {
    let before = source
        .get(..offset)
        .context("Invalid completion cursor offset")?;
    let line = u32::try_from(before.bytes().filter(|&byte| byte == b'\n').count())?;
    let column = before.rsplit('\n').next().unwrap_or_default();
    Ok(Position::new(
        prefix_lines + line,
        u32::try_from(column.encode_utf16().count())?,
    ))
}

fn completion_response(
    value: Value,
    source: &str,
    prefix_lines: u32,
) -> Result<CompletionResponse> {
    if value.is_null() {
        return Ok(CompletionResponse::Array(Vec::new()));
    }
    let mut response: CompletionResponse =
        serde_json::from_value(value).context("Invalid language-server completion response")?;
    let items = match &mut response {
        CompletionResponse::Array(items) => items,
        CompletionResponse::List(list) => &mut list.items,
    };
    if !items.is_empty() {
        let lines: Vec<_> = source
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        items.retain_mut(|item| remap_completion(item, &lines, prefix_lines));
    }
    Ok(response)
}

fn remap_completion(item: &mut CompletionItem, lines: &[&str], prefix_lines: u32) -> bool {
    // Kit inserts plain text and does not apply additional edits such as auto-imports.
    if item.insert_text_format == Some(InsertTextFormat::SNIPPET)
        || item
            .additional_text_edits
            .as_ref()
            .is_some_and(|edits| !edits.is_empty())
    {
        return false;
    }
    let remap = |range: &mut Range| -> Option<()> {
        let editor_position = |position: Position| -> Option<Position> {
            let line = position.line.checked_sub(prefix_lines)?;
            let text = lines.get(line as usize)?;
            let mut utf16 = 0;
            let mut scalar = 0;
            for char in text.chars() {
                if utf16 >= position.character {
                    break;
                }
                utf16 += char.len_utf16() as u32;
                scalar += 1;
            }
            // Kit's Rope uses Unicode scalar columns, not LSP's UTF-16 columns.
            (utf16 == position.character).then_some(Position::new(line, scalar))
        };
        *range = Range::new(editor_position(range.start)?, editor_position(range.end)?);
        (range.start <= range.end).then_some(())
    };
    match &mut item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => remap(&mut edit.range).is_some(),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => {
            remap(&mut edit.insert).is_some() && remap(&mut edit.replace).is_some()
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_wrapper_and_utf16_columns_map_back_to_the_snippet() -> Result<()> {
        let source = "let s = \"🚀\"; s.le";
        let caret = wire_position(source, source.len(), 2)?;
        assert_eq!(caret, Position::new(2, 18));
        let response = json!([
            {"label": "len", "textEdit": {"range": {"start": {"line": 2, "character": 16}, "end": caret}, "newText": "len"}},
            {"label": "wrapper edit", "textEdit": {"range": {"start": {"line": 1, "character": 0}, "end": caret}, "newText": "bad"}},
            {"label": "split emoji", "textEdit": {"range": {"start": {"line": 2, "character": 10}, "end": caret}, "newText": "bad"}}
        ]);
        let CompletionResponse::Array(items) = completion_response(response, source, 2)? else {
            panic!("expected completion array");
        };
        assert_eq!(items.len(), 1);
        let Some(CompletionTextEdit::Edit(edit)) = &items[0].text_edit else {
            panic!("expected plain text edit");
        };
        assert_eq!(
            edit.range,
            Range::new(Position::new(0, 15), Position::new(0, 17))
        );
        Ok(())
    }
}
