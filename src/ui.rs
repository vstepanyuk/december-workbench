use anyhow::Result;
use gpui_kit::{Div, SharedString, Styled as _, div};

#[derive(Default)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Loading,
    Failed(SharedString),
}

pub(crate) struct Resource<T> {
    pub(crate) value: Option<T>,
    pub(crate) phase: Phase,
}

impl<T> Default for Resource<T> {
    fn default() -> Self {
        Self {
            value: None,
            phase: Phase::Idle,
        }
    }
}

impl<T> Resource<T> {
    pub(crate) fn begin(&mut self) -> bool {
        if matches!(self.phase, Phase::Loading) {
            return false;
        }
        self.phase = Phase::Loading;
        true
    }

    pub(crate) fn finish(&mut self, result: Result<T>) {
        self.phase = match result {
            Ok(value) => {
                self.value = Some(value);
                Phase::Idle
            }
            Err(error) => Phase::Failed(format!("{error:#}").into()),
        };
    }
}

pub(crate) fn column() -> Div {
    div().flex().flex_col().min_w_0().min_h_0()
}

pub(crate) fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}
