//! Keeps the computer from sleeping while agents work: held from the first moment one works
//! until [`RELEASE_GRACE`] after the last one stops. The display may still turn off.

use std::io::{self, ErrorKind};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bridges the gap between back-to-back turns, so a queue doesn't let the computer sleep.
const RELEASE_GRACE: Duration = Duration::from_secs(60);
/// How long the first retry of an inhibitor that stopped waits; each one doubles it.
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_CAP: Duration = Duration::from_secs(10 * 60);
/// How long an inhibitor must stay up for its earlier failures to be forgotten.
const STEADY: Duration = Duration::from_secs(60);
/// How often a held inhibitor is checked for having stopped on its own.
const POLL: Duration = Duration::from_secs(5);
/// Whether this platform has an inhibitor to hold.
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

/// What stops the operating system from sleeping while it is held.
trait Inhibitor: Send + 'static {
    /// Starts holding. [`ErrorKind::NotFound`] means this system has none to run.
    fn acquire(&mut self) -> io::Result<()>;
    fn release(&mut self);
    /// What was acquired stopped on its own.
    fn exited(&mut self) -> bool;
}

struct Hold<I: Inhibitor> {
    inhibitor: I,
    grace: Duration,
    enabled: bool,
    busy: bool,
    /// The inhibitor turned out not to exist here, so it is not tried again.
    unavailable: bool,
    held_since: Option<Instant>,
    release_at: Option<Instant>,
    failures: u32,
    retry_at: Option<Instant>,
}

impl<I: Inhibitor> Hold<I> {
    fn new(inhibitor: I, grace: Duration) -> Self {
        Self {
            inhibitor,
            grace,
            enabled: true,
            busy: false,
            unavailable: false,
            held_since: None,
            release_at: None,
            failures: 0,
            retry_at: None,
        }
    }

    fn held(&self) -> bool {
        self.held_since.is_some()
    }

    fn set_busy(&mut self, busy: bool, now: Instant) {
        if busy {
            self.release_at = None;
        } else if self.busy {
            self.release_at = Some(now + self.grace);
        }
        self.busy = busy;
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Agents work, or stopped less than the grace ago while it was held.
    fn wanted(&self, now: Instant) -> bool {
        self.enabled
            && !self.unavailable
            && (self.busy || (self.held() && self.release_at.is_some_and(|at| now < at)))
    }

    fn start(&mut self, now: Instant) {
        match self.inhibitor.acquire() {
            Ok(()) => {
                self.held_since = Some(now);
                self.retry_at = None;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                self.unavailable = true;
                self.retry_at = None;
                eprintln!(
                    "hoshi: no sleep inhibitor to run ({error}); the computer may sleep while agents work"
                );
            }
            Err(error) => {
                if self.fail(now) {
                    eprintln!("hoshi: failed to start the sleep inhibitor: {error}; trying again");
                }
            }
        }
    }

    /// Schedules the next try; whether this is the first failure since it last held steadily.
    fn fail(&mut self, now: Instant) -> bool {
        self.failures = self.failures.saturating_add(1);
        let delay = RETRY_BASE
            .saturating_mul(2u32.saturating_pow(self.failures - 1))
            .min(RETRY_CAP);
        self.retry_at = Some(now + delay);
        self.failures == 1
    }

    fn release_now(&mut self) {
        if self.held_since.take().is_some() {
            self.inhibitor.release();
        }
        self.release_at = None;
        self.retry_at = None;
    }

    /// Acquires, releases and retries the inhibitor as the flags ask; when it next has to.
    fn tick(&mut self, now: Instant) -> Option<Instant> {
        if self.held() && self.inhibitor.exited() {
            self.held_since = None;
            self.inhibitor.release();
            if self.busy && self.enabled && self.fail(now) {
                eprintln!("hoshi: the sleep inhibitor stopped; trying again");
            }
        }
        if !self.wanted(now) {
            self.release_now();
            return None;
        }
        match self.held_since {
            Some(since) if now.saturating_duration_since(since) >= STEADY => self.failures = 0,
            Some(_) => {}
            None if self.retry_at.is_none_or(|at| at <= now) => self.start(now),
            None => {}
        }
        let polled = self.held().then(|| now + POLL);
        let released = self.release_at.filter(|_| !self.busy);
        [released, self.retry_at, polled]
            .into_iter()
            .flatten()
            .min()
    }
}

#[derive(Default)]
struct Flags {
    busy: bool,
    enabled: bool,
    closed: bool,
    /// Counts the changes, so the worker sees one made while it worked.
    changes: u64,
}

struct Shared {
    flags: Mutex<Flags>,
    changed: Condvar,
}

/// Holds the system awake as [`KeepAwake::set_busy`] and [`KeepAwake::set_enabled`] ask, from
/// a thread of its own: setting them never waits for the inhibitor.
pub(crate) struct KeepAwake {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl KeepAwake {
    /// The operating system's inhibitor, off until [`KeepAwake::set_enabled`] turns it on.
    pub fn system() -> Self {
        Self::new(SystemInhibitor::default(), RELEASE_GRACE)
    }

