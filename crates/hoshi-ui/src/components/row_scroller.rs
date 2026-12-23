//! A virtualized column of rows of any height, as a chat's transcript: it follows its end until
//! the reader scrolls up, and from then on what they read stays where it is, whatever the rows
//! around it do.
//!
//! `gpui::list` places the rows from the one at the top down, with the heights it last measured
//! for those above. So when a row comes into view taller or shorter than it was, or rows are
//! replaced, what is on screen would move. [`HeldList`] compares where each row was with where
//! the list puts it, and lays the list out again, before anything is painted, when they differ.

use super::Lane;
use gpui_kit::base::ScrollBounce;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

const OVERDRAW: Pixels = px(400.);
/// The height a row counts as until it is measured. Were it none, a turn of the wheel would skip
/// every row not measured yet, or take the last measured one for the end.
const UNMEASURED_HEIGHT: Pixels = px(120.);
/// Rows this close to where they were have not moved.
const SETTLED: Pixels = px(0.5);
/// How many times a frame lays the rows out again to put them back where they were.
const MAX_CORRECTIONS: usize = 3;
/// How many times a frame lays the rows out on the way to where a long turn of the wheel goes.
const MAX_STEPS: usize = 12;
const CONTROLS_TRANSITION: Duration = Duration::from_millis(200);

/// Where a pass over the list puts each row, by its index.
type Placed = Rc<RefCell<Vec<(usize, Bounds<Pixels>)>>>;

type RenderRow = Rc<RefCell<dyn FnMut(usize, &mut Window, &mut App) -> AnyElement>>;

/// Where a replaced row goes on: `row` is the new row that shows it, and starts where the old
/// row `starts_with` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Carried {
    pub row: usize,
    pub starts_with: usize,
}

/// Where a row was last drawn, from the top of the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DrawnRow {
    index: usize,
    top: Pixels,
    height: Pixels,
    /// It just came in above the others. It may still settle on its height, as a long message
    /// that folds once measured, so the others say where the rows go.
    entered: bool,
}

/// The rows on screen, as last laid out.
#[derive(Default)]
struct Drawn {
    rows: Vec<DrawnRow>,
    /// How far the list was scrolled.
    offset: Pixels,
    top: ListOffset,
    following: bool,
    width: Option<Pixels>,
    /// The row at the top was replaced, so the rows go back to where they were even if the list
    /// has to move for it.
    replaced: bool,
    /// Some rows count as having no height.
    unmeasured: bool,
}

/// The scroll position of a [`RowScroller`] and the heights of its rows.
pub struct RowScrollerState {
    list: ListState,
    drawn: Rc<RefCell<Drawn>>,
}

impl RowScrollerState {
    /// The state for `count` rows, at the end and following it.
    pub fn new(count: usize) -> Self {
        let list = ListState::new(count, ListAlignment::Top, OVERDRAW);
        list.set_follow_mode(FollowMode::Tail);
        Self {
            list,
            drawn: Rc::default(),
        }
    }

    pub fn row_count(&self) -> usize {
        self.list.item_count()
    }

    /// Whether the reader left the end.
    pub fn is_scrolled_up(&self) -> bool {
        is_scrolled_up(&self.list)
    }

    pub fn is_following_end(&self) -> bool {
        self.list.is_following_tail()
    }

    /// The row at the top of the viewport and how far into it the list is scrolled.
    pub fn top(&self) -> ListOffset {
        self.list.logical_scroll_top()
    }

    /// The rows on screen, the only ones [`Self::replace`] asks where they go on.
    pub fn drawn_rows(&self) -> Vec<usize> {
        let drawn = self.drawn.borrow();
        drawn.rows.iter().map(|row| row.index).collect()
    }

    /// Starts over with `count` rows, at the end.
    pub fn reset(&mut self, count: usize) {
        self.list.reset(count);
        self.list.set_follow_mode(FollowMode::Tail);
        let mut drawn = self.drawn.borrow_mut();
        drawn.rows.clear();
        drawn.unmeasured = true;
    }

