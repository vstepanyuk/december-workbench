use std::future::Future;

use anyhow::{Context as _, Result};
use tokio::{runtime::Handle, task::JoinHandle};

use crate::{aoc::Aoc, runner::autocomplete::Autocomplete, storage::Store};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fetch {
    CachedFirst,
    Refresh,
}

#[derive(Clone)]
pub(crate) struct Backend {
    pub(crate) aoc: Aoc,
    pub(crate) store: Store,
    pub(crate) autocomplete: Autocomplete,
    pub(crate) runtime: Handle,
}

impl Backend {
    pub(crate) fn new(runtime: Handle) -> Result<Self> {
        Ok(Self {
            aoc: Aoc::new()?,
            store: Store::new()?,
            autocomplete: Autocomplete::default(),
            runtime,
        })
    }

    pub(crate) fn spawn<T: Send + 'static>(
        &self,
        job: impl Future<Output = Result<T>> + Send + 'static,
    ) -> JoinHandle<Result<T>> {
        self.runtime.spawn(job)
    }

    pub(crate) fn disk<T: Send + 'static>(
        &self,
        job: impl FnOnce(Store) -> Result<T> + Send + 'static,
    ) -> JoinHandle<Result<T>> {
        let store = self.store.clone();
        self.runtime.spawn_blocking(move || job(store))
    }

    pub(crate) fn cached<T: Send + 'static>(
        &self,
        mode: Fetch,
        read: impl FnOnce(Store) -> Result<Option<T>> + Send + 'static,
        download: impl Future<Output = Result<T>> + Send + 'static,
        write: impl FnOnce(Store, &T) -> Result<()> + Send + 'static,
    ) -> JoinHandle<Result<T>> {
        let backend = self.clone();
        self.spawn(async move {
            if mode == Fetch::CachedFirst
                && let Some(data) = finish(backend.disk(read)).await?
            {
                return Ok(data);
            }
            let data = download.await?;
            finish(backend.disk(move |store| {
                write(store, &data)?;
                Ok(data)
            }))
            .await
        })
    }
}

pub(crate) async fn finish<T>(job: JoinHandle<Result<T>>) -> Result<T> {
    job.await
        .context("The background operation did not complete")?
}
