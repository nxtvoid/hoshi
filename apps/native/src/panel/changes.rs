use super::panel_message;
use crate::m;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Icon;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::*;
use hoshi_core::{
    CommandError, DiffFile, DiffFileStatus, DiffPlace, DiffScope, DiffSide, FileDiff,
};
use hoshi_engine::{Changes, Engine};
use hoshi_ui::assets::file_icon;
use hoshi_ui::prelude::*;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// How long a read takes before placeholders stand in for what it reads, so that a quick one
/// doesn't flash them.
const SLOW_READ: Duration = Duration::from_millis(150);

/// Where a list of changed files comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Thread(DiffScope),
    Turn(String),
    PullRequest,
}

impl Source {
    fn files(&self, engine: &Engine, thread_id: &str) -> Result<Changes, Option<CommandError>> {
        match self {
            Self::Thread(scope) => engine.thread_diff_files(thread_id, *scope).map_err(Some),
            Self::Turn(turn_id) => engine.turn_diff_files(thread_id, turn_id).map_err(Some),
            Self::PullRequest => engine
                .pull_request_files(thread_id)
                .map(|files| Changes {
                    base: String::new(),
                    tip: None,
                    files,
                })
                .ok_or(None),
        }
    }

    /// `Ok(None)` when the file has no diff to show, such as a binary.
    fn diff(
        &self,
        engine: &Engine,
        thread_id: &str,
        base: &str,
        tip: Option<&str>,
        file: &DiffFile,
    ) -> Result<Option<FileDiff>, ()> {
        match self {
            Self::Thread(_) => engine
                .thread_file_diff(thread_id, base, tip, file)
                .map(Some)
                .map_err(drop),
            Self::Turn(turn_id) => engine
                .turn_file_diff(thread_id, turn_id, base, file)
                .map(Some)
                .map_err(drop),
            Self::PullRequest => Ok(engine.pull_request_file_diff(thread_id, &file.path)),
        }
    }
}

pub enum Files {
    Loading,
    Ready(Vec<DiffFile>),
    Failed(Option<CommandError>),
}

pub enum FileDiffState {
    /// Read for the first time, and slow to come.
    Loading,
    Ready {
        lines: Rc<Vec<DiffLine>>,
        truncated: bool,
    },
    Unavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    Failed,
    Unavailable,
    Truncated,
}

/// What a pull request shows under a line of its diff, by its place in the detail's lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remark {
    Thread(usize),
    Pending(usize),
    /// The box a new comment is written in.
    Editor,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    File,
    Line(usize),
    Remark(DiffPlace, Remark),
    Loading,
    Note(Note),
}

/// A line of a diff with the ones around it, to tell it from others that read the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quoted {
    text: String,
    before: Option<String>,
    after: Option<String>,
}

/// Where a quoted line is in the diff now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    At(DiffPlace),
    Gone,
    /// The file's diff isn't loaded.
    Unread,
}

pub enum DiffEvent {
    /// Every diff is being read again, and shows as it was meanwhile.
    Rereading,
    /// The files are known again; the diffs of those that show come after.
    Listed,
    /// A file's diff was read, for the first time or again.
    Read { path: String },
}

impl EventEmitter<DiffEvent> for ChangedFiles {}

/// Each line of one side of a diff, by its number, with its neighbors.
fn quoted(lines: &[DiffLine], side: DiffSide) -> Vec<(u32, Quoted)> {
    let numbered: Vec<(u32, &str)> = lines
        .iter()
        .filter_map(|line| {
            let number = match side {
                DiffSide::New => line.new_line,
                DiffSide::Old => line.old_line,
            };
            Some((number?, line.text.as_str()))
        })
        .collect();
    let text = |index: Option<usize>| Some(numbered.get(index?)?.1.to_owned());
    numbered
        .iter()
        .enumerate()
        .map(|(index, (number, line))| {
            let quoted = Quoted {
                text: (*line).to_owned(),
                before: text(index.checked_sub(1)),
                after: text(Some(index + 1)),
            };
            (*number, quoted)
        })
        .collect()
}

/// The line that reads as `sought` nearest to `near`. One of several only counts with a
/// neighbor of its own, as a lone brace is everywhere.
fn find_line(lines: &[DiffLine], side: DiffSide, near: u32, sought: &Quoted) -> Option<u32> {
    let same: Vec<(u32, usize)> = quoted(lines, side)
        .into_iter()
        .filter(|(_, line)| line.text == sought.text)
        .map(|(number, line)| {
            let neighbors = [(&line.before, &sought.before), (&line.after, &sought.after)];
            let kept = neighbors
                .iter()
                .filter(|(now, then)| now.is_some() && now == then);
            (number, kept.count())
        })
        .collect();
    let alone = same.len() == 1 && !sought.text.trim().is_empty();
    same.into_iter()
        .filter(|(_, neighbors)| alone || *neighbors > 0)
        .min_by_key(|(number, neighbors)| (std::cmp::Reverse(*neighbors), number.abs_diff(near)))
        .map(|(number, _)| number)
}

type DrawRemark = Rc<dyn Fn(&DiffPlace, &Remark, &mut Window, &mut App) -> AnyElement>;
type StartComment = Rc<dyn Fn(DiffPlace, &mut Window, &mut App)>;

/// How a list shows what is said about its lines; whoever made the list draws it.
pub struct Remarks {
    placed: Vec<(DiffPlace, Remark)>,
    commenting: bool,
    draw: DrawRemark,
    start: StartComment,
}

impl Remarks {
    pub fn new(
        draw: impl Fn(&DiffPlace, &Remark, &mut Window, &mut App) -> AnyElement + 'static,
        start: impl Fn(DiffPlace, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            placed: Vec::new(),
            commenting: false,
            draw: Rc::new(draw),
            start: Rc::new(start),
        }
    }
}

/// Where a comment on `line` goes: the new file's line, or the old one's for a removed line.
fn place_of(path: &str, line: &DiffLine) -> Option<DiffPlace> {
    let (line, side) = match (line.new_line, line.old_line) {
        (Some(line), _) => (line, DiffSide::New),
        (None, Some(line)) => (line, DiffSide::Old),
        (None, None) => return None,
    };
    Some(DiffPlace {
        path: path.to_owned(),
        line,
        side,
    })
}

