// SPDX-License-Identifier: AGPL-3.0-only
use serde::{Deserialize, Serialize};
use std::{sync::Mutex, time::Duration};
use tokio::{sync::Notify, time::Instant};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorPlaybackCommand {
    Inspect,
    Pause,
    Step,
    Resume,
    Slow(u32),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MirrorPlaybackSnapshot {
    pub paused: bool,
    pub delay_ms: u32,
    pub waiting_type: Option<String>,
    pub waiting_type_truncated: bool,
    pub waiting_bytes: Option<usize>,
    pub released: u64,
}

#[derive(Default)]
struct State {
    paused: bool,
    step: bool,
    delay_ms: u32,
    waiting: Option<(String, usize, Instant)>,
    type_truncated: bool,
    held: Duration,
    hold_started: Option<Instant>,
    released: u64,
}

#[derive(Default)]
pub(super) struct Gate {
    state: Mutex<State>,
    changed: Notify,
}

impl Gate {
    pub(super) fn held_time(&self) -> Duration {
        let state = self.state.lock().unwrap();
        state.held
            + state
                .hold_started
                .map_or(Duration::ZERO, |start| start.elapsed())
    }
    pub(super) fn control(
        &self,
        cmd: MirrorPlaybackCommand,
    ) -> Result<MirrorPlaybackSnapshot, &'static str> {
        let mut state = self.state.lock().unwrap();
        match cmd {
            MirrorPlaybackCommand::Inspect => {}
            MirrorPlaybackCommand::Step
                if state.paused && state.waiting.is_some() && !state.step =>
            {
                state.step = true;
            }
            MirrorPlaybackCommand::Step => {
                return Err("step requires a paused copy waiting for dispatch")
            }
            MirrorPlaybackCommand::Slow(0 | 60001..) => {
                return Err("delay must be 1..=60000 milliseconds")
            }
            cmd => {
                state.paused = matches!(cmd, MirrorPlaybackCommand::Pause);
                state.delay_ms = match cmd {
                    MirrorPlaybackCommand::Slow(ms) => ms,
                    _ => 0,
                };
                state.step = false;
                if let Some((_, _, since)) = &mut state.waiting {
                    *since = Instant::now();
                }
            }
        }
        let snapshot = MirrorPlaybackSnapshot {
            paused: state.paused,
            delay_ms: state.delay_ms,
            waiting_type: state.waiting.as_ref().map(|(key, _, _)| key.clone()),
            waiting_type_truncated: state.waiting.is_some() && state.type_truncated,
            waiting_bytes: state.waiting.as_ref().map(|(_, bytes, _)| *bytes),
            released: state.released,
        };
        drop(state);
        if !matches!(cmd, MirrorPlaybackCommand::Inspect) {
            self.changed.notify_one();
        }
        Ok(snapshot)
    }

    pub(super) async fn before_dispatch(&self, key: &str, bytes: usize) -> Duration {
        {
            let mut state = self.state.lock().unwrap();
            if !state.paused && state.delay_ms == 0 {
                state.released = state.released.saturating_add(1);
                return state.held;
            }
            // Keep inspection metadata bounded even for custom local codec names.
            let mut end = key.len().min(256);
            while !key.is_char_boundary(end) {
                end -= 1;
            }
            state.type_truncated = end < key.len();
            let now = Instant::now();
            state.waiting = Some((key[..end].to_owned(), bytes, now));
            state.hold_started = Some(now);
        }
        loop {
            let until = {
                let mut state = self.state.lock().unwrap();
                let since = state.waiting.as_ref().unwrap().2;
                let at = since + Duration::from_millis(u64::from(state.delay_ms));
                if state.step || (!state.paused && Instant::now() >= at) {
                    state.step = false;
                    state.waiting = None;
                    state.released = state.released.saturating_add(1);
                    let elapsed = state.hold_started.take().unwrap().elapsed();
                    state.held += elapsed;
                    return state.held;
                }
                (!state.paused).then_some(at)
            };
            match until {
                Some(at) => tokio::select! {
                    _ = self.changed.notified() => {},
                    _ = tokio::time::sleep_until(at) => {},
                },
                None => self.changed.notified().await,
            }
        }
    }
}
