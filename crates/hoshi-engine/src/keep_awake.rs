//! Keeps the computer from sleeping while agents work: held from the first running turn until
//! [`RELEASE_GRACE`] after the last one ends. The display may still turn off.

use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Bridges the gap between back-to-back turns, so a queue doesn't let the computer sleep.
const RELEASE_GRACE: Duration = Duration::from_secs(60);
/// How long the first retry of an inhibitor that stopped waits; each one doubles it.
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_CAP: Duration = Duration::from_secs(10 * 60);
/// How often a held inhibitor is checked for having stopped on its own.
const POLL: Duration = Duration::from_secs(5);
/// Whether this platform has an inhibitor to hold.
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

/// What stops the operating system from sleeping while it is held.
trait Inhibitor: Send {
    /// Starts holding; whether it did.
    fn acquire(&mut self) -> bool;
    fn release(&mut self);
    /// What was acquired stopped on its own.
    fn exited(&mut self) -> bool;
}

struct Hold<I: Inhibitor> {
    inhibitor: I,
    grace: Duration,
    enabled: bool,
    busy: bool,
    held: bool,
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
            held: false,
            release_at: None,
            failures: 0,
            retry_at: None,
        }
    }

    fn wanted(&self) -> bool {
        self.enabled && self.busy
    }

    fn set_busy(&mut self, busy: bool, now: Instant) {
        self.busy = busy;
        self.update(now);
    }

    fn set_enabled(&mut self, enabled: bool, now: Instant) {
        self.enabled = enabled;
        self.update(now);
    }

    fn update(&mut self, now: Instant) {
        if self.wanted() {
            self.release_at = None;
            if !self.held && self.retry_at.is_none() {
                self.start(now);
            }
        } else if !self.enabled {
            self.release_now();
        } else if self.held {
            self.release_at.get_or_insert(now + self.grace);
        } else {
            self.release_now();
        }
    }

    fn start(&mut self, now: Instant) {
        if self.inhibitor.acquire() {
            self.held = true;
            self.retry_at = None;
        } else {
            self.fail(now);
        }
    }

    fn fail(&mut self, now: Instant) {
        self.failures += 1;
        if self.failures == 1 {
            eprintln!("hoshi: the sleep inhibitor stopped; trying again");
        }
        let delay = RETRY_BASE
            .saturating_mul(2u32.saturating_pow(self.failures - 1))
            .min(RETRY_CAP);
        self.retry_at = Some(now + delay);
    }

    fn release_now(&mut self) {
        if self.held {
            self.held = false;
            self.inhibitor.release();
        }
        self.release_at = None;
        self.retry_at = None;
        self.failures = 0;
    }

    /// Releases the hold once its grace ran out and retries one that stopped; when it will
    /// next have to do either.
    fn tick(&mut self, now: Instant) -> Option<Instant> {
        if self.held && self.inhibitor.exited() {
            self.held = false;
            self.inhibitor.release();
            if self.wanted() {
                self.fail(now);
            }
        }
        if self.release_at.is_some_and(|at| at <= now) {
            self.release_now();
        }
        if self.wanted() && !self.held && self.retry_at.is_some_and(|at| at <= now) {
            self.start(now);
        }
        let polled = self.held.then(|| now + POLL);
        [self.release_at, self.retry_at, polled]
            .into_iter()
            .flatten()
            .min()
    }
}

struct Shared {
    hold: Mutex<Option<Hold<SystemInhibitor>>>,
    changed: Condvar,
}

/// Holds the system awake as [`KeepAwake::set_busy`] and [`KeepAwake::set_enabled`] ask for.
pub(crate) struct KeepAwake {
    shared: Arc<Shared>,
}

impl KeepAwake {
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            hold: Mutex::new(Some(Hold::new(SystemInhibitor::default(), RELEASE_GRACE))),
            changed: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let started = thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || run(&worker));
        if let Err(error) = started {
            eprintln!("hoshi: failed to start the keep-awake thread: {error}");
        }
        Self { shared }
    }

    pub fn set_busy(&self, busy: bool) {
        self.with(|hold, now| hold.set_busy(busy, now));
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.with(|hold, now| hold.set_enabled(enabled, now));
    }

    fn with(&self, change: impl FnOnce(&mut Hold<SystemInhibitor>, Instant)) {
        let mut guard = self
            .shared
            .hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(hold) = guard.as_mut() {
            change(hold, Instant::now());
        }
        drop(guard);
        self.shared.changed.notify_all();
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        let mut guard = self
            .shared
            .hold
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mut hold) = guard.take() {
            hold.release_now();
        }
        drop(guard);
        self.shared.changed.notify_all();
    }
}

