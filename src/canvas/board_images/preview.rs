use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Instant,
};

use bevy::prelude::*;

use super::ImageAsset;
use crate::canvas::images::{ImagePixels, PreviewPixels, render_texture};

type PreviewResult = Result<PreviewPixels, Box<dyn std::error::Error + Send + Sync>>;
type Completed = (String, PreviewResult);
type LoaderState = (Mutex<Work>, Condvar);

const MAX_COMPLETED: usize = 8;

#[derive(Default)]
struct Work {
    queued: VecDeque<Arc<ImageAsset>>,
    loading: Option<String>,
    completed: Vec<Completed>,
    deadline: Option<Instant>,
    stopping: bool,
}

#[derive(Resource)]
pub(in crate::canvas) struct PreviewLoader {
    state: Arc<LoaderState>,
    thread: Option<JoinHandle<()>>,
}

impl PreviewLoader {
    pub(in crate::canvas) fn start(
        read: impl Fn(&str) -> PreviewResult + Send + 'static,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let state = Arc::new(LoaderState::default());
        let worker_state = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("board-image-preview".into())
            .spawn(move || {
                let (work, _) = &*worker_state;
                while let Some(asset) = next_asset(&worker_state, &wake) {
                    let result = load_preview(&asset, &read);
                    let mut work = work.lock().unwrap();
                    work.loading = None;
                    work.completed.push((asset.path.clone(), result));
                    drop(work);
                    wake();
                }
            })?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    pub(super) fn set_visible(&self, mut queued: VecDeque<Arc<ImageAsset>>) {
        let (work, changed) = &*self.state;
        let mut work = work.lock().unwrap();
        queued.retain(|asset| {
            work.loading.as_ref() != Some(&asset.path)
                && !work.completed.iter().any(|(path, _)| *path == asset.path)
        });
        work.queued = queued;
        changed.notify_one();
    }

    pub(super) fn take_completed(&self) -> Vec<Completed> {
        let (work, changed) = &*self.state;
        let mut work = work.lock().unwrap();
        let completed = std::mem::take(&mut work.completed);
        if !completed.is_empty() {
            changed.notify_one();
        }
        completed
    }

    pub(super) fn wake_at(&self, deadline: Option<Instant>) {
        let (work, changed) = &*self.state;
        work.lock().unwrap().deadline = deadline;
        changed.notify_one();
    }
}

impl Drop for PreviewLoader {
    fn drop(&mut self) {
        let (work, changed) = &*self.state;
        work.lock().unwrap().stopping = true;
        changed.notify_one();
        let _ = self.thread.take().unwrap().join();
    }
}

fn next_asset(state: &LoaderState, wake: &impl Fn()) -> Option<Arc<ImageAsset>> {
    let (work, changed) = state;
    let mut work = work.lock().unwrap();
    loop {
        if work.stopping {
            return None;
        }
        let remaining = work
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            work.deadline = None;
            wake();
        }
        // A camera move replaces queued work. Only the current decode can finish off screen.
        if work.completed.len() < MAX_COMPLETED
            && let Some(asset) = work.queued.pop_front()
        {
            work.loading = Some(asset.path.clone());
            return Some(asset);
        }
        work = match work.deadline.zip(remaining) {
            Some((_, remaining)) => changed.wait_timeout(work, remaining).unwrap().0,
            None => changed.wait(work).unwrap(),
        };
    }
}

fn load_preview(asset: &ImageAsset, read: &impl Fn(&str) -> PreviewResult) -> PreviewResult {
    if let Some(pending) = &asset.pending {
        let mut pending = pending.lock().unwrap();
        if let Some(pixels) = pending.as_mut() {
            if let Some(prepared) = pixels.take_prepared_preview() {
                return Ok(prepared);
            }
            if let ImagePixels::Static {
                original,
                thumbnail,
                ..
            } = pixels
            {
                let is_thumbnail = thumbnail.is_some();
                let image = thumbnail.as_ref().unwrap_or(original).clone();
                drop(pending);
                return Ok(PreviewPixels::Static(render_texture(image), is_thumbnail));
            }
        }
    }
    read(&asset.path)
}