    fn new(inhibitor: impl Inhibitor, grace: Duration) -> Self {
        let shared = Arc::new(Shared {
            flags: Mutex::default(),
            changed: Condvar::new(),
        });
        let hold = Hold::new(inhibitor, grace);
        let worker = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || run(&worker, hold))
            .inspect_err(|error| eprintln!("hoshi: failed to start the keep-awake thread: {error}"))
            .ok();
        Self { shared, worker }
    }

    pub fn set_busy(&self, busy: bool) {
        self.change(|flags| &mut flags.busy, busy);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.change(|flags| &mut flags.enabled, enabled);
    }

    fn change(&self, flag: impl FnOnce(&mut Flags) -> &mut bool, value: bool) {
        let mut flags = lock(&self.shared.flags);
        let current = flag(&mut flags);
        if *current == value {
            return;
        }
        *current = value;
        flags.changes += 1;
        drop(flags);
        self.shared.changed.notify_all();
    }

    #[cfg(test)]
    pub fn busy(&self) -> bool {
        lock(&self.shared.flags).busy
    }

    #[cfg(test)]
    pub fn changes(&self) -> u64 {
        lock(&self.shared.flags).changes
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        lock(&self.shared.flags).closed = true;
        self.shared.changed.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn run<I: Inhibitor>(shared: &Shared, mut hold: Hold<I>) {
    let mut flags = lock(&shared.flags);
    while !flags.closed {
        let (busy, enabled, seen) = (flags.busy, flags.enabled, flags.changes);
        drop(flags);
        let now = Instant::now();
        hold.set_enabled(enabled);
        hold.set_busy(busy, now);
        let next = hold.tick(now);
        flags = lock(&shared.flags);
        if flags.changes != seen || flags.closed {
            continue;
        }
        flags = match next {
            Some(at) => {
                let wait = at.saturating_duration_since(Instant::now());
                shared
                    .changed
                    .wait_timeout(flags, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => shared
                .changed
                .wait(flags)
                .unwrap_or_else(PoisonError::into_inner),
        };
    }
    drop(flags);
    hold.release_now();
}

/// A helper process that holds the inhibitor while it runs and ends on its own if hoshi dies.
#[derive(Default)]
struct SystemInhibitor {
    child: Option<Child>,
}

impl Inhibitor for SystemInhibitor {
    fn acquire(&mut self) -> io::Result<()> {
        let Some(mut command) = helper_command() else {
            return Ok(());
        };
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        self.child = Some(child);
        Ok(())
    }

    fn release(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(None)))
    }
}

/// `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`, held by the script's thread
/// until the process ends. Any error ends the script, so a hold that failed shows as stopped.
#[cfg(windows)]
fn helper_command() -> Option<Command> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = "$ErrorActionPreference='Stop'; $t = Add-Type -Name Power -Namespace Hoshi -PassThru -MemberDefinition '[DllImport(\"kernel32.dll\")] public static extern uint SetThreadExecutionState(uint f);'; [void]$t::SetThreadExecutionState([uint32]2147483649); [Console]::Out.WriteLine()";
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{script}; Wait-Process -Id {}", std::process::id()))
        .creation_flags(CREATE_NO_WINDOW);
    Some(command)
}

#[cfg(target_os = "linux")]
fn helper_command() -> Option<Command> {
    let mut command = Command::new("systemd-inhibit");
    command
        .args([
            "--what=sleep",
            "--who=hoshi",
            "--why=Agents are working",
            "--mode=block",
            "sh",
            "-c",
            "exec tail --pid=\"$0\" -f /dev/null",
        ])
        .arg(std::process::id().to_string());
    Some(command)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn helper_command() -> Option<Command> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct State {
        calls: Vec<&'static str>,
        refuses: Option<ErrorKind>,
        exited: bool,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<State>>);

    impl Fake {
        fn refusing(kind: ErrorKind) -> Self {
            let fake = Self::default();
            fake.0.lock().unwrap().refuses = Some(kind);
            fake
        }

        fn exit(&self) {
            self.0.lock().unwrap().exited = true;
        }
    }

    impl Inhibitor for Fake {
        fn acquire(&mut self) -> io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.calls.push("acquire");
            state.exited = false;
            state.refuses.map_or(Ok(()), |kind| Err(kind.into()))
        }
        fn release(&mut self) {
            self.0.lock().unwrap().calls.push("release");
        }
        fn exited(&mut self) -> bool {
            self.0.lock().unwrap().exited
        }
    }

