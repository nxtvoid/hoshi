use gpui_kit::base::{
    TextSelectionContentKey, TextSelectionEndpoint, TextSelectionEvent, TextSelectionHandle,
    TextSelectionRegistration, TextSelectionRun,
};
use gpui_kit::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

const OFFSET_BITS: u32 = 24;
const MAX_OFFSET: usize = (1 << OFFSET_BITS) - 1;
/// Rows drawn before that are kept on each side of the view, more than the list's own layer keeps.
const KEPT_ROWS: usize = 500;

/// A place in the text of a list's lines, ordered as the lines are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinePoint {
    pub line: u64,
    pub offset: usize,
}

impl LinePoint {
    fn key(self) -> u64 {
        self.line << OFFSET_BITS | self.offset.min(MAX_OFFSET) as u64
    }

    fn of_key(key: u64) -> Self {
        Self {
            line: key >> OFFSET_BITS,
            offset: key as usize & MAX_OFFSET,
        }
    }
}

fn char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// What `selected` takes of `line`, which reads `text`; `None` when the line is not in it.
pub fn selected_in_line(
    selected: &Range<LinePoint>,
    line: u64,
    text: &str,
) -> Option<Range<usize>> {
    if line < selected.start.line || line > selected.end.line {
        return None;
    }
    let start = if line == selected.start.line {
        char_boundary(text, selected.start.offset)
    } else {
        0
    };
    let end = if line == selected.end.line {
        char_boundary(text, selected.end.offset)
    } else {
        text.len()
    };
    Some(start..end.max(start))
}

struct DrawnLine {
    line: u64,
    text: SharedString,
    layout: TextLayout,
    cell: Bounds<Pixels>,
    /// From the top of its row to the top of its text.
    inset: Pixels,
}

#[derive(Default)]
struct Drawn {
    /// By row. The list may show a row again without drawing it, so where a row is comes from
    /// `tops`, and its layout only tells what is inside it.
    lines: BTreeMap<usize, DrawnLine>,
    /// The rows drawn in this frame.
    fresh: Vec<usize>,
    /// Where text can be picked: the list without what covers its top.
    view: Bounds<Pixels>,
    origin: Point<Pixels>,
    /// How far the lines moved since the list was first shown.
    scrolled: Point<Pixels>,
    /// How far they are to move sideways in the next frame.
    sideways: Pixels,
    /// Whether any line is to move sideways in the next frame.
    aside: bool,
    /// The list's own measure of its scroll in the last frame.
    list_offset: Pixels,
    /// Where the rows in view were in the last frame.
    tops: Vec<(usize, Pixels)>,
    /// The ends of the word or line that a double or triple click selected, by where they were
    /// in the content. A drag from it asks for them again, with their line gone from view.
    held: Vec<(Point<Pixels>, u64)>,
    /// How many of those ends are still to be told.
    holding: usize,
    /// Where the last gesture began and where it is.
    marks: Vec<u64>,
    /// The ends in other texts, each with the place it counts as here.
    outside: Vec<(TextSelectionEndpoint, u64)>,
    /// Where the pointer last was with the button down.
    pointer: Option<Point<Pixels>>,
}

impl Drawn {
    /// The place in the text nearest to `position`, in window coordinates, as last drawn.
    fn nearest(&self, position: Point<Pixels>) -> Option<LinePoint> {
        if position.y < self.view.top()
            && let Some(caret) = self.covered_caret(position)
        {
            return Some(caret);
        }
        // Past the view it is the row of text at its edge, as the rest of a long line is not seen.
        let (x, y) = if position.y < self.view.top() {
            (self.view.left(), self.view.top())
        } else if position.y > self.view.bottom() {
            (px(f32::MAX), self.view.bottom() - px(1.))
        } else {
            (position.x, position.y)
        };
        let Some((drawn, top)) = self.shown().take_while(|(_, top)| *top <= y).last() else {
            let (first, _) = self.shown().next()?;
            return Some(LinePoint {
                line: first.line,
                offset: 0,
            });
        };
        let inside = drawn.layout.bounds();
        let offset = if y >= top + inside.size.height {
            drawn.text.len()
        } else {
            drawn.offset_at(point(x, y - top + inside.top()))
        };
        Some(LinePoint {
            line: drawn.line,
            offset,
        })
    }