/// A file's lines, each followed by what is said about it; what is on a line the diff
/// doesn't show goes after them.
fn line_rows(path: &str, lines: &[DiffLine], placed: &[(DiffPlace, Remark)]) -> Vec<RowKind> {
    let mut left: Vec<&(DiffPlace, Remark)> = placed
        .iter()
        .filter(|(place, _)| place.path == path)
        .collect();
    let mut rows = Vec::with_capacity(lines.len() + left.len());
    for (index, line) in lines.iter().enumerate() {
        rows.push(RowKind::Line(index));
        if left.is_empty() {
            continue;
        }
        left.retain(|(place, remark)| {
            let shown = match place.side {
                DiffSide::New => line.new_line,
                DiffSide::Old => line.old_line,
            };
            let here = shown == Some(place.line);
            if here {
                rows.push(RowKind::Remark(place.clone(), remark.clone()));
            }
            !here
        });
    }
    rows.extend(
        left.into_iter()
            .map(|(place, remark)| RowKind::Remark(place.clone(), remark.clone())),
    );
    rows
}

/// One row of the list: a file's header, a line of its diff, or a note under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub path: Rc<str>,
    pub kind: RowKind,
}

/// The rows the files show, each open one followed by its diff once loaded.
pub fn build_rows(
    files: &[DiffFile],
    open: &HashSet<String>,
    diffs: &HashMap<String, FileDiffState>,
    placed: &[(DiffPlace, Remark)],
) -> Vec<Row> {
    let mut rows = Vec::new();
    for file in files {
        let path: Rc<str> = file.path.as_str().into();
        let row = |kind| Row {
            path: path.clone(),
            kind,
        };
        rows.push(row(RowKind::File));
        if !open.contains(&file.path) {
            continue;
        }
        match diffs.get(&file.path) {
            None => {}
            Some(FileDiffState::Loading) => rows.push(row(RowKind::Loading)),
            Some(FileDiffState::Failed) => rows.push(row(RowKind::Note(Note::Failed))),
            Some(FileDiffState::Unavailable) => {
                rows.push(row(RowKind::Note(Note::Unavailable)));
            }
            Some(FileDiffState::Ready { lines, truncated }) => {
                if lines.is_empty() {
                    rows.push(row(RowKind::Note(Note::Unavailable)));
                }
                rows.extend(line_rows(&file.path, lines, placed).into_iter().map(row));
                if *truncated {
                    rows.push(row(RowKind::Note(Note::Truncated)));
                }
            }
        }
    }
    rows
}

/// The rows of `old` to replace and how many of `new` take their place; `None` when equal.
pub fn changed_rows<T: PartialEq>(old: &[T], new: &[T]) -> Option<(Range<usize>, usize)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let room = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    Some((prefix..old.len() - suffix, new.len() - prefix - suffix))
}

pub fn totals(files: &[DiffFile]) -> (u32, u32) {
    files.iter().fold((0, 0), |(additions, deletions), file| {
        (
            additions + file.additions.unwrap_or(0),
            deletions + file.deletions.unwrap_or(0),
        )
    })
}

/// What reading a file's diff gave.
enum DiffRead {
    /// The diff that already shows.
    Same,
    Lines(Arc<FileDiff>, Vec<DiffLine>),
    Unavailable,
    Failed,
}

/// A file's diff being read.
struct Reading {
    /// Whether it changed meanwhile, so it is read once more afterwards.
    again: bool,
    _task: Task<()>,
    _slow: Option<Task<()>>,
}

/// Changed files that each open to their diff, loaded only when opened. One virtual list for
/// every file, so long diffs only build the lines in view.
pub struct ChangedFiles {
    engine: Arc<Engine>,
    thread_id: String,
    source: Source,
    files: Files,
    /// What the files were compared with.
    base: String,
    tip: Option<String>,
    positions: HashMap<String, usize>,
    open: HashSet<String>,
    /// The diffs read, also of files closed since, which show them again while they are read.
    diffs: HashMap<String, FileDiffState>,
    /// The text of each diff that shows its lines, to tell whether another read changed it.
    texts: HashMap<String, Arc<FileDiff>>,
    /// The files whose diff shows as it was, while it is read again.
    outdated: HashSet<String>,
    rows: Vec<Row>,
    /// Where each file's header is in `rows`, in order.
    headers: Vec<usize>,
    list: ListState,
    selection: LineSelection,
    /// What is selected, as of the last render.
    selected: Option<Range<LinePoint>>,
    /// Each file's number in the selection, which stays while the files around it change.
    numbers: HashMap<Rc<str>, u64>,
    next_number: u64,
    /// How many times the files were asked to be read again.
    asked: usize,
    /// The files being read, one read at a time: asked again meanwhile, they are read once
    /// more afterwards, so a slow read always gets to show.
    listing: Option<Task<()>>,
    relist: bool,
    /// Whether the first list is slow to come; the task waits to tell.
    slow_list: bool,
    slow_list_wait: Option<Task<()>>,
    reading: HashMap<String, Reading>,
    /// Opened and scrolled into view when the files arrive.
    focus_path: Option<String>,
    /// How far each open file's diff is scrolled sideways when lines don't wrap.
    scroll_x: HashMap<String, Pixels>,
    /// Each open file's widest line with its numbers, by the font it was measured in.
    widths: HashMap<String, (String, Pixels)>,
    /// The scrollbar thumb being dragged: its file, where the drag began and the scroll then.
    thumb: Option<(Rc<str>, Pixels, Pixels)>,
    /// The list's width when it last drew; the list can't be asked while it builds rows.
    viewport: Pixels,
    remarks: Option<Remarks>,
    /// How long each read takes before it begins, on the test's clock.
    #[cfg(test)]
    pub read_delay: Duration,
}

/// What a sideways scrollbar thumb drags.
struct ThumbDrag;

/// Where diff lines sit in the window's reading order: after anything ordered by painting,
/// such as the transcript.
const SELECTION_ORDER: u64 = 1 << 48;
/// How much of a line's number in the selection is its place in its file.
const LINE_BITS: u32 = 24;

/// The scroll an offset may reach for content `content` wide in a `viewport` wide view.
pub fn max_scroll(content: Pixels, viewport: Pixels) -> Pixels {
    (content - viewport).max(px(0.))
}

/// Where a sideways scroll ends after a wheel `delta`: the content follows the wheel.
pub fn scrolled(offset: Pixels, delta: Pixels, max: Pixels) -> Pixels {
    (offset - delta).clamp(px(0.), max)
}

/// The thumb of a sideways scrollbar as its left edge and width in a `viewport` wide track.
pub fn thumb(offset: Pixels, content: Pixels, viewport: Pixels) -> (Pixels, Pixels) {
    let width = (viewport * (viewport / content)).max(px(24.)).min(viewport);
    let max = max_scroll(content, viewport);
    let left = if max > px(0.) {
        (viewport - width) * (offset / max)
    } else {
        px(0.)
    };
    (left, width)
}

