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
use std::sync::atomic::{AtomicU64, Ordering};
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
const MAX_SCALE: f64 = 3.0;
const METRICS_RECOVERY_COOLDOWN: Duration = Duration::from_millis(250);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);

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

struct Viewport {
    size: (u32, u32),
    zoom: f64,
    scale: f64,
    suppress: usize,
    good_frame_seq: u64,
    recovered_at: Option<Instant>,
    retry_scheduled: bool,
    pending_recovery_seq: Option<u64>,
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
        let viewport = Arc::new(Mutex::new(Viewport::new(size)));
        let metrics_lock = Arc::new(TimedLock::new());
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        let held = Arc::default();
        listen(
            &self.connection,
            &session_id,
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&self.screen),
            Arc::downgrade(&metrics_lock),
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

#[allow(clippy::too_many_arguments)]
fn listen(
    connection: &Arc<Connection>,
    session: &str,
    console: Weak<Mutex<VecDeque<String>>>,
    viewport: Weak<Mutex<Viewport>>,
    screen: Weak<Screen>,
    metrics_lock: Weak<TimedLock>,
    dialog: Weak<Mutex<Option<Dialog>>>,
    last_location: Weak<Mutex<(String, String)>>,
    held: Arc<Mutex<act::HeldState>>,
    observer: Observer,
) {
    let target = session.to_owned();
    let events = connection.subscribe_with(move |event, seq| {
        if event.method == "Page.frameNavigated"
            && event.session_id.as_deref() == Some(&target)
            && event.params["frame"]["parentId"].is_null()
        {
            lock(&held).navigated(seq);
        }
    });
    let connection = Arc::downgrade(connection);
    let session = session.to_owned();
    thread::spawn(move || {
        for event in events {
            let Some(console) = console.upgrade() else {
                return;
            };
            if event.session_id.as_deref() != Some(session.as_str()) {
                continue;
            }
            let Some(connection) = connection.upgrade() else {
                return;
            };
            let changed = match event.method.as_str() {
                "Page.screencastFrame" => {
                    let _ = connection.call(
                        "Page.screencastFrameAck",
                        json!({ "sessionId": event.params["sessionId"] }),
                        Some(&session),
                    );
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
                        let action = {
                            let mut state = lock(viewport);
                            if state.matches(width, height) {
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
                            }
                        };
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
                        let deferred = {
                            let mut state = lock(viewport);
                            if state.matches(width, height)
                                && state.matches_pixels(pixels, screen_dpr)
                            {
                                state.good_frame_seq = state.good_frame_seq.wrapping_add(1);
                                None
                            } else {
                                let dialog_open =
                                    dialog.upgrade().is_some_and(|held| lock(&held).is_some());
                                Some(state.defer_recovery(dialog_open))
                            }
                        };
                        if let Some(retry) = deferred {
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
                    observer(PageEvent::Frame {
                        jpeg,
                        width,
                        height,
                    });
                    false
                }
                "Page.frameNavigated" => {
                    let top = event.params["frame"]["parentId"].is_null();
                    if top
                        && let Some(url) = event.params["frame"]["url"]
                            .as_str()
                            .filter(|url| !url.is_empty())
                        && let Some(location) = last_location.upgrade()
                    {
                        lock(&location).0 = url.to_owned();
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
            };
            if changed {
                let errors = lock(&console).iter().filter(|line| is_error(line)).count() as u32;
                let place = connection
                    .call(
                        "Runtime.evaluate",
                        json!({ "expression": "[location.href, document.title]", "returnByValue": true }),
                        Some(&session),
                    )
                    .ok();
                let value = place.as_ref().map(|place| &place["result"]["value"]);
                let text = |index: usize| {
                    value
                        .and_then(|value| value[index].as_str())
                        .unwrap_or_default()
                        .to_owned()
                };
                let url = text(0);
                let title = text(1);
                if !url.is_empty()
                    && let Some(location) = last_location.upgrade()
                {
                    *lock(&location) = (url.clone(), title.clone());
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
    let events = connection.subscribe_with(move |event, _| {
        if event.session_id.as_deref() != Some(target.as_str()) {
            return;
        }
        let Some(dialog) = live.upgrade() else {
            return;
        };
        match event.method.as_str() {
            "Page.javascriptDialogOpening" if event.params["type"] != "beforeunload" => {
                let next = serial.fetch_add(1, Ordering::Relaxed) + 1;
                *lock(&dialog) = Some(Dialog {
                    serial: next,
                    offered: text_of(&event.params["defaultPrompt"]),
                    kind: text_of(&event.params["type"]),
                    message: text_of(&event.params["message"]),
                });
            }
            "Page.javascriptDialogClosed" => *lock(&dialog) = None,
            _ => {}
        }
    });
    let connection = Arc::downgrade(connection);
    let session = session.to_owned();
    thread::spawn(move || {
        for event in events {
            if dialog.upgrade().is_none() {
                return;
            }
            if event.session_id.as_deref() != Some(session.as_str()) {
                continue;
            }
            if event.method == "Page.javascriptDialogOpening"
                && event.params["type"] == "beforeunload"
            {
                let Some(connection) = connection.upgrade() else {
                    return;
                };
                let _ = connection.call(
                    "Page.handleJavaScriptDialog",
                    json!({ "accept": true }),
                    Some(&session),
                );
            }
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

    /// Streams what the page paints to its observer, one device pixel per pixel.
    pub fn start_screencast(&self) -> Result<(), String> {
        self.screen
            .set_streaming(&self.connection, &self.target_id, true);
        let (width, height) = self.device_size();
        if let Err(error) = self.call(
            "Page.startScreencast",
            json!({ "format": "jpeg", "quality": SCREENCAST_QUALITY, "maxWidth": width, "maxHeight": height, "everyNthFrame": 1 }),
        ) {
            self.screen
                .set_streaming(&self.connection, &self.target_id, false);
            return Err(error);
        }
        lock(&self.viewport).pending_recovery_seq = None;
        Ok(())
    }

    pub fn stop_screencast(&self) {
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
        let _ = self.connection.call_within(
            "Page.stopScreencast",
            json!({}),
            Some(&self.session_id),
            RECOVERY_TIMEOUT,
        );
        self.start_screencast()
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
        let dialog = Arc::new(Mutex::new(None));
        let last_location = Arc::new(Mutex::new((String::new(), String::new())));
        listen(
            &connection,
            "page",
            Arc::downgrade(&console),
            Arc::downgrade(&viewport),
            Arc::downgrade(&screen),
            Arc::downgrade(&metrics_lock),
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
        for (width, height) in [(426, 266), (482, 88), (1280, 800)] {
            connection.report(&cdp::CdpEvent {
                method: "Page.screencastFrame".into(),
                params: json!({
                    "sessionId": 1,
                    "data": data,
                    "metadata": { "deviceWidth": width, "deviceHeight": height }
                }),
                session_id: Some("page".into()),
            });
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
        for (jpeg_w, jpeg_h) in [(1278, 798), (1280, 674), (1078, 674), (1280, 800)] {
            connection.report(&cdp::CdpEvent {
                method: "Page.screencastFrame".into(),
                params: json!({
                    "sessionId": 1,
                    "data": fake_jpeg(jpeg_w, jpeg_h),
                    "metadata": { "deviceWidth": 1280, "deviceHeight": 800 }
                }),
                session_id: Some("page".into()),
            });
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
        let shows_pdf_fixture = |(yellow, dark)| yellow > 10_000 && dark > 5_000;
        let product = browser
            .connection
            .call("Browser.getVersion", json!({}), None)
            .map(|version| version["product"].clone());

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
        page.navigate(
            &format!("{base}/doc.pdf#view=Fit&toolbar=0"),
            Duration::from_secs(10),
        )
        .unwrap();
        let pdf_deadline = Instant::now() + Duration::from_secs(15);
        let mut received = 0;
        let mut undecodable = 0;
        let mut last_colors = None;
        loop {
            let (jpeg, size, width, height) = pdf_deadline
                .checked_duration_since(Instant::now())
                .ok_or(std::sync::mpsc::RecvTimeoutError::Timeout)
                .and_then(|remaining| frames.recv_timeout(remaining))
                .unwrap_or_else(|error| {
                    panic!(
                        "waiting for full-size PDF frame failed ({error:?}): {received} frames, {undecodable} undecodable, \
                         last (yellow, dark)={last_colors:?}, dpr={dpr}, browser={product:?}"
                    )
                });
            received += 1;
            assert_eq!(
                (size, width, height),
                (Some(DEFAULT_SIZE), DEFAULT_SIZE.0, DEFAULT_SIZE.1)
            );
            let Some(colors) = pdf_colors(&jpeg) else {
                undecodable += 1;
                continue;
            };
            if shows_pdf_fixture(colors) {
                break;
            }
            last_colors = Some(colors);
        }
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
