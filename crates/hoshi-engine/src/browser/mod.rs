//! The headless browser agents drive, a page per thread: real input events, the accessibility
//! tree with refs to act on, screenshots and console.

mod act;
mod cdp;
pub(crate) mod html;
mod keys;
mod launch;
mod outline;
mod refs;
pub(crate) mod tools;

pub use launch::find_browser;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cdp::{CALL_TIMEOUT, CallOutcome, Connection};
use launch::BrowserProcess;
use refs::{Place, Refs, Tree, text_of};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_SIZE: (u32, u32) = (1280, 800);
const SCREEN_SIZE: (u32, u32) = (1920, 1080);
const CONSOLE_KEPT: usize = 200;
/// Dialogs in a row dismissed for a page to go elsewhere.
const MAX_DISMISSED: usize = 20;
/// The longest side of a screenshot, in pixels.
const MAX_SCREENSHOT_SIDE: f64 = 1600.0;
const READY_POLL: Duration = Duration::from_millis(100);
const SCREENCAST_QUALITY: u8 = 85;
const SCREENCAST_SETTLE_DELAY: Duration = Duration::from_millis(400);
const SCREENCAST_BURST_SETTLE_DELAYS: &[Duration] = &[SCREENCAST_SETTLE_DELAY];
const SCREENCAST_NAV_SETTLE_DELAYS: &[Duration] = &[
    SCREENCAST_SETTLE_DELAY,
    Duration::from_millis(1200),
    Duration::from_millis(2500),
    Duration::from_millis(4000),
];
const SCREENCAST_STAGED_NAV_WINDOW: Duration = Duration::from_secs(8);
const SCREENCAST_BURST_WINDOW: Duration = Duration::from_millis(400);
/// Each restart for dropped frames waits twice as long as the last, up to this many doublings.
const MAX_DROPPED_BACKOFF: u32 = 3;
/// How long without such a restart until the next one waits the least again.
const DROPPED_BACKOFF_RESET: Duration = Duration::from_secs(8);
const SCREENCAST_SETTLE_FRAME_TTL: Duration = Duration::from_secs(2);
const SETTLE_WAKE_SLICE: Duration = Duration::from_millis(50);
const MAX_SETTLE_RETRIES: usize = 4;
const SETTLE_CANCELLED: &str = "cancelled";
const MAX_SCALE: f64 = 3.0;
const METRICS_RECOVERY_COOLDOWN: Duration = Duration::from_millis(250);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);

fn screencast_params((width, height): (u32, u32)) -> Value {
    json!({
        "format": "jpeg",
        "quality": SCREENCAST_QUALITY,
        "maxWidth": width,
        "maxHeight": height,
        "everyNthFrame": 1,
    })
}

/// `size` in device pixels at `scale`.
fn device_pixels(size: (u32, u32), scale: f64) -> (u32, u32) {
    let side = |side: u32| (f64::from(side) * scale).round().max(1.0) as u32;
    (side(size.0), side(size.1))
}

fn layout_pixels(size: (u32, u32), zoom: f64) -> (u32, u32) {
    let side = |side: u32| (f64::from(side) / zoom).round().max(1.0) as u32;
    (side(size.0), side(size.1))
}

fn expected_frame_pixels(size: (u32, u32), zoom: f64, scale: f64, screen_dpr: f64) -> (u32, u32) {
    let (layout_w, layout_h) = layout_pixels(size, zoom);
    let dsf = (zoom * scale).min(screen_dpr);
    let surface_w = f64::from(layout_w) * dsf;
    let surface_h = f64::from(layout_h) * dsf;
    let (max_w, max_h) = device_pixels(size, scale);
    let fit = 1.0_f64
        .min(f64::from(max_w) / surface_w)
        .min(f64::from(max_h) / surface_h);
    (
        (surface_w * fit).round().max(1.0) as u32,
        (surface_h * fit).round().max(1.0) as u32,
    )
}

/// The width and height of a JPEG, from its frame header.
fn jpeg_size(jpeg: &[u8]) -> Option<(u32, u32)> {
    if jpeg.len() < 4 || jpeg[0] != 0xff || jpeg[1] != 0xd8 {
        return None;
    }
    let mut at = 2;
    while at + 1 < jpeg.len() {
        while at < jpeg.len() && jpeg[at] != 0xff {
            at += 1;
        }
        while at < jpeg.len() && jpeg[at] == 0xff {
            at += 1;
        }
        if at >= jpeg.len() {
            return None;
        }
        let marker = jpeg[at];
        at += 1;
        if marker == 0x00 || marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        if marker == 0xd9 || marker == 0xda {
            return None;
        }
        if at + 2 > jpeg.len() {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([jpeg[at], jpeg[at + 1]]));
        if length < 2 || at + length > jpeg.len() {
            return None;
        }
        let is_sof = matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        );
        if is_sof && length >= 7 {
            let side = |from: usize| u32::from(u16::from_be_bytes([jpeg[from], jpeg[from + 1]]));
            return Some((side(at + 5), side(at + 3)));
        }
        at += length;
    }
    None
}

fn metrics_params(size: (u32, u32), zoom: f64, scale: f64) -> Value {
    let (width, height) = layout_pixels(size, zoom);
    json!({
        "width": width,
        "height": height,
        "deviceScaleFactor": zoom * scale,
        "mobile": false,
    })
}

struct TimedLock {
    held: Mutex<bool>,
    ready: Condvar,
}

struct TimedLockGuard<'a>(&'a TimedLock);

impl Drop for TimedLockGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.0.held) = false;
        self.0.ready.notify_all();
    }
}

impl Default for TimedLock {
    fn default() -> Self {
        Self::new()
    }
}

impl TimedLock {
    fn new() -> Self {
        Self {
            held: Mutex::new(false),
            ready: Condvar::new(),
        }
    }

    fn lock(&self) -> TimedLockGuard<'_> {
        let mut held = lock(&self.held);
        while *held {
            held = self
                .ready
                .wait(held)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *held = true;
        TimedLockGuard(self)
    }

    fn try_lock(&self) -> Option<TimedLockGuard<'_>> {
        let mut held = lock(&self.held);
        if *held {
            return None;
        }
        *held = true;
        Some(TimedLockGuard(self))
    }

    fn lock_until(&self, deadline: Instant) -> Option<TimedLockGuard<'_>> {
        let mut held = lock(&self.held);
        while *held {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, result) = self
                .ready
                .wait_timeout(held, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            held = guard;
            if *held && result.timed_out() {
                return None;
            }
        }
        *held = true;
        Some(TimedLockGuard(self))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PageScreen {
    dpr: f64,
    size: (u32, u32),
    streaming: bool,
    token: u64,
}

/// The headless browser's virtual screen, kept at the highest DPR any streaming page paints at
/// so screencasts stay sharp on HiDPI displays without forcing a permanent 3x mismatch.
#[derive(Default)]
struct Screen {
    state: Mutex<ScreenState>,
    rpc: TimedLock,
}

struct ScreenState {
    id: Option<String>,
    initial_size: (u32, u32),
    applied: Option<((u32, u32), f64)>,
    next_token: u64,
    pages: HashMap<String, PageScreen>,
}

impl Default for ScreenState {
    fn default() -> Self {
        Self {
            id: None,
            initial_size: SCREEN_SIZE,
            applied: Some((SCREEN_SIZE, 1.0)),
            next_token: 0,
            pages: HashMap::new(),
        }
    }
}

impl ScreenState {
    fn wanted(&self) -> ((u32, u32), f64) {
        let any_streaming = self.pages.values().any(|page| page.streaming);
        let dpr = self
            .pages
            .values()
            .filter(|page| !any_streaming || page.streaming)
            .map(|page| page.dpr)
            .fold(1.0_f64, f64::max)
            .clamp(1.0, MAX_SCALE);
        let (mut width, mut height) = (
            self.initial_size.0.max(SCREEN_SIZE.0),
            self.initial_size.1.max(SCREEN_SIZE.1),
        );
        for page in self.pages.values() {
            width = width.max(page.size.0);
            height = height.max(page.size.1);
        }
        ((width, height), dpr)
    }

    fn needed(&self) -> Option<(String, (u32, u32), f64)> {
        let id = self.id.as_ref()?;
        let (size, dpr) = self.wanted();
        if self.applied.is_some_and(|(applied_size, applied_dpr)| {
            size == applied_size && (dpr - applied_dpr).abs() <= 1e-4
        }) {
            return None;
        }
        Some((id.clone(), size, dpr))
    }

    fn record_update_error(&mut self, error: &str) -> bool {
        if error.contains("wasn't found") || error.contains("not implemented") {
            self.id = None;
            return false;
        }
        if error.contains("didn't answer") {
            self.applied = None;
        }
        true
    }
}

impl Screen {
    fn discover(connection: &Connection) -> Self {
        if cfg!(target_os = "macos") {
            return Self::default();
        }
        let info = connection
            .call_within(
                "Emulation.getScreenInfos",
                json!({}),
                None,
                RECOVERY_TIMEOUT,
            )
            .ok();
        let screens = info
            .as_ref()
            .and_then(|value| value["screenInfos"].as_array());
        let primary = screens.and_then(|list| {
            list.iter()
                .find(|screen| screen["isPrimary"] == true)
                .or_else(|| list.first())
        });
        let id = primary
            .and_then(|screen| screen["id"].as_str())
            .map(str::to_owned);
        let side = |key: &str, fallback: u32| {
            primary
                .and_then(|screen| screen[key].as_u64())
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0)
                .unwrap_or(fallback)
        };
        let initial_size = (side("width", SCREEN_SIZE.0), side("height", SCREEN_SIZE.1));
        let applied_dpr = primary
            .and_then(|screen| screen["devicePixelRatio"].as_f64())
            .filter(|value| value.is_finite() && *value >= 1.0)
            .unwrap_or(1.0);
        Self {
            state: Mutex::new(ScreenState {
                id,
                initial_size,
                applied: Some((initial_size, applied_dpr)),
                next_token: 0,
                pages: HashMap::new(),
            }),
            rpc: TimedLock::new(),
        }
    }

    fn set_page_within(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        target_id: &str,
        size: (u32, u32),
        dpr: f64,
        timeout: Duration,
    ) -> (u64, Option<PageScreen>) {
        let dpr = dpr.clamp(1.0, MAX_SCALE);
        let (token, previous) = {
            let mut state = lock(&self.state);
            state.next_token = state.next_token.wrapping_add(1);
            let token = state.next_token;
            let streaming = state
                .pages
                .get(target_id)
                .is_some_and(|page| page.streaming);
            let previous = state.pages.insert(
                target_id.to_owned(),
                PageScreen {
                    dpr,
                    size,
                    streaming,
                    token,
                },
            );
            (token, previous)
        };
        self.sync_within(connection, timeout);
        (token, previous)
    }

    fn restore_page_within(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        target_id: &str,
        token: u64,
        previous: Option<PageScreen>,
        timeout: Duration,
    ) {
        let restored = {
            let mut state = lock(&self.state);
            if state
                .pages
                .get(target_id)
                .is_none_or(|current| current.token != token)
            {
                false
            } else {
                match previous {
                    Some(page) => {
                        state.pages.insert(target_id.to_owned(), page);
                    }
                    None => {
                        state.pages.remove(target_id);
                    }
                }
                true
            }
        };
        if restored {
            self.sync_within(connection, timeout);
        }
    }

    fn set_streaming(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        target_id: &str,
        streaming: bool,
    ) {
        let changed = {
            let mut state = lock(&self.state);
            match state.pages.get_mut(target_id) {
                Some(page) if page.streaming != streaming => {
                    page.streaming = streaming;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.sync_within(connection, RECOVERY_TIMEOUT);
        }
    }

    fn release(self: &Arc<Self>, connection: &Arc<Connection>, target_id: &str) {
        let removed = lock(&self.state).pages.remove(target_id).is_some();
        if removed {
            self.sync_within(connection, RECOVERY_TIMEOUT);
        }
    }

    fn applied_dpr(&self) -> Option<f64> {
        if cfg!(target_os = "macos") {
            return Some(MAX_SCALE);
        }
        lock(&self.state).applied.map(|(_, dpr)| dpr)
    }

    fn spawn_sync(self: &Arc<Self>, connection: &Arc<Connection>) {
        let screen = self.clone();
        let connection = Arc::downgrade(connection);
        thread::spawn(move || {
            if let Some(connection) = connection.upgrade() {
                screen.sync_within(&connection, RECOVERY_TIMEOUT);
            }
        });
    }

    fn sync_within(self: &Arc<Self>, connection: &Arc<Connection>, timeout: Duration) {
        if lock(&self.state).needed().is_none() {
            return;
        }
        if timeout.is_zero() {
            self.spawn_sync(connection);
            return;
        }
        let deadline = Instant::now() + timeout;
        let Some(_rpc) = self.rpc.lock_until(deadline) else {
            self.spawn_sync(connection);
            return;
        };
        loop {
            let Some((id, size, dpr)) = lock(&self.state).needed() else {
                return;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.spawn_sync(connection);
                return;
            }
            match connection.call_within(
                "Emulation.updateScreen",
                json!({
                    "screenId": id,
                    "width": size.0,
                    "height": size.1,
                    "devicePixelRatio": dpr,
                }),
                None,
                remaining,
            ) {
                Ok(_) => {
                    lock(&self.state).applied = Some((size, dpr));
                }
                Err(error) => {
                    let should_log = lock(&self.state).record_update_error(&error);
                    if should_log && connection.is_open() {
                        eprintln!("hoshi: browser screen update failed: {error}");
                    }
                    return;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SettlePlan {
    epoch: u64,
    staged: bool,
    nav_generation: u64,
}

fn is_staged_nav_mime(mime: Option<&str>) -> bool {
    match mime {
        Some(mime) => !mime.eq_ignore_ascii_case("text/html"),
        None => true,
    }
}

/// A frame of the wrong size isn't shown, yet it may hold the page's last paint: until a good
/// one follows, the screencast restarts to send it again.
#[derive(Default)]
struct DroppedFrame {
    /// When the first one since the last good frame came, or the last restart since then.
    at: Option<Instant>,
    /// The pending settle is only for this frame, so a good one calls it off.
    settling: bool,
    restarts: u32,
    restarted_at: Option<Instant>,
}

impl DroppedFrame {
    fn wait(&self, now: Instant) -> Duration {
        let wait = SCREENCAST_SETTLE_DELAY * (1 << self.restarts.min(MAX_DROPPED_BACKOFF));
        self.at.map_or(Duration::ZERO, |at| {
            (at + wait).saturating_duration_since(now)
        })
    }

    fn note_restart(&mut self, now: Instant) {
        if let Some(at) = &mut self.at {
            *at = now;
        }
        if self.settling {
            self.restarts += 1;
            self.restarted_at = Some(now);
        }
    }

    fn called_off(&self) -> bool {
        self.settling && self.at.is_none()
    }
}

struct Viewport {
    size: (u32, u32),
    zoom: f64,
    scale: f64,
    suppress: usize,
    good_frame_seq: u64,
    recovered_at: Option<Instant>,
    retry_scheduled: bool,
    pending_recovery_seq: Option<u64>,
    target_id: String,
    streaming: bool,
    stream_epoch: u64,
    last_frame_at: Option<Instant>,
    navigated_seq: Option<u64>,
    nav_staged: bool,
    staged_nav_until: Option<Instant>,
    settle_nav_generation: u64,
    burst_while_pending: bool,
    settle_pending: bool,
    settle_after: Option<(u64, Instant)>,
    dropped: DroppedFrame,
}

impl Viewport {
    fn new(size: (u32, u32)) -> Self {
        Self {
            size,
            zoom: 1.0,
            scale: 1.0,
            suppress: 0,
            good_frame_seq: 0,
            recovered_at: None,
            retry_scheduled: false,
            pending_recovery_seq: None,
            target_id: String::new(),
            streaming: false,
            stream_epoch: 0,
            last_frame_at: None,
            navigated_seq: None,
            nav_staged: false,
            staged_nav_until: None,
            settle_nav_generation: 0,
            burst_while_pending: false,
            settle_pending: false,
            settle_after: None,
            dropped: DroppedFrame::default(),
        }
    }

    fn bump_stream_epoch(&mut self) {
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        self.burst_while_pending = false;
        self.settle_pending = false;
        self.settle_after = None;
        self.dropped = DroppedFrame::default();
    }

    fn start_stream(&mut self) {
        self.streaming = true;
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        self.last_frame_at = None;
        self.navigated_seq = None;
        self.burst_while_pending = false;
        self.settle_pending = false;
        self.settle_after = None;
        self.dropped = DroppedFrame::default();
    }

    fn stop_stream(&mut self) {
        self.streaming = false;
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        self.last_frame_at = None;
        self.navigated_seq = None;
        self.nav_staged = false;
        self.staged_nav_until = None;
        self.burst_while_pending = false;
        self.settle_pending = false;
        self.settle_after = None;
        self.dropped = DroppedFrame::default();
    }

    fn note_navigation(&mut self, seq: u64, staged: bool) {
        if self.streaming {
            self.navigated_seq = Some(seq);
            self.nav_staged = staged;
            if !staged {
                self.staged_nav_until = None;
            }
            self.settle_after = None;
            self.dropped = DroppedFrame {
                settling: self.dropped.settling,
                ..DroppedFrame::default()
            };
        }
    }

    fn arm_navigation_settle(&mut self, now: Instant) -> Option<SettlePlan> {
        if !self.streaming || self.navigated_seq.is_none() {
            return None;
        }
        self.last_frame_at = Some(now);
        self.navigated_seq = None;
        self.burst_while_pending = false;
        let staged = self.nav_staged;
        self.staged_nav_until = staged.then_some(now + SCREENCAST_STAGED_NAV_WINDOW);
        self.settle_nav_generation = self.settle_nav_generation.wrapping_add(1);
        self.dropped.settling = false;
        if self.settle_pending {
            return None;
        }
        self.settle_pending = true;
        Some(SettlePlan {
            epoch: self.stream_epoch,
            staged,
            nav_generation: self.settle_nav_generation,
        })
    }

    fn rearm_staged_nav_if_active(&mut self, now: Instant) -> Option<SettlePlan> {
        if !self.streaming {
            return None;
        }
        let until = self.staged_nav_until?;
        if now >= until {
            self.staged_nav_until = None;
            return None;
        }
        self.last_frame_at = Some(now);
        self.nav_staged = true;
        self.burst_while_pending = false;
        self.dropped.settling = false;
        if self.settle_pending {
            self.settle_nav_generation = self.settle_nav_generation.wrapping_add(1);
            return None;
        }
        self.settle_pending = true;
        Some(SettlePlan {
            epoch: self.stream_epoch,
            staged: true,
            nav_generation: self.settle_nav_generation,
        })
    }

    fn record_good_frame(
        &mut self,
        received_at: Instant,
        event_seq: u64,
        coalesced: bool,
    ) -> Option<SettlePlan> {
        self.good_frame_seq = self.good_frame_seq.wrapping_add(1);
        self.dropped.at = None;
        let nav_ready = self.navigated_seq.is_some_and(|nav| event_seq >= nav);
        if let Some((min_seq, deadline)) = self.settle_after {
            if received_at <= deadline && !nav_ready {
                if event_seq > min_seq {
                    self.settle_after = None;
                    self.last_frame_at = None;
                }
                return None;
            }
            self.settle_after = None;
        }
        let prev = self.last_frame_at.replace(received_at);
        let in_burst = coalesced
            || prev
                .and_then(|at| received_at.checked_duration_since(at))
                .is_some_and(|gap| gap < SCREENCAST_BURST_WINDOW);
        if nav_ready {
            self.navigated_seq = None;
            self.burst_while_pending = false;
            self.staged_nav_until = self
                .nav_staged
                .then_some(received_at + SCREENCAST_STAGED_NAV_WINDOW);
            self.settle_nav_generation = self.settle_nav_generation.wrapping_add(1);
            self.dropped.settling = false;
        }
        if !self.streaming {
            return None;
        }
        if self.settle_pending {
            if in_burst {
                self.burst_while_pending = true;
                self.dropped.settling = false;
            }
            return None;
        }
        if in_burst || nav_ready {
            self.settle_pending = true;
            Some(SettlePlan {
                epoch: self.stream_epoch,
                staged: nav_ready && self.nav_staged,
                nav_generation: self.settle_nav_generation,
            })
        } else {
            None
        }
    }

    fn record_dropped_frame(
        &mut self,
        epoch: u64,
        received_at: Instant,
        event_seq: u64,
    ) -> Option<SettlePlan> {
        if !self.streaming
            || self.stream_epoch != epoch
            || self.navigated_seq.is_some_and(|nav| event_seq < nav)
        {
            return None;
        }
        if self
            .settle_after
            .is_some_and(|(min_seq, deadline)| received_at <= deadline && event_seq <= min_seq)
        {
            return None;
        }
        if self
            .dropped
            .restarted_at
            .is_some_and(|at| received_at.saturating_duration_since(at) >= DROPPED_BACKOFF_RESET)
        {
            self.dropped.restarts = 0;
            self.dropped.restarted_at = None;
        }
        self.dropped.at.get_or_insert(received_at);
        if self.settle_pending {
            return None;
        }
        self.dropped.settling = true;
        self.settle_pending = true;
        Some(SettlePlan {
            epoch: self.stream_epoch,
            staged: false,
            nav_generation: self.settle_nav_generation,
        })
    }

    fn clear_settle_pending(&mut self, epoch: u64) {
        if self.stream_epoch == epoch {
            self.burst_while_pending = false;
            self.settle_pending = false;
            self.dropped.settling = false;
        }
    }

    fn matches(&self, width: u32, height: u32) -> bool {
        let (expected_w, expected_h) = layout_pixels(self.size, self.zoom);
        width > 0
            && height > 0
            && width.abs_diff(expected_w) <= 2
            && height.abs_diff(expected_h) <= 2
    }

    fn matches_pixels(&self, pixels: Option<(u32, u32)>, screen_dpr: Option<f64>) -> bool {
        let Some((width, height)) = pixels else {
            return true;
        };
        let within = |dpr: f64| {
            let (expected_w, expected_h) =
                expected_frame_pixels(self.size, self.zoom, self.scale, dpr);
            width > 0
                && height > 0
                && width.abs_diff(expected_w) <= 1
                && height.abs_diff(expected_h) <= 1
        };
        match screen_dpr {
            Some(dpr) => within(dpr),
            None => within(MAX_SCALE) || within(1.0),
        }
    }

    fn defer_recovery(&mut self, dialog_open: bool) -> Option<(Duration, u64)> {
        if dialog_open {
            return None;
        }
        if self.suppress > 0 {
            self.pending_recovery_seq = Some(self.good_frame_seq);
            return None;
        }
        if !self.retry_scheduled {
            self.retry_scheduled = true;
            let remaining = self
                .recovered_at
                .and_then(|at| METRICS_RECOVERY_COOLDOWN.checked_sub(at.elapsed()));
            let delay = remaining.unwrap_or(METRICS_RECOVERY_COOLDOWN);
            Some((delay, self.good_frame_seq))
        } else {
            self.pending_recovery_seq = Some(self.good_frame_seq);
            None
        }
    }

    fn metrics(&self) -> Value {
        metrics_params(self.size, self.zoom, self.scale)
    }

    fn take_pending_retry(&mut self) -> Option<(Duration, u64)> {
        if self.suppress > 0 || self.retry_scheduled {
            return None;
        }
        let seq = self.pending_recovery_seq.take()?;
        if self.good_frame_seq != seq {
            return None;
        }
        self.retry_scheduled = true;
        let delay = self
            .recovered_at
            .and_then(|at| METRICS_RECOVERY_COOLDOWN.checked_sub(at.elapsed()))
            .unwrap_or(Duration::from_millis(50));
        Some((delay, seq))
    }
}

struct SuppressFrames<'a> {
    connection: &'a Arc<Connection>,
    session: &'a str,
    metrics_lock: &'a Arc<TimedLock>,
    viewport: &'a Arc<Mutex<Viewport>>,
    dialog: &'a Arc<Mutex<Option<Dialog>>>,
}

impl<'a> SuppressFrames<'a> {
    fn new(page: &'a Page) -> Self {
        lock(&page.viewport).suppress += 1;
        Self {
            connection: &page.connection,
            session: &page.session_id,
            metrics_lock: &page.metrics_lock,
            viewport: &page.viewport,
            dialog: &page.dialog,
        }
    }
}

impl Drop for SuppressFrames<'_> {
    fn drop(&mut self) {
        let pending = {
            let mut viewport = lock(self.viewport);
            viewport.suppress = viewport.suppress.saturating_sub(1);
            viewport.take_pending_retry()
        };
        if let Some((delay, seq)) = pending {
            let metrics_lock = Arc::downgrade(self.metrics_lock);
            let dialog = Arc::downgrade(self.dialog);
            schedule_viewport_recovery(
                self.connection,
                self.session,
                &metrics_lock,
                self.viewport,
                &dialog,
                delay,
                seq,
            );
        }
    }
}

struct ClearRetry<'a> {
    connection: &'a Arc<Connection>,
    session: &'a str,
    metrics_lock: &'a Weak<TimedLock>,
    viewport: &'a Arc<Mutex<Viewport>>,
    dialog: &'a Weak<Mutex<Option<Dialog>>>,
}

impl Drop for ClearRetry<'_> {
    fn drop(&mut self) {
        let pending = {
            let mut viewport = lock(self.viewport);
            viewport.retry_scheduled = false;
            viewport.take_pending_retry()
        };
        if let Some((delay, seq)) = pending {
            schedule_viewport_recovery(
                self.connection,
                self.session,
                self.metrics_lock,
                self.viewport,
                self.dialog,
                delay,
                seq,
            );
        }
    }
}

#[cfg(test)]
struct TestBrowserSlot(usize);

#[cfg(test)]
impl TestBrowserSlot {
    const MAX: usize = 2;

    fn pool() -> &'static (Mutex<usize>, Condvar) {
        static ACTIVE: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());
        &ACTIVE
    }

    fn acquire_n(permits: usize) -> Self {
        debug_assert!(permits <= Self::MAX);
        let (active, ready) = Self::pool();
        let mut count = lock(active);
        while *count + permits > Self::MAX {
            count = ready.wait(count).unwrap_or_else(PoisonError::into_inner);
        }
        *count += permits;
        Self(permits)
    }

    fn acquire() -> Self {
        Self::acquire_n(1)
    }
}