    /// The caret drawn at exactly `position`: the end of a word is told by the top of its
    /// caret, which is covered when its line shows only in part.
    fn covered_caret(&self, position: Point<Pixels>) -> Option<LinePoint> {
        let (drawn, top) = self
            .shown()
            .take_while(|(_, top)| *top <= position.y)
            .last()?;
        let place = point(position.x, position.y - top + drawn.layout.bounds().top());
        let offset = drawn.offset_at(place);
        let caret = drawn.layout.position_for_index(offset)?;
        let same = |a: Pixels, b: Pixels| (a - b).abs() < px(0.01);
        (same(caret.x, place.x) && same(caret.y, place.y)).then_some(LinePoint {
            line: drawn.line,
            offset,
        })
    }

    fn resolve(&mut self, place: Point<Pixels>) -> Option<u64> {
        if let Some((_, key)) = self.held.iter().find(|(held, _)| *held == place) {
            return Some(*key);
        }
        let position = place + self.origin + self.scrolled;
        let key = self.nearest(position)?.key();
        if self.holding > 0 {
            self.holding -= 1;
            self.held.push((place, key));
        }
        self.marks.truncate(1);
        self.marks.push(key);
        Some(key)
    }

    /// Follows the rows since the last frame, and forgets those far from view. Tells whether
    /// they moved.
    fn follow(&mut self, list: &ListState, bounds: Bounds<Pixels>) -> bool {
        for row in std::mem::take(&mut self.fresh) {
            if let Some(item) = list.bounds_for_item(row)
                && let Some(drawn) = self.lines.get_mut(&row)
            {
                drawn.inset = drawn.layout.bounds().top() - item.top();
            }
        }
        let moved = self
            .tops
            .iter()
            .rev()
            .find_map(|(row, top)| Some(list.bounds_for_item(*row)?.top() - *top));
        let list_offset = list.scroll_px_offset_for_scrollbar().y;
        let moved = moved.unwrap_or_else(|| {
            if self.tops.is_empty() {
                px(0.)
            } else {
                list_offset - self.list_offset
            }
        });
        self.list_offset = list_offset;
        let sideways = std::mem::take(&mut self.sideways);
        let aside = std::mem::take(&mut self.aside);
        self.scrolled += point(sideways, moved);
        let first = list.logical_scroll_top().item_ix;
        self.tops = (first..list.item_count())
            .map_while(|row| {
                let top = list.bounds_for_item(row)?.top();
                (top < bounds.bottom()).then_some((row, top))
            })
            .collect();
        let last = first + self.tops.len();
        if self.lines.len() > self.tops.len() + KEPT_ROWS * 2 {
            self.lines
                .retain(|row, _| *row + KEPT_ROWS >= first && *row <= last + KEPT_ROWS);
        }
        self.settle();
        moved != px(0.) || aside
    }

    /// Corrects what was scrolled by where the word or line held is, if in view: rows not
    /// measured yet make a jump inexact.
    fn settle(&mut self) {
        let Some((place, key)) = self.held.first().copied() else {
            return;
        };
        let held = LinePoint::of_key(key);
        let caret = self
            .shown()
            .find(|(drawn, _)| drawn.line == held.line)
            .and_then(|(drawn, top)| {
                let caret = drawn.layout.position_for_index(held.offset)?;
                Some(caret.y - drawn.layout.bounds().top() + top)
            });
        if let Some(caret) = caret {
            let scrolled = caret - self.origin.y - place.y;
            if (scrolled - self.scrolled.y).abs() > px(0.5) {
                self.scrolled.y = scrolled;
            }
        }
    }

    fn shown(&self) -> impl Iterator<Item = (&DrawnLine, Pixels)> {
        self.tops.iter().filter_map(|(row, top)| {
            let drawn = self.lines.get(row)?;
            Some((drawn, *top + drawn.inset))
        })
    }
}

