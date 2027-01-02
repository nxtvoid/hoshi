//! Shells in pseudo-terminals, one per terminal id. They outlive the view that shows
//! them: a remounted view reattaches and redraws from the bounded history.

use hoshi_core::{CommandError, TerminalAttach, TerminalEvent, TerminalExit};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Enough to redraw a screen and some scrollback, small enough to send at once.
const HISTORY_BYTES: usize = 256 * 1024;
const READ_BUFFER: usize = 16 * 1024;
/// How long an exited shell's output stays quiet before it counts as drained without its end.
const DRAINED_AFTER: Duration = Duration::from_millis(500);
const DRAIN_POLL: Duration = Duration::from_millis(20);

pub type TerminalSink = Box<dyn Fn(TerminalEvent) + Send + Sync>;

/// Where a new shell starts and what it learns about the thread.
pub struct Launch<'a> {
    pub thread_id: &'a str,
    pub cwd: &'a str,
    pub project_root: &'a str,
    pub worktree_path: Option<&'a str>,
    /// Run by the shell, which exits with it, instead of an interactive session.
    pub command: Option<&'a str>,
    /// For a thread a draft will create: kept while the thread doesn't exist yet.
    pub draft: bool,
}

#[derive(Default)]
pub struct Terminals {
    sessions: Mutex<HashMap<String, Session>>,
    running: Arc<Mutex<HashMap<String, usize>>>,
    transferring: Mutex<std::collections::HashSet<String>>,
}

struct RunningShell {
    counts: Arc<Mutex<HashMap<String, usize>>>,
    thread_id: String,
}

impl RunningShell {
    fn new(terminals: &Terminals, thread_id: &str) -> Self {
        *guard(&terminals.running)
            .entry(thread_id.into())
            .or_default() += 1;
        Self {
            counts: terminals.running.clone(),
            thread_id: thread_id.into(),
        }
    }
}

impl Drop for RunningShell {
    fn drop(&mut self) {
        let mut counts = guard(&self.counts);
        if let Some(count) = counts.get_mut(&self.thread_id) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.thread_id);
            }
        }
    }
}

struct Session {
    thread_id: String,
    draft: bool,
    cwd: String,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    shared: Arc<Mutex<Shared>>,
}

/// What the reader and waiter threads share with the commands.
struct Shared {
    history: String,
    sink: Option<TerminalSink>,
    /// Hears everything too, whether a view is attached or not.
    observer: Option<TerminalSink>,
    /// Dropped once the shell exits, which ends the reader on every platform.
    master: Option<Box<dyn MasterPty + Send>>,
    exit: Option<TerminalExit>,
    last_output: Instant,
    reader_done: bool,
    exit_sent: bool,
}

impl Shared {
    fn send(&self, event: TerminalEvent) {
        if let Some(observer) = &self.observer {
            observer(event.clone());
        }
        if let Some(sink) = &self.sink {
            sink(event);
        }
    }

    /// The shell's exit is reported once both its output is drained and its status is known.
    fn report_exit(&mut self) {
        if self.exit_sent || !self.reader_done {
            return;
        }
        if let Some(exit) = self.exit {
            self.exit_sent = true;
            self.send(TerminalEvent::Exited { exit });
        }
    }
}

pub(crate) struct TransferGuard<'a> {
    terminals: &'a Terminals,
    threads: [&'a str; 2],
}

impl Drop for TransferGuard<'_> {
    fn drop(&mut self) {
        let mut busy = guard(&self.terminals.transferring);
        for id in self.threads {
            busy.remove(id);
        }
    }
}