impl ChangedFiles {
    pub fn new(
        engine: Arc<Engine>,
        thread_id: String,
        source: Source,
        focus_path: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(400.));
        let (copied, changed) = (cx.weak_entity(), cx.weak_entity());
        let selection = LineSelection::new(
            list.clone(),
            move |cx| {
                copied
                    .read_with(cx, |this, cx| this.selected_text(cx))
                    .unwrap_or_default()
            },
            move |cx| {
                changed.update(cx, |_, cx| cx.notify()).ok();
            },
            cx,
        );
        let mut this = Self {
            engine,
            thread_id,
            source,
            files: Files::Loading,
            base: String::new(),
            tip: None,
            positions: HashMap::new(),
            open: HashSet::new(),
            diffs: HashMap::new(),
            texts: HashMap::new(),
            outdated: HashSet::new(),
            rows: Vec::new(),
            headers: Vec::new(),
            list,
            selection,
            selected: None,
            numbers: HashMap::new(),
            next_number: 0,
            asked: 0,
            listing: None,
            relist: false,
            slow_list: false,
            slow_list_wait: None,
            reading: HashMap::new(),
            focus_path,
            scroll_x: HashMap::new(),
            widths: HashMap::new(),
            thumb: None,
            viewport: px(0.),
            remarks: None,
            #[cfg(test)]
            read_delay: Duration::ZERO,
        };
        this.reload(cx);
        this
    }

    pub fn with_remarks(mut self, remarks: Remarks) -> Self {
        self.remarks = Some(remarks);
        self
    }

    /// Shows `placed` under their lines, and offers new comments when `commenting`.
    pub fn place(
        &mut self,
        placed: Vec<(DiffPlace, Remark)>,
        commenting: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(remarks) = &mut self.remarks else {
            return;
        };
        if remarks.placed != placed || remarks.commenting != commenting {
            remarks.placed = placed;
            remarks.commenting = commenting;
            self.rebuild(cx);
        }
    }

    fn lines_of(&self, path: &str) -> Option<&[DiffLine]> {
        match self.diffs.get(path)? {
            FileDiffState::Ready { lines, .. } => Some(lines),
            _ => None,
        }
    }

    pub fn has(&self, path: &str) -> bool {
        self.positions.contains_key(path)
    }

    /// Whether the lines that show of a file are those of its latest diff.
    pub fn is_current(&self, path: &str) -> bool {
        !self.outdated.contains(path) && self.lines_of(path).is_some()
    }

    /// What the diff says at `place`.
    pub fn quote(&self, place: &DiffPlace) -> Option<Quoted> {
        quoted(self.lines_of(&place.path)?, place.side)
            .into_iter()
            .find(|(number, _)| *number == place.line)
            .map(|(_, quoted)| quoted)
    }

    /// Where the line that was `sought` at `place` is now.
    pub fn find(&self, place: &DiffPlace, sought: &Quoted) -> Found {
        let Some(lines) = self.lines_of(&place.path) else {
            return Found::Unread;
        };
        find_line(lines, place.side, place.line, sought).map_or(Found::Gone, |line| {
            Found::At(DiffPlace {
                line,
                ..place.clone()
            })
        })
    }

    pub fn files(&self) -> &Files {
        &self.files
    }

    /// Shows another list, as a new one: nothing open, from the top.
    pub fn show(&mut self, source: Source, focus_path: Option<String>, cx: &mut Context<Self>) {
        if source == self.source && focus_path == self.focus_path {
            return;
        }
        self.source = source;
        self.focus_path = focus_path;
        self.files = Files::Loading;
        self.positions.clear();
        self.open.clear();
        self.diffs.clear();
        self.texts.clear();
        self.listing = None;
        self.slow_list = false;
        self.reading.clear();
        self.scroll_x.clear();
        self.widths.clear();
        self.rows.clear();
        self.headers.clear();
        self.selection.rows_changed();
        self.numbers.clear();
        self.list.reset(0);
        self.reload(cx);
    }

    /// Reads the files again, and the diffs that are open, keeping what shows meanwhile.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.asked += 1;
        self.outdated = self.diffs.keys().cloned().collect();
        cx.emit(DiffEvent::Rereading);
        cx.notify();
        if self.listing.is_some() {
            self.relist = true;
        } else {
            self.list_files(cx);
        }
    }

    fn list_files(&mut self, cx: &mut Context<Self>) {
        self.relist = false;
        self.slow_list_wait = matches!(self.files, Files::Loading).then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SLOW_READ).await;
                this.update(cx, |this, cx| {
                    this.slow_list = true;
                    cx.notify();
                })
                .ok();
            })
        });
        let (engine, thread_id, source) = (
            self.engine.clone(),
            self.thread_id.clone(),
            self.source.clone(),
        );
        #[cfg(test)]
        let delay = self.read_delay;
        self.listing = Some(cx.spawn(async move |this, cx| {
            #[cfg(test)]
            cx.background_executor().timer(delay).await;
            let changes = cx
                .background_spawn(async move { source.files(&engine, &thread_id) })
                .await;
            this.update(cx, |this, cx| {
                this.listing = None;
                if this.relist {
                    this.list_files(cx);
                }
                this.receive_files(changes, cx);
            })
            .ok();
        }));
    }

    fn receive_files(
        &mut self,
        changes: Result<Changes, Option<CommandError>>,
        cx: &mut Context<Self>,
    ) {
        self.slow_list_wait = None;
        let Changes { base, tip, files } = match changes {
            Ok(changes) => changes,
            Err(_) if self.listing.is_some() && matches!(self.files, Files::Ready(_)) => return,
            Err(error) => {
                self.files = Files::Failed(error);
                self.rebuild(cx);
                return;
            }
        };
        self.base = base;
        self.tip = tip;
        self.positions = files
            .iter()
            .enumerate()
            .map(|(index, file)| (file.path.clone(), index))
            .collect();
        let focus = self
            .focus_path
            .take_if(|path| self.positions.contains_key(path) || self.listing.is_none())
            .filter(|path| self.positions.contains_key(path));
        if let Some(path) = &focus {
            self.open.insert(path.clone());
        }
        self.files = Files::Ready(files);
        // A file missing from a list that is being read again may be back in the next one.
        if self.listing.is_none() {
            let listed = |path: &String| self.positions.contains_key(path);
            self.open.retain(listed);
            self.diffs.retain(|path, _| listed(path));
            self.texts.retain(|path, _| listed(path));
            self.outdated.retain(listed);
            self.widths.retain(|path, _| listed(path));
            self.scroll_x.retain(|path, _| listed(path));
            self.reading.retain(|path, _| listed(path));
            cx.emit(DiffEvent::Listed);
        }
        for path in self.open.clone() {
            self.read_again(path, cx);
        }
        self.rebuild(cx);
        if let Some(path) = focus
            && let Some(index) = self.header_index(&path)
        {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
    }

    /// Reads a file's diff, after the read of it under way if there is one.
    fn read_again(&mut self, path: String, cx: &mut Context<Self>) {
        match self.reading.get_mut(&path) {
            Some(reading) => reading.again = true,
            None => self.read_diff(path, cx),
        }
    }

    fn read_diff(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(file) = self.file(&path).cloned() else {
            return;
        };
        let (engine, thread_id, source, base, tip) = (
            self.engine.clone(),
            self.thread_id.clone(),
            self.source.clone(),
            self.base.clone(),
            self.tip.clone(),
        );
        let shown = self.texts.get(&path).cloned();
        let first = shown.is_none();
        // A pull request's diffs come from the last list read.
        let asked = self.listing.is_none().then_some(self.asked);
        #[cfg(test)]
        let delay = self.read_delay;
        let read_path = path.clone();
        let task = cx.spawn(async move |this, cx| {
            #[cfg(test)]
            cx.background_executor().timer(delay).await;
            let (mut read, plain) = cx
                .background_spawn(async move {
                    let read = match source.diff(&engine, &thread_id, &base, tip.as_deref(), &file)
                    {
                        Ok(Some(diff)) if shown.as_deref() == Some(&diff) => DiffRead::Same,
                        Ok(Some(diff)) => {
                            let lines = parse_unified_diff(&diff.text);
                            DiffRead::Lines(Arc::new(diff), lines)
                        }
                        Ok(None) => DiffRead::Unavailable,
                        Err(()) => DiffRead::Failed,
                    };
                    let plain = match &read {
                        DiffRead::Lines(diff, lines) if first => {
                            Some(DiffRead::Lines(diff.clone(), lines.clone()))
                        }
                        _ => None,
                    };
                    (read, plain)
                })
                .await;
            if let DiffRead::Lines(diff, mut lines) = read {
                if let Some(plain) = plain {
                    this.update(cx, |this, cx| this.receive_diff(&path, plain, asked, cx))
                        .ok();
                }
                let colored = path.clone();
                lines = cx
                    .background_spawn(async move {
                        highlight_diff(&colored, &mut lines);
                        lines
                    })
                    .await;
                read = DiffRead::Lines(diff, lines);
            }
            this.update(cx, |this, cx| {
                match read {
                    DiffRead::Lines(_, lines) if first => this.color(&path, lines, cx),
                    read => this.receive_diff(&path, read, asked, cx),
                }
                let again = this
                    .reading
                    .remove(&path)
                    .is_some_and(|reading| reading.again);
                if again && this.open.contains(&path) {
                    this.read_diff(path, cx);
                }
            })
            .ok();
        });
        let slow = (!self.diffs.contains_key(&read_path)).then(|| {
            let path = read_path.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SLOW_READ).await;
                this.update(cx, |this, cx| {
                    if let Entry::Vacant(diff) = this.diffs.entry(path) {
                        diff.insert(FileDiffState::Loading);
                        this.rebuild(cx);
                    }
                })
                .ok();
            })
        });
        self.reading.insert(
            read_path,
            Reading {
                again: false,
                _task: task,
                _slow: slow,
            },
        );
    }

    /// Shows what was read of a file's diff; `asked` is which ask it answers, if any.
    fn receive_diff(
        &mut self,
        path: &str,
        read: DiffRead,
        asked: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if asked == Some(self.asked) {
            self.outdated.remove(path);
        } else {
            self.outdated.insert(path.to_owned());
        }
        let state = match read {
            DiffRead::Same => None,
            DiffRead::Lines(diff, lines) => {
                let truncated = diff.truncated;
                self.texts.insert(path.to_owned(), diff);
                Some(FileDiffState::Ready {
                    lines: Rc::new(lines),
                    truncated,
                })
            }
            DiffRead::Unavailable => Some(FileDiffState::Unavailable),
            DiffRead::Failed => Some(FileDiffState::Failed),
        };
        if let Some(state) = state {
            if !matches!(state, FileDiffState::Ready { .. }) {
                self.texts.remove(path);
            }
            let lines = match &state {
                FileDiffState::Ready { lines, .. } => Some(lines.clone()),
                _ => None,
            };
            self.drop_lost_ends(path, lines.as_ref().map(|lines| lines.as_slice()));
            self.diffs.insert(path.to_owned(), state);
            self.widths.remove(path);
            self.rebuild(cx);
            if let Some(range) = self.file_rows(path) {
                self.list.remeasure_items(range);
            }
        }
        cx.emit(DiffEvent::Read {
            path: path.to_owned(),
        });
    }

    /// Puts the syntax colors on a diff that shows without them.
    fn color(&mut self, path: &str, colored: Vec<DiffLine>, cx: &mut Context<Self>) {
        if let Some(FileDiffState::Ready { lines, .. }) = self.diffs.get_mut(path) {
            *lines = Rc::new(colored);
            cx.notify();
        }
    }

    fn file(&self, path: &str) -> Option<&DiffFile> {
        let Files::Ready(files) = &self.files else {
            return None;
        };
        files.get(*self.positions.get(path)?)
    }

    pub fn toggle(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.open.remove(path) {
            self.scroll_x.remove(path);
        } else if self.file(path).is_some() {
            self.open.insert(path.to_owned());
            self.read_again(path.to_owned(), cx);
        }
        self.rebuild(cx);
    }

    /// Shows one open file with this `git diff`, as if it had been read.
    #[cfg(test)]
    pub fn show_diff(&mut self, path: &str, diff: &str, cx: &mut Context<Self>) {
        self.listing = None;
        self.reading.clear();
        self.positions = HashMap::from([(path.to_owned(), 0)]);
        self.open = HashSet::from([path.to_owned()]);
        self.files = Files::Ready(vec![DiffFile {
            path: path.to_owned(),
            old_path: None,
            status: DiffFileStatus::Modified,
            additions: Some(1),
            deletions: Some(1),
        }]);
        let ready = FileDiffState::Ready {
            lines: Rc::new(parse_unified_diff(diff)),
            truncated: false,
        };
        self.diffs = HashMap::from([(path.to_owned(), ready)]);
        self.texts.clear();
        self.outdated.clear();
        cx.emit(DiffEvent::Listed);
        self.rebuild(cx);
        cx.emit(DiffEvent::Read {
            path: path.to_owned(),
        });
    }

    /// Shows an open file with this `git diff`, as if a reload had overtaken its read.
    #[cfg(test)]
    pub fn show_superseded_diff(&mut self, path: &str, diff: &str, cx: &mut Context<Self>) {
        let read = FileDiff {
            text: diff.to_owned(),
            truncated: false,
        };
        let lines = parse_unified_diff(diff);
        self.receive_diff(path, DiffRead::Lines(Arc::new(read), lines), None, cx);
    }

    #[cfg(test)]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    #[cfg(test)]
    pub fn scroll_of(&self, path: &str) -> Pixels {
        self.scroll_x.get(path).copied().unwrap_or_default()
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let rows = match &self.files {
            Files::Ready(files) => {
                let placed = self
                    .remarks
                    .as_ref()
                    .map_or(&[][..], |remarks| &remarks.placed);
                build_rows(files, &self.open, &self.diffs, placed)
            }
            _ => Vec::new(),
        };
        if let Some((range, count)) = changed_rows(&self.rows, &rows) {
            self.list.splice(range, count);
            self.selection.rows_changed();
        }
        self.headers = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.kind == RowKind::File)
            .map(|(index, _)| index)
            .collect();
        self.rows = rows;
        cx.notify();
    }

    /// The number of a line in the selection.
    fn line_number(&mut self, path: &Rc<str>, line: usize) -> u64 {
        let file = *self.numbers.entry(path.clone()).or_insert_with(|| {
            self.next_number += 1;
            self.next_number
        });
        file << LINE_BITS | line as u64
    }

    /// Ends a selection held by a line of `path` that is not the same in `lines`, so that it
    /// doesn't go on over other text.
    fn drop_lost_ends(&mut self, path: &str, lines: Option<&[DiffLine]>) {
        let Some(number) = self.numbers.get(path) else {
            return;
        };
        let before = self.lines_of(path);
        let same = |index: usize| {
            let (Some(old), Some(new)) = (
                before.and_then(|lines| lines.get(index)),
                lines.and_then(|lines| lines.get(index)),
            ) else {
                return false;
            };
            (old.kind, &old.text, old.old_line, old.new_line)
                == (new.kind, &new.text, new.old_line, new.new_line)
        };
        let lost = self.selection.ends().into_iter().any(|end| {
            end >> LINE_BITS == *number && !same((end & ((1 << LINE_BITS) - 1)) as usize)
        });
        if lost {
            self.numbers.remove(path);
        }
    }

    /// What is selected, by the lines' order in the list.
    fn selected(&self, cx: &App) -> Option<Range<LinePoint>> {
        let order = |number: u64| {
            let file = number >> LINE_BITS;
            let (path, _) = self.numbers.iter().find(|(_, number)| **number == file)?;
            let position = *self.positions.get(&**path)? as u64;
            Some(position << LINE_BITS | number & ((1 << LINE_BITS) - 1))
        };
        self.selection.selected(order, cx)
    }

    fn selected_text(&self, cx: &App) -> String {
        let Some(selected) = self.selected(cx) else {
            return String::new();
        };
        let lines = self.rows.iter().filter_map(|row| {
            let RowKind::Line(line) = row.kind else {
                return None;
            };
            let position = *self.positions.get(&*row.path)? as u64;
            let text = &self.lines_of(&row.path)?.get(line)?.text;
            let order = position << LINE_BITS | line as u64;
            let taken = &text[selected_in_line(&selected, order, text)?];
            (!taken.is_empty() || text.is_empty()).then_some(taken)
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    fn header_index(&self, path: &str) -> Option<usize> {
        self.headers
            .iter()
            .copied()
            .find(|index| &*self.rows[*index].path == path)
    }

    fn file_rows(&self, path: &str) -> Option<Range<usize>> {
        let start = self.header_index(path)?;
        let len = self.rows[start..]
            .iter()
            .take_while(|row| &*row.path == path)
            .count();
        Some(start..start + len)
    }

    /// How wide the file's widest line draws, numbers and sign included.
    fn content_width(&mut self, path: &str, window: &mut Window, cx: &App) -> Pixels {
        let theme = cx.theme();
        let (family, size) = (theme.mono_font_family.clone(), theme.mono_font_size);
        let key = format!("{family}:{size:?}:{:?}", window.rem_size());
        if let Some((measured, width)) = self.widths.get(path)
            && *measured == key
        {
            return *width;
        }
        let Some(FileDiffState::Ready { lines, .. }) = self.diffs.get(path) else {
            return px(0.);
        };
        let widest = lines
            .iter()
            .max_by_key(|line| line.text.chars().count())
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let run = TextRun {
            len: widest.len(),
            font: font(family),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let text = window
            .text_system()
            .shape_line(widest.into(), size, &[run], None)
            .width;
        let width = (text + window.rem_size() * 6.5).ceil() + px(2.);
        self.widths.insert(path.to_owned(), (key, width));
        width
    }

    fn sideways(&self, path: &str) -> (Pixels, Pixels) {
        let viewport = self.viewport;
        let content = self.widths.get(path).map_or(px(0.), |(_, width)| *width);
        (content, viewport)
    }

    fn scroll_sideways(&mut self, path: &str, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(20.));
        let delta = if delta.x != px(0.) {
            delta.x
        } else if event.modifiers.shift {
            delta.y
        } else {
            return;
        };
        let (content, viewport) = self.sideways(path);
        let max = max_scroll(content, viewport);
        let offset = self.scroll_x.get(path).copied().unwrap_or_default();
        let next = scrolled(offset, delta, max);
        cx.stop_propagation();
        if next != offset {
            self.moved_sideways(path, offset - next);
            self.scroll_x.insert(path.to_owned(), next);
            cx.notify();
        }
    }

    fn drag_thumb(&mut self, pointer: Pixels, cx: &mut Context<Self>) {
        let Some((path, start, from)) = self.thumb.clone() else {
            return;
        };
        let (content, viewport) = self.sideways(&path);
        let max = max_scroll(content, viewport);
        let (_, width) = thumb(from, content, viewport);
        let track = viewport - width;
        if track <= px(0.) {
            return;
        }
        let next = (from + (pointer - start) * (max / track)).clamp(px(0.), max);
        let shown = self.scroll_x.insert(path.to_string(), next);
        self.moved_sideways(&path, shown.unwrap_or_default() - next);
        cx.notify();
    }

    fn moved_sideways(&self, path: &str, by: Pixels) {
        if let Some(file) = self.numbers.get(path) {
            let lines = file << LINE_BITS..(file + 1) << LINE_BITS;
            self.selection.moved_sideways(lines, by);
        }
    }

    /// The line at `index` of a file's diff, in the list's row `row`.
    fn selectable_line(
        &mut self,
        path: &Rc<str>,
        line: DiffLine,
        row: usize,
        index: usize,
    ) -> DiffLineRow {
        let file = self.positions.get(&**path).copied().unwrap_or_default() as u64;
        let selected = self.selected.as_ref().and_then(|selected| {
            selected_in_line(selected, file << LINE_BITS | index as u64, &line.text)
        });
        let number = self.line_number(path, index);
        DiffLineRow::new(line).selectable(SelectableLine {
            selection: self.selection.clone(),
            row,
            line: number,
            selected,
        })
    }

    /// One line of a file's diff; without wrapping it is as wide as the widest line and moves
    /// sideways with the rest of the file.
    fn line_row(
        &mut self,
        path: Rc<str>,
        row: DiffLineRow,
        index: usize,
        last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if hoshi_ui::theme::fonts(cx).word_wrap {
            return div().child(row).into_any_element();
        }
        let content = self.content_width(&path, window, cx);
        let (_, viewport) = self.sideways(&path);
        let max = max_scroll(content, viewport);
        let offset = self
            .scroll_x
            .get(&*path)
            .copied()
            .unwrap_or_default()
            .min(max);
        let colors = cx.hoshi().clone();
        let wheel = path.clone();
        div()
            .id(SharedString::from(format!("diff-row:{path}:{index}")))
            .relative()
            .when(last && max > px(0.), |row| row.pb(px(8.)))
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, _, cx| {
                this.scroll_sideways(&wheel, event, cx)
            }))
            .child(
                div()
                    .relative()
                    .left(-offset)
                    .flex_none()
                    .w(content.max(viewport))
                    .child(row),
            )
            .when(last && max > px(0.), |row| {
                let (left, width) = thumb(offset, content, viewport);
                let dragged = path.clone();
                let selector = format!("diff-thumb-{path}");
                row.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(1.))
                        .h(px(6.))
                        .child(
                            div()
                                .id(SharedString::from(format!("diff-thumb:{path}")))
                                .debug_selector(move || selector)
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(left)
                                .w(width)
                                .rounded_full()
                                .bg(colors.scrollbar)
                                .hover(|thumb| thumb.bg(colors.scrollbar_hover))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                        gpui_kit::base::GlobalState::suppress_text_selection(cx);
                                        this.thumb =
                                            Some((dragged.clone(), event.position.x, offset));
                                    }),
                                )
                                .on_drag(ThumbDrag, |_, _, _, cx| cx.new(|_| EmptyView)),
                        ),
                )
            })
            .into_any_element()
    }

    /// The + that comments on a line, shown while the pointer is on it.
    fn comment_button(
        &self,
        path: &str,
        line: &DiffLine,
        group: SharedString,
        colors: &Colors,
    ) -> Option<AnyElement> {
        let remarks = self.remarks.as_ref().filter(|remarks| remarks.commenting)?;
        let place = place_of(path, line)?;
        let start = remarks.start.clone();
        let selector = format!("comment-line-{path}:{:?}:{}", place.side, place.line);
        Some(
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector)
                .absolute()
                .left(px(2.))
                .top(px(1.))
                .size_4()
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .bg(colors.primary)
                .text_color(colors.primary_foreground)
                .cursor_pointer()
                .opacity(0.)
                .group_hover(group, |button| button.opacity(1.))
                .child(Icon::new(IconName::Plus).size_3())
                .on_click(move |_, window, cx| start(place.clone(), window, cx))
                .with_tooltip(m::comment_on_line())
                .into_any_element(),
        )
    }

    fn render_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi().clone();
        let (Some(row), Files::Ready(files)) = (self.rows.get(index).cloned(), &self.files) else {
            return div().into_any_element();
        };
        let last = self
            .rows
            .get(index + 1)
            .is_none_or(|next| next.path != row.path);
        let body = match &row.kind {
            RowKind::File => {
                let Some(file) = self.positions.get(&*row.path).and_then(|at| files.get(*at))
                else {
                    return div().into_any_element();
                };
                self.file_header(index, file, false, &colors, cx)
            }
            RowKind::Line(line) => match self.diffs.get(&*row.path) {
                Some(FileDiffState::Ready { lines, .. }) if *line < lines.len() => {
                    let line = *line;
                    let last_line = line + 1 == lines.len();
                    let diff_line = lines[line].clone();
                    let group = SharedString::from(format!("diff-line:{}:{line}", row.path));
                    let comment =
                        self.comment_button(&row.path, &diff_line, group.clone(), &colors);
                    let text = self.selectable_line(&row.path, diff_line, index, line);
                    div()
                        .relative()
                        .group(group)
                        .when(last_line, |row| row.pb_1())
                        .when(line == 0, |row| row.pt_0p5())
                        .child(self.line_row(row.path.clone(), text, line, last_line, window, cx))
                        .children(comment)
                        .into_any_element()
                }
                _ => div().into_any_element(),
            },
            RowKind::Remark(place, remark) => {
                let Some(draw) = self.remarks.as_ref().map(|remarks| remarks.draw.clone()) else {
                    return div().into_any_element();
                };
                div()
                    .px_3()
                    .py_2()
                    .child(draw(place, remark, window, cx))
                    .into_any_element()
            }
            RowKind::Loading => {
                let selector = format!("diff-loading-{}", row.path);
                placeholders(&DIFF_PLACEHOLDERS, |bar| bar.pl(px(28.)).pr_3(), &colors)
                    .debug_selector(move || selector)
                    .pt_1()
                    .pb_3()
                    .gap_2()
                    .with_loop(hoshi_ui::looping(PULSE), pulse)
                    .into_any_element()
            }
            RowKind::Note(note) => panel_message(
                match note {
                    Note::Failed => m::diff_load_failed(),
                    Note::Unavailable => m::diff_unavailable(),
                    Note::Truncated => m::diff_truncated(),
                },
                &colors,
            )
            .into_any_element(),
        };
        div()
            .when(last, |row| {
                row.border_b_1().border_color(colors.border.opacity(0.6))
            })
            .child(body)
            .into_any_element()
    }

    fn file_header(
        &self,
        index: usize,
        file: &DiffFile,
        pinned: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.open.contains(&file.path);
        let said = self.remarks.as_ref().map_or(0, |remarks| {
            let on_file = |(place, remark): &&(DiffPlace, Remark)| {
                place.path == file.path && *remark != Remark::Editor
            };
            remarks.placed.iter().filter(on_file).count()
        });
        let (folder, name) = match file.path.rfind('/') {
            Some(slash) => file.path.split_at(slash + 1),
            None => ("", file.path.as_str()),
        };
        let name_color = match file.status {
            DiffFileStatus::Added | DiffFileStatus::Untracked => colors.pr_open,
            DiffFileStatus::Deleted => colors.status_error,
            DiffFileStatus::Modified | DiffFileStatus::Renamed => colors.foreground,
        };
        let (icon, tint) = file_path_icon(&file.path);
        let path = file.path.clone();
        let name_id = if pinned {
            "pinned-file"
        } else {
            "changed-file"
        };
        let selector = format!("{name_id}-{}", file.path);
        let mono = cx.theme().mono_font_family.clone();
        div()
            .id((name_id, index))
            .debug_selector(move || selector)
            .flex()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1p5()
            .text_xs()
            .cursor_pointer()
            .hover(|row| row.bg(colors.accent.opacity(0.6)))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size_3()
                .flex_none()
                .text_color(colors.muted_foreground),
            )
            .child(
                svg()
                    .path(file_icon(icon))
                    .size_3p5()
                    .flex_none()
                    .text_color(tint(colors)),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .font_family(mono)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(colors.muted_foreground)
                            .child(folder.to_owned()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(name_color)
                            .child(name.to_owned()),
                    ),
            )
            .when(said > 0, |row| {
                row.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_color(colors.muted_foreground)
                        .child(Icon::new(IconName::MessageSquare).size_3())
                        .child(said.to_string()),
                )
            })
            .map(|row| match (file.additions, file.deletions) {
                (None, _) => row.child(
                    div()
                        .flex_none()
                        .text_color(colors.muted_foreground)
                        .child(m::diff_binary()),
                ),
                (Some(additions), deletions) => {
                    row.child(DiffStat::new(additions, deletions.unwrap_or(0)))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                if pinned {
                    this.list.scroll_to(ListOffset {
                        item_ix: index,
                        offset_in_item: px(0.),
                    });
                }
                this.toggle(&path, cx);
            }))
            .into_any_element()
    }

    /// The header of the file whose diff is at the top of the list, once its own row is
    /// scrolled past, and where the next file begins. After a resize the list's offset may
    /// reach past its row, so what is at the top is told by where the headers are.
    fn pinned_header(&self, top: Pixels) -> Option<(usize, Option<Pixels>)> {
        let offset = self.list.logical_scroll_top();
        let top_of = |index: usize| Some(self.list.bounds_for_item(index)?.top());
        let mut after = self
            .headers
            .partition_point(|index| *index <= offset.item_ix);
        while let Some(next) = self.headers.get(after)
            && top_of(*next).is_some_and(|next| next <= top)
        {
            after += 1;
        }
        let header = *self.headers.get(after.checked_sub(1)?)?;
        let next = self.headers.get(after).copied().unwrap_or(self.rows.len());
        let passed = top_of(header).is_none_or(|header| header < top);
        (passed && header + 1 < next).then(|| (header, top_of(next)))
    }

    /// Lays the pinned header over the list, which must have been laid out already: the next
    /// file's header pushes it out of view. Also gives how much of the list it covers.
    fn lay_pinned_header(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, Pixels)> {
        let (header, next) = self.pinned_header(bounds.top())?;
        let colors = cx.hoshi().clone();
        let file = self.file(&self.rows[header].path)?;
        let mut element = div()
            .w(bounds.size.width)
            .bg(colors.background.alpha(1.))
            .occlude()
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                this.list.scroll_by(-event.delta.pixel_delta(px(20.)).y);
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                gpui_kit::base::GlobalState::suppress_text_selection(cx);
            })
            .child(self.file_header(header, file, true, &colors, cx))
            .into_any_element();
        let available = size(
            AvailableSpace::Definite(bounds.size.width),
            AvailableSpace::MinContent,
        );
        let height = element.layout_as_root(available, window, cx).height;
        let top = next.map_or(bounds.top(), |next| bounds.top().min(next - height));
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            element.prepaint_at(point(bounds.left(), top), window, cx);
        });
        Some((element, top + height - bounds.top()))
    }
}