#[cfg(test)]
impl Drop for TestBrowserSlot {
    fn drop(&mut self) {
        let (active, ready) = Self::pool();
        let mut count = lock(active);
        *count = count.saturating_sub(self.0);
        ready.notify_all();
    }
}

pub struct Browser {
    connection: Arc<Connection>,
    screen: Arc<Screen>,
    _process: BrowserProcess,
    #[cfg(test)]
    _test_slot: TestBrowserSlot,
}

impl Browser {
    /// Starts `executable` headless, with its profile under `profile`.
    pub fn start(executable: &Path, profile: &Path) -> Result<Self, String> {
        #[cfg(test)]
        let _test_slot = TestBrowserSlot::acquire();
        let process = launch::launch(executable, profile)?;
        let connection = Arc::new(Connection::connect(&process.url)?);
        let screen = Arc::new(Screen::discover(&connection));
        Ok(Self {
            connection,
            screen,
            _process: process,
            #[cfg(test)]
            _test_slot,
        })
    }

    /// A new blank page of `size` CSS pixels; `observer` hears what it shows.
    pub fn open_page(&self, size: (u32, u32), observer: Observer) -> Result<Page, String> {
        let target =
            self.connection
                .call("Target.createTarget", json!({ "url": "about:blank" }), None)?;
        let target_id = target["targetId"]
            .as_str()
            .ok_or("the browser opened no page")?
            .to_owned();
        let attached = self.connection.call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
        )?;
        let session_id = attached["sessionId"]
            .as_str()
            .ok_or("the browser gave no session")?
            .to_owned();
        let console = Arc::new(Mutex::new(VecDeque::new()));
        let dialog = Arc::new(Mutex::new(None));
        let mut initial_viewport = Viewport::new(size);
        initial_viewport.target_id = target_id.clone();
        let viewport = Arc::new(Mutex::new(initial_viewport));
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        let held = Arc::default();
        listen(
            &self.connection,
            &session_id,
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&self.screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::clone(&held),
            observer,
        );
        follow_dialogs(&self.connection, &session_id, Arc::downgrade(&dialog));
        let mut page = Page {
            connection: self.connection.clone(),
            screen: self.screen.clone(),
            target_id,
            session_id,
            refs: Refs::default(),
            dialog,
            viewport,
            metrics_lock,
            screencast_lock,
            last_location,
            acted_at: None,
            held,
            acted: false,
            act_epoch: None,
            console,
            size,
            zoom: 1.0,
            scale: 1.0,
        };
        for domain in ["Page.enable", "Runtime.enable", "DOM.enable"] {
            page.call(domain, json!({}))?;
        }
        // Behind another thread's page it would count as hidden: its timers slow down and
        // pointing at it takes seconds.
        page.call(
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }),
        )?;
        page.resize(size)?;
        Ok(page)
    }

    /// Closes a page by its target, whatever it is busy with.
    pub fn close_target(&self, target_id: &str) {
        self.screen.release(&self.connection, target_id);
        let _ = self
            .connection
            .call("Target.closeTarget", json!({ "targetId": target_id }), None);
    }

    /// `false` once the browser quit or crashed: nothing it had answers any more.
    pub fn is_connected(&self) -> bool {
        self.connection.is_open()
    }
}