    /// Replaces the rows of `range` with `count` others. What the reader sees stays in place:
    /// `carried` tells where a row on screen goes on once it is replaced.
    pub fn replace(
        &mut self,
        range: Range<usize>,
        count: usize,
        carried: impl Fn(usize) -> Option<Carried>,
    ) {
        if range.start > range.end || range.end > self.row_count() {
            return;
        }
        let following = self.list.is_following_tail();
        let held = if following {
            Vec::new()
        } else {
            self.held_rows(&range, count, carried)
        };
        let top_replaced = !following && range.contains(&self.top().item_ix);

        self.list.splice(range.clone(), count);
        // The first and the last row are padded apart from the others, so the rows that were or
        // became one are measured again.
        let last = self.row_count().checked_sub(1);
        let first = (range.start == 0).then_some([0, count]);
        for row in last
            .into_iter()
            .chain(range.start.checked_sub(1))
            .chain(first.into_iter().flatten())
        {
            self.remeasure(row..row + 1);
        }

        let mut drawn = self.drawn.borrow_mut();
        if count > 0 {
            drawn.unmeasured = true;
            if !following {
                guess_heights(&self.list, &mut drawn);
            }
        }
        if top_replaced && let Some(row) = held.first() {
            self.list.scroll_to(ListOffset {
                item_ix: row.index,
                offset_in_item: (-row.top).max(px(0.)),
            });
        }
        drawn.replaced |= top_replaced && !held.is_empty();
        drawn.rows = held;
        drawn.offset = offset(&self.list);
        drawn.top = self.list.logical_scroll_top();
    }

    /// Stops following the end until the reader is back at it, so a row the reader opens there
    /// grows down from where it is.
    pub fn stay(&self) {
        self.list.pause_following_tail();
    }

    /// Measures the rows of `range` again, which changed in place.
    pub fn remeasure(&mut self, range: Range<usize>) {
        if range.start < range.end && range.end <= self.row_count() {
            self.list.remeasure_items(range);
        }
    }

    /// Puts the row at `index` at the top.
    pub fn scroll_to_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.row_count() {
            return;
        }
        self.drawn.borrow_mut().rows.clear();
        self.list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    /// Goes to the end and follows it.
    pub fn scroll_to_end(&mut self, cx: &mut Context<Self>) {
        self.drawn.borrow_mut().rows.clear();
        self.list.set_follow_mode(FollowMode::Tail);
        self.list.scroll_to_end();
        cx.notify();
    }

    /// The rows on screen by the index each will have once `range` becomes `count` rows, with
    /// where each is now.
    fn held_rows(
        &self,
        range: &Range<usize>,
        count: usize,
        carried: impl Fn(usize) -> Option<Carried>,
    ) -> Vec<DrawnRow> {
        let now = offset(&self.list);
        let drawn = self.drawn.borrow();
        let moved = now - drawn.offset;
        let viewport = self.list.viewport_bounds().size.height;
        let mut held = Vec::new();
        for row in &drawn.rows {
            let mut row = DrawnRow {
                top: row.top - moved,
                ..*row
            };
            if row.top >= viewport || row.top + row.height <= px(0.) {
                continue;
            }
            if row.index >= range.end {
                row.index = row.index - range.len() + count;
            } else if row.index >= range.start {
                let Some(carried) = carried(row.index) else {
                    continue;
                };
                if carried.starts_with != row.index {
                    let bottom = row.top + row.height;
                    row.top = self.offset_of(carried.starts_with) - now;
                    row.height = bottom - row.top;
                }
                row.index = carried.row;
            }
            held.push(row);
        }
        held
    }

    /// How far the list scrolls for the row at `index` to be at the top.
    fn offset_of(&self, index: usize) -> Pixels {
        let top = self.list.logical_scroll_top();
        self.list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        let at = offset(&self.list);
        self.list.scroll_to(top);
        at
    }
}

fn offset(list: &ListState) -> Pixels {
    -list.scroll_px_offset_for_scrollbar().y
}

fn is_scrolled_up(list: &ListState) -> bool {
    list.max_offset_for_scrollbar().y > px(0.)
        && !list.is_following_tail()
        && !list.is_scrolled_to_end().unwrap_or(false)
}

/// Whether the reader left the end, and the row at the top when it does not follow it.
fn position(list: &ListState) -> (bool, Option<usize>) {
    let top = (!list.is_following_tail()).then(|| list.logical_scroll_top().item_ix);
    (is_scrolled_up(list), top)
}