impl Terminals {
    pub(crate) fn reserve_transfer<'a>(
        &'a self,
        threads: [&'a str; 2],
    ) -> Result<TransferGuard<'a>, String> {
        let mut busy = guard(&self.transferring);
        for id in threads {
            if busy.contains(id) || self.any_open_for(id) {
                return Err("Close active terminals in both threads and wait for any branch transfer to finish.".into());
            }
        }
        busy.extend(threads.map(str::to_owned));
        Ok(TransferGuard {
            terminals: self,
            threads,
        })
    }

    fn allow_launch(
        &self,
        thread_id: &str,
    ) -> Result<MutexGuard<'_, std::collections::HashSet<String>>, CommandError> {
        let busy = guard(&self.transferring);
        if busy.contains(thread_id) {
            return Err(CommandError::ThreadBusy {
                thread_id: thread_id.into(),
            });
        }
        Ok(busy)
    }

    /// Attaches `sink` to the terminal, starting its shell first if it is not running.
    pub fn open(
        &self,
        terminal_id: &str,
        launch: Launch<'_>,
        size: (u16, u16),
        sink: TerminalSink,
    ) -> Result<TerminalAttach, CommandError> {
        let _launch = self.allow_launch(launch.thread_id)?;
        let mut sessions = guard(&self.sessions);
        if !sessions.contains_key(terminal_id) {
            let session = spawn(self, terminal_id, &launch, size, None)?;
            sessions.insert(terminal_id.to_owned(), session);
        }
        let session = &sessions[terminal_id];
        let mut shared = guard(&session.shared);
        if let Some(master) = &shared.master {
            let _ = master.resize(pty_size(size));
        }
        shared.sink = Some(sink);
        Ok(TerminalAttach {
            cwd: session.cwd.clone(),
            history: shared.history.clone(),
            exit: shared.exit,
        })
    }

    /// Starts `launch` afresh, replacing a terminal of the same id, with `observer` hearing
    /// its output and exit until it ends.
    pub fn run(
        &self,
        terminal_id: &str,
        launch: Launch<'_>,
        observer: TerminalSink,
    ) -> Result<(), CommandError> {
        let permit = self.allow_launch(launch.thread_id)?;
        let session = spawn(self, terminal_id, &launch, (120, 30), Some(observer))?;
        let replaced = guard(&self.sessions).insert(terminal_id.to_owned(), session);
        drop(permit);
        if let Some(replaced) = replaced {
            stop(replaced);
        }
        Ok(())
    }

    pub fn write(&self, terminal_id: &str, data: &str) -> Result<(), CommandError> {
        let writer = self.with_session(terminal_id, |session| session.writer.clone())?;
        let mut writer = guard(&writer);
        writer
            .write_all(data.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| CommandError::TerminalFailed {
                detail: error.to_string(),
            })
    }

    pub fn resize(&self, terminal_id: &str, size: (u16, u16)) -> Result<(), CommandError> {
        self.with_session(terminal_id, |session| {
            if let Some(master) = &guard(&session.shared).master {
                let _ = master.resize(pty_size(size));
            }
        })
    }

    /// Stops streaming to the view; the shell keeps running.
    pub fn detach(&self, terminal_id: &str) {
        if let Some(session) = guard(&self.sessions).get(terminal_id) {
            guard(&session.shared).sink = None;
        }
    }

    pub fn close(&self, terminal_id: &str) {
        let session = guard(&self.sessions).remove(terminal_id);
        if let Some(session) = session {
            stop(session);
        }
    }

    /// Whether a shell still runs for the thread; one that exited keeps only its output.
    pub fn any_open_for(&self, thread_id: &str) -> bool {
        guard(&self.running).contains_key(thread_id)
    }

    /// Closes the terminals of every thread `keep` rejects.
    pub fn retain_threads(&self, keep: impl Fn(&str) -> bool) {
        let closed: Vec<_> = {
            let mut sessions = guard(&self.sessions);
            let mut ids = Vec::new();
            for (id, session) in sessions.iter_mut() {
                if keep(&session.thread_id) {
                    session.draft = false;
                } else if !session.draft {
                    ids.push(id.clone());
                }
            }
            ids.iter().filter_map(|id| sessions.remove(id)).collect()
        };
        closed.into_iter().for_each(stop);
    }

    fn with_session<T>(
        &self,
        terminal_id: &str,
        read: impl FnOnce(&Session) -> T,
    ) -> Result<T, CommandError> {
        guard(&self.sessions)
            .get(terminal_id)
            .map(read)
            .ok_or_else(|| CommandError::TerminalNotFound {
                terminal_id: terminal_id.to_owned(),
            })
    }
}

impl Drop for Terminals {
    fn drop(&mut self) {
        let sessions = std::mem::take(&mut *guard(&self.sessions));
        sessions.into_values().for_each(stop);
    }
}

fn stop(mut session: Session) {
    let _ = session.killer.kill();
    let master = {
        let mut shared = guard(&session.shared);
        shared.sink = None;
        shared.observer = None;
        shared.master.take()
    };
    drop(master);
}