    const GRACE: Duration = Duration::from_secs(60);

    fn hold() -> (Hold<Fake>, Fake, Instant) {
        hold_with(Fake::default())
    }

    fn hold_with(fake: Fake) -> (Hold<Fake>, Fake, Instant) {
        (Hold::new(fake.clone(), GRACE), fake, Instant::now())
    }

    /// The engine sets the flag and the worker then ticks.
    fn busy(hold: &mut Hold<Fake>, busy: bool, now: Instant) {
        hold.set_busy(busy, now);
        hold.tick(now);
    }

    fn enabled(hold: &mut Hold<Fake>, enabled: bool, now: Instant) {
        hold.set_enabled(enabled);
        hold.tick(now);
    }

    fn calls(fake: &Fake) -> Vec<&'static str> {
        fake.0.lock().unwrap().calls.clone()
    }

    fn acquires(fake: &Fake) -> usize {
        calls(fake)
            .iter()
            .filter(|call| **call == "acquire")
            .count()
    }

    #[test]
    fn setting_the_flags_leaves_the_inhibitor_to_the_tick() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(true, start);
        hold.set_enabled(false);
        hold.set_enabled(true);
        assert!(calls(&fake).is_empty());

        hold.tick(start);
        assert_eq!(calls(&fake), ["acquire"]);
    }

    #[test]
    fn holds_while_a_turn_runs_and_releases_after_the_grace() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, true, start);
        assert_eq!(calls(&fake), ["acquire"]);

        let ended = start + Duration::from_secs(10);
        busy(&mut hold, false, ended);
        assert_eq!(hold.tick(ended + POLL), Some(ended + POLL * 2));
        hold.tick(ended + GRACE - Duration::from_secs(1));
        assert_eq!(calls(&fake), ["acquire"]);

        hold.tick(ended + GRACE);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }

    #[test]
    fn a_turn_inside_the_grace_keeps_the_same_hold() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, true, start);
        busy(&mut hold, false, start);
        busy(&mut hold, true, start + Duration::from_secs(30));

        hold.tick(start + GRACE * 2);
        assert_eq!(calls(&fake), ["acquire"]);

        busy(&mut hold, false, start + GRACE * 2);
        hold.tick(start + GRACE * 4);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }

    #[test]
    fn turning_it_off_releases_at_once_and_on_holds_again() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, true, start);
        enabled(&mut hold, false, start);
        assert_eq!(calls(&fake), ["acquire", "release"]);

        enabled(&mut hold, true, start);
        assert_eq!(calls(&fake), ["acquire", "release", "acquire"]);
    }

    #[test]
    fn idle_never_holds() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, false, start);
        enabled(&mut hold, false, start);
        enabled(&mut hold, true, start);
        assert_eq!(hold.tick(start + GRACE), None);
        assert!(calls(&fake).is_empty());
    }

    #[test]
    fn an_inhibitor_that_stops_while_wanted_is_retried_with_a_growing_delay() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, true, start);

        let mut now = start + Duration::from_secs(1);
        for delay in [5, 10, 20] {
            fake.exit();
            hold.tick(now);
            let before = acquires(&fake);

            hold.tick(now + Duration::from_secs(delay - 1));
            assert_eq!(acquires(&fake), before);
            now += Duration::from_secs(delay);
            hold.tick(now);
            assert_eq!(acquires(&fake), before + 1);
        }
    }

    #[test]
    fn an_inhibitor_that_stays_up_forgets_its_earlier_failures() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, true, start);
        let mut now = start;
        for delay in [5, 10, 20] {
            fake.exit();
            hold.tick(now);
            now += Duration::from_secs(delay);
            hold.tick(now);
        }
        assert_eq!(hold.failures, 3);

        hold.tick(now + STEADY - Duration::from_secs(1));
        assert_eq!(hold.failures, 3);
        now += STEADY;
        hold.tick(now);
        assert_eq!(hold.failures, 0);

        fake.exit();
        hold.tick(now);
        assert_eq!(hold.retry_at, Some(now + RETRY_BASE));
    }

    #[test]
    fn the_retry_delay_stops_growing_at_the_cap() {
        let (mut hold, _fake, start) = hold();
        hold.failures = 30;
        hold.fail(start);
        assert_eq!(hold.retry_at, Some(start + RETRY_CAP));
    }

    #[test]
    fn an_inhibitor_that_fails_to_start_is_retried() {
        let (mut hold, fake, start) = hold_with(Fake::refusing(ErrorKind::PermissionDenied));
        busy(&mut hold, true, start);
        assert_eq!(hold.retry_at, Some(start + RETRY_BASE));

        hold.tick(start + RETRY_BASE);
        assert_eq!(acquires(&fake), 2);
    }

    #[test]
    fn a_missing_inhibitor_is_not_tried_again() {
        let (mut hold, fake, start) = hold_with(Fake::refusing(ErrorKind::NotFound));
        busy(&mut hold, true, start);
        assert_eq!(hold.tick(start + RETRY_CAP), None);

        busy(&mut hold, false, start + RETRY_CAP);
        busy(&mut hold, true, start + RETRY_CAP * 2);
        enabled(&mut hold, false, start + RETRY_CAP * 2);
        enabled(&mut hold, true, start + RETRY_CAP * 2);
        assert_eq!(calls(&fake), ["acquire"]);
    }

    #[test]
    fn an_inhibitor_that_stops_after_the_turns_ended_is_not_retried() {
        let (mut hold, fake, start) = hold();
        busy(&mut hold, true, start);
        busy(&mut hold, false, start);
        fake.exit();
        hold.tick(start + Duration::from_secs(1));
        hold.tick(start + Duration::from_secs(10));
        hold.tick(start + GRACE * 4);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }

    fn wait_for(fake: &Fake, expected: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while calls(fake) != expected {
            assert!(Instant::now() < deadline, "got {:?}", calls(fake));
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn its_thread_holds_once_turned_on_and_releases_when_dropped() {
        let fake = Fake::default();
        let keep_awake = KeepAwake::new(fake.clone(), GRACE);
        keep_awake.set_busy(true);
        thread::sleep(Duration::from_millis(50));
        assert!(calls(&fake).is_empty());

        keep_awake.set_enabled(true);
        wait_for(&fake, &["acquire"]);
        keep_awake.set_busy(false);
        keep_awake.set_busy(true);
        drop(keep_awake);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }
}