fn guess_heights(list: &ListState, drawn: &mut Drawn) {
    let _ = list.clone().with_uniform_item_height(UNMEASURED_HEIGHT);
    drawn.unmeasured = false;
}

/// The rows the last pass over the list placed, from where it starts: a list places its rows
/// again when one asks to be scrolled into view, and a focused row out of view goes after them.
fn last_pass(placed: &[(usize, Bounds<Pixels>)], list: Bounds<Pixels>) -> Vec<DrawnRow> {
    let mut rows: Vec<DrawnRow> = Vec::new();
    for (index, bounds) in placed {
        let row = DrawnRow {
            index: *index,
            top: bounds.top() - list.top(),
            height: bounds.size.height,
            entered: false,
        };
        if row.top >= list.size.height {
            continue;
        }
        if rows
            .last()
            .is_some_and(|last| row.index != last.index + 1 || row.top < last.top)
        {
            rows.clear();
        }
        rows.push(row);
    }
    rows
}

/// How far below its place the first of the rows `was`, scrolled by `moved` since, is now, for
/// those that should be on screen.
fn displacement(
    was: &[DrawnRow],
    moved: Pixels,
    now: &[DrawnRow],
    viewport: Pixels,
) -> Option<Pixels> {
    let settled = was.iter().filter(|row| !row.entered);
    let mut expected = settled
        .chain(was.iter().filter(|row| row.entered))
        .map(|row| (row.index, row.top - moved, row.height))
        .filter(|(_, top, height)| *top < viewport && *top + *height > px(0.))
        .peekable();
    let (first, first_top, _) = *expected.peek()?;
    let found = expected.find_map(|(index, top, _)| {
        let now = now.iter().find(|now| now.index == index)?;
        Some(now.top - top)
    });
    // Rows that came in above can be so tall that they push it out of view.
    found.or_else(|| {
        let last = now.last().filter(|last| last.index < first)?;
        Some(last.top + last.height - first_top)
    })
}

/// The list of a [`RowScroller`], which keeps the rows on screen where they were.
struct HeldList {
    list: ListState,
    drawn: Rc<RefCell<Drawn>>,
    row: RenderRow,
    scroller: WeakEntity<RowScrollerState>,
}