fn spawn(
    terminals: &Terminals,
    terminal_id: &str,
    launch: &Launch<'_>,
    size: (u16, u16),
    observer: Option<TerminalSink>,
) -> Result<Session, CommandError> {
    let running = RunningShell::new(terminals, launch.thread_id);
    let failed = |error: &dyn std::fmt::Display| CommandError::TerminalFailed {
        detail: error.to_string(),
    };
    let pair = native_pty_system()
        .openpty(pty_size(size))
        .map_err(|error| failed(&error))?;
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| failed(&error))?;
    let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(
        pair.master.take_writer().map_err(|error| failed(&error))?,
    ));
    let mut child = pair
        .slave
        .spawn_command(shell_command(terminal_id, launch))
        .map_err(|error| failed(&error))?;
    drop(pair.slave);
    let killer = child.clone_killer();
    let shared = Arc::new(Mutex::new(Shared {
        history: String::new(),
        sink: None,
        observer,
        master: Some(pair.master),
        exit: None,
        last_output: Instant::now(),
        reader_done: false,
        exit_sent: false,
    }));

    follow(&shared, reader, writer.clone(), DRAINED_AFTER, move || {
        let code = child.wait().ok().map(|status| status.exit_code());
        drop(running);
        code
    });

    Ok(Session {
        thread_id: launch.thread_id.to_owned(),
        draft: launch.draft,
        cwd: launch.cwd.to_owned(),
        writer,
        killer,
        shared,
    })
}

/// Reads the shell's output and reports its exit, once `wait` gives its code.
fn follow(
    shared: &Arc<Mutex<Shared>>,
    reader: Box<dyn Read + Send>,
    answers: Arc<Mutex<Box<dyn Write + Send>>>,
    drained_after: Duration,
    wait: impl FnOnce() -> Option<u32> + Send + 'static,
) {
    let output = shared.clone();
    thread::spawn(move || read_output(reader, &output, &answers));
    let waited = shared.clone();
    thread::spawn(move || {
        let code = wait();
        let master = {
            let mut shared = guard(&waited);
            shared.exit = Some(TerminalExit { code });
            shared.report_exit();
            shared.master.take()
        };
        // Closing a Windows pseudo console waits for its output to be read, so the
        // reader must be free to take the lock meanwhile.
        drop(master);
        settle_output(&waited, drained_after);
    });
}

/// Ends the wait for an exited shell's output once it stays quiet. Windows makes a new pseudo
/// console's output inheritable for a moment, so a process started just then keeps it open, and
/// its end may not come until that process exits.
fn settle_output(shared: &Mutex<Shared>, drained_after: Duration) {
    let closed = Instant::now();
    loop {
        {
            let mut shared = guard(shared);
            if shared.last_output.max(closed).elapsed() >= drained_after {
                shared.reader_done = true;
                shared.report_exit();
            }
            if shared.reader_done {
                return;
            }
        }
        thread::sleep(DRAIN_POLL);
    }
}

/// Asked by Windows' pseudo console before a shell starts; a view answers it, and with
/// none attached the shell would wait forever.
const CURSOR_POSITION_QUERY: &str = "\u{1b}[6n";

fn read_output(
    mut reader: Box<dyn Read + Send>,
    shared: &Mutex<Shared>,
    writer: &Mutex<Box<dyn Write + Send>>,
) {
    let mut buffer = vec![0; READ_BUFFER];
    let mut decoder = Utf8Decoder::default();
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let data = decoder.decode(&buffer[..read]);
        if data.is_empty() {
            continue;
        }
        let mut shared = guard(shared);
        if shared.sink.is_none() && data.contains(CURSOR_POSITION_QUERY) {
            let mut writer = guard(writer);
            let _ = writer.write_all(b"\x1b[1;1R").and_then(|()| writer.flush());
        }
        push_history(&mut shared.history, &data);
        shared.send(TerminalEvent::Output { data });
        shared.last_output = Instant::now();
    }
    let mut shared = guard(shared);
    shared.reader_done = true;
    shared.report_exit();
}

fn push_history(history: &mut String, data: &str) {
    history.push_str(data);
    if history.len() <= HISTORY_BYTES {
        return;
    }
    let mut cut = history.len() - HISTORY_BYTES;
    while !history.is_char_boundary(cut) {
        cut += 1;
    }
    let cut = history[cut..]
        .find('\n')
        .map_or(cut, |newline| cut + newline + 1);
    history.drain(..cut);
}