impl Drop for Browser {
    /// Closes it through the protocol too: the process started may not be the browser.
    fn drop(&mut self) {
        let _ =
            self.connection
                .call_within("Browser.close", json!({}), None, Duration::from_secs(2));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a page shows or became, for whoever displays it.
pub enum PageEvent {
    /// A JPEG of the page as it paints, while it is screencast.
    Frame {
        jpeg: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// It went somewhere else, finished loading, or logged an error.
    Changed {
        url: String,
        title: String,
        errors: u32,
    },
}

pub type Observer = Arc<dyn Fn(PageEvent) + Send + Sync>;

fn is_error(line: &str) -> bool {
    line.starts_with("error:")
}

/// Follows the page's events: keeps its console, answers screencast frames, and tells
/// `observer` what it shows and where it went. Ends once the page is gone.
fn recover_viewport(
    connection: &Connection,
    session: &str,
    metrics_lock: &TimedLock,
    viewport: &Mutex<Viewport>,
    dialog: &Weak<Mutex<Option<Dialog>>>,
    seen_good_seq: Option<u64>,
) {
    let deadline = Instant::now() + RECOVERY_TIMEOUT;
    let Some(_metrics) = metrics_lock.lock_until(deadline) else {
        let mut state = lock(viewport);
        if seen_good_seq.is_none_or(|seq| state.good_frame_seq == seq) {
            state.pending_recovery_seq = seen_good_seq.or(Some(state.good_frame_seq));
        }
        return;
    };
    let params = {
        let mut state = lock(viewport);
        if seen_good_seq.is_some_and(|seq| state.good_frame_seq != seq) {
            return;
        }
        if state.suppress > 0 {
            state.pending_recovery_seq = seen_good_seq.or(Some(state.good_frame_seq));
            return;
        }
        state.pending_recovery_seq = None;
        state.recovered_at = Some(Instant::now());
        state.metrics()
    };
    let held = || {
        dialog
            .upgrade()
            .and_then(|d| lock(&d).as_ref().map(Dialog::says))
    };
    if held().is_some() {
        return;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        let mut state = lock(viewport);
        if seen_good_seq.is_none_or(|seq| state.good_frame_seq == seq) {
            state.pending_recovery_seq = seen_good_seq.or(Some(state.good_frame_seq));
        }
        return;
    }
    let _ = connection.call_unless(
        "Emulation.setDeviceMetricsOverride",
        params,
        Some(session),
        remaining,
        held,
    );
}

fn schedule_viewport_recovery(
    connection: &Arc<Connection>,
    session: &str,
    metrics_lock: &Weak<TimedLock>,
    viewport: &Arc<Mutex<Viewport>>,
    dialog: &Weak<Mutex<Option<Dialog>>>,
    delay: Duration,
    good_seq: u64,
) {
    let connection = Arc::downgrade(connection);
    let session = session.to_owned();
    let metrics_lock = metrics_lock.clone();
    let viewport = Arc::downgrade(viewport);
    let dialog = dialog.clone();
    thread::spawn(move || {
        thread::sleep(delay);
        let (Some(connection), Some(metrics_lock_arc), Some(viewport)) = (
            connection.upgrade(),
            metrics_lock.upgrade(),
            viewport.upgrade(),
        ) else {
            return;
        };
        let _clear = ClearRetry {
            connection: &connection,
            session: &session,
            metrics_lock: &metrics_lock,
            viewport: &viewport,
            dialog: &dialog,
        };
        recover_viewport(
            &connection,
            &session,
            &metrics_lock_arc,
            &viewport,
            &dialog,
            Some(good_seq),
        );
    });
}

struct ClearSettlePending {
    viewport: Weak<Mutex<Viewport>>,
    epoch: u64,
    armed: bool,
}

impl ClearSettlePending {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClearSettlePending {
    fn drop(&mut self) {
        if self.armed
            && let Some(viewport) = self.viewport.upgrade()
        {
            lock(&viewport).clear_settle_pending(self.epoch);
        }
    }
}

struct SettleContext<'a> {
    connection: &'a Arc<Connection>,
    session: &'a str,
    screencast_lock: &'a Weak<TimedLock>,
    metrics_lock: &'a Weak<TimedLock>,
    screen: &'a Weak<Screen>,
    viewport: &'a Arc<Mutex<Viewport>>,
    dialog: &'a Weak<Mutex<Option<Dialog>>>,
}

struct SettleConfig {
    burst_delays: &'static [Duration],
    nav_delays: &'static [Duration],
    call_timeout: Duration,
}

/// Restarts the screencast after a frame burst settles (or in bounded stages after a
/// non-HTML top-level navigation such as a PDF) so the final frame is never lost to
/// Chromium's `kMaxScreencastFramesInFlight` drop or out-of-process rasterization.
fn schedule_screencast_settle(ctx: SettleContext<'_>, plan: SettlePlan) {
    schedule_screencast_settle_stages(
        ctx,
        plan,
        SettleConfig {
            burst_delays: SCREENCAST_BURST_SETTLE_DELAYS,
            nav_delays: SCREENCAST_NAV_SETTLE_DELAYS,
            call_timeout: RECOVERY_TIMEOUT,
        },
    );
}

fn schedule_screencast_settle_stages(
    ctx: SettleContext<'_>,
    plan: SettlePlan,
    config: SettleConfig,
) {
    let connection = Arc::downgrade(ctx.connection);
    let session = ctx.session.to_owned();
    let screencast_lock = ctx.screencast_lock.clone();
    let metrics_lock = ctx.metrics_lock.clone();
    let screen = ctx.screen.clone();
    let viewport = Arc::downgrade(ctx.viewport);
    let dialog = ctx.dialog.clone();
    let epoch = plan.epoch;
    thread::spawn(move || {
        let mut clear = ClearSettlePending {
            viewport: viewport.clone(),
            epoch,
            armed: true,
        };
        let mut delays = if plan.staged {
            config.nav_delays
        } else {
            config.burst_delays
        };
        if delays.is_empty() {
            return;
        }
        let mut stage = 0usize;
        let mut observed_nav_gen = plan.nav_generation;
        let mut wait = delays[0];
        let mut stop_confirmed = false;
        let mut stop_may_have_sent = false;
        let mut retries = 0usize;
        let reset_for_nav = |state: &mut Viewport,
                             observed_nav_gen: &mut u64,
                             delays: &mut &'static [Duration],
                             stage: &mut usize|
         -> Option<Duration> {
            if state.settle_nav_generation == *observed_nav_gen {
                return None;
            }
            *observed_nav_gen = state.settle_nav_generation;
            *delays = if state.nav_staged {
                config.nav_delays
            } else {
                config.burst_delays
            };
            *stage = 0;
            state.burst_while_pending = false;
            Some(
                state
                    .last_frame_at
                    .and_then(|at| delays[0].checked_sub(at.elapsed()))
                    .unwrap_or(Duration::ZERO),
            )
        };
        let rollback_stream = |connection: &Arc<Connection>, viewport_arc: &Mutex<Viewport>| {
            let target_id = {
                let mut state = lock(viewport_arc);
                if state.streaming && state.stream_epoch == epoch {
                    state.stop_stream();
                    Some(state.target_id.clone())
                } else {
                    None
                }
            };
            if let Some(target_id) = target_id.filter(|id| !id.is_empty())
                && let Some(screen_arc) = screen.upgrade()
            {
                screen_arc.set_streaming(connection, &target_id, false);
            }
        };
        loop {
            let retry_poll = delays[0].clamp(Duration::from_millis(1), SETTLE_WAKE_SLICE);
            if !wait.is_zero() {
                let wake_at = Instant::now() + wait;
                loop {
                    let remaining = wake_at.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::sleep(remaining.min(SETTLE_WAKE_SLICE));
                    let (Some(conn), Some(vp)) = (connection.upgrade(), viewport.upgrade()) else {
                        return;
                    };
                    if !conn.is_open() {
                        return;
                    }
                    let mut state = lock(&vp);
                    if !state.streaming || state.stream_epoch != epoch {
                        return;
                    }
                    if !stop_may_have_sent
                        && (reset_for_nav(
                            &mut state,
                            &mut observed_nav_gen,
                            &mut delays,
                            &mut stage,
                        )
                        .is_some()
                            || state.burst_while_pending
                            || state.dropped.called_off())
                    {
                        break;
                    }
                }
            }
            let (
                Some(connection),
                Some(screencast_lock_arc),
                Some(metrics_lock_arc),
                Some(viewport_arc),
            ) = (
                connection.upgrade(),
                screencast_lock.upgrade(),
                metrics_lock.upgrade(),
                viewport.upgrade(),
            )
            else {
                return;
            };
            if !connection.is_open() {
                return;
            }
            let stream_active = || {
                let state = lock(&viewport_arc);
                state.streaming && state.stream_epoch == epoch
            };
            if !stream_active() {
                return;
            }
            if !stop_may_have_sent {
                let mut state = lock(&viewport_arc);
                if let Some(next_wait) =
                    reset_for_nav(&mut state, &mut observed_nav_gen, &mut delays, &mut stage)
                    && !next_wait.is_zero()
                {
                    wait = next_wait;
                    continue;
                }
            }
            let dialog_reason = || {
                dialog
                    .upgrade()
                    .and_then(|d| lock(&d).as_ref().map(Dialog::says))
            };
            if dialog_reason().is_some() {
                retries = 0;
                wait = retry_poll;
                continue;
            }
            let Some(_screencast_guard) = screencast_lock_arc.try_lock() else {
                wait = retry_poll;
                continue;
            };
            let Some(mut metrics_guard) = metrics_lock_arc.try_lock() else {
                drop(_screencast_guard);
                wait = retry_poll;
                continue;
            };
            let burst_quiet = delays[0];
            let ready = {
                let mut state = lock(&viewport_arc);
                if !state.streaming || state.stream_epoch != epoch {
                    Ok(false)
                } else if state.suppress > 0 {
                    Err(retry_poll)
                } else if !stop_may_have_sent && state.dropped.called_off() {
                    state.clear_settle_pending(epoch);
                    clear.disarm();
                    Ok(false)
                } else if !stop_may_have_sent
                    && state.dropped.settling
                    && let remaining = state.dropped.wait(Instant::now())
                    && !remaining.is_zero()
                {
                    Err(remaining)
                } else if !stop_may_have_sent
                    && let Some(remaining) = state
                        .last_frame_at
                        .and_then(|at| burst_quiet.checked_sub(at.elapsed()))
                {
                    Err(remaining)
                } else {
                    state.burst_while_pending = false;
                    Ok(true)
                }
            };
            match ready {
                Ok(true) => {}
                Ok(false) => return,
                Err(delay) => {
                    drop(metrics_guard);
                    drop(_screencast_guard);
                    wait = delay;
                    continue;
                }
            }

            if !stop_confirmed {
                let stop_vp = viewport_arc.clone();
                let stop_dialog = dialog.clone();
                let stop_dialog_cancelled = Arc::new(AtomicBool::new(false));
                let before_dialog_flag = stop_dialog_cancelled.clone();
                let before_stop: Box<dyn FnOnce() -> Option<String> + Send> = Box::new(move || {
                    if let Some(reason) = stop_dialog
                        .upgrade()
                        .and_then(|d| lock(&d).as_ref().map(Dialog::says))
                    {
                        before_dialog_flag.store(true, Ordering::Release);
                        return Some(reason);
                    }
                    let state = lock(&stop_vp);
                    if !state.streaming
                        || state.stream_epoch != epoch
                        || state.suppress > 0
                        || (!stop_may_have_sent && state.dropped.called_off())
                    {
                        return Some(SETTLE_CANCELLED.into());
                    }
                    None
                });
                let stop_cancelled = || {
                    if let Some(reason) = dialog_reason() {
                        stop_dialog_cancelled.store(true, Ordering::Release);
                        return Some(reason);
                    }
                    (!stream_active()).then(|| "stopped".into())
                };
                let outcome = connection.call_guarded(
                    "Page.stopScreencast",
                    json!({}),
                    Some(&session),
                    config.call_timeout,
                    Some(before_stop),
                    stop_cancelled,
                );
                if outcome.sent {
                    stop_may_have_sent = true;
                }
                if let Err(error) = outcome.result {
                    if error == "Session with given id not found."
                        || !connection.is_open()
                        || !stream_active()
                    {
                        return;
                    }
                    drop(metrics_guard);
                    if dialog_reason().is_some() || stop_dialog_cancelled.load(Ordering::Acquire) {
                        drop(_screencast_guard);
                        retries = 0;
                        wait = retry_poll;
                        continue;
                    }
                    if !outcome.sent && error == SETTLE_CANCELLED {
                        drop(_screencast_guard);
                        wait = retry_poll;
                        continue;
                    }
                    if error.contains("didn't answer") {
                        retries += 1;
                        if retries <= MAX_SETTLE_RETRIES {
                            drop(_screencast_guard);
                            wait = Duration::from_millis(100 << (retries - 1))
                                .min(Duration::from_millis(800));
                            continue;
                        }
                    }
                    if stop_may_have_sent {
                        rollback_stream(&connection, &viewport_arc);
                    }
                    return;
                }
                stop_confirmed = true;
                stop_may_have_sent = true;
                drop(metrics_guard);
                let Some(next_metrics) = metrics_lock_arc.try_lock() else {
                    drop(_screencast_guard);
                    wait = retry_poll;
                    continue;
                };
                metrics_guard = next_metrics;
            }

            let size = {
                let state = lock(&viewport_arc);
                if !state.streaming || state.stream_epoch != epoch {
                    return;
                }
                if state.suppress > 0 {
                    drop(state);
                    drop(metrics_guard);
                    drop(_screencast_guard);
                    wait = retry_poll;
                    continue;
                }
                device_pixels(state.size, state.scale)
            };
            let recorded_seq = Arc::new(AtomicU64::new(0));
            let start_vp = viewport_arc.clone();
            let start_conn = connection.clone();
            let start_seq = recorded_seq.clone();
            let start_dialog_cancelled = Arc::new(AtomicBool::new(false));
            let before_start: Box<dyn FnOnce() -> Option<String> + Send> = Box::new(move || {
                let mut state = lock(&start_vp);
                if !state.streaming || state.stream_epoch != epoch {
                    return Some("stopped".into());
                }
                let min_seq = start_conn.wire_seq();
                state.settle_after = Some((min_seq, Instant::now() + SCREENCAST_SETTLE_FRAME_TTL));
                start_seq.store(min_seq, Ordering::Release);
                None
            });
            let start_stopped = || {
                if let Some(reason) = dialog_reason() {
                    start_dialog_cancelled.store(true, Ordering::Release);
                    return Some(reason);
                }
                (!stream_active()).then(|| "stopped".into())
            };
            let start_outcome = connection.call_guarded(
                "Page.startScreencast",
                screencast_params(size),
                Some(&session),
                config.call_timeout,
                Some(before_start),
                start_stopped,
            );
            if start_outcome.result.is_ok() {
                drop(metrics_guard);
                drop(_screencast_guard);
                stop_confirmed = false;
                stop_may_have_sent = false;
                retries = 0;
                let mut state = lock(&viewport_arc);
                if !state.streaming || state.stream_epoch != epoch {
                    return;
                }
                if state.navigated_seq.is_none() {
                    state.dropped.note_restart(Instant::now());
                }
                if let Some(next_wait) =
                    reset_for_nav(&mut state, &mut observed_nav_gen, &mut delays, &mut stage)
                {
                    wait = next_wait;
                    continue;
                }
                if stage + 1 < delays.len() {
                    stage += 1;
                    wait = if state.burst_while_pending {
                        state
                            .last_frame_at
                            .and_then(|at| delays[0].checked_sub(at.elapsed()))
                            .unwrap_or(Duration::ZERO)
                    } else {
                        delays[stage]
                    };
                    continue;
                }
                if state.burst_while_pending {
                    state.burst_while_pending = false;
                    delays = config.burst_delays;
                    stage = 0;
                    wait = state
                        .last_frame_at
                        .and_then(|at| delays[0].checked_sub(at.elapsed()))
                        .unwrap_or(Duration::ZERO);
                    continue;
                }
                if state.dropped.at.is_some() {
                    state.dropped.settling = true;
                    delays = config.burst_delays;
                    stage = 0;
                    wait = state.dropped.wait(Instant::now());
                    continue;
                }
                state.clear_settle_pending(epoch);
                clear.disarm();
                return;
            }
            let min_seq = recorded_seq.load(Ordering::Acquire);
            if min_seq > 0 {
                let mut state = lock(&viewport_arc);
                if state.stream_epoch == epoch
                    && state.settle_after.is_some_and(|(seq, _)| seq == min_seq)
                {
                    state.settle_after = None;
                }
            }
            let Err(error) = start_outcome.result else {
                return;
            };
            if error == "Session with given id not found."
                || !connection.is_open()
                || !stream_active()
            {
                return;
            }
            drop(metrics_guard);
            if dialog_reason().is_some() || start_dialog_cancelled.load(Ordering::Acquire) {
                drop(_screencast_guard);
                retries = 0;
                wait = retry_poll;
                continue;
            }
            // During a renderer swap the old page can be inactive before frameNavigated arrives.
            if error.contains("didn't answer") || error == "Not attached to an active page" {
                retries += 1;
                if retries <= MAX_SETTLE_RETRIES {
                    drop(_screencast_guard);
                    wait =
                        Duration::from_millis(100 << (retries - 1)).min(Duration::from_millis(800));
                    continue;
                }
            }
            rollback_stream(&connection, &viewport_arc);
            return;
        }
    });
}

enum ListenItem {
    Frame,
    Event(cdp::CdpEvent),
}

struct PendingFrame {
    event: cdp::CdpEvent,
    epoch: u64,
    seq: u64,
    received_at: Instant,
    coalesced: bool,
}

#[allow(clippy::too_many_arguments)]
fn listen(
    connection: &Arc<Connection>,
    session: &str,
    console: Weak<Mutex<VecDeque<String>>>,
    viewport: Weak<Mutex<Viewport>>,
    screen: Weak<Screen>,
    metrics_lock: Weak<TimedLock>,
    screencast_lock: Weak<TimedLock>,
    dialog: Weak<Mutex<Option<Dialog>>>,
    last_location: Weak<Mutex<(String, String)>>,
    held: Arc<Mutex<act::HeldState>>,
    observer: Observer,
) {
    let target = session.to_owned();
    let ack_connection = Arc::downgrade(connection);
    let live = console.clone();
    let viewport_wire = viewport.clone();
    let latest_frame: Arc<Mutex<Option<PendingFrame>>> = Arc::default();
    let latest_frame_wire = latest_frame.clone();
    let (items_tx, items_rx) = std::sync::mpsc::channel();
    connection.add_listener(move |event, seq| {
        if live.strong_count() == 0 {
            return false;
        }
        if event.session_id.as_deref() != Some(&target) {
            return true;
        }
        match event.method.as_str() {
            "Page.screencastFrame" => {
                if let Some(connection) = ack_connection.upgrade() {
                    connection.notify(
                        "Page.screencastFrameAck",
                        json!({ "sessionId": event.params["sessionId"] }),
                        Some(&target),
                    );
                }
                let epoch = viewport_wire
                    .upgrade()
                    .map_or(0, |viewport| lock(&viewport).stream_epoch);
                let wake = {
                    let mut slot = lock(&latest_frame_wire);
                    let was_none = slot.is_none();
                    *slot = Some(PendingFrame {
                        event: event.clone(),
                        epoch,
                        seq,
                        received_at: Instant::now(),
                        coalesced: !was_none,
                    });
                    was_none
                };
                !wake || items_tx.send(ListenItem::Frame).is_ok()
            }
            "Page.frameNavigated" => {
                if event.params["frame"]["parentId"].is_null() {
                    lock(&held).navigated(seq);
                    if let Some(viewport) = viewport_wire.upgrade() {
                        let staged = is_staged_nav_mime(event.params["frame"]["mimeType"].as_str());
                        lock(&viewport).note_navigation(seq, staged);
                    }
                }
                items_tx.send(ListenItem::Event(event.clone())).is_ok()
            }
            "Page.loadEventFired"
            | "Page.navigatedWithinDocument"
            | "Runtime.consoleAPICalled"
            | "Runtime.exceptionThrown" => items_tx.send(ListenItem::Event(event.clone())).is_ok(),
            _ => true,
        }
    });
    let connection = Arc::downgrade(connection);
    let session = session.to_owned();
    thread::spawn(move || {
        let settle = |connection: &Arc<Connection>, viewport: &Arc<Mutex<Viewport>>, plan| {
            schedule_screencast_settle(
                SettleContext {
                    connection,
                    session: &session,
                    screencast_lock: &screencast_lock,
                    metrics_lock: &metrics_lock,
                    screen: &screen,
                    viewport,
                    dialog: &dialog,
                },
                plan,
            );
        };
        for item in items_rx {
            let Some(console) = console.upgrade() else {
                return;
            };
            let Some(connection) = connection.upgrade() else {
                return;
            };
            let changed = match item {
                ListenItem::Frame => {
                    let Some(PendingFrame {
                        event,
                        epoch,
                        seq: event_seq,
                        received_at,
                        coalesced,
                    }) = lock(&latest_frame).take()
                    else {
                        continue;
                    };
                    let metadata = &event.params["metadata"];
                    let side = |key: &str| {
                        metadata[key]
                            .as_f64()
                            .filter(|value| value.is_finite() && *value > 0.0)
                            .map_or(0, |value| value.round() as u32)
                    };
                    let (width, height) = (side("deviceWidth"), side("deviceHeight"));
                    let viewport_arc = viewport.upgrade();
                    if let Some(viewport) = viewport_arc.as_ref()
                        && !lock(viewport).matches(width, height)
                    {
                        let metrics_guard = metrics_lock.upgrade();
                        let held_lock = metrics_guard.as_deref().and_then(TimedLock::try_lock);
                        let (action, plan) = {
                            let mut state = lock(viewport);
                            let plan = state.record_dropped_frame(epoch, received_at, event_seq);
                            let action = if state.matches(width, height) {
                                None
                            } else {
                                let dialog_open =
                                    dialog.upgrade().is_some_and(|held| lock(&held).is_some());
                                let remaining = state.recovered_at.and_then(|at| {
                                    METRICS_RECOVERY_COOLDOWN.checked_sub(at.elapsed())
                                });
                                if state.suppress > 0 {
                                    if !dialog_open {
                                        state.pending_recovery_seq = Some(state.good_frame_seq);
                                    }
                                    None
                                } else if held_lock.is_some() && !dialog_open && remaining.is_none()
                                {
                                    state.pending_recovery_seq = None;
                                    state.recovered_at = Some(Instant::now());
                                    Some(Err(state.metrics()))
                                } else {
                                    state.defer_recovery(dialog_open).map(Ok)
                                }
                            };
                            (action, plan)
                        };
                        if let Some(plan) = plan {
                            settle(&connection, viewport, plan);
                        }
                        match action {
                            Some(Err(params)) => {
                                let held = || {
                                    dialog
                                        .upgrade()
                                        .and_then(|d| lock(&d).as_ref().map(Dialog::says))
                                };
                                if held().is_none() {
                                    let _ = connection.call_unless(
                                        "Emulation.setDeviceMetricsOverride",
                                        params,
                                        Some(&session),
                                        RECOVERY_TIMEOUT,
                                        held,
                                    );
                                }
                            }
                            Some(Ok((delay, seq))) => {
                                drop(held_lock);
                                schedule_viewport_recovery(
                                    &connection,
                                    &session,
                                    &metrics_lock,
                                    viewport,
                                    &dialog,
                                    delay,
                                    seq,
                                );
                            }
                            None => {}
                        }
                        continue;
                    }
                    let data = event.params["data"].as_str().unwrap_or_default();
                    let Ok(jpeg) = STANDARD.decode(data) else {
                        continue;
                    };
                    if let Some(viewport) = viewport_arc.as_ref() {
                        let pixels = jpeg_size(&jpeg);
                        let screen_dpr = screen.upgrade().and_then(|screen| screen.applied_dpr());
                        let outcome = {
                            let mut state = lock(viewport);
                            if state.matches(width, height)
                                && state.matches_pixels(pixels, screen_dpr)
                            {
                                Ok(state.record_good_frame(received_at, event_seq, coalesced))
                            } else {
                                let dialog_open =
                                    dialog.upgrade().is_some_and(|held| lock(&held).is_some());
                                Err((
                                    state.defer_recovery(dialog_open),
                                    state.record_dropped_frame(epoch, received_at, event_seq),
                                ))
                            }
                        };
                        match outcome {
                            Ok(Some(plan)) => {
                                settle(&connection, viewport, plan);
                            }
                            Ok(None) => {}
                            Err((retry, plan)) => {
                                if let Some(plan) = plan {
                                    settle(&connection, viewport, plan);
                                }
                                if let Some((delay, seq)) = retry {
                                    schedule_viewport_recovery(
                                        &connection,
                                        &session,
                                        &metrics_lock,
                                        viewport,
                                        &dialog,
                                        delay,
                                        seq,
                                    );
                                }
                                continue;
                            }
                        }
                    }
                    observer(PageEvent::Frame {
                        jpeg,
                        width,
                        height,
                    });
                    false
                }
                ListenItem::Event(event) => match event.method.as_str() {
                    "Page.frameNavigated" => {
                        let top = event.params["frame"]["parentId"].is_null();
                        if top {
                            if let Some(url) = event.params["frame"]["url"]
                                .as_str()
                                .filter(|url| !url.is_empty())
                                && let Some(location) = last_location.upgrade()
                            {
                                lock(&location).0 = url.to_owned();
                            }
                            if let Some(viewport) = viewport.upgrade()
                                && let Some(plan) =
                                    lock(&viewport).arm_navigation_settle(Instant::now())
                            {
                                settle(&connection, &viewport, plan);
                            }
                        }
                        top
                    }
                    "Page.loadEventFired" | "Page.navigatedWithinDocument" => true,
                    "Runtime.consoleAPICalled" | "Runtime.exceptionThrown" => {
                        let line = console_line(&event.method, &event.params);
                        let error = is_error(&line);
                        let mut kept = lock(&console);
                        if kept.len() >= CONSOLE_KEPT {
                            kept.pop_front();
                        }
                        kept.push_back(line);
                        error
                    }
                    _ => false,
                },
            };
            if changed {
                let errors = lock(&console).iter().filter(|line| is_error(line)).count() as u32;
                let held = || {
                    dialog
                        .upgrade()
                        .and_then(|d| lock(&d).as_ref().map(Dialog::says))
                };
                let place = if held().is_none() {
                    connection
                        .call_unless(
                            "Runtime.evaluate",
                            json!({ "expression": "[location.href, document.title]", "returnByValue": true }),
                            Some(&session),
                            RECOVERY_TIMEOUT,
                            held,
                        )
                        .ok()
                } else {
                    None
                };
                let value = place.as_ref().map(|place| &place["result"]["value"]);
                let text = |index: usize| {
                    value
                        .and_then(|value| value[index].as_str())
                        .unwrap_or_default()
                        .to_owned()
                };
                let (mut url, mut title) = (text(0), text(1));
                if let Some(location) = last_location.upgrade() {
                    let mut saved = lock(&location);
                    if url.is_empty() {
                        (url, title) = saved.clone();
                    } else {
                        *saved = (url.clone(), title.clone());
                    }
                }
                observer(PageEvent::Changed { url, title, errors });
            }
        }
    });
}

fn console_line(method: &str, params: &Value) -> String {
    if method == "Runtime.exceptionThrown" {
        let details = &params["exceptionDetails"];
        let description = details["exception"]["description"]
            .as_str()
            .or_else(|| details["text"].as_str())
            .unwrap_or_default();
        return format!("error: {description}");
    }
    let kind = params["type"].as_str().unwrap_or("log");
    let args: Vec<String> = params["args"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|arg| match &arg["value"] {
            Value::String(text) => text.clone(),
            Value::Null => arg["description"].as_str().unwrap_or_default().to_owned(),
            value => value.to_string(),
        })
        .collect();
    format!("{kind}: {}", args.join(" "))
}

/// A dialog of the page's own: an alert, a confirm or a prompt.
struct Dialog {
    /// Tells it from the next one, which may open as it closes.
    serial: u64,
    kind: String,
    message: String,
    /// What a prompt offers as its answer.
    offered: String,
}

impl Dialog {
    fn says(&self) -> String {
        format!(
            "the page waits on a dialog ({}) that says {:?}: press Enter to accept it or Escape to dismiss it",
            self.kind, self.message
        )
    }
}

/// Keeps `dialog` with the one the page shows. Leaving a page is accepted on its own, as
/// whoever asked to leave meant it.
fn follow_dialogs(
    connection: &Arc<Connection>,
    session: &str,
    dialog: Weak<Mutex<Option<Dialog>>>,
) {
    let target = session.to_owned();
    let live = dialog.clone();
    let serial = AtomicU64::new(0);
    let (beforeunload_tx, beforeunload_rx) = std::sync::mpsc::channel();
    connection.add_listener(move |event, _| {
        let Some(dialog) = live.upgrade() else {
            return false;
        };
        if event.session_id.as_deref() != Some(target.as_str()) {
            return true;
        }
        match event.method.as_str() {
            "Page.javascriptDialogOpening" if event.params["type"] == "beforeunload" => {
                beforeunload_tx.send(()).is_ok()
            }
            "Page.javascriptDialogOpening" => {
                let next = serial.fetch_add(1, Ordering::Relaxed) + 1;
                *lock(&dialog) = Some(Dialog {
                    serial: next,
                    offered: text_of(&event.params["defaultPrompt"]),
                    kind: text_of(&event.params["type"]),
                    message: text_of(&event.params["message"]),
                });
                true
            }
            "Page.javascriptDialogClosed" => {
                *lock(&dialog) = None;
                true
            }
            _ => true,
        }
    });
    let connection = Arc::downgrade(connection);
    let session = session.to_owned();
    thread::spawn(move || {
        for () in beforeunload_rx {
            if dialog.upgrade().is_none() {
                return;
            }
            let Some(connection) = connection.upgrade() else {
                return;
            };
            let _ = connection.call(
                "Page.handleJavaScriptDialog",
                json!({ "accept": true }),
                Some(&session),
            );
        }
    });
}

pub struct Page {
    connection: Arc<Connection>,
    screen: Arc<Screen>,
    target_id: String,
    session_id: String,
    refs: Refs,
    /// The dialog the page shows, which holds it until answered.
    dialog: Arc<Mutex<Option<Dialog>>>,
    viewport: Arc<Mutex<Viewport>>,
    metrics_lock: Arc<TimedLock>,
    screencast_lock: Arc<TimedLock>,
    last_location: Arc<Mutex<(String, String)>>,
    /// Where the agent last acted on an element.
    acted_at: Option<(f64, f64)>,
    held: Arc<Mutex<act::HeldState>>,
    /// Whether the agent's action reached the page.
    acted: bool,
    /// Cancel epoch captured when the agent's action was admitted.
    act_epoch: Option<u64>,
    console: Arc<Mutex<VecDeque<String>>>,
    size: (u32, u32),
    /// Page zoom: the page lays out at `size / zoom` CSS pixels and paints at `size`.
    zoom: f64,
    /// Device pixels per pixel of `size` on the screen that shows it.
    scale: f64,
}

impl Drop for Page {
    fn drop(&mut self) {
        lock(&self.viewport).stop_stream();
        if self.connection.is_open() {
            self.screen.release(&self.connection, &self.target_id);
        }
    }
}

impl Page {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call_within(method, params, CALL_TIMEOUT)
    }

    /// Gives up at once while a dialog holds the page, which answers nothing until it closes.
    fn call_within(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.call_guarded(method, params, timeout, None).result
    }

    fn call_guarded(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        before_send: Option<Box<dyn FnOnce() -> Option<String> + Send>>,
    ) -> CallOutcome {
        let held = || lock(&self.dialog).as_ref().map(Dialog::says);
        if let Some(reason) = held() {
            return CallOutcome {
                result: Err(reason),
                #[cfg(test)]
                seq: 0,
                send_seq: 0,
                sent: false,
            };
        }
        let dialog = self.dialog.clone();
        let guard: Box<dyn FnOnce() -> Option<String> + Send> = Box::new(move || {
            if let Some(reason) = lock(&dialog).as_ref().map(Dialog::says) {
                return Some(reason);
            }
            before_send.and_then(|check| check())
        });
        let mut outcome = self.connection.call_guarded(
            method,
            params,
            Some(&self.session_id),
            timeout,
            Some(guard),
            held,
        );
        outcome.result = outcome.result.map_err(|error| match error.as_str() {
            "Session with given id not found." => "the page was closed".into(),
            _ => error,
        });
        outcome
    }

    /// Accepts or dismisses the dialog the page shows; `false` when it shows none.
    fn answer_dialog(&self, accept: bool) -> Result<bool, String> {
        let Some((serial, offered)) = lock(&self.dialog)
            .as_ref()
            .map(|dialog| (dialog.serial, dialog.offered.clone()))
        else {
            return Ok(false);
        };
        self.connection.call(
            "Page.handleJavaScriptDialog",
            json!({ "accept": accept, "promptText": offered }),
            Some(&self.session_id),
        )?;
        lock(&self.dialog).take_if(|dialog| dialog.serial == serial);
        Ok(true)
    }

    fn prepare_navigation(&mut self) -> Result<(), String> {
        for _ in 0..MAX_DISMISSED {
            if self.answer_dialog(false)? {
                thread::sleep(READY_POLL);
                continue;
            }
            match self.cancel_press() {
                Err(_) if self.dialog_says().is_some() => continue,
                result => return result,
            }
        }
        self.cancel_press()
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Goes to `url` and waits until it loaded, or `timeout` passed.
    pub fn navigate(&mut self, url: &str, timeout: Duration) -> Result<(), String> {
        self.prepare_navigation()?;
        let result = self.call("Page.navigate", json!({ "url": url }))?;
        if let Some(error) = result["errorText"]
            .as_str()
            .filter(|error| !error.is_empty())
        {
            return Err(format!("couldn't open {url}: {error}"));
        }
        self.refs.clear();
        self.wait_ready(timeout)?;
        let _ = self.apply_metrics_within(RECOVERY_TIMEOUT);
        Ok(())
    }

    /// The page's address and title.
    pub fn location(&self) -> Result<(String, String), String> {
        let value = self.evaluate("[location.href, document.title]")?;
        let url = value[0].as_str().unwrap_or_default().to_owned();
        let title = value[1].as_str().unwrap_or_default().to_owned();
        if !url.is_empty() {
            *lock(&self.last_location) = (url.clone(), title.clone());
        }
        Ok((url, title))
    }

    pub fn last_location(&self) -> (String, String) {
        lock(&self.last_location).clone()
    }

    /// How much smaller than the page its screenshots are, as large ones cost agents dearly.
    fn screenshot_shrink(&self) -> f64 {
        (MAX_SCREENSHOT_SIDE / f64::from(self.size.0.max(self.size.1))).min(1.0)
    }

    /// Pixels of a screenshot per CSS pixel.
    pub fn screenshot_scale(&self) -> f64 {
        self.screenshot_shrink() * self.zoom
    }

    /// A PNG of what the page shows, base64, at `size` whatever screen shows it, up to a limit.
    pub fn screenshot(&self) -> Result<String, String> {
        let mut params = json!({ "format": "png" });
        let shrunk = self.screenshot_shrink();
        if self.scale != 1.0 || shrunk != 1.0 {
            let metrics = self.call("Page.getLayoutMetrics", json!({}))?;
            let viewport = &metrics["cssVisualViewport"];
            let side = |key: &str| viewport[key].as_f64().unwrap_or_default();
            params["clip"] = json!({
                "x": side("pageX"),
                "y": side("pageY"),
                "width": side("clientWidth"),
                "height": side("clientHeight"),
                "scale": shrunk / self.scale,
            });
        }
        let _metrics = self.metrics_lock.lock();
        let _suppress = SuppressFrames::new(self);
        let shot = self.call("Page.captureScreenshot", params)?;
        shot["data"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "the browser gave no screenshot".into())
    }

    /// The page as an outline, with a ref for what can be acted on.
    pub fn snapshot(&mut self, max_chars: usize) -> Result<String, String> {
        let place = self.place()?;
        let nodes = self.nodes()?;
        let tree = Tree::new(&nodes);
        self.refs.begin(&tree, place);
        let text = outline::outline(&tree, max_chars, &mut self.refs);
        self.refs.trim();
        Ok(text)
    }

    /// The page's accessibility nodes, the root first.
    fn nodes(&self) -> Result<Vec<Value>, String> {
        let mut tree = self.call("Accessibility.getFullAXTree", json!({}))?;
        match tree["nodes"].take() {
            Value::Array(nodes) => Ok(nodes),
            _ => Ok(Vec::new()),
        }
    }

    fn place(&self) -> Result<Place, String> {
        let value = self.evaluate("[String(performance.timeOrigin), location.href]")?;
        Ok(Place {
            document: text_of(&value[0]),
            url: text_of(&value[1]),
        })
    }

    /// Runs `expression` in the page and returns its value, awaiting a promise.
    pub fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let result = self.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
        )?;
        script_result(&result)
    }

    /// Waits until the page shows `text` or has an element matching `selector`; `false`
    /// when `timeout` passed first.
    pub fn wait_for(
        &self,
        text: Option<&str>,
        selector: Option<&str>,
        timeout: Duration,
    ) -> Result<bool, String> {
        let check = format!(
            "(() => {{ const text = {}; const selector = {}; return (!text || (document.body?.innerText ?? '').includes(text)) && (!selector || document.querySelector(selector) !== null); }})()",
            json!(text),
            json!(selector)
        );
        let deadline = Instant::now() + timeout;
        loop {
            if self.evaluate(&check)? == json!(true) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(READY_POLL);
        }
    }

    fn apply_metrics_for_within(
        &self,
        size: (u32, u32),
        zoom: f64,
        scale: f64,
        timeout: Duration,
    ) -> Result<(), String> {
        if let Some(reason) = lock(&self.dialog).as_ref().map(Dialog::says) {
            return Err(reason);
        }
        let deadline = Instant::now() + timeout;
        let Some(_metrics) = self.metrics_lock.lock_until(deadline) else {
            return Err("the browser did not answer in time".into());
        };
        let _suppress = SuppressFrames::new(self);
        let previous_viewport = {
            let mut viewport = lock(&self.viewport);
            let prev = (viewport.size, viewport.zoom, viewport.scale);
            viewport.size = size;
            viewport.zoom = zoom;
            viewport.scale = scale;
            prev
        };
        let (screen_token, previous_screen) = self.screen.set_page_within(
            &self.connection,
            &self.target_id,
            layout_pixels(size, zoom),
            zoom * scale,
            deadline.saturating_duration_since(Instant::now()),
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        let applied = if remaining.is_zero() {
            Err("the browser did not answer in time".into())
        } else {
            self.call_within(
                "Emulation.setDeviceMetricsOverride",
                metrics_params(size, zoom, scale),
                remaining,
            )
            .map(|_| ())
        };
        if let Err(error) = applied {
            let mut viewport = lock(&self.viewport);
            (viewport.size, viewport.zoom, viewport.scale) = previous_viewport;
            drop(viewport);
            self.screen.restore_page_within(
                &self.connection,
                &self.target_id,
                screen_token,
                previous_screen,
                deadline.saturating_duration_since(Instant::now()),
            );
            return Err(error);
        }
        lock(&self.viewport).pending_recovery_seq = None;
        Ok(())
    }

    pub fn apply_metrics_within(&self, timeout: Duration) -> Result<(), String> {
        self.apply_metrics_for_within(self.size, self.zoom, self.scale, timeout)
    }

    pub fn resize(&mut self, size: (u32, u32)) -> Result<(), String> {
        self.apply_metrics_for_within(size, self.zoom, self.scale, CALL_TIMEOUT)?;
        self.size = size;
        Ok(())
    }

    /// Zooms the page by `zoom` (1 is 100%), keeping its size.
    pub fn set_zoom(&mut self, zoom: f64) -> Result<(), String> {
        let zoom = zoom.clamp(0.25, 5.0);
        self.apply_metrics_for_within(self.size, zoom, self.scale, CALL_TIMEOUT)?;
        self.zoom = zoom;
        Ok(())
    }

    /// Paints `scale` device pixels per pixel of its size, as the screen showing it has.
    pub fn set_scale(&mut self, scale: f64) -> Result<(), String> {
        let scale = scale.clamp(1.0, MAX_SCALE);
        self.apply_metrics_for_within(self.size, self.zoom, scale, CALL_TIMEOUT)?;
        self.scale = scale;
        Ok(())
    }

    /// Its size in the device pixels it paints.
    pub fn device_size(&self) -> (u32, u32) {
        device_pixels(self.size, self.scale)
    }

    /// `dark`, `light`, or `None` for the system's.
    pub fn set_color_scheme(&self, scheme: Option<&str>) -> Result<(), String> {
        let features = match scheme {
            Some(scheme) => json!([{ "name": "prefers-color-scheme", "value": scheme }]),
            None => json!([]),
        };
        self.call(
            "Emulation.setEmulatedMedia",
            json!({ "features": features }),
        )
        .map(|_| ())
    }

    /// The latest console messages and errors, oldest first.
    pub fn console(&self, last: usize) -> Vec<String> {
        let console = lock(&self.console);
        console
            .iter()
            .skip(console.len().saturating_sub(last))
            .cloned()
            .collect()
    }

    fn start_screencast_inner(&self, stop_first: bool) -> Result<(), String> {
        lock(&self.viewport).bump_stream_epoch();
        let _screencast = self.screencast_lock.lock();
        if stop_first {
            let _ = self.connection.call_within(
                "Page.stopScreencast",
                json!({}),
                Some(&self.session_id),
                RECOVERY_TIMEOUT,
            );
        }
        self.screen
            .set_streaming(&self.connection, &self.target_id, true);
        lock(&self.viewport).start_stream();
        if let Err(error) = self.call(
            "Page.startScreencast",
            screencast_params(self.device_size()),
        ) {
            lock(&self.viewport).stop_stream();
            self.screen
                .set_streaming(&self.connection, &self.target_id, false);
            return Err(error);
        }
        let rearm = {
            let mut viewport = lock(&self.viewport);
            viewport.pending_recovery_seq = None;
            viewport.rearm_staged_nav_if_active(Instant::now())
        };
        drop(_screencast);
        if let Some(plan) = rearm {
            let screencast_weak = Arc::downgrade(&self.screencast_lock);
            let metrics_weak = Arc::downgrade(&self.metrics_lock);
            let screen_weak = Arc::downgrade(&self.screen);
            let dialog_weak = Arc::downgrade(&self.dialog);
            schedule_screencast_settle(
                SettleContext {
                    connection: &self.connection,
                    session: &self.session_id,
                    screencast_lock: &screencast_weak,
                    metrics_lock: &metrics_weak,
                    screen: &screen_weak,
                    viewport: &self.viewport,
                    dialog: &dialog_weak,
                },
                plan,
            );
        }
        Ok(())
    }

    /// Streams what the page paints to its observer, one device pixel per pixel.
    pub fn start_screencast(&self) -> Result<(), String> {
        self.start_screencast_inner(false)
    }

    pub fn stop_screencast(&self) {
        lock(&self.viewport).stop_stream();
        let _screencast = self
            .screencast_lock
            .lock_until(Instant::now() + RECOVERY_TIMEOUT);
        let stopped = self.connection.call_within(
            "Page.stopScreencast",
            json!({}),
            Some(&self.session_id),
            RECOVERY_TIMEOUT,
        );
        let gone = matches!(&stopped, Err(error) if error == "Session with given id not found.")
            || !self.connection.is_open();
        if stopped.is_ok() || gone {
            self.screen
                .set_streaming(&self.connection, &self.target_id, false);
        }
    }

    pub fn restart_screencast(&self) -> Result<(), String> {
        self.start_screencast_inner(true)
    }

    /// Back (`-1`) or forward (`1`) in the page's history.
    pub fn go(&mut self, delta: i32, timeout: Duration) -> Result<(), String> {
        self.prepare_navigation()?;
        self.evaluate(&format!("history.go({delta})"))?;
        self.refs.clear();
        thread::sleep(READY_POLL);
        self.wait_ready(timeout)?;
        let _ = self.apply_metrics_within(RECOVERY_TIMEOUT);
        Ok(())
    }

    pub fn reload(&mut self, timeout: Duration) -> Result<(), String> {
        self.prepare_navigation()?;
        self.call("Page.reload", json!({}))?;
        self.refs.clear();
        thread::sleep(READY_POLL);
        self.wait_ready(timeout)?;
        let _ = self.apply_metrics_within(RECOVERY_TIMEOUT);
        Ok(())
    }

    fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.evaluate("document.readyState")? == json!("complete") {
                break;
            }
            thread::sleep(READY_POLL);
        }
        Ok(())
    }