impl DrawnLine {
    fn offset_at(&self, position: Point<Pixels>) -> usize {
        let offset = match self.layout.index_for_position(position) {
            Ok(offset) => char_boundary(&self.text, offset),
            Err(offset) => return char_boundary(&self.text, offset),
        };
        let Some(character) = self.text[offset..].chars().next() else {
            return offset;
        };
        let next = offset + character.len_utf8();
        let ends = (
            self.layout.position_for_index(offset),
            self.layout.position_for_index(next),
        );
        match ends {
            (Some(start), Some(end))
                if start.y == end.y && position.x > start.x + (end.x - start.x) / 2. =>
            {
                next
            }
            _ => offset,
        }
    }
}

type Seen = (
    Option<TextSelectionContentKey>,
    Option<TextSelectionContentKey>,
    [Option<Point<Pixels>>; 2],
    bool,
);

/// One text selection over the lines of a virtual list. It holds places in the text and not on
/// screen, so it outlives the rows it began in, which the list drops as they leave the view.
///
/// Lines are told apart by a number of up to 40 bits that stays with a line as rows move.
#[derive(Clone)]
pub struct LineSelection {
    list: ListState,
    handle: TextSelectionHandle,
    drawn: Rc<RefCell<Drawn>>,
    changed: Rc<dyn Fn(&mut App)>,
}

impl LineSelection {
    /// `copy` gives the selected text, and `changed` draws the list again.
    pub fn new(
        list: ListState,
        copy: impl Fn(&mut App) -> String + 'static,
        changed: impl Fn(&mut App) + 'static,
        cx: &mut App,
    ) -> Self {
        let handle = TextSelectionHandle::new("", cx);
        let drawn = Rc::new(RefCell::new(Drawn::default()));
        let changed: Rc<dyn Fn(&mut App)> = Rc::new(changed);
        handle.copy_with(copy, cx);
        handle.resolve_content_key_with(
            {
                let drawn = drawn.clone();
                move |place, _| {
                    drawn
                        .borrow_mut()
                        .resolve(place)
                        .map(TextSelectionContentKey::new)
                }
            },
            cx,
        );
        let own = handle.entity_id();
        let mut seen: Option<Seen> = None;
        handle
            .subscribe(
                {
                    let changed = changed.clone();
                    move |event, cx| {
                        let TextSelectionEvent::SelectionChanged(snapshot) = event else {
                            return;
                        };
                        let now = snapshot.map(|snapshot| {
                            let ends = [snapshot.anchor(), snapshot.cursor()];
                            (
                                snapshot.anchor().content_key(),
                                snapshot.cursor().content_key(),
                                ends.map(|end| {
                                    (end.entity_id() != Some(own)).then(|| end.content_point())
                                }),
                                snapshot.is_selecting(),
                            )
                        });
                        if now != seen {
                            seen = now;
                            changed(cx);
                        }
                    }
                },
                cx,
            )
            .detach();
        Self {
            list,
            handle,
            drawn,
            changed,
        }
    }

    /// Forgets where the lines were drawn: the list's rows are others now.
    pub fn rows_changed(&self) {
        let mut drawn = self.drawn.borrow_mut();
        drawn.lines.clear();
        drawn.fresh.clear();
        drawn.tops.clear();
    }

    /// Tells that `lines` are to be drawn moved sideways by `by`. The selection moves along only
    /// when it began in one of them.
    pub fn moved_sideways(&self, lines: Range<u64>, by: Pixels) {
        let mut drawn = self.drawn.borrow_mut();
        drawn.aside = true;
        let held = drawn.held.first().map(|(_, key)| *key);
        let anchor = held.or(drawn.marks.first().copied());
        if anchor.is_some_and(|key| lines.contains(&LinePoint::of_key(key).line)) {
            drawn.sideways += by;
        }
    }