const DIFF_PLACEHOLDERS: [f32; 3] = [0.72, 0.54, 0.64];
const LIST_PLACEHOLDERS: [f32; 3] = [0.62, 0.48, 0.7];
const PULSE: Duration = Duration::from_secs(2);

fn pulse(placeholders: Div, delta: f32) -> Div {
    placeholders.opacity(1. - 0.5 * (delta * std::f32::consts::PI).sin())
}

/// Bars of these widths, each in a row that `row` lays out.
fn placeholders(widths: &[f32], row: impl Fn(Div) -> Div, colors: &Colors) -> Div {
    div().flex().flex_col().children(widths.iter().map(|width| {
        row(div()).child(
            div()
                .h_2()
                .w(relative(*width))
                .rounded_sm()
                .bg(colors.muted),
        )
    }))
}

/// Stands in for the files until the first list comes.
fn list_placeholder(colors: &Colors) -> AnyElement {
    let row = |row: Div| {
        row.flex()
            .items_center()
            .gap_1p5()
            .h_8()
            .px_2()
            .border_b_1()
            .border_color(colors.border.opacity(0.6))
            .child(div().size_3().flex_none().rounded_sm().bg(colors.muted))
    };
    placeholders(&LIST_PLACEHOLDERS, row, colors)
        .debug_selector(|| "changed-files-loading".into())
        .with_loop(hoshi_ui::looping(PULSE), pulse)
        .into_any_element()
}