    /// Console errors kept so far.
    pub fn errors(&self) -> u32 {
        lock(&self.console)
            .iter()
            .filter(|line| is_error(line))
            .count() as u32
    }

    pub fn close(&self) {
        lock(&self.viewport).stop_stream();
        self.screen.release(&self.connection, &self.target_id);
        let _ = self.connection.call(
            "Target.closeTarget",
            json!({ "targetId": self.target_id }),
            None,
        );
    }
}

fn script_result(result: &Value) -> Result<Value, String> {
    if let Some(details) = result.get("exceptionDetails") {
        let description = details["exception"]["description"]
            .as_str()
            .or_else(|| details["text"].as_str())
            .unwrap_or("the script failed");
        return Err(description.to_owned());
    }
    Ok(result["result"]["value"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_s_listener_stops_once_the_page_is_gone() {
        let connection = Arc::new(Connection::offline());
        let console = Arc::new(Mutex::new(VecDeque::new()));
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog = Arc::new(Mutex::new(None));
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        listen(
            &connection,
            "page",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::default(),
            Arc::new(|_| {}),
        );
        let elsewhere = cdp::CdpEvent {
            method: "Page.screencastFrame".into(),
            params: json!({}),
            session_id: Some("other".into()),
        };
        assert_eq!(connection.report(&elsewhere), 1);

        drop(console);

        let deadline = Instant::now() + Duration::from_secs(5);
        while connection.report(&elsewhere) > 0 {
            assert!(Instant::now() < deadline, "the listener kept running");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_real_page_can_be_read_clicked_and_typed_into() {
        let Some(executable) = find_browser() else {
            eprintln!("no Chromium-based browser here; skipping");
            return;
        };
        let profile = std::env::temp_dir().join(format!("hoshi-browser-{}", std::process::id()));
        let browser = Browser::start(&executable, &profile).unwrap();
        let mut page = browser.open_page(DEFAULT_SIZE, Arc::new(|_| {})).unwrap();
        let html = "<h1>Hi</h1><input aria-label='Name'><button onclick=\"document.querySelector('h1').textContent = 'Clicked ' + document.querySelector('input').value; console.log('done')\">Go</button>";
        let url = format!(
            "data:text/html,{}",
            html.replace(' ', "%20").replace('#', "%23")
        );

        page.navigate(&url, Duration::from_secs(10)).unwrap();
        let snapshot = page.snapshot(10_000).unwrap();
        let reference = |label: &str| {
            snapshot
                .lines()
                .find(|line| line.contains(label))
                .and_then(|line| line.rsplit_once(" [e"))
                .map(|(_, rest)| format!("e{}", rest.trim_end_matches(']')))
                .unwrap()
        };
        page.type_text(&reference("textbox"), "Ana", true).unwrap();
        page.click(&reference("button \"Go\"")).unwrap();

        assert!(
            page.wait_for(Some("Clicked Ana"), None, Duration::from_secs(5))
                .unwrap()
        );
        assert_eq!(page.evaluate("document.title === ''").unwrap(), json!(true));
        assert!(!page.screenshot().unwrap().is_empty());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !page.console(10).iter().any(|line| line == "log: done") {
            assert!(Instant::now() < deadline, "console never logged done");
            thread::sleep(Duration::from_millis(20));
        }
        page.close();
        drop(browser);
        let _ = std::fs::remove_dir_all(&profile);
    }

    #[test]
    fn a_zoomed_page_lays_out_narrower_at_the_same_size() {
        let Some(executable) = find_browser() else {
            eprintln!("no Chromium-based browser here; skipping");
            return;
        };
        let profile = std::env::temp_dir().join(format!("hoshi-zoom-{}", std::process::id()));
        let browser = Browser::start(&executable, &profile).unwrap();
        let mut page = browser.open_page((1000, 600), Arc::new(|_| {})).unwrap();

        page.set_zoom(1.25).unwrap();
        page.set_color_scheme(Some("dark")).unwrap();
        let laid_out = page.evaluate("window.innerWidth").unwrap();
        let dark = page
            .evaluate("matchMedia('(prefers-color-scheme: dark)').matches")
            .unwrap();
        page.close();
        drop(browser);
        let _ = std::fs::remove_dir_all(&profile);

        assert_eq!(laid_out, json!(800));
        assert_eq!(dark, json!(true));
        assert_eq!(page.size(), (1000, 600));
    }

    #[test]
    fn a_page_s_device_pixels_follow_the_screen_s_scale() {
        assert_eq!(device_pixels((800, 600), 1.0), (800, 600));
        assert_eq!(device_pixels((800, 600), 1.5), (1200, 900));
        assert_eq!(device_pixels((801, 333), 1.25), (1001, 416));
        assert_eq!(device_pixels((0, 0), 2.0), (1, 1));
    }

    #[test]
    fn a_scaled_page_streams_device_pixels_and_screenshots_at_its_size() {
        let Some(executable) = find_browser() else {
            eprintln!("no Chromium-based browser here; skipping");
            return;
        };
        let profile = std::env::temp_dir().join(format!("hoshi-scale-{}", std::process::id()));
        let browser = Browser::start(&executable, &profile).unwrap();
        let (sender, frames) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let mut page = browser
            .open_page(
                (400, 300),
                Arc::new(move |event| {
                    if let PageEvent::Frame {
                        jpeg,
                        width,
                        height,
                    } = event
                    {
                        let _ = lock(&sender).send((jpeg_size(&jpeg), width, height));
                    }
                }),
            )
            .unwrap();
        page.navigate(
            "data:text/html,<body style='height:3000px'>Sharp</body>",
            Duration::from_secs(10),
        )
        .unwrap();

        page.set_scale(1.5).unwrap();
        page.evaluate("scrollTo(0, 500)").unwrap();
        let ratio = page.evaluate("devicePixelRatio").unwrap();
        let laid_out = page.evaluate("innerWidth").unwrap();
        let shot = STANDARD.decode(page.screenshot().unwrap()).unwrap();
        page.start_screencast().unwrap();
        let frame = frames.recv_timeout(Duration::from_secs(30)).unwrap();
        page.close();
        drop(browser);
        let _ = std::fs::remove_dir_all(&profile);

        assert!((ratio.as_f64().unwrap() - 1.5).abs() < 0.001);
        assert_eq!(laid_out, json!(400));
        let side = |from: usize| u32::from_be_bytes(shot[from..from + 4].try_into().unwrap());
        assert_eq!((side(16), side(20)), (400, 300));
        assert_eq!(page.device_size(), (600, 450));
        assert_eq!(frame, (Some((600, 450)), 400, 300));
    }

    #[test]
    fn viewport_rejects_shrunk_and_zero_frames() {
        let mut viewport = Viewport::new(DEFAULT_SIZE);
        assert!(viewport.matches(1280, 800));
        assert!(viewport.matches(1279, 801));
        assert!(!viewport.matches(426, 266));
        assert!(!viewport.matches(482, 88));
        assert!(!viewport.matches(0, 0));

        viewport.zoom = 1.25;
        assert!(viewport.matches(1024, 640));
        assert!(!viewport.matches(1280, 800));
    }

    #[test]
    fn jpeg_size_parses_sof_and_ignores_incomplete_data() {
        let sof = |marker: u8, width: u16, height: u16| {
            let [wh, wl] = width.to_be_bytes();
            let [hh, hl] = height.to_be_bytes();
            vec![
                0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xff, marker, 0x00, 0x0b,
                0x08, hh, hl, wh, wl, 0x01, 0x01, 0x11, 0x00, 0xff, 0xd9,
            ]
        };
        assert_eq!(jpeg_size(&sof(0xc0, 1280, 800)), Some((1280, 800)));
        assert_eq!(jpeg_size(&sof(0xc2, 1278, 798)), Some((1278, 798)));
        assert_eq!(jpeg_size(&[0xff, 0xd8, 0xff, 0xd9]), None);
        assert_eq!(jpeg_size(&[0xff, 0xd8, 0xff, 0xda, 0x00, 0x02]), None);
        assert_eq!(jpeg_size(&[0xff, 0xd8, 0xff, 0xc0, 0x00, 0x05]), None);
        assert_eq!(jpeg_size(&[]), None);
    }

    #[test]
    fn viewport_rejects_mismatched_jpeg_pixel_dimensions() {
        let mut viewport = Viewport::new(DEFAULT_SIZE);
        assert!(viewport.matches_pixels(Some((1280, 800)), Some(3.0)));
        assert!(viewport.matches_pixels(Some((1279, 800)), Some(3.0)));
        assert!(!viewport.matches_pixels(Some((1278, 798)), Some(3.0)));
        assert!(!viewport.matches_pixels(Some((1280, 674)), Some(3.0)));
        assert!(!viewport.matches_pixels(Some((0, 0)), Some(3.0)));
        assert!(viewport.matches_pixels(None, Some(3.0)));

        viewport.zoom = 1.1;
        viewport.scale = 1.25;
        assert!(viewport.matches_pixels(Some((1600, 999)), Some(3.0)));

        let mut zoomed = Viewport::new((802, 600));
        zoomed.zoom = 2.0;
        zoomed.scale = 2.0;
        assert!(zoomed.matches_pixels(Some((1203, 900)), Some(3.0)));

        let mut scaled = Viewport::new((400, 300));
        scaled.scale = 1.5;
        assert!(scaled.matches_pixels(Some((400, 300)), Some(1.0)));
        assert!(!scaled.matches_pixels(Some((600, 450)), Some(1.0)));
        assert!(scaled.matches_pixels(Some((600, 450)), Some(1.5)));
        assert!(scaled.matches_pixels(Some((600, 450)), None));
        assert!(scaled.matches_pixels(Some((400, 300)), None));
        assert!(!scaled.matches_pixels(Some((398, 298)), None));
    }

    #[test]
    fn screen_tracks_streaming_max_dpr_and_size() {
        let mut state = ScreenState {
            id: Some("screen-1".into()),
            initial_size: (800, 600),
            applied: Some(((800, 600), 1.0)),
            next_token: 2,
            pages: HashMap::new(),
        };
        assert_eq!(state.wanted(), (SCREEN_SIZE, 1.0));
        state.pages.insert(
            "a".into(),
            PageScreen {
                dpr: 2.0,
                size: (1280, 800),
                streaming: false,
                token: 1,
            },
        );
        // No page streaming yet: falls back to all open pages.
        assert_eq!(state.wanted(), (SCREEN_SIZE, 2.0));
        state.pages.insert(
            "b".into(),
            PageScreen {
                dpr: 1.0,
                size: (2560, 1440),
                streaming: true,
                token: 2,
            },
        );
        // Only streaming page B is considered for DPR; size covers all pages.
        assert_eq!(state.wanted(), ((2560, 1440), 1.0));
        state.pages.get_mut("a").unwrap().streaming = true;
        assert_eq!(state.wanted(), ((2560, 1440), 2.0));
        state.pages.remove("a");
        assert_eq!(state.wanted(), ((2560, 1440), 1.0));
        state.applied = Some(((2560, 1440), 1.0));
        assert!(state.needed().is_none());
    }

    #[test]
    fn screen_rollback_ignores_target_released_during_resize() {
        let connection = Arc::new(Connection::offline());
        let screen = Arc::new(Screen::default());
        let (first_token, _) =
            screen.set_page_within(&connection, "target-1", (1280, 800), 2.0, RECOVERY_TIMEOUT);
        let (second_token, previous) =
            screen.set_page_within(&connection, "target-1", (1600, 900), 1.5, RECOVERY_TIMEOUT);
        assert_ne!(first_token, second_token);
        screen.release(&connection, "target-1");
        screen.restore_page_within(
            &connection,
            "target-1",
            second_token,
            previous,
            RECOVERY_TIMEOUT,
        );
        assert!(!lock(&screen.state).pages.contains_key("target-1"));
    }

    #[test]
    fn a_page_s_listener_drops_mismatched_screencast_frames() {
        let connection = Arc::new(Connection::offline());
        let console = Arc::new(Mutex::new(VecDeque::new()));
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog = Arc::new(Mutex::new(None));
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        let (sender, frames) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        listen(
            &connection,
            "page",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::default(),
            Arc::new(move |event| {
                if let PageEvent::Frame { width, height, .. } = event {
                    let _ = lock(&sender).send((width, height));
                }
            }),
        );
        let data = STANDARD.encode([0xffu8, 0xd8, 0xff, 0xd9]);
        let barrier = |expected: usize| {
            connection.report(&cdp::CdpEvent {
                method: "Runtime.consoleAPICalled".into(),
                params: json!({ "type": "log", "args": [{ "value": "sync" }] }),
                session_id: Some("page".into()),
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while lock(&console).len() < expected {
                assert!(Instant::now() < deadline, "listener did not process frame");
                thread::sleep(Duration::from_millis(5));
            }
        };
        for (index, (width, height)) in [(426, 266), (482, 88), (1280, 800)].into_iter().enumerate()
        {
            connection.report(&cdp::CdpEvent {
                method: "Page.screencastFrame".into(),
                params: json!({
                    "sessionId": 1,
                    "data": data,
                    "metadata": { "deviceWidth": width, "deviceHeight": height }
                }),
                session_id: Some("page".into()),
            });
            barrier(index + 1);
        }
        assert_eq!(
            frames.recv_timeout(Duration::from_secs(5)).unwrap(),
            (1280, 800)
        );
        assert!(frames.try_recv().is_err());
        assert_eq!(lock(&viewport).good_frame_seq, 1);
    }

    #[test]
    fn a_page_s_listener_drops_frames_whose_jpeg_size_mismatches_viewport() {
        let connection = Arc::new(Connection::offline());
        let console = Arc::new(Mutex::new(VecDeque::new()));
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog = Arc::new(Mutex::new(None));
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        let (sender, frames) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        listen(
            &connection,
            "page",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::default(),
            Arc::new(move |event| {
                if let PageEvent::Frame {
                    jpeg,
                    width,
                    height,
                } = event
                {
                    let _ = lock(&sender).send((jpeg_size(&jpeg), width, height));
                }
            }),
        );
        let fake_jpeg = |width: u16, height: u16| {
            let [wh, wl] = width.to_be_bytes();
            let [hh, hl] = height.to_be_bytes();
            STANDARD.encode([
                0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, hh, hl, wh, wl, 0x01, 0x01, 0x11, 0x00,
                0xff, 0xd9,
            ])
        };
        let barrier = |expected: usize| {
            connection.report(&cdp::CdpEvent {
                method: "Runtime.consoleAPICalled".into(),
                params: json!({ "type": "log", "args": [{ "value": "sync" }] }),
                session_id: Some("page".into()),
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while lock(&console).len() < expected {
                assert!(Instant::now() < deadline, "listener did not process frame");
                thread::sleep(Duration::from_millis(5));
            }
        };
        for (index, (jpeg_w, jpeg_h)) in [(1278, 798), (1280, 674), (1078, 674), (1280, 800)]
            .into_iter()
            .enumerate()
        {
            connection.report(&cdp::CdpEvent {
                method: "Page.screencastFrame".into(),
                params: json!({
                    "sessionId": 1,
                    "data": fake_jpeg(jpeg_w, jpeg_h),
                    "metadata": { "deviceWidth": 1280, "deviceHeight": 800 }
                }),
                session_id: Some("page".into()),
            });
            barrier(index + 1);
        }
        assert_eq!(
            frames.recv_timeout(Duration::from_secs(5)).unwrap(),
            (Some((1280, 800)), 1280, 800)
        );
        assert!(frames.try_recv().is_err());
        assert_eq!(lock(&viewport).good_frame_seq, 1);
    }

    #[test]
    fn suppressed_mismatch_remains_pending_until_suppression_ends() {
        let connection = Arc::new(Connection::offline());
        let console = Arc::new(Mutex::new(VecDeque::new()));
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog = Arc::new(Mutex::new(None));
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        let (sender, frames) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        listen(
            &connection,
            "page",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::default(),
            Arc::new(move |event| {
                if let PageEvent::Frame { width, height, .. } = event {
                    let _ = lock(&sender).send((width, height));
                }
            }),
        );
        let suppress = SuppressFrames {
            connection: &connection,
            session: "page",
            metrics_lock: &metrics_lock,
            viewport: &viewport,
            dialog: &dialog,
        };
        lock(&viewport).suppress = 1;
        let data = STANDARD.encode([0xffu8, 0xd8, 0xff, 0xd9]);
        connection.report(&cdp::CdpEvent {
            method: "Page.screencastFrame".into(),
            params: json!({
                "sessionId": 1,
                "data": data,
                "metadata": { "deviceWidth": 426, "deviceHeight": 266 }
            }),
            session_id: Some("page".into()),
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).pending_recovery_seq.is_none() {
            assert!(Instant::now() < deadline, "mismatch was not recorded");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&viewport).pending_recovery_seq, Some(0));
        assert!(!lock(&viewport).retry_scheduled);
        assert!(frames.try_recv().is_err());

        drop(suppress);
        assert_eq!(lock(&viewport).suppress, 0);
        assert_eq!(lock(&viewport).pending_recovery_seq, None);
        assert!(lock(&viewport).retry_scheduled);
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).retry_scheduled {
            assert!(Instant::now() < deadline, "scheduled retry did not finish");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(lock(&viewport).recovered_at.is_some());
    }

    #[test]
    fn suppress_guard_drop_with_scheduled_retry_preserves_and_reschedules_recovery() {
        let connection = Arc::new(Connection::offline());
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let metrics_lock = Arc::new(TimedLock::new());
        let dialog = Arc::new(Mutex::new(None));
        let metrics_weak = Arc::downgrade(&metrics_lock);
        let dialog_weak = Arc::downgrade(&dialog);

        lock(&viewport).suppress = 1;
        lock(&viewport).retry_scheduled = true;
        let suppress = SuppressFrames {
            connection: &connection,
            session: "page",
            metrics_lock: &metrics_lock,
            viewport: &viewport,
            dialog: &dialog,
        };
        let clear = ClearRetry {
            connection: &connection,
            session: "page",
            metrics_lock: &metrics_weak,
            viewport: &viewport,
            dialog: &dialog_weak,
        };

        // Scheduled retry runs while suppression is active and defers recovery.
        recover_viewport(
            &connection,
            "page",
            &metrics_lock,
            &viewport,
            &dialog_weak,
            Some(0),
        );
        assert_eq!(lock(&viewport).pending_recovery_seq, Some(0));

        // Suppression ends before ClearRetry drops: pending recovery must not be dropped.
        drop(suppress);
        assert_eq!(lock(&viewport).suppress, 0);
        assert!(lock(&viewport).retry_scheduled);
        assert_eq!(lock(&viewport).pending_recovery_seq, Some(0));

        // ClearRetry drops and hands off the pending recovery to a new retry.
        drop(clear);
        assert_eq!(lock(&viewport).pending_recovery_seq, None);
        assert!(lock(&viewport).retry_scheduled);

        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).retry_scheduled {
            assert!(
                Instant::now() < deadline,
                "rescheduled retry did not finish"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(lock(&viewport).recovered_at.is_some());
    }

    #[test]
    fn apply_metrics_respects_deadline_under_metrics_lock_contention() {
        let connection = Arc::new(Connection::offline());
        let metrics_lock = Arc::new(TimedLock::new());
        let page = Page {
            connection,
            screen: Arc::default(),
            target_id: "t".into(),
            session_id: "s".into(),
            refs: Refs::default(),
            dialog: Arc::default(),
            viewport: Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE))),
            metrics_lock: metrics_lock.clone(),
            screencast_lock: Arc::new(TimedLock::new()),
            last_location: Arc::default(),
            acted_at: None,
            held: Arc::default(),
            acted: false,
            act_epoch: None,
            console: Arc::default(),
            size: DEFAULT_SIZE,
            zoom: 1.0,
            scale: 1.0,
        };
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = thread::spawn(move || {
            let _guard = metrics_lock.lock();
            let _ = locked_tx.send(());
            thread::sleep(Duration::from_millis(350));
        });
        locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let started = Instant::now();
        let result = page.apply_metrics_within(Duration::from_millis(50));
        let elapsed = started.elapsed();

        assert!(result.is_err());
        assert!(
            elapsed < Duration::from_millis(250),
            "apply_metrics_within blocked past its deadline: {elapsed:?}"
        );
        holder.join().unwrap();
    }

    #[test]
    fn screen_sync_respects_deadline_under_rpc_lock_contention() {
        let connection = Arc::new(Connection::offline());
        let screen = Arc::new(Screen::default());
        {
            let mut state = lock(&screen.state);
            state.id = Some("screen-1".into());
            state.pages.insert(
                "target-1".into(),
                PageScreen {
                    dpr: 2.0,
                    size: DEFAULT_SIZE,
                    streaming: true,
                    token: 1,
                },
            );
        }
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let held_screen = screen.clone();
        let holder = thread::spawn(move || {
            let _guard = held_screen.rpc.lock();
            let _ = locked_tx.send(());
            thread::sleep(Duration::from_millis(350));
        });
        locked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let started = Instant::now();
        screen.sync_within(&connection, Duration::from_millis(50));
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "sync_within blocked past its deadline: {elapsed:?}"
        );
        holder.join().unwrap();
    }

    #[test]
    fn screen_marks_applied_unknown_after_timeout_so_rollback_resyncs() {
        let mut state = ScreenState {
            id: Some("screen-1".into()),
            initial_size: SCREEN_SIZE,
            applied: Some((SCREEN_SIZE, 1.0)),
            next_token: 0,
            pages: HashMap::new(),
        };
        assert_eq!(state.needed(), None);

        // Confirmed protocol rejection keeps applied state intact.
        assert!(state.record_update_error("Invalid parameters"));
        assert_eq!(state.applied, Some((SCREEN_SIZE, 1.0)));
        assert_eq!(state.needed(), None);

        // Timeout leaves applied state unknown so even a rollback back to SCREEN_SIZE resyncs.
        assert!(
            state.record_update_error("the browser didn't answer Emulation.updateScreen in time")
        );
        assert_eq!(state.applied, None);
        assert_eq!(state.needed(), Some(("screen-1".into(), SCREEN_SIZE, 1.0)));
    }

    #[test]
    fn screencast_settle_ignores_isolated_slow_frames_and_guards_with_wire_seq() {
        let mut viewport = Viewport::new(DEFAULT_SIZE);
        let t0 = Instant::now();
        assert_eq!(viewport.record_good_frame(t0, 1, false), None);

        viewport.start_stream();
        let epoch = viewport.stream_epoch;
        assert_eq!(viewport.record_good_frame(t0, 10, false), None);
        assert_eq!(
            viewport.record_good_frame(t0 + Duration::from_millis(530), 11, false),
            None
        );
        assert!(!viewport.settle_pending);

        let burst = t0 + Duration::from_millis(700);
        assert_eq!(
            viewport.record_good_frame(burst, 12, false),
            Some(SettlePlan {
                epoch,
                staged: false,
                nav_generation: 0,
            })
        );
        assert_eq!(
            viewport.record_good_frame(burst + Duration::from_millis(50), 13, false),
            None
        );
        assert!(viewport.settle_pending);
        assert!(viewport.burst_while_pending);

        viewport.clear_settle_pending(epoch);
        viewport.settle_after = Some((20, burst + Duration::from_secs(2)));
        assert_eq!(
            viewport.record_good_frame(burst + Duration::from_millis(100), 19, false),
            None
        );
        assert!(viewport.settle_after.is_some());

        assert_eq!(
            viewport.record_good_frame(burst + Duration::from_millis(420), 21, false),
            None
        );
        assert!(viewport.settle_after.is_none());
        for cycle in 0..4u64 {
            let blink_at = burst + Duration::from_millis(530 + cycle * 530);
            assert_eq!(
                viewport.record_good_frame(blink_at, 22 + cycle, false),
                None
            );
            assert!(!viewport.settle_pending);
        }

        let later = burst + Duration::from_secs(5);
        assert_eq!(
            viewport.record_good_frame(later, 40, true),
            Some(SettlePlan {
                epoch,
                staged: false,
                nav_generation: 0,
            })
        );
        viewport.clear_settle_pending(epoch);

        assert!(!is_staged_nav_mime(Some("text/html")));
        assert!(!is_staged_nav_mime(Some("TEXT/HTML")));
        assert!(is_staged_nav_mime(Some("application/pdf")));
        assert!(is_staged_nav_mime(None));

        viewport.settle_after = Some((45, later + Duration::from_secs(2)));
        viewport.note_navigation(50, true);
        assert!(viewport.settle_after.is_none());
        viewport.settle_after = Some((51, later + Duration::from_secs(2)));
        assert_eq!(
            viewport.record_good_frame(later + Duration::from_millis(50), 49, false),
            None
        );
        assert_eq!(viewport.navigated_seq, Some(50));
        assert_eq!(
            viewport.record_good_frame(later + Duration::from_millis(100), 52, false),
            Some(SettlePlan {
                epoch,
                staged: true,
                nav_generation: 1,
            })
        );
        assert!(viewport.settle_after.is_none());
        assert!(viewport.navigated_seq.is_none());

        viewport.clear_settle_pending(epoch);
        viewport.note_navigation(60, false);
        assert_eq!(
            viewport.arm_navigation_settle(later + Duration::from_secs(2)),
            Some(SettlePlan {
                epoch,
                staged: false,
                nav_generation: 2,
            })
        );
        assert!(viewport.settle_pending);
        assert!(viewport.navigated_seq.is_none());
        assert_eq!(viewport.staged_nav_until, None);
        assert_eq!(
            viewport.arm_navigation_settle(later + Duration::from_secs(3)),
            None
        );

        viewport.note_navigation(70, true);
        assert_eq!(
            viewport.arm_navigation_settle(later + Duration::from_secs(4)),
            None
        );
        assert_eq!(viewport.settle_nav_generation, 3);
        assert!(viewport.navigated_seq.is_none());
        assert!(viewport.staged_nav_until.is_some());

        viewport.start_stream();
        let restarted_epoch = viewport.stream_epoch;
        assert_ne!(restarted_epoch, epoch);
        assert_eq!(
            viewport.rearm_staged_nav_if_active(later + Duration::from_secs(5)),
            Some(SettlePlan {
                epoch: restarted_epoch,
                staged: true,
                nav_generation: 3,
            })
        );

        viewport.stop_stream();
        assert_ne!(viewport.stream_epoch, restarted_epoch);
        assert!(!viewport.streaming);
        assert!(!viewport.settle_pending);
        assert!(viewport.staged_nav_until.is_none());
    }

    #[test]
    fn screencast_frame_ack_is_immediate_latest_frame_wins_and_stops_after_drop() {
        let (connection, sent) = Connection::unanswered();
        let connection = Arc::new(connection);
        let console = Arc::new(Mutex::new(VecDeque::new()));
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog = Arc::new(Mutex::new(None));
        let last_location = Arc::new(Mutex::new((
            "https://example.com/kept".to_owned(),
            "Kept Title".to_owned(),
        )));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let seen_tx = Mutex::new(seen_tx);
        let (changed_tx, changed_rx) = std::sync::mpsc::channel();
        let changed_tx = Mutex::new(changed_tx);
        let first_gate = Mutex::new(Some(started_tx));
        listen(
            &connection,
            "page",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::default(),
            Arc::new(move |event| match event {
                PageEvent::Frame { jpeg, .. } => {
                    let _ = lock(&seen_tx).send(jpeg);
                    if let Some(tx) = lock(&first_gate).take() {
                        let _ = tx.send(());
                        let _ = lock(&release_rx).recv_timeout(Duration::from_secs(5));
                    }
                }
                PageEvent::Changed { url, title, errors } => {
                    let _ = lock(&changed_tx).send((url, title, errors));
                }
            }),
        );
        let frame = |session_id: u64, marker: u8| cdp::CdpEvent {
            method: "Page.screencastFrame".into(),
            params: json!({
                "sessionId": session_id,
                "data": STANDARD.encode([0xffu8, 0xd8, 0xff, 0xd9, marker]),
                "metadata": { "deviceWidth": 1280, "deviceHeight": 800 }
            }),
            session_id: Some("page".into()),
        };

        connection.report(&frame(1, 1));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        connection.report(&frame(2, 2));
        connection.report(&frame(3, 3));

        let acked: Vec<u64> = (0..3)
            .map(|_| {
                let outgoing = sent.try_recv().unwrap();
                let payload: Value = serde_json::from_str(&outgoing.text).unwrap();
                assert_eq!(payload["method"], "Page.screencastFrameAck");
                assert_eq!(payload["sessionId"], "page");
                payload["params"]["sessionId"].as_u64().unwrap()
            })
            .collect();
        assert_eq!(acked, vec![1, 2, 3]);

        let _ = release_tx.send(());
        assert_eq!(seen_rx.recv_timeout(Duration::from_secs(5)).unwrap()[4], 1);
        assert_eq!(seen_rx.recv_timeout(Duration::from_secs(5)).unwrap()[4], 3);
        assert!(seen_rx.try_recv().is_err());

        // Dialog open during PageEvent::Changed keeps last_location and skips Runtime.evaluate.
        *lock(&dialog) = Some(Dialog {
            serial: 1,
            kind: "alert".into(),
            message: "hold".into(),
            offered: String::new(),
        });
        connection.report(&cdp::CdpEvent {
            method: "Page.loadEventFired".into(),
            params: json!({}),
            session_id: Some("page".into()),
        });
        assert_eq!(
            changed_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            (
                "https://example.com/kept".to_owned(),
                "Kept Title".to_owned(),
                0
            )
        );
        assert!(sent.try_recv().is_err());

        drop(console);
        let elsewhere = cdp::CdpEvent {
            method: "Page.screencastFrame".into(),
            params: json!({}),
            session_id: Some("other".into()),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while connection.report(&elsewhere) > 0 {
            assert!(Instant::now() < deadline, "listener did not tear down");
            thread::sleep(Duration::from_millis(5));
        }
        connection.report(&frame(4, 4));
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn screencast_settle_defers_for_locks_retries_after_dialog_and_cancels_on_stop() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let seen_server = seen.clone();
        let dialog: Arc<Mutex<Option<Dialog>>> = Arc::default();
        let dialog_server = dialog.clone();
        let open_dialog_on_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let open_dialog_server = open_dialog_on_stop.clone();
        let fail_start_session_gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_start_server = fail_start_session_gone.clone();
        let (stop_dialog_tx, stop_dialog_rx) = std::sync::mpsc::channel();
        let (start_release_tx, start_release_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            while let Ok(message) = socket.read() {
                let tungstenite::Message::Text(text) = message else {
                    break;
                };
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                let id = value["id"].as_u64().unwrap();
                let method = value["method"].as_str().unwrap_or_default().to_owned();
                let params = value["params"].clone();
                lock(&seen_server).push((method.clone(), params));
                if method == "Page.stopScreencast"
                    && open_dialog_server.swap(false, Ordering::AcqRel)
                {
                    *lock(&dialog_server) = Some(Dialog {
                        serial: 1,
                        kind: "alert".into(),
                        message: "pause".into(),
                        offered: String::new(),
                    });
                    let reply = json!({ "id": id, "result": {} }).to_string();
                    if socket.send(tungstenite::Message::text(reply)).is_err() {
                        break;
                    }
                    let _ = stop_dialog_tx.send(());
                    continue;
                }
                if method == "Page.startScreencast"
                    && fail_start_server.swap(false, Ordering::AcqRel)
                {
                    *lock(&dialog_server) = Some(Dialog {
                        serial: 2,
                        kind: "alert".into(),
                        message: "gone".into(),
                        offered: String::new(),
                    });
                    let reply = json!({
                        "id": id,
                        "error": { "message": "Session with given id not found." }
                    })
                    .to_string();
                    if socket.send(tungstenite::Message::text(reply)).is_err() {
                        break;
                    }
                    continue;
                }
                if method == "Page.startScreencast" && lock(&dialog_server).is_some() {
                    let _ = start_release_rx.recv_timeout(Duration::from_secs(5));
                }
                let reply = json!({ "id": id, "result": {} }).to_string();
                if socket.send(tungstenite::Message::text(reply)).is_err() {
                    break;
                }
            }
        });

        let connection = Arc::new(Connection::connect(&format!("ws://{address}")).unwrap());
        connection.notify(
            "Page.screencastFrameAck",
            json!({ "sessionId": 7 }),
            Some("s"),
        );
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let metrics_weak = Arc::downgrade(&metrics_lock);
        let screencast_weak = Arc::downgrade(&screencast_lock);
        let screen_weak = Arc::downgrade(&screen);
        let dialog_weak = Arc::downgrade(&dialog);

        let ctx = || SettleContext {
            connection: &connection,
            session: "s",
            screencast_lock: &screencast_weak,
            metrics_lock: &metrics_weak,
            screen: &screen_weak,
            viewport: &viewport,
            dialog: &dialog_weak,
        };
        let epoch1 = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.settle_pending = true;
            state.last_frame_at = Some(Instant::now());
            SettlePlan {
                epoch: state.stream_epoch,
                staged: false,
                nav_generation: state.settle_nav_generation,
            }
        };
        const SINGLE_25: &[Duration] = &[Duration::from_millis(25)];
        const SINGLE_20: &[Duration] = &[Duration::from_millis(20)];
        const SINGLE_10: &[Duration] = &[Duration::from_millis(10)];
        let guard = metrics_lock.lock();
        schedule_screencast_settle_stages(
            ctx(),
            epoch1,
            SettleConfig {
                burst_delays: SINGLE_25,
                nav_delays: SINGLE_25,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        thread::sleep(Duration::from_millis(80));
        assert!(
            !lock(&seen).iter().any(|(m, _)| m == "Page.stopScreencast"),
            "settle must not stop screencast while metrics_lock is held"
        );
        lock(&viewport).scale = 1.5;
        drop(guard);

        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(Instant::now() < deadline, "settle did not complete");
            thread::sleep(Duration::from_millis(10));
        }
        {
            let recorded = lock(&seen);
            assert!(recorded.iter().any(|(m, _)| m == "Page.screencastFrameAck"));
            let start = recorded
                .iter()
                .find(|(m, _)| m == "Page.startScreencast")
                .expect("expected settle Page.startScreencast");
            assert_eq!(start.1["maxWidth"], 1920);
            assert_eq!(start.1["maxHeight"], 1200);
        }
        assert!(lock(&viewport).settle_after.is_some());

        lock(&seen).clear();
        open_dialog_on_stop.store(true, Ordering::Release);
        let epoch2 = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.settle_pending = true;
            state.last_frame_at = Some(Instant::now());
            SettlePlan {
                epoch: state.stream_epoch,
                staged: false,
                nav_generation: state.settle_nav_generation,
            }
        };
        schedule_screencast_settle_stages(
            ctx(),
            epoch2,
            SettleConfig {
                burst_delays: SINGLE_20,
                nav_delays: SINGLE_20,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        stop_dialog_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        thread::sleep(Duration::from_millis(60));
        assert!(lock(&viewport).settle_pending);
        *lock(&dialog) = None;
        let _ = start_release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(
                Instant::now() < deadline,
                "dialog-deferred settle did not complete"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let methods: Vec<String> = lock(&seen).iter().map(|(m, _)| m.clone()).collect();
        assert_eq!(
            methods.first().map(String::as_str),
            Some("Page.stopScreencast")
        );
        assert_eq!(
            methods.last().map(String::as_str),
            Some("Page.startScreencast")
        );
        assert!(lock(&viewport).streaming);
        assert!(lock(&viewport).settle_after.is_some());

        lock(&seen).clear();
        fail_start_session_gone.store(true, Ordering::Release);
        let epoch3 = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.settle_pending = true;
            state.last_frame_at = Some(Instant::now());
            SettlePlan {
                epoch: state.stream_epoch,
                staged: false,
                nav_generation: state.settle_nav_generation,
            }
        };
        schedule_screencast_settle_stages(
            ctx(),
            epoch3,
            SettleConfig {
                burst_delays: SINGLE_20,
                nav_delays: SINGLE_20,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(
                Instant::now() < deadline,
                "session-gone settle did not exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
        *lock(&dialog) = None;
        let methods: Vec<String> = lock(&seen).iter().map(|(m, _)| m.clone()).collect();
        assert_eq!(methods, vec!["Page.stopScreencast", "Page.startScreencast"]);

        lock(&seen).clear();
        let sc_guard = screencast_lock.lock();
        let epoch4 = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.settle_pending = true;
            state.last_frame_at = Some(Instant::now());
            SettlePlan {
                epoch: state.stream_epoch,
                staged: false,
                nav_generation: state.settle_nav_generation,
            }
        };
        schedule_screencast_settle_stages(
            ctx(),
            epoch4,
            SettleConfig {
                burst_delays: SINGLE_10,
                nav_delays: SINGLE_10,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        lock(&viewport).stop_stream();
        drop(sc_guard);
        thread::sleep(Duration::from_millis(80));
        assert!(lock(&seen).is_empty());

        drop(connection);
        let _ = server.join();
    }

    #[test]
    fn screencast_settle_resumes_after_start_hits_an_inactive_page_during_navigation() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let mut methods = Vec::new();
            let mut inactive = true;
            while let Ok(tungstenite::Message::Text(text)) = socket.read() {
                let call: Value = serde_json::from_str(&text).unwrap();
                let method = call["method"].as_str().unwrap();
                methods.push(method.to_owned());
                let swapping = method == "Page.startScreencast" && inactive;
                let reply = if swapping {
                    json!({
                        "id": call["id"],
                        "error": {"message": "Not attached to an active page"}
                    })
                } else {
                    json!({"id": call["id"], "result": {}})
                };
                socket
                    .send(tungstenite::Message::text(reply.to_string()))
                    .unwrap();
                if swapping {
                    inactive = false;
                    let navigation = json!({"method": "Page.frameNavigated", "sessionId": "s"});
                    socket
                        .send(tungstenite::Message::text(navigation.to_string()))
                        .unwrap();
                }
            }
            methods
        });

        let connection = Arc::new(Connection::connect(&format!("ws://{address}")).unwrap());
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let nav_viewport = viewport.clone();
        connection.add_listener(move |event, seq| {
            if event.method == "Page.frameNavigated" {
                let mut state = lock(&nav_viewport);
                state.note_navigation(seq, true);
                assert!(state.arm_navigation_settle(Instant::now()).is_none());
            }
            true
        });
        let plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.record_good_frame(Instant::now(), 1, true).unwrap()
        };
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        schedule_screencast_settle_stages(
            SettleContext {
                connection: &connection,
                session: "s",
                screencast_lock: &Arc::downgrade(&screencast_lock),
                metrics_lock: &Arc::downgrade(&metrics_lock),
                screen: &Weak::new(),
                viewport: &viewport,
                dialog: &Weak::new(),
            },
            plan,
            SettleConfig {
                burst_delays: &[Duration::ZERO],
                nav_delays: &[Duration::ZERO; 2],
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(Instant::now() < deadline, "settle did not finish");
            thread::sleep(Duration::from_millis(10));
        }
        drop(connection);
        let methods = server.join().unwrap();
        assert!(lock(&viewport).streaming, "{methods:?}");
        assert_eq!(
            methods,
            [
                "Page.stopScreencast",
                "Page.startScreencast",
                "Page.startScreencast",
                "Page.stopScreencast",
                "Page.startScreencast",
                "Page.stopScreencast",
                "Page.startScreencast",
            ]
        );
    }

    /// A frame of `width` in its metadata and `jpeg_width` in its image, told apart by `last`.
    fn frame_event(width: u32, jpeg_width: u16, last: u8) -> Value {
        let [high, low] = jpeg_width.to_be_bytes();
        let jpeg = [
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x03, 0x20, high, low, 0x01, 0x01, 0x11,
            0x00, 0xff, 0xd9, last,
        ];
        json!({
            "method": "Page.screencastFrame",
            "sessionId": "s",
            "params": {
                "sessionId": 1,
                "data": STANDARD.encode(jpeg),
                "metadata": { "deviceWidth": width, "deviceHeight": 800 }
            }
        })
    }

    struct FakeScreencast {
        connection: Arc<Connection>,
        viewport: Arc<Mutex<Viewport>>,
        /// The last byte of each frame shown.
        frames: std::sync::mpsc::Receiver<Option<u8>>,
        /// When each `Page.startScreencast` came.
        starts: std::sync::mpsc::Receiver<Instant>,
    }

    impl FakeScreencast {
        fn wait_for_settle(&self, pending: bool) {
            let since = Instant::now();
            while lock(&self.viewport).settle_pending != pending {
                assert!(since.elapsed() < Duration::from_secs(20), "{pending}");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Listens to a browser that sends `first` once enabled and answers each restart with the
    /// next of `restarts`, or its last: an error, or the frames that follow.
    fn with_fake_screencast(
        first: Vec<Value>,
        restarts: Vec<Result<Vec<Value>, &'static str>>,
        prepare: impl FnOnce(&mut Viewport),
        check: impl FnOnce(&FakeScreencast),
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (started, starts) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let mut count = 0;
            while let Ok(tungstenite::Message::Text(text)) = socket.read() {
                let call: Value = serde_json::from_str(&text).unwrap();
                let mut messages = vec![json!({ "id": call["id"], "result": {} })];
                match call["method"].as_str().unwrap() {
                    "Page.enable" => messages.extend(first.clone()),
                    "Page.startScreencast" => {
                        let _ = started.send(Instant::now());
                        match restarts.get(count).or(restarts.last()) {
                            Some(Ok(frames)) => messages.extend(frames.clone()),
                            Some(Err(error)) => {
                                messages =
                                    vec![json!({ "id": call["id"], "error": { "message": error } })]
                            }
                            None => {}
                        }
                        count += 1;
                    }
                    _ => {}
                }
                for message in messages {
                    let text = tungstenite::Message::text(message.to_string());
                    if socket.send(text).is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });

        let connection = Arc::new(Connection::connect(&format!("ws://{address}")).unwrap());
        let console = Arc::default();
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        {
            let mut state = lock(&viewport);
            state.start_stream();
            prepare(&mut state);
        }
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog = Arc::default();
        let last_location = Arc::default();
        let (sender, frames) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        listen(
            &connection,
            "s",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
            Arc::downgrade(&screencast_lock),
            Arc::downgrade(&dialog),
            Arc::downgrade(&last_location),
            Arc::default(),
            Arc::new(move |event| {
                if let PageEvent::Frame { jpeg, .. } = event {
                    let _ = lock(&sender).send(jpeg.last().copied());
                }
            }),
        );
        connection
            .call("Page.enable", json!({}), Some("s"))
            .unwrap();
        let fake = FakeScreencast {
            connection,
            viewport,
            frames,
            starts,
        };
        check(&fake);
        drop(fake);
        server.join().unwrap();
    }

    #[test]
    fn a_page_that_stops_on_a_dropped_frame_is_sent_again() {
        let good = frame_event(1280, 1280, 3);
        for dropped in [frame_event(1256, 1256, 2), frame_event(1280, 1256, 2)] {
            with_fake_screencast(
                vec![dropped.clone()],
                vec![Ok(vec![dropped.clone(), good.clone()])],
                |_| {},
                |fake| {
                    let shown = fake.frames.recv_timeout(Duration::from_secs(20));
                    assert_eq!(shown, Ok(Some(3)));
                    fake.wait_for_settle(false);
                    assert!(fake.starts.try_iter().count() > 0);
                    let again = fake.starts.recv_timeout(Duration::from_millis(1200));
                    assert!(again.is_err());
                },
            );
            with_fake_screencast(
                vec![dropped],
                vec![Ok(vec![good.clone()])],
                |state| state.suppress = 1,
                |fake| {
                    fake.wait_for_settle(true);
                    let restart = fake.starts.recv_timeout(Duration::from_millis(600));
                    assert!(restart.is_err());
                    lock(&fake.viewport).suppress = 0;
                    let shown = fake.frames.recv_timeout(Duration::from_secs(20));
                    assert_eq!(shown, Ok(Some(3)));
                },
            );
        }
    }

    #[test]
    fn a_restart_without_a_good_frame_is_followed_by_a_later_one() {
        let dropped = frame_event(1280, 1256, 2);
        let good = frame_event(1280, 1280, 3);
        with_fake_screencast(
            vec![dropped.clone()],
            vec![Ok(vec![]), Ok(vec![dropped]), Ok(vec![good])],
            |_| {},
            |fake| {
                let next = || fake.starts.recv_timeout(Duration::from_secs(20)).unwrap();
                let (first, second, third) = (next(), next(), next());
                assert!(second - first >= SCREENCAST_SETTLE_DELAY * 2);
                assert!(third - second >= SCREENCAST_SETTLE_DELAY * 4);
                let shown = fake.frames.recv_timeout(Duration::from_secs(20));
                assert_eq!(shown, Ok(Some(3)));
                fake.wait_for_settle(false);
            },
        );
    }

    #[test]
    fn a_restart_the_browser_refuses_at_first_counts_once() {
        let inactive = Err("Not attached to an active page");
        with_fake_screencast(
            vec![frame_event(1280, 1256, 2)],
            vec![
                inactive.clone(),
                inactive,
                Ok(vec![frame_event(1280, 1280, 3)]),
            ],
            |_| {},
            |fake| {
                let shown = fake.frames.recv_timeout(Duration::from_secs(20));
                assert_eq!(shown, Ok(Some(3)));
                fake.wait_for_settle(false);
                assert_eq!(fake.starts.try_iter().count(), 3);
                assert_eq!(lock(&fake.viewport).dropped.restarts, 1);
            },
        );
    }

    #[test]
    fn dropped_frames_keep_the_staged_restarts_of_a_navigation_apart() {
        let navigated = json!({
            "method": "Page.frameNavigated",
            "sessionId": "s",
            "params": { "frame": { "url": "http://localhost/doc.pdf", "mimeType": "application/pdf" } }
        });
        for dropped in [frame_event(1256, 1256, 2), frame_event(1280, 1256, 2)] {
            with_fake_screencast(
                vec![navigated.clone()],
                vec![Ok(vec![dropped, frame_event(1280, 1280, 3)])],
                |_| {},
                |fake| {
                    let next = || fake.starts.recv_timeout(Duration::from_secs(20)).unwrap();
                    let (first, second) = (next(), next());
                    let gap = second - first;
                    assert!(gap >= SCREENCAST_NAV_SETTLE_DELAYS[1], "{gap:?}");
                },
            );
        }
    }

    #[test]
    fn dropped_frames_restart_the_screencast_less_and_less_often() {
        let mut viewport = Viewport::new(DEFAULT_SIZE);
        let t0 = Instant::now();
        let tick = Duration::from_millis(100);
        assert_eq!(viewport.record_dropped_frame(0, t0, 1), None);

        viewport.start_stream();
        let epoch = viewport.stream_epoch;
        let (mut now, mut seq) = (t0, 1);
        for doublings in [0, 1, 2, 3, 3] {
            let wait = SCREENCAST_SETTLE_DELAY * (1 << doublings);
            seq += 1;
            assert!(viewport.record_dropped_frame(epoch, now, seq).is_some());
            assert_eq!(viewport.record_dropped_frame(epoch, now + tick, seq), None);
            assert!(!viewport.burst_while_pending);
            assert_eq!(viewport.dropped.wait(now + tick), wait - tick);
            now += wait;
            assert_eq!(viewport.dropped.wait(now), Duration::ZERO);

            viewport.settle_after = Some((seq, now + SCREENCAST_SETTLE_FRAME_TTL));
            viewport.dropped.note_restart(now);
            viewport.clear_settle_pending(epoch);
            assert_eq!(viewport.record_dropped_frame(epoch, now, seq), None);
        }

        now += DROPPED_BACKOFF_RESET;
        let plan = viewport.record_dropped_frame(epoch, now, seq + 1);
        assert!(plan.is_some());
        assert_eq!(viewport.dropped.restarts, 0);
    }

    #[test]
    fn a_good_frame_or_a_navigation_takes_over_from_a_dropped_one() {
        let t0 = Instant::now();
        let soon = t0 + Duration::from_millis(50);
        let mut viewport = Viewport::new(DEFAULT_SIZE);
        viewport.start_stream();
        let epoch = viewport.stream_epoch;
        assert!(viewport.record_dropped_frame(epoch, t0, 1).is_some());
        assert_eq!(viewport.record_good_frame(soon, 2, false), None);
        assert!(viewport.dropped.called_off());
        assert!(!viewport.burst_while_pending);
        assert_eq!(viewport.record_good_frame(soon, 3, false), None);
        assert!(viewport.burst_while_pending);
        assert!(!viewport.dropped.called_off());

        viewport.start_stream();
        assert_eq!(viewport.record_dropped_frame(epoch, t0, 4), None);
        assert!(viewport.dropped.at.is_none());
        let epoch = viewport.stream_epoch;
        assert!(viewport.record_dropped_frame(epoch, t0, 4).is_some());
        viewport.dropped.restarts = 3;
        viewport.note_navigation(6, true);
        assert_eq!(viewport.dropped.restarts, 0);
        assert_eq!(viewport.record_dropped_frame(epoch, t0, 5), None);
        assert!(viewport.dropped.called_off());
        assert_eq!(viewport.arm_navigation_settle(t0), None);
        assert!(!viewport.dropped.called_off());

        viewport.start_stream();
        let epoch = viewport.stream_epoch;
        let plan = viewport.record_dropped_frame(epoch, t0, 7).unwrap();
        assert!(!plan.staged);
        let generation = viewport.settle_nav_generation;
        assert_eq!(viewport.rearm_staged_nav_if_active(soon), None);
        assert!(viewport.nav_staged);
        assert_ne!(viewport.settle_nav_generation, generation);
        assert!(!viewport.dropped.settling);
    }

    #[test]
    fn a_good_frame_calls_off_the_restart_for_a_dropped_one() {
        let an_hour = Duration::from_secs(3600);
        let dropped = || vec![frame_event(1280, 1256, 2)];
        let in_an_hour = |state: &mut Viewport| state.dropped.at = Some(Instant::now() + an_hour);

        with_fake_screencast(dropped(), vec![], in_an_hour, |fake| {
            fake.wait_for_settle(true);
            thread::sleep(SCREENCAST_SETTLE_DELAY * 2);
            lock(&fake.viewport).record_good_frame(Instant::now(), 1000, false);
            fake.wait_for_settle(false);
            assert!(fake.starts.try_recv().is_err());
        });

        // The good frame comes once the restart is queued, while the socket is held.
        with_fake_screencast(dropped(), vec![], in_an_hour, |fake| {
            fake.wait_for_settle(true);
            let (held, holding) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let connection = fake.connection.clone();
            let holder = thread::spawn(move || {
                let hold = Box::new(move || {
                    held.send(()).unwrap();
                    let _ = released.recv();
                    Some("held".to_owned())
                });
                let timeout = Duration::from_secs(60);
                connection
                    .call_guarded("Test.hold", json!({}), None, timeout, Some(hold), || None)
                    .sent
            });
            holding.recv().unwrap();
            {
                let mut state = lock(&fake.viewport);
                state.dropped.at = Some(Instant::now() - SCREENCAST_SETTLE_DELAY);
                state.burst_while_pending = true;
            }
            let since = Instant::now();
            while lock(&fake.viewport).burst_while_pending {
                assert!(since.elapsed() < Duration::from_secs(20));
                thread::sleep(Duration::from_millis(1));
            }
            lock(&fake.viewport).record_good_frame(Instant::now(), 1000, false);
            drop(release);
            assert!(!holder.join().unwrap());
            fake.wait_for_settle(false);
            assert!(fake.starts.try_recv().is_err());
        });
    }

    #[test]
    fn a_dropped_frame_of_an_earlier_stream_restarts_nothing() {
        let (connection, _calls) = Connection::unanswered();
        let connection = Arc::new(connection);
        let console = Arc::default();
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        lock(&viewport).start_stream();
        let (seen, events) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let ends = Mutex::new((seen, released));
        listen(
            &connection,
            "s",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Weak::new(),
            Weak::new(),
            Weak::new(),
            Weak::new(),
            Weak::new(),
            Arc::default(),
            Arc::new(move |event| {
                let ends = lock(&ends);
                let _ = ends.0.send(());
                if let PageEvent::Frame { .. } = event {
                    let _ = ends.1.recv();
                }
            }),
        );
        let report = |method: &str, params: &Value| {
            connection.report(&cdp::CdpEvent {
                method: method.into(),
                params: params.clone(),
                session_id: Some("s".into()),
            })
        };
        let frame = |jpeg_width| frame_event(1280, jpeg_width, 0)["params"].clone();
        let wait = Duration::from_secs(20);
        report("Page.screencastFrame", &frame(1280));
        events.recv_timeout(wait).unwrap();
        report("Page.screencastFrame", &frame(1256));
        report("Page.loadEventFired", &json!({}));
        lock(&viewport).start_stream();
        drop(release);
        events.recv_timeout(wait).unwrap();
        assert!(lock(&viewport).dropped.at.is_none());
    }

    #[test]
    fn screencast_staged_nav_settle_handles_bursts_upgrades_stop_and_timeouts() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen_server = seen.clone();
        let slow_reply = Arc::new(AtomicBool::new(false));
        let slow_server = slow_reply.clone();
        let nav_on_start = Arc::new(AtomicBool::new(false));
        let nav_on_start_server = nav_on_start.clone();
        let viewport = Arc::new(Mutex::new(Viewport::new(DEFAULT_SIZE)));
        let viewport_server = viewport.clone();
        let (stage_done_tx, stage_done_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            while let Ok(message) = socket.read() {
                let tungstenite::Message::Text(text) = message else {
                    break;
                };
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                let id = value["id"].as_u64().unwrap();
                let method = value["method"].as_str().unwrap_or_default().to_owned();
                lock(&seen_server).push(method.clone());
                if method == "Page.startScreencast"
                    && nav_on_start_server.swap(false, Ordering::AcqRel)
                {
                    let mut state = lock(&viewport_server);
                    state.note_navigation(99, false);
                    assert_eq!(state.arm_navigation_settle(Instant::now()), None);
                }
                if slow_server.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(600));
                }
                let reply = json!({ "id": id, "result": {} }).to_string();
                if socket.send(tungstenite::Message::text(reply)).is_err() {
                    break;
                }
                if method == "Page.startScreencast" {
                    let _ = stage_done_tx.send(());
                }
            }
        });

        let connection = Arc::new(Connection::connect(&format!("ws://{address}")).unwrap());
        let screen = Arc::new(Screen::default());
        let metrics_lock = Arc::new(TimedLock::new());
        let screencast_lock = Arc::new(TimedLock::new());
        let dialog: Arc<Mutex<Option<Dialog>>> = Arc::default();
        let metrics_weak = Arc::downgrade(&metrics_lock);
        let screencast_weak = Arc::downgrade(&screencast_lock);
        let screen_weak = Arc::downgrade(&screen);
        let dialog_weak = Arc::downgrade(&dialog);
        let ctx = || SettleContext {
            connection: &connection,
            session: "s",
            screencast_lock: &screencast_weak,
            metrics_lock: &metrics_weak,
            screen: &screen_weak,
            viewport: &viewport,
            dialog: &dialog_weak,
        };

        const BURST_DELAYS: &[Duration] = &[Duration::from_millis(20)];
        const NAV_DELAYS: &[Duration] = &[
            Duration::from_millis(20),
            Duration::from_millis(30),
            Duration::from_millis(40),
        ];
        const LONG_STAGE_DELAYS: &[Duration] = &[Duration::from_millis(20), Duration::from_secs(5)];
        let three_stages = vec![
            "Page.stopScreencast",
            "Page.startScreencast",
            "Page.stopScreencast",
            "Page.startScreencast",
            "Page.stopScreencast",
            "Page.startScreencast",
        ];

        let plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.note_navigation(1, true);
            state.arm_navigation_settle(Instant::now()).unwrap()
        };
        schedule_screencast_settle_stages(
            ctx(),
            plan,
            SettleConfig {
                burst_delays: BURST_DELAYS,
                nav_delays: NAV_DELAYS,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(Instant::now() < deadline, "staged nav settle did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*lock(&seen), three_stages);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(lock(&seen).len(), 6);
        while stage_done_rx.try_recv().is_ok() {}

        lock(&seen).clear();
        let guard = metrics_lock.lock();
        let burst_plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.settle_pending = true;
            state.last_frame_at = Some(Instant::now());
            SettlePlan {
                epoch: state.stream_epoch,
                staged: false,
                nav_generation: state.settle_nav_generation,
            }
        };
        schedule_screencast_settle_stages(
            ctx(),
            burst_plan,
            SettleConfig {
                burst_delays: BURST_DELAYS,
                nav_delays: NAV_DELAYS,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        {
            let mut state = lock(&viewport);
            state.note_navigation(2, true);
            assert_eq!(state.arm_navigation_settle(Instant::now()), None);
        }
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(Instant::now() < deadline, "upgraded settle did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*lock(&seen), three_stages);
        while stage_done_rx.try_recv().is_ok() {}

        lock(&seen).clear();
        let long_plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.note_navigation(3, true);
            state.arm_navigation_settle(Instant::now()).unwrap()
        };
        schedule_screencast_settle_stages(
            ctx(),
            long_plan,
            SettleConfig {
                burst_delays: BURST_DELAYS,
                nav_delays: LONG_STAGE_DELAYS,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        stage_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let wake_start = Instant::now();
        {
            let mut state = lock(&viewport);
            state.settle_after = None;
            assert_eq!(state.record_good_frame(wake_start, 50, true), None);
            assert!(state.burst_while_pending);
        }
        stage_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            wake_start.elapsed() < Duration::from_secs(1),
            "burst during stage sleep waited for full stage delay: {:?}",
            wake_start.elapsed()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(Instant::now() < deadline, "burst-woken settle did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        while stage_done_rx.try_recv().is_ok() {}

        lock(&seen).clear();
        nav_on_start.store(true, Ordering::Release);
        let inflight_plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.note_navigation(4, false);
            state.arm_navigation_settle(Instant::now()).unwrap()
        };
        schedule_screencast_settle_stages(
            ctx(),
            inflight_plan,
            SettleConfig {
                burst_delays: BURST_DELAYS,
                nav_delays: NAV_DELAYS,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(
                Instant::now() < deadline,
                "in-flight navigation settle did not complete"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *lock(&seen),
            vec![
                "Page.stopScreencast",
                "Page.startScreencast",
                "Page.stopScreencast",
                "Page.startScreencast",
            ]
        );
        while stage_done_rx.try_recv().is_ok() {}

        lock(&seen).clear();
        let stop_plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.note_navigation(5, true);
            state.arm_navigation_settle(Instant::now()).unwrap()
        };
        schedule_screencast_settle_stages(
            ctx(),
            stop_plan,
            SettleConfig {
                burst_delays: BURST_DELAYS,
                nav_delays: LONG_STAGE_DELAYS,
                call_timeout: RECOVERY_TIMEOUT,
            },
        );
        stage_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let stopped_at = Instant::now();
        lock(&viewport).stop_stream();
        assert!(!lock(&viewport).settle_pending);
        thread::sleep(Duration::from_millis(120));
        assert!(stopped_at.elapsed() < Duration::from_secs(1));
        assert_eq!(
            *lock(&seen),
            vec!["Page.stopScreencast", "Page.startScreencast"]
        );

        lock(&seen).clear();
        slow_reply.store(true, Ordering::Release);
        let slow_plan = {
            let mut state = lock(&viewport);
            state.start_stream();
            state.settle_pending = true;
            state.last_frame_at = Some(Instant::now());
            SettlePlan {
                epoch: state.stream_epoch,
                staged: false,
                nav_generation: state.settle_nav_generation,
            }
        };
        schedule_screencast_settle_stages(
            ctx(),
            slow_plan,
            SettleConfig {
                burst_delays: BURST_DELAYS,
                nav_delays: BURST_DELAYS,
                call_timeout: Duration::from_millis(1100),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&viewport).settle_pending {
            assert!(Instant::now() < deadline, "slow settle did not complete");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *lock(&seen),
            vec!["Page.stopScreencast", "Page.startScreencast"]
        );
        assert!(lock(&viewport).streaming);

        drop(connection);
        let _ = server.join();
    }

    #[test]
    fn screencast_stays_full_size_across_screenshots_and_pdf_round_trip() {
        let Some(executable) = find_browser() else {
            eprintln!("no Chromium-based browser here; skipping");
            return;
        };
        struct ProfileGuard(std::path::PathBuf);
        impl Drop for ProfileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        struct ServerGuard {
            server: Arc<tiny_http::Server>,
            thread: Option<thread::JoinHandle<()>>,
        }
        impl Drop for ServerGuard {
            fn drop(&mut self) {
                self.server.unblock();
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
            }
        }

        let profile = std::env::temp_dir().join(format!("hoshi-viewport-{}", std::process::id()));
        let _profile = ProfileGuard(profile.clone());

        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let address = server.server_addr().to_ip().unwrap();
        let base = format!("http://{address}");
        let pdf: &'static [u8] = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >> endobj\n4 0 obj << /Length 57 >>\nstream\n1 0.85 0 rg 0 0 612 792 re f 0 0 0 rg 40 360 532 80 re f\nendstream\nendobj\nxref\n0 5\n0000000000 65535 f \n0000000009 00000 n \n0000000058 00000 n \n0000000115 00000 n \n0000000202 00000 n \ntrailer << /Size 5 /Root 1 0 R >>\nstartxref\n308\n%%EOF\n";
        let html: &'static [u8] = b"<!doctype html><html><body style='margin:0;background:#3366cc;height:1600px'>Page</body></html>";
        let serving = server.clone();
        let server_thread = thread::spawn(move || {
            for request in serving.incoming_requests() {
                let (content_type, body) = if request.url().starts_with("/doc.pdf") {
                    ("application/pdf", pdf)
                } else {
                    ("text/html", html)
                };
                let header = tiny_http::Header::from_bytes("Content-Type", content_type).unwrap();
                let _ = request.respond(tiny_http::Response::from_data(body).with_header(header));
            }
        });
        let _server = ServerGuard {
            server,
            thread: Some(server_thread),
        };

        let browser = Browser::start(&executable, &profile).unwrap();
        let pdf_colors = |jpeg: &[u8]| {
            let rgb = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
                .ok()?
                .to_rgb8();
            let (mut yellow, mut dark) = (0usize, 0usize);
            for pixel in rgb.pixels() {
                if pixel[0] > 200 && pixel[1] > 170 && pixel[2] < 60 {
                    yellow += 1;
                } else if pixel[0] < 40 && pixel[1] < 40 && pixel[2] < 40 {
                    dark += 1;
                }
            }
            Some((yellow, dark))
        };
        let center_pixel = |jpeg: &[u8]| {
            let rgb = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
                .ok()?
                .to_rgb8();
            Some(rgb.get_pixel(rgb.width() / 2, rgb.height() / 2).0)
        };
        let shows_pdf_fixture = |(yellow, dark)| yellow > 10_000 && dark > 5_000;
        let pdf_url = format!("{base}/doc.pdf#view=Fit&toolbar=0");
        let product = browser
            .connection
            .call("Browser.getVersion", json!({}), None)
            .map(|version| version["product"].clone());
        // Browsers load what draws PDFs on the first one, which takes long on a busy disk. This
        // page waits for that, and stays open to keep it loaded, so the wait below is hoshi's.
        let mut other_page = browser.open_page(DEFAULT_SIZE, Arc::new(|_| {})).unwrap();
        other_page
            .navigate(&pdf_url, Duration::from_secs(30))
            .unwrap();
        let painted_by = Instant::now() + Duration::from_secs(180);
        loop {
            // One taken as the page changes may never be answered.
            let colors = other_page
                .connection
                .call_within(
                    "Page.captureScreenshot",
                    json!({ "format": "jpeg" }),
                    Some(&other_page.session_id),
                    Duration::from_secs(5),
                )
                .map(|shot| {
                    let jpeg = STANDARD.decode(shot["data"].as_str()?).ok()?;
                    pdf_colors(&jpeg)
                });
            if matches!(colors, Ok(Some(colors)) if shows_pdf_fixture(colors)) {
                break;
            }
            assert!(
                other_page.connection.is_open() && Instant::now() < painted_by,
                "no screenshot of the first page had the PDF, before any screencast: \
                 last (yellow, dark)={colors:?}, open={}, browser={product:?}",
                other_page.connection.is_open()
            );
            thread::sleep(Duration::from_millis(250));
        }
        let (sender, frames) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let mut page = browser
            .open_page(
                DEFAULT_SIZE,
                Arc::new(move |event| {
                    if let PageEvent::Frame {
                        jpeg,
                        width,
                        height,
                    } = event
                    {
                        let size = jpeg_size(&jpeg);
                        let _ = lock(&sender).send((jpeg, size, width, height));
                    }
                }),
            )
            .unwrap();
        page.navigate(&format!("{base}/start"), Duration::from_secs(10))
            .unwrap();
        let dpr = page.evaluate("devicePixelRatio").unwrap().as_f64().unwrap();
        if cfg!(target_os = "macos") {
            assert!((dpr - 1.0).abs() < 0.001, "dpr={dpr}");
        } else {
            assert_eq!(dpr, 1.0);
        }
        page.start_screencast().unwrap();
        let (start_jpeg, initial_size, initial_w, initial_h) =
            frames.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_eq!(
            (initial_size, initial_w, initial_h),
            (Some(DEFAULT_SIZE), DEFAULT_SIZE.0, DEFAULT_SIZE.1)
        );
        assert!(!pdf_colors(&start_jpeg).is_some_and(shows_pdf_fixture));

        assert!(!page.screenshot().unwrap().is_empty());
        while frames.try_recv().is_ok() {}
        page.navigate(&pdf_url, Duration::from_secs(10)).unwrap();
        // A screenshot would wake a stalled screencast, so none is taken until the wait is over.
        let pdf_deadline = Instant::now() + Duration::from_secs(15);
        let mut received = 0;
        let mut inspected = 0;
        let mut undecodable = 0;
        let mut last_colors = None;
        loop {
            let expired = Instant::now() >= pdf_deadline;
            let first =
                match frames.recv_timeout(pdf_deadline.saturating_duration_since(Instant::now())) {
                    Ok(frame) => Some(frame),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(error) => panic!("{error} after {received} frames, browser={product:?}"),
                };
            let mut newest = None;
            // Only the newest is inspected: a slow runner falls behind reading every pixel of each.
            for (jpeg, size, width, height) in first.into_iter().chain(frames.try_iter()) {
                received += 1;
                assert_eq!(
                    (size, width, height),
                    (Some(DEFAULT_SIZE), DEFAULT_SIZE.0, DEFAULT_SIZE.1)
                );
                newest = Some(jpeg);
            }
            if let Some(jpeg) = newest {
                inspected += 1;
                match pdf_colors(&jpeg) {
                    Some(colors) if shows_pdf_fixture(colors) => break,
                    Some(colors) => last_colors = Some(colors),
                    None => undecodable += 1,
                }
            }
            if expired {
                let screenshot = page
                    .call("Page.captureScreenshot", json!({ "format": "jpeg" }))
                    .map(|shot| {
                        let jpeg = STANDARD.decode(shot["data"].as_str().unwrap_or_default());
                        jpeg.ok()
                            .and_then(|jpeg| Some((pdf_colors(&jpeg)?, center_pixel(&jpeg)?)))
                    });
                let missing = match screenshot {
                    Ok(Some((colors, _))) if shows_pdf_fixture(colors) => {
                        "the screencast didn't show the PDF, but a screenshot after the wait does"
                    }
                    Ok(Some(_)) => "neither the screencast nor a screenshot after it shows the PDF",
                    _ => "the screencast didn't show the PDF, and the screenshot after it failed",
                };
                let location = page.location();
                panic!(
                    "{missing}: {received} frames, {inspected} inspected, \
                     {undecodable} undecodable, last (yellow, dark)={last_colors:?}, \
                     screenshot and its center={screenshot:?}, page={location:?}, dpr={dpr}, \
                     browser={product:?}"
                );
            }
        }
        other_page.close();
        assert!(!page.screenshot().unwrap().is_empty());
        page.go(-1, Duration::from_secs(10)).unwrap();
        assert!(page.location().unwrap().0.ends_with("/start"));
        while frames.try_recv().is_ok() {}
        let expect_repaint = |page: &Page, expected, colors: [[u8; 3]; 2]| {
            let deadline = Instant::now() + Duration::from_secs(15);
            for [r, g, b] in colors.into_iter().cycle() {
                assert!(Instant::now() < deadline, "no repaint for {colors:?}");
                page.evaluate(&format!(
                    "document.body.style.background = 'rgb({r},{g},{b})'"
                ))
                .unwrap();
                let (jpeg, size, width, height) =
                    match frames.recv_timeout(Duration::from_millis(500)) {
                        Ok(frame) => frame,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(error) => panic!("{error}"),
                    };
                assert_eq!(size, Some(expected));
                assert_eq!((width, height), DEFAULT_SIZE);
                let frame = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
                    .unwrap()
                    .to_rgb8();
                let pixel = frame.get_pixel(frame.width() / 2, frame.height() / 2);
                if colors
                    .iter()
                    .any(|color| pixel.0.iter().zip(color).all(|(a, b)| a.abs_diff(*b) < 12))
                {
                    break;
                }
            }
            for (_, size, width, height) in frames.try_iter() {
                assert_eq!(size, Some(expected));
                assert_eq!((width, height), DEFAULT_SIZE);
            }
        };
        expect_repaint(&page, DEFAULT_SIZE, [[34, 170, 85], [34, 221, 85]]);

        page.set_scale(1.25).unwrap();
        page.stop_screencast();
        while frames.try_recv().is_ok() {}
        page.start_screencast().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut scaled = None;
        while Instant::now() < deadline {
            let (_, size, width, height) = frames
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            assert_eq!((width, height), DEFAULT_SIZE);
            if size == Some((1600, 1000)) {
                scaled = Some((size, width, height));
                break;
            }
        }
        assert_eq!(
            scaled,
            Some((Some((1600, 1000)), DEFAULT_SIZE.0, DEFAULT_SIZE.1))
        );
        while frames.try_recv().is_ok() {}
        assert!(!page.screenshot().unwrap().is_empty());
        expect_repaint(&page, (1600, 1000), [[204, 68, 68], [255, 68, 68]]);

        page.close();
    }
}