    /// What is selected, with each line's number replaced by its `order` in the list; `None`
    /// also when an end is in a line that has no order any more. An end in another text, such as
    /// one between the lines, counts as the line at its height.
    pub fn selected(
        &self,
        order: impl Fn(u64) -> Option<u64>,
        cx: &App,
    ) -> Option<Range<LinePoint>> {
        let snapshot = self.handle.snapshot(cx)?;
        let points = snapshot.window_points()?;
        let mut drawn = self.drawn.borrow_mut();
        let known = std::mem::take(&mut drawn.outside);
        let mut place = |end: TextSelectionEndpoint, at: Point<Pixels>| {
            let key = if end.entity_id() == Some(self.handle.entity_id()) {
                end.content_key()?.value()
            } else {
                let key = match known.iter().find(|(known, _)| *known == end) {
                    Some((_, key)) => *key,
                    None => drawn.nearest(at)?.key(),
                };
                drawn.outside.push((end, key));
                key
            };
            let place = LinePoint::of_key(key);
            Some(LinePoint {
                line: order(place.line)?,
                ..place
            })
        };
        let anchor = place(snapshot.anchor(), points.anchor());
        let cursor = place(snapshot.cursor(), points.cursor());
        let (anchor, cursor) = (anchor?, cursor?);
        Some(anchor.min(cursor)..anchor.max(cursor))
    }

    /// The lines a selection made or begun is held by.
    pub fn ends(&self) -> Vec<u64> {
        let drawn = self.drawn.borrow();
        let held = drawn.held.iter().map(|(_, key)| *key);
        let outside = drawn.outside.iter().map(|(_, key)| *key);
        (drawn.marks.iter().copied().chain(held).chain(outside))
            .map(|key| LinePoint::of_key(key).line)
            .collect()
    }

    /// Takes part in the window's selection with the lines the list, at `bounds`, has laid out.
    /// `covered` is how much of its top something else covers. `order` places the list among the
    /// window's other texts.
    pub fn register(
        &self,
        bounds: Bounds<Pixels>,
        covered: Pixels,
        order: u64,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        let hitbox = window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.insert_hitbox(bounds, HitboxBehavior::Normal)
        });
        let (registration, moved) = {
            let mut drawn = self.drawn.borrow_mut();
            drawn.origin = bounds.origin;
            let moved = drawn.follow(&self.list, bounds);
            let covered = covered.clamp(px(0.), bounds.size.height);
            drawn.view = Bounds::from_corners(
                point(bounds.left(), bounds.top() + covered),
                bounds.bottom_right(),
            );
            let text = drawn
                .shown()
                .map(|(line, top)| {
                    let height = line.layout.bounds().size.height;
                    Bounds::new(
                        point(line.cell.left(), top),
                        size(line.cell.size.width, height),
                    )
                    .intersect(&drawn.view)
                })
                .collect();
            let registration = TextSelectionRegistration::new(hitbox.clone(), bounds)
                .with_scroll_offset(drawn.scrolled)
                .with_document_order(order)
                .with_text_bounds(text);
            (registration, moved)
        };
        let registration = registration.with_rendered_element(&self.handle, window, cx);
        self.handle.register(registration, window, cx);
        let Some(snapshot) = self
            .handle
            .snapshot(cx)
            .filter(|snapshot| snapshot.is_selecting())
        else {
            return hitbox;
        };
        // A drag that began here stays here while the pointer is over no other text, such as
        // below the window.
        if snapshot.anchor().entity_id() == Some(self.handle.entity_id()) {
            window.capture_pointer(hitbox.id);
        }
        // What is under a pointer that stays still is only known once the rows moved.
        if moved && let Some(position) = self.drawn.borrow().pointer {
            window.defer(cx, move |window, cx| {
                let moved = MouseMoveEvent {
                    position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: window.modifiers(),
                };
                window.dispatch_event(PlatformInput::MouseMove(moved), cx);
            });
        }
        hitbox
    }

    /// Completes [`Self::register`] once the list has painted.
    pub fn paint(&self, hitbox: Hitbox, window: &mut Window, cx: &mut App) {
        let view = self.drawn.borrow().view;
        let runs: Vec<TextSelectionRun> = self
            .drawn
            .borrow()
            .shown()
            .filter(|(line, top)| *top + line.layout.bounds().size.height > view.top())
            .filter(|(line, top)| (line.layout.bounds().top() - *top).abs() < px(1.))
            .map(|(line, _)| {
                let seen = line.cell.intersect(&view);
                TextSelectionRun::new(line.text.clone(), line.layout.clone(), seen)
                    .with_document_order(line.line)
            })
            .collect();
        self.handle.update_runs(&runs, cx);
        // Words are picked from the rows as drawn, and a scroll moves rows without drawing them:
        // the first click has them drawn for the second.
        let drawn = self.drawn.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, _| {
            if phase.capture() {
                let pressed = event.pressed_button == Some(MouseButton::Left);
                drawn.borrow_mut().pointer = pressed.then_some(event.position);
            }
        });
        let drawn = self.drawn.clone();
        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, _| {
            if phase.capture() {
                drawn.borrow_mut().pointer = None;
            }
        });
        let (changed, drawn) = (self.changed.clone(), self.drawn.clone());
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if !phase.capture() || event.button != MouseButton::Left || !hitbox.is_hovered(window) {
                return;
            }
            if event.click_count > 1 || !event.modifiers.shift {
                let mut drawn = drawn.borrow_mut();
                drawn.held.clear();
                drawn.marks.clear();
                drawn.holding = if event.click_count > 1 { 2 } else { 0 };
            }
            drawn.borrow_mut().pointer = Some(event.position);
            if event.click_count == 1 {
                changed(cx);
            }
        });
    }
}