impl Render for ChangedFiles {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport = self.list.viewport_bounds().size.width;
        self.selected = self.selected(cx);
        let selection = self.selection.clone();
        let colors = cx.hoshi().clone();
        let message = |text| Some(panel_message(text, &colors).into_any_element());
        let body = match &self.files {
            Files::Loading => self.slow_list.then(|| list_placeholder(&colors)),
            Files::Failed(Some(CommandError::NotAGitRepository { .. })) => {
                message(m::diff_not_a_repository())
            }
            Files::Failed(_) => message(m::diff_load_failed()),
            Files::Ready(files) if files.is_empty() => message(m::no_changes()),
            Files::Ready(_) => None,
        };
        let ready = matches!(&self.files, Files::Ready(files) if !files.is_empty());
        div()
            .id("changed-files")
            .relative()
            .flex_1()
            .min_h_0()
            .size_full()
            .on_drag_move::<ThumbDrag>(cx.listener(
                |this, event: &DragMoveEvent<ThumbDrag>, _, cx| {
                    this.drag_thumb(event.event.position.x, cx)
                },
            ))
            .children(body)
            .when(ready, |this| {
                this.child(list(self.list.clone(), cx.processor(Self::render_row)).size_full())
                    .child(
                        canvas(
                            cx.processor(|this, bounds, window, cx| {
                                let header = this.lay_pinned_header(bounds, window, cx);
                                let (header, covered) = header.unzip();
                                let hitbox = this.selection.register(
                                    bounds,
                                    covered.unwrap_or_default(),
                                    SELECTION_ORDER,
                                    window,
                                    cx,
                                );
                                (header, hitbox)
                            }),
                            move |bounds, (header, hitbox), window, cx| {
                                selection.paint(hitbox, window, cx);
                                if let Some(mut header) = header {
                                    window.with_content_mask(
                                        Some(ContentMask { bounds }),
                                        |window| header.paint(window, cx),
                                    );
                                }
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .vertical_scrollbar(&self.list)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{FileDiffState, Note, Remark, Row, RowKind, build_rows, changed_rows, totals};
    use hoshi_core::{DiffFile, DiffFileStatus, DiffPlace, DiffSide};
    use hoshi_ui::{DiffLine, DiffLineKind};
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    fn file(path: &str, additions: Option<u32>) -> DiffFile {
        DiffFile {
            path: path.into(),
            old_path: None,
            status: DiffFileStatus::Modified,
            additions,
            deletions: additions.map(|_| 1),
        }
    }

    fn lines(count: usize) -> Rc<Vec<DiffLine>> {
        Rc::new(
            (0..count)
                .map(|index| DiffLine {
                    kind: DiffLineKind::Context,
                    text: index.to_string(),
                    old_line: Some(index as u32),
                    new_line: Some(index as u32),
                    syntax: Vec::new(),
                })
                .collect(),
        )
    }

    fn kinds(rows: &[Row]) -> Vec<(&str, RowKind)> {
        rows.iter()
            .map(|row| (&*row.path, row.kind.clone()))
            .collect()
    }

    #[test]
    fn an_open_file_shows_its_lines_once_loaded_and_a_note_when_cut_short() {
        let files = [
            file("a.rs", Some(2)),
            file("b.rs", Some(1)),
            file("c.bin", None),
        ];
        let open: HashSet<String> = ["a.rs", "b.rs", "c.bin"].map(String::from).into();
        let mut diffs = HashMap::new();
        diffs.insert(
            "a.rs".to_owned(),
            FileDiffState::Ready {
                lines: lines(2),
                truncated: true,
            },
        );
        diffs.insert("c.bin".to_owned(), FileDiffState::Unavailable);

        let rows = build_rows(&files, &open, &diffs, &[]);

        assert_eq!(
            kinds(&rows),
            [
                ("a.rs", RowKind::File),
                ("a.rs", RowKind::Line(0)),
                ("a.rs", RowKind::Line(1)),
                ("a.rs", RowKind::Note(Note::Truncated)),
                ("b.rs", RowKind::File),
                ("c.bin", RowKind::File),
                ("c.bin", RowKind::Note(Note::Unavailable)),
            ]
        );
    }

    #[test]
    fn what_is_said_shows_under_its_line_and_after_the_diff_when_the_line_is_not_in_it() {
        let files = [file("a.rs", Some(2)), file("b.rs", Some(1))];
        let open: HashSet<String> = ["a.rs"].map(String::from).into();
        let ready = FileDiffState::Ready {
            lines: lines(2),
            truncated: false,
        };
        let diffs = HashMap::from([("a.rs".to_owned(), ready)]);
        let at = |path: &str, line, side| DiffPlace {
            path: path.into(),
            line,
            side,
        };
        let placed = [
            (at("a.rs", 40, DiffSide::New), Remark::Thread(0)),
            (at("a.rs", 0, DiffSide::Old), Remark::Thread(1)),
            (at("b.rs", 0, DiffSide::New), Remark::Pending(0)),
        ];

        assert_eq!(
            kinds(&build_rows(&files, &open, &diffs, &placed)),
            [
                ("a.rs", RowKind::File),
                ("a.rs", RowKind::Line(0)),
                (
                    "a.rs",
                    RowKind::Remark(placed[1].0.clone(), Remark::Thread(1))
                ),
                ("a.rs", RowKind::Line(1)),
                (
                    "a.rs",
                    RowKind::Remark(placed[0].0.clone(), Remark::Thread(0))
                ),
                ("b.rs", RowKind::File),
            ]
        );
    }

    #[test]
    fn a_closed_file_is_only_its_header_and_an_empty_diff_says_so() {
        let files = [file("a.rs", Some(2)), file("b.rs", Some(1))];
        let open: HashSet<String> = ["b.rs"].map(String::from).into();
        let mut diffs = HashMap::new();
        diffs.insert(
            "a.rs".to_owned(),
            FileDiffState::Ready {
                lines: lines(3),
                truncated: false,
            },
        );
        diffs.insert(
            "b.rs".to_owned(),
            FileDiffState::Ready {
                lines: lines(0),
                truncated: false,
            },
        );

        assert_eq!(
            kinds(&build_rows(&files, &open, &diffs, &[])),
            [
                ("a.rs", RowKind::File),
                ("b.rs", RowKind::File),
                ("b.rs", RowKind::Note(Note::Unavailable)),
            ]
        );
    }

    #[test]
    fn only_the_rows_between_the_shared_ends_change() {
        assert_eq!(changed_rows(&[1, 2, 3], &[1, 2, 3]), None);
        assert_eq!(changed_rows(&[1, 4], &[1, 2, 3, 4]), Some((1..1, 2)));
        assert_eq!(changed_rows(&[1, 2, 3, 4], &[1, 4]), Some((1..3, 0)));
        assert_eq!(changed_rows(&[1, 1], &[1, 1, 1]), Some((2..2, 1)));
        assert_eq!(changed_rows::<u8>(&[], &[5]), Some((0..0, 1)));
        assert_eq!(changed_rows(&[1, 2], &[3]), Some((0..2, 1)));
    }

    #[test]
    fn totals_skip_binaries() {
        assert_eq!(
            totals(&[file("a", Some(3)), file("b", None), file("c", Some(2))]),
            (5, 2)
        );
    }
}