fn run(shared: &Shared) {
    let mut guard = shared
        .hold
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        let Some(hold) = guard.as_mut() else { return };
        let now = Instant::now();
        guard = match hold.tick(now) {
            Some(at) => {
                shared
                    .changed
                    .wait_timeout(guard, at.saturating_duration_since(now))
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0
            }
            None => shared
                .changed
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        };
    }
}

/// A helper process that holds the inhibitor while it runs and ends on its own if hoshi dies.
#[derive(Default)]
struct SystemInhibitor {
    child: Option<Child>,
}

impl Inhibitor for SystemInhibitor {
    fn acquire(&mut self) -> bool {
        let Some(mut command) = helper_command() else {
            return true;
        };
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.child = Some(child);
                true
            }
            Err(_) => false,
        }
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
/// until the process ends.
#[cfg(windows)]
fn helper_command() -> Option<Command> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = "$t = Add-Type -Name Power -Namespace Hoshi -PassThru -MemberDefinition '[DllImport(\"kernel32.dll\")] public static extern uint SetThreadExecutionState(uint f);'; [void]$t::SetThreadExecutionState([uint32]2147483649); [Console]::Out.WriteLine()";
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
        accepts: bool,
        exited: bool,
    }

    #[derive(Clone)]
    struct Fake(Arc<Mutex<State>>);

    impl Fake {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(State {
                accepts: true,
                ..State::default()
            })))
        }
    }

    impl Inhibitor for Fake {
        fn acquire(&mut self) -> bool {
            let mut state = self.0.lock().unwrap();
            state.calls.push("acquire");
            state.exited = false;
            state.accepts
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
        let fake = Fake::new();
        (Hold::new(fake.clone(), GRACE), fake, Instant::now())
    }

    fn calls(fake: &Fake) -> Vec<&'static str> {
        fake.0.lock().unwrap().calls.clone()
    }

    #[test]
    fn holds_while_a_turn_runs_and_releases_after_the_grace() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(true, start);
        assert_eq!(calls(&fake), ["acquire"]);

        let ended = start + Duration::from_secs(10);
        hold.set_busy(false, ended);
        hold.tick(ended + GRACE - Duration::from_secs(1));
        assert_eq!(calls(&fake), ["acquire"]);

        hold.tick(ended + GRACE);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }

    #[test]
    fn a_turn_inside_the_grace_keeps_the_same_hold() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(true, start);
        hold.set_busy(false, start);
        hold.set_busy(true, start + Duration::from_secs(30));

        hold.tick(start + GRACE * 2);
        assert_eq!(calls(&fake), ["acquire"]);

        hold.set_busy(false, start + GRACE * 2);
        hold.tick(start + GRACE * 4);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }

    #[test]
    fn turning_it_off_releases_at_once_and_on_holds_again() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(true, start);
        hold.set_enabled(false, start);
        assert_eq!(calls(&fake), ["acquire", "release"]);

        hold.set_enabled(true, start);
        assert_eq!(calls(&fake), ["acquire", "release", "acquire"]);
    }

    #[test]
    fn idle_never_holds() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(false, start);
        hold.set_enabled(false, start);
        hold.set_enabled(true, start);
        assert_eq!(hold.tick(start + GRACE), None);
        assert!(calls(&fake).is_empty());
    }

    #[test]
    fn an_inhibitor_that_stops_while_wanted_is_retried_with_a_growing_delay() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(true, start);

        let mut now = start + Duration::from_secs(1);
        for delay in [5, 10, 20] {
            fake.0.lock().unwrap().exited = true;
            hold.tick(now);
            let acquires = calls(&fake)
                .iter()
                .filter(|call| **call == "acquire")
                .count();

            hold.tick(now + Duration::from_secs(delay - 1));
            assert_eq!(
                calls(&fake)
                    .iter()
                    .filter(|call| **call == "acquire")
                    .count(),
                acquires
            );
            now += Duration::from_secs(delay);
            hold.tick(now);
            assert_eq!(
                calls(&fake)
                    .iter()
                    .filter(|call| **call == "acquire")
                    .count(),
                acquires + 1
            );
        }
    }

    #[test]
    fn the_retry_delay_stops_growing_at_the_cap() {
        let (mut hold, fake, start) = hold();
        fake.0.lock().unwrap().accepts = false;
        hold.set_busy(true, start);
        hold.failures = 30;
        hold.fail(start);
        assert_eq!(hold.retry_at, Some(start + RETRY_CAP));
    }

    #[test]
    fn an_inhibitor_that_stops_after_the_turns_ended_is_not_retried() {
        let (mut hold, fake, start) = hold();
        hold.set_busy(true, start);
        hold.set_busy(false, start);
        fake.0.lock().unwrap().exited = true;
        hold.tick(start + Duration::from_secs(1));
        hold.tick(start + GRACE * 4);
        assert_eq!(calls(&fake), ["acquire", "release"]);
    }
}