/// A line of a [`LineSelection`], in the row of its list at `row`.
pub struct SelectableLine {
    pub selection: LineSelection,
    pub row: usize,
    pub line: u64,
    pub selected: Option<Range<usize>>,
}

impl SelectableLine {
    /// Draws what is selected of `text` behind it, and tells the selection where it is. Goes in
    /// the same cell as the text, before it.
    pub(super) fn behind(
        self,
        text: SharedString,
        layout: TextLayout,
        color: Hsla,
    ) -> impl IntoElement {
        let drawn_layout = layout.clone();
        canvas(
            move |cell, _, _| {
                let mut drawn = self.selection.drawn.borrow_mut();
                drawn.fresh.push(self.row);
                drawn.lines.insert(
                    self.row,
                    DrawnLine {
                        line: self.line,
                        text,
                        layout: drawn_layout,
                        cell,
                        inset: px(0.),
                    },
                );
            },
            move |_, _, window, _| {
                let Some(range) = self.selected.filter(|range| !range.is_empty()) else {
                    return;
                };
                for quad in selection_quads(&layout, range) {
                    window.paint_quad(fill(quad, color));
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

fn selection_quads(layout: &TextLayout, range: Range<usize>) -> Vec<Bounds<Pixels>> {
    let (Some(start), Some(end)) = (
        layout.position_for_index(range.start),
        layout.position_for_index(range.end),
    ) else {
        return Vec::new();
    };
    let (bounds, height) = (layout.bounds(), layout.line_height());
    if start.y == end.y {
        return vec![Bounds::from_corners(start, point(end.x, end.y + height))];
    }
    vec![
        Bounds::from_corners(start, point(bounds.right(), start.y + height)),
        Bounds::from_corners(
            point(bounds.left(), start.y + height),
            point(bounds.right(), end.y),
        ),
        Bounds::from_corners(point(bounds.left(), end.y), point(end.x, end.y + height)),
    ]
}

#[cfg(test)]
mod tests {
    use super::{LinePoint, selected_in_line};

    #[test]
    fn a_place_survives_its_key() {
        let place = LinePoint {
            line: (1 << 40) - 1,
            offset: 77,
        };
        assert_eq!(LinePoint::of_key(place.key()), place);
    }

    #[test]
    fn the_first_and_last_lines_are_cut_where_the_selection_ends() {
        let at = |line, offset| LinePoint { line, offset };
        let selected = at(2, 3)..at(4, 1);
        assert_eq!(selected_in_line(&selected, 1, "alpha"), None);
        assert_eq!(selected_in_line(&selected, 2, "alpha"), Some(3..5));
        assert_eq!(selected_in_line(&selected, 3, ""), Some(0..0));
        assert_eq!(selected_in_line(&selected, 4, "ñu"), Some(0..0));
        assert_eq!(selected_in_line(&selected, 5, "alpha"), None);
        assert_eq!(selected_in_line(&(at(2, 9)..at(2, 9)), 2, "a"), Some(1..1));
    }
}