impl HeldList {
    /// The list itself, which notes in `placed` where it puts each row.
    fn list(&self, placed: &Placed) -> AnyElement {
        let row = self.row.clone();
        let placed = placed.clone();
        // The list is borrowed while it renders a row, so its count is read before.
        let count = self.list.item_count();
        list(self.list.clone(), move |index, window, cx| {
            let placed = placed.clone();
            div()
                .relative()
                .w_full()
                .when(index == 0, |this| this.pt_2())
                .when(index + 1 == count, |this| this.pb_2())
                .child((row.borrow_mut())(index, window, cx))
                .child(
                    canvas(
                        move |bounds, _, _| placed.borrow_mut().push((index, bounds)),
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
                .into_any_element()
        })
        .size_full()
        .into_any_element()
    }

    /// Lays the list out with the rows of `last` where they were, but for what the reader
    /// scrolled since.
    fn place(
        &self,
        last: &Drawn,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> (AnyElement, Vec<DrawnRow>) {
        let moved = offset(&self.list) - last.offset;
        let holds = !self.list.is_following_tail() && !self.list.is_scrollbar_dragging();
        let placed = Placed::default();
        let mut corrections = 0;
        loop {
            placed.borrow_mut().clear();
            let top = self.list.logical_scroll_top();
            let pass = window.transact(|window| {
                let mut list = self.list(&placed);
                list.layout_as_root(bounds.size.map(AvailableSpace::Definite), window, cx);
                list.prepaint_at(bounds.origin, window, cx);
                let rows = last_pass(&placed.borrow(), bounds);
                // The list moves on its own to show what asks for it, or not to go past its end.
                let list_moved = self.list.logical_scroll_top() != top;
                if !holds
                    || corrections == MAX_CORRECTIONS
                    || self.list.is_following_tail()
                    || (list_moved && !last.replaced)
                {
                    return Ok((list, rows));
                }
                match displacement(&last.rows, moved, &rows, bounds.size.height) {
                    Some(off) if off.abs() > SETTLED => Err(off),
                    _ => Ok((list, rows)),
                }
            });
            match pass {
                Ok(done) => return done,
                Err(off) => {
                    self.list.scroll_by(off);
                    corrections += 1;
                }
            }
        }
    }

    /// Goes where a long turn of the wheel took the list a stretch at a time, as the rows past
    /// those measured are taller or shorter than they count for. Leaves the last stretch to be
    /// laid out.
    fn walk(&self, last: &mut Drawn, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let stretch = OVERDRAW.min(bounds.size.height * 0.75);
        let reached_end = self.list.is_following_tail();
        let mut left = if reached_end {
            self.list.max_offset_for_scrollbar().y - last.offset
        } else {
            offset(&self.list) - last.offset
        };
        if last.rows.is_empty()
            || last.following
            || last.replaced
            || last.width != Some(bounds.size.width)
            || self.list.is_scrollbar_dragging()
            || stretch <= px(0.)
            || left.abs() <= stretch
        {
            return;
        }
        self.list.pause_following_tail();
        self.list.scroll_to(last.top);
        last.offset = offset(&self.list);
        for _ in 0..MAX_STEPS {
            if left.abs() <= stretch {
                break;
            }
            let step = if left > px(0.) { stretch } else { -stretch };
            self.list.scroll_by(step);
            left -= step;
            let rows =
                window.transact(|window| Err::<(), _>(self.place(last, bounds, window, cx).1));
            last.rows = rows.unwrap_err();
            last.offset = offset(&self.list);
        }
        self.list.scroll_by(left);
        if reached_end && self.list.is_scrolled_to_end() == Some(true) {
            self.list.set_follow_mode(FollowMode::Tail);
            self.list.scroll_to_end();
        }
    }
}

impl IntoElement for HeldList {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for HeldList {
    type RequestLayoutState = ();
    type PrepaintState = AnyElement;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        style.min_size.height = px(0.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let rendered = position(&self.list);
        let mut last = std::mem::take(&mut *self.drawn.borrow_mut());
        self.walk(&mut last, bounds, window, cx);
        let moved = offset(&self.list) - last.offset;
        let (list, mut rows) = self.place(&last, bounds, window, cx);

        if let Some(first) = last.rows.first() {
            for row in &mut rows {
                row.entered = row.index < first.index;
            }
        }

        let mut drawn = self.drawn.borrow_mut();
        drawn.width = Some(bounds.size.width);
        // A list laid out at another width forgets every height. Rows added at the end while it is
        // followed are measured as they come, and guessing has the rows near the view measured
        // again, so it waits until the reader leaves the end.
        drawn.unmeasured = last.unmeasured;
        if last.width != drawn.width || (last.unmeasured && !self.list.is_following_tail()) {
            guess_heights(&self.list, &mut drawn);
        }
        drawn.rows = rows;
        drawn.offset = offset(&self.list);
        drawn.top = self.list.logical_scroll_top();
        drawn.following = self.list.is_following_tail();
        if (self.list.is_scrollbar_dragging() && moved.abs() > SETTLED)
            || position(&self.list) != rendered
        {
            let scroller = self.scroller.clone();
            cx.defer(move |cx| {
                scroller.update(cx, |_, cx| cx.notify()).ok();
            });
        }
        list
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        list: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        list.paint(window, cx);
    }
}

/// The rows of a [`RowScrollerState`], with a scrollbar and a button back to the end while the
/// reader is away from it.
#[derive(IntoElement)]
pub struct RowScroller {
    id: ElementId,
    state: Entity<RowScrollerState>,
    row: RenderRow,
    fade: Hsla,
    to_end: SharedString,
}

impl RowScroller {
    /// `row` renders the row at an index. The rows cut at the bottom fade into `fade`, the color
    /// behind the scroller, and `to_end` labels the button back to the end.
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<RowScrollerState>,
        fade: Hsla,
        to_end: impl Into<SharedString>,
        row: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            state,
            row: Rc::new(RefCell::new(row)),
            fade,
            to_end: to_end.into(),
        }
    }
}

impl RenderOnce for RowScroller {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            state,
            row,
            fade,
            to_end,
        } = self;
        let (list, drawn, scrolled_up) = {
            let state = state.read(cx);
            (
                state.list.clone(),
                state.drawn.clone(),
                state.is_scrolled_up(),
            )
        };
        let away = transition(
            (id.clone(), "away-from-end"),
            if scrolled_up { 1. } else { 0. },
            Transition::new(CONTROLS_TRANSITION),
            window,
            cx,
        );
        let scroller = state.downgrade();
        let rows = HeldList {
            list: list.clone(),
            drawn,
            row,
            scroller: scroller.clone(),
        };
        let theme = cx.theme();
        let radius = theme.radius_full();
        let tokens = theme.semantic_tokens().colors;
        let viewport = div()
            .id((id.clone(), "viewport"))
            .role(Role::Log)
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(
                ScrollBounce::new((id.clone(), "bounce"), &list, rows).on_scroll(move |_, cx| {
                    scroller.update(cx, |_, cx| cx.notify()).ok();
                }),
            )
            .when(away > 0., |this| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(rems(3.))
                        .opacity(away)
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(fade.opacity(0.), 0.),
                            linear_color_stop(fade, 1.),
                        )),
                )
            })
            .vertical_scrollbar(&list);
        div()
            .id(id.clone())
            .relative()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .child(viewport)
            .when(away > 0., |this| {
                this.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(rems(0.5 + away * 0.5))
                        .opacity(away)
                        .child(
                            Lane::new().child(
                                div().flex().justify_center().child(
                                    div().debug_selector(|| "jump-to-latest".into()).child(
                                        Button::new((id, "jump-to-latest"))
                                            .secondary()
                                            .icon(IconName::ChevronDown)
                                            .label(to_end)
                                            .rounded(radius)
                                            .border_1()
                                            .border_color(tokens.border)
                                            .bg(tokens.background)
                                            .text_color(tokens.foreground)
                                            .xsmall()
                                            // The chevron's own margin makes its side look wider.
                                            .pl(px(9.))
                                            .pr_3()
                                            .shadow_sm()
                                            .on_click(move |_, _, cx| {
                                                state.update(cx, |state, cx| {
                                                    state.scroll_to_end(cx)
                                                });
                                            })
                                            .when(!scrolled_up, |button| button.disabled(true)),
                                    ),
                                ),
                            ),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{CONTROLS_TRANSITION, Carried, RowScroller, RowScrollerState};
    use crate::components::LaneRoom;
    use gpui_kit::{
        AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
        Pixels, Render, ScrollDelta, ScrollEvent, Styled as _, TestAppContext, VisualTestContext,
        Window, div, point, px,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    const VIEWPORT: Pixels = px(400.);

    /// Rows named by what they show, each as tall as it says.
    type Rows = Rc<RefCell<Vec<(usize, f32)>>>;

    struct Harness {
        state: Entity<RowScrollerState>,
        rows: Rows,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let rows = self.rows.clone();
            div().w(px(300.)).h(VIEWPORT).child(RowScroller::new(
                "rows",
                self.state.clone(),
                gpui_kit::white(),
                "End",
                move |index, _, _| {
                    let (name, height) = rows.borrow()[index];
                    div()
                        .debug_selector(move || format!("row-{name}"))
                        .h(px(height))
                        .w_full()
                        .into_any_element()
                },
            ))
        }
    }

    fn open(
        cx: &mut TestAppContext,
        rows: Vec<(usize, f32)>,
    ) -> (VisualTestContext, Entity<RowScrollerState>, Rows) {
        cx.update(gpui_kit::init);
        let state = cx.new(|_| RowScrollerState::new(rows.len()));
        let rows: Rows = Rc::new(RefCell::new(rows));
        let harness = Harness {
            state: state.clone(),
            rows: rows.clone(),
        };
        let (_, cx) = cx.add_window_view(|_, _| harness);
        let mut cx = cx.clone();
        draw(&mut cx);
        (cx, state, rows)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    }

    fn turn_wheel(cx: &mut VisualTestContext, delta: f32) {
        cx.simulate_event(ScrollEvent {
            position: point(px(100.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
            ..Default::default()
        });
    }

    fn wheel(cx: &mut VisualTestContext, delta: f32) {
        turn_wheel(cx, delta);
        draw(cx);
    }

    fn top_of(cx: &mut VisualTestContext, name: &'static str) -> Pixels {
        cx.debug_bounds(name)
            .unwrap_or_else(|| panic!("{name} is not on screen"))
            .top()
    }

    fn even(count: usize) -> Vec<(usize, f32)> {
        (0..count).map(|name| (name, 100.)).collect()
    }

    #[gpui_kit::test]
    fn a_row_that_changed_out_of_view_comes_in_without_moving_the_rest(cx: &mut TestAppContext) {
        for changed in [700., 10.] {
            let (mut cx, state, rows) = open(cx, even(50));
            cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(20, cx)));
            draw(&mut cx);
            assert_eq!(top_of(&mut cx, "row-20"), px(0.));
            rows.borrow_mut()[19].1 = changed;
            wheel(&mut cx, 30.);
            assert_eq!(top_of(&mut cx, "row-20"), px(30.), "{changed} tall");
            wheel(&mut cx, 30.);
            assert_eq!(top_of(&mut cx, "row-20"), px(60.), "{changed} tall");
        }
    }

    #[gpui_kit::test]
    fn a_row_that_settles_on_its_height_as_it_comes_in_moves_nothing(cx: &mut TestAppContext) {
        let (mut cx, state, rows) = open(cx, even(50));
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(20, cx)));
        draw(&mut cx);
        turn_wheel(&mut cx, 30.);
        assert_eq!(top_of(&mut cx, "row-20"), px(30.));
        rows.borrow_mut()[19].1 = 60.;
        draw(&mut cx);
        assert_eq!(top_of(&mut cx, "row-20"), px(30.));
        rows.borrow_mut()[19].1 = 90.;
        draw(&mut cx);
        assert_eq!(
            top_of(&mut cx, "row-19"),
            px(-30.),
            "from then on it grows down"
        );
    }

    #[gpui_kit::test]
    fn the_button_to_the_end_is_centered_on_the_lane(cx: &mut TestAppContext) {
        let (mut cx, _, _) = open(cx, even(50));
        cx.update(|_, cx| {
            LaneRoom::set(
                LaneRoom {
                    right: px(100.),
                    gutter: px(0.),
                },
                cx,
            )
        });
        wheel(&mut cx, 200.);
        cx.executor().advance_clock(CONTROLS_TRANSITION);
        draw(&mut cx);
        let button = cx.debug_bounds("jump-to-latest").unwrap();
        // The lane is what the paddings of 24 and the room at the right leave of 300.
        assert_eq!(button.center().x, px(100.));
    }

    #[gpui_kit::test]
    fn rows_not_measured_yet_are_scrolled_through(cx: &mut TestAppContext) {
        let (mut cx, state, _) = open(cx, even(200));
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(10, cx)));
        draw(&mut cx);
        wheel(&mut cx, -3_000.);
        assert!(!state.read_with(&cx, |state, _| state.is_following_end()));
        assert_eq!(top_of(&mut cx, "row-40"), px(0.));
    }

    #[gpui_kit::test]
    fn a_long_turn_of_the_wheel_goes_as_far_as_it_says(cx: &mut TestAppContext) {
        let tall = (0..40).map(|name| (name, 900.)).collect();
        let (mut cx, state, _) = open(cx, tall);
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(20, cx)));
        draw(&mut cx);
        wheel(&mut cx, 1_950.);
        assert_eq!(top_of(&mut cx, "row-17"), px(-750.));
        wheel(&mut cx, -1_950.);
        assert_eq!(top_of(&mut cx, "row-20"), px(0.));
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(30, cx)));
        draw(&mut cx);
        wheel(&mut cx, -1_950.);
        assert_eq!(top_of(&mut cx, "row-32"), px(-150.));
    }

    #[gpui_kit::test]
    fn a_long_turn_of_the_wheel_stops_short_of_an_end_not_reached(cx: &mut TestAppContext) {
        let tall = (0..40).map(|name| (name, 900.)).collect();
        let (mut cx, state, _) = open(cx, tall);
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(33, cx)));
        draw(&mut cx);
        wheel(&mut cx, -3_000.);
        state.read_with(&cx, |state, _| {
            assert!(!state.is_following_end());
            assert!(state.top().item_ix < 37, "at row {}", state.top().item_ix);
        });
        for _ in 0..4 {
            wheel(&mut cx, -3_000.);
        }
        assert!(state.read_with(&cx, |state, _| state.is_following_end()));
        assert_eq!(top_of(&mut cx, "row-39"), VIEWPORT - px(908.));
    }

    #[gpui_kit::test]
    fn observers_hear_where_a_long_turn_of_the_wheel_ended(cx: &mut TestAppContext) {
        // Shorter than unmeasured rows count for, it goes past more of them, and taller, it does
        // not reach the end it seemed to.
        for (height, start, delta) in [(20., 150, 1_950.), (900., 33, -3_000.)] {
            let rows = (0..if height < 100. { 200 } else { 40 })
                .map(|name| (name, height))
                .collect();
            let (mut cx, state, _) = open(cx, rows);
            cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(start, cx)));
            draw(&mut cx);
            let position = |state: &RowScrollerState| (state.is_scrolled_up(), state.top().item_ix);
            let heard = Rc::new(RefCell::new(None));
            let _observer = cx.update(|_, cx| {
                let heard = heard.clone();
                cx.observe(&state, move |state, cx| {
                    *heard.borrow_mut() = Some(position(state.read(cx)));
                })
            });
            wheel(&mut cx, delta);
            let ended = state.read_with(&cx, |state, _| position(state));
            assert!(ended.0, "away from the end, at row {}", ended.1);
            assert_eq!(*heard.borrow(), Some(ended), "rows {height} tall");
        }
    }

    #[gpui_kit::test]
    fn the_row_read_stays_when_those_above_it_on_screen_are_replaced(cx: &mut TestAppContext) {
        let (mut cx, state, rows) = open(cx, even(50));
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(20, cx)));
        draw(&mut cx);
        wheel(&mut cx, -50.);
        assert_eq!(top_of(&mut cx, "row-22"), px(150.));
        rows.borrow_mut().splice(15..22, [(100, 20.)]);
        cx.update(|_, cx| state.update(cx, |state, _| state.replace(15..22, 1, |_| None)));
        draw(&mut cx);
        assert_eq!(top_of(&mut cx, "row-22"), px(150.));
    }

    #[gpui_kit::test]
    fn rows_joined_into_one_go_on_where_they_were(cx: &mut TestAppContext) {
        let (mut cx, state, rows) = open(cx, even(50));
        cx.update(|_, cx| state.update(cx, |state, cx| state.scroll_to_row(20, cx)));
        draw(&mut cx);
        wheel(&mut cx, -50.);
        rows.borrow_mut().splice(18..30, [(100, 1_200.)]);
        cx.update(|_, cx| {
            state.update(cx, |state, _| {
                state.replace(18..30, 1, |_| {
                    Some(Carried {
                        row: 18,
                        starts_with: 18,
                    })
                })
            })
        });
        draw(&mut cx);
        assert_eq!(top_of(&mut cx, "row-100"), px(-250.));
    }

    #[gpui_kit::test]
    fn the_end_is_followed_until_the_reader_leaves_it(cx: &mut TestAppContext) {
        let (mut cx, state, rows) = open(cx, even(50));
        let add = |cx: &mut VisualTestContext, name| {
            rows.borrow_mut().push((name, 100.));
            let count = rows.borrow().len();
            cx.update(|_, cx| {
                state.update(cx, |state, _| {
                    state.replace(count - 1..count - 1, 1, |_| None)
                })
            });
            draw(cx);
        };
        add(&mut cx, 60);
        assert_eq!(top_of(&mut cx, "row-60"), VIEWPORT - px(108.));
        wheel(&mut cx, 40.);
        let left = top_of(&mut cx, "row-60");
        add(&mut cx, 61);
        assert_eq!(top_of(&mut cx, "row-60"), left);
        assert!(state.read_with(&cx, |state, _| state.is_scrolled_up()));
        wheel(&mut cx, -1_000.);
        add(&mut cx, 62);
        assert_eq!(top_of(&mut cx, "row-62"), VIEWPORT - px(108.));
    }
}