fn shell_command(terminal_id: &str, launch: &Launch<'_>) -> CommandBuilder {
    let mut command = default_shell();
    if let Some(script) = launch.command {
        command.args(script_args(script));
    }
    command.cwd(launch.cwd);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    if let Some(path) = hoshi_providers::shell_path() {
        command.env("PATH", path);
    }
    command.env("HOSHI_PROJECT_ROOT", launch.project_root);
    if let Some(worktree) = launch.worktree_path {
        command.env("HOSHI_WORKTREE_PATH", worktree);
    }
    for (name, value) in crate::servers::terminal_environment(launch.thread_id, terminal_id) {
        command.env(name, value);
    }
    command
}

#[cfg(windows)]
fn default_shell() -> CommandBuilder {
    let program = if on_path("pwsh.exe") {
        "pwsh.exe"
    } else {
        "powershell.exe"
    };
    let mut command = CommandBuilder::new(program);
    command.arg("-NoLogo");
    command
}

#[cfg(not(windows))]
fn default_shell() -> CommandBuilder {
    let program = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut command = CommandBuilder::new(program);
    if cfg!(target_os = "macos") {
        command.arg("-l");
    }
    command
}

#[cfg(windows)]
fn script_args(script: &str) -> [&str; 2] {
    ["-Command", script]
}

#[cfg(not(windows))]
fn script_args(script: &str) -> [&str; 2] {
    ["-c", script]
}

#[cfg(windows)]
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

