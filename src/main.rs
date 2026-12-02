mod aoc;
mod app;
mod backend;
mod code_editor;
mod puzzle_view;
mod runner;
mod storage;
mod submission;
mod ui;
mod workspace;

use anyhow::{Context as _, Result};
use gpui_kit::{
    AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, application, assets,
    open_window, px, size,
};

use crate::{app::Workbench, backend::Backend};

const TITLE: &str = "December Workbench";

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Start the Tokio runtime")?;
    let backend = Backend::new(runtime.handle().clone())?;

    application().with_assets(assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        code_editor::init(cx);
        let bounds = Bounds::centered(None, size(px(1240.), px(780.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(TITLE.into()),
                ..Default::default()
            }),
            window_min_size: Some(size(px(720.), px(570.))),
            ..Default::default()
        };
        let result = open_window(options, cx, move |window, cx| {
            let view = cx.new(|cx| Workbench::new(backend, window, cx));
            let weak = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                weak.update(cx, |view, cx| view.should_close(window, cx))
                    .unwrap_or(true)
            });
            view
        });
        if let Err(error) = result {
            eprintln!("Unable to open {TITLE}: {error:#}");
            cx.quit();
            return;
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}