fn pty_size((cols, rows): (u16, u16)) -> PtySize {
    PtySize {
        cols: cols.max(1),
        rows: rows.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn guard<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Decodes a byte stream whose reads may split a character, keeping the split part
/// for the next read.
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn decode(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest = self.pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match error.error_len() {
                        Some(invalid) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[invalid..];
                        }
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};

    #[test]
    fn transfer_waits_for_removed_shells_until_the_last_waiter_finishes() {
        let terminals = Terminals::default();
        let closing = RunningShell::new(&terminals, "child");
        assert!(terminals.any_open_for("child"));
        let replacement = RunningShell::new(&terminals, "child");
        drop(replacement);
        assert!(terminals.reserve_transfer(["parent", "child"]).is_err());
        drop(closing);
        assert!(!terminals.any_open_for("child"));
        assert!(terminals.reserve_transfer(["parent", "child"]).is_ok());
    }

    #[test]
    fn transfer_excludes_launches_only_for_the_participants() {
        let terminals = Terminals::default();
        let transfer = terminals.reserve_transfer(["parent", "child"]).unwrap();
        assert!(terminals.allow_launch("parent").is_err());
        assert!(terminals.allow_launch("child").is_err());
        assert!(terminals.allow_launch("other").is_ok());
        drop(transfer);
        assert!(terminals.allow_launch("parent").is_ok());
    }

    #[test]
    fn a_character_split_across_reads_is_kept_for_the_next_one() {
        let mut decoder = Utf8Decoder::default();
        let bytes = "añ".as_bytes();

        assert_eq!(decoder.decode(&bytes[..2]), "a");
        assert_eq!(decoder.decode(&bytes[2..]), "ñ");
    }

    #[test]
    fn invalid_bytes_become_replacement_characters() {
        let mut decoder = Utf8Decoder::default();

        assert_eq!(decoder.decode(b"a\xffb"), "a\u{fffd}b");
    }

    #[test]
    fn history_keeps_the_latest_whole_lines() {
        let mut history = String::new();
        push_history(&mut history, &"x".repeat(HISTORY_BYTES));
        push_history(&mut history, "\nlast line\n");

        assert!(history.len() <= HISTORY_BYTES);
        assert_eq!(history, "last line\n");
    }

    /// A shell's output that ends only once its sender is dropped.
    struct Output(Receiver<&'static str>);

    impl Read for Output {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Ok(data) = self.0.recv() else {
                return Ok(0);
            };
            buffer[..data.len()].copy_from_slice(data.as_bytes());
            Ok(data.len())
        }
    }

    /// Follows a shell that runs until the sender of `exited` is dropped.
    fn follow_shell(
        output: Receiver<&'static str>,
        exited: Receiver<()>,
        quiet: Duration,
        deliver: impl Fn(&TerminalEvent) + Send + Sync + 'static,
    ) -> Receiver<TerminalEvent> {
        let (sender, events) = channel();
        let shared = Arc::new(Mutex::new(Shared {
            history: String::new(),
            sink: Some(Box::new(move |event| {
                deliver(&event);
                let _ = sender.send(event);
            })),
            observer: None,
            master: None,
            exit: None,
            last_output: Instant::now(),
            reader_done: false,
            exit_sent: false,
        }));
        let answers: Box<dyn Write + Send> = Box::new(std::io::sink());
        follow(
            &shared,
            Box::new(Output(output)),
            Arc::new(Mutex::new(answers)),
            quiet,
            move || {
                let _ = exited.recv();
                Some(0)
            },
        );
        events
    }

    #[test]
    fn an_exit_is_reported_once_while_another_process_holds_the_output_open() {
        let (output, held) = channel();
        let (running, exited) = channel();
        output.send("done").unwrap();
        let events = follow_shell(held, exited, Duration::from_millis(100), |_| {});
        let next = || events.recv_timeout(Duration::from_secs(10));

        assert!(matches!(next(), Ok(TerminalEvent::Output { data }) if data == "done"));
        drop(running);
        assert!(matches!(next(), Ok(TerminalEvent::Exited { exit }) if exit.code == Some(0)));
        drop(output);
        assert!(next().is_err(), "the exit was reported twice");
    }

    #[test]
    fn an_exit_waits_for_output_that_keeps_coming() {
        let (output, slow) = channel();
        let (running, exited) = channel();
        let events = follow_shell(slow, exited, Duration::from_secs(2), |_| {});
        drop(running);
        for _ in 0..25 {
            thread::sleep(Duration::from_millis(100));
            output.send("line\n").unwrap();
        }
        drop(output);

        let all: Vec<_> = events.iter().collect();
        assert_eq!(all.len(), 26);
        assert!(matches!(all.last(), Some(TerminalEvent::Exited { .. })));
    }

    #[test]
    fn an_exit_waits_for_the_output_behind_a_slow_delivery() {
        let (output, held) = channel();
        let (running, exited) = channel();
        let quiet = Duration::from_secs(2);
        let events = follow_shell(held, exited, quiet, move |event| {
            if matches!(event, TerminalEvent::Output { data } if data == "slow") {
                thread::sleep(quiet + Duration::from_millis(500));
            }
        });
        let next = || events.recv_timeout(Duration::from_secs(10));
        drop(running);
        thread::sleep(Duration::from_millis(200));
        output.send("slow").unwrap();
        assert!(matches!(next(), Ok(TerminalEvent::Output { data }) if data == "slow"));
        thread::sleep(Duration::from_millis(200));
        output.send("last").unwrap();

        assert!(matches!(next(), Ok(TerminalEvent::Output { data }) if data == "last"));
        assert!(matches!(next(), Ok(TerminalEvent::Exited { .. })));
    }

    #[test]
    fn a_shell_starts_in_the_given_folder_and_reports_its_exit() {
        let dir = std::env::temp_dir();
        let cwd = dir.to_string_lossy().into_owned();
        let terminals = Terminals::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let launch = Launch {
            thread_id: "t",
            cwd: &cwd,
            project_root: &cwd,
            worktree_path: None,
            command: None,
            draft: false,
        };

        let attach = terminals
            .open(
                "term",
                launch,
                (80, 24),
                Box::new(move |event| {
                    let _ = sender.send(event);
                }),
            )
            .unwrap();
        terminals.write("term", "exit\r").unwrap();

        assert_eq!(attach.cwd, cwd);
        let deadline = Instant::now() + Duration::from_secs(20);
        let exited = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receiver.recv_timeout(left).expect("the shell did not exit") {
                TerminalEvent::Exited { exit } => break exit,
                // A Windows pseudo console asks where the cursor is and waits for the answer.
                TerminalEvent::Output { data } if data.contains("\x1b[6n") => {
                    terminals.write("term", "\x1b[1;1R").unwrap();
                }
                TerminalEvent::Output { .. } => {}
            }
        };
        assert_eq!(exited.code, Some(0));
    }
}
