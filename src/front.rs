//! Whether the person's app gets the front back from an app that took it during a request, and which windows count.

use winhand_proto::geometry::{Point, Rect};
use winhand_proto::protocol::{ActionKind, WindowStateOp};

/// The front is given back at most this often in one request.
pub const MAX_GIVE_BACKS: u8 = 2;

/// What is known when the front app is looked at during a request.
pub struct Look<'a> {
    /// The app the person had in front.
    pub before: Option<i32>,
    /// The app in front now.
    pub now: Option<i32>,
    /// The apps this request uses in the background.
    pub used: &'a [i32],
    /// The person clicked, or pressed a modifier as Command-Tab does, since the last look.
    pub person: bool,
    /// The current step asks for focus.
    pub asks_focus: bool,
    /// How often this request gave the front back already.
    pub given: u8,
}

/// The app to give the front back to: only when an app in use came forward by itself.
pub fn give_back(look: &Look) -> Option<i32> {
    let now = look.now?;
    let before = look.before.filter(|b| *b != now)?;
    let by_itself = look.used.contains(&now) && !look.person && !look.asks_focus;
    (by_itself && look.given < MAX_GIVE_BACKS).then_some(before)
}

/// How often the person's window is put back on top after one act.
pub const MAX_PUT_BACKS: u8 = 8;

/// A window on the screen, listed from front to back: its process, its number, and whether it is an ordinary window.
pub type Stacked = (i32, u32, bool);

/// The windows of the app in front that are above all of `app`. What `app` has over them already is there with the
/// person's knowledge.
pub fn above(stack: &[Stacked], front: i32, app: i32) -> Vec<u32> {
    stack.iter().filter(|w| w.2).take_while(|w| w.0 != app).filter(|w| w.0 == front).map(|w| w.1).collect()
}

/// The windows of the app in front that `app` came over, from front to back. None while one of them is still on top, and
/// none if its windows that were above before are gone from the screen: closed, hidden or on another Space. `were` may
/// name windows of other apps too, which were in front in between.
pub fn covered(stack: &[Stacked], front: i32, app: i32, were: &[u32]) -> Vec<u32> {
    let own = |w: &&Stacked| w.2 && w.0 == front;
    let Some(at) = stack.iter().position(|w| w.2 && w.0 == app) else { return Vec::new() };
    let (over, under) = stack.split_at(at);
    if over.iter().any(|w| own(&w)) || !under.iter().any(|w| own(&w) && were.contains(&w.1)) {
        return Vec::new();
    }
    under.iter().filter(own).map(|w| w.1).collect()
}

/// The point nearest to the wish, at the same height in `wide`, that none of the other windows covers.
pub fn in_the_open(at: Point, wide: Rect, others: &[Rect]) -> Option<Point> {
    let across = (1..16).map(|part| Point::new(wide.x + wide.width * part / 16, at.y));
    let mut points: Vec<Point> = std::iter::once(at).chain(across).collect();
    points.sort_by_key(|p| (p.x - at.x).abs());
    points.into_iter().find(|p| (*p == at || wide.contains(*p)) && !others.iter().any(|r| r.contains(*p)))
}

/// Whether an action asks for its app to come to the front.
pub fn asks_focus(kind: &ActionKind) -> bool {
    matches!(kind, ActionKind::WindowState { state: WindowStateOp::Focus })
}

/// A window on the screen: its process, layer, whether it has no title, width and height.
pub type Shape = (i32, i64, bool, i32, i32);

/// The bubble that macOS lays beside selected text for Writing Tools (53 by 48 points). It is a window of the app, in
/// front of the one with the text, and would be taken for the app's window by everybody who names only the app.
/// Small palettes look the same from outside, so what is in it decides.
pub fn may_be_bubble(window: &Shape, all: &[Shape]) -> bool {
    let (pid, layer, untitled, width, height) = *window;
    untitled && layer == 0 && width <= 80 && height <= 80
        && all.iter().any(|w| w.0 == pid && w.1 == 0 && w.3 > 80 && w.4 > 80)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(now: i32) -> Look<'static> {
        Look { before: Some(1), now: Some(now), used: &[2, 3], person: false, asks_focus: false, given: 0 }
    }

    #[test]
    fn an_app_in_use_that_came_forward_by_itself_gives_the_front_back() {
        assert_eq!(give_back(&look(2)), Some(1));
        assert_eq!(give_back(&Look { given: 1, ..look(3) }), Some(1));
    }

    #[test]
    fn the_front_stays_when_the_person_or_the_request_moved_it() {
        assert_eq!(give_back(&Look { person: true, ..look(2) }), None);
        assert_eq!(give_back(&Look { asks_focus: true, ..look(2) }), None);
        assert_eq!(give_back(&Look { given: MAX_GIVE_BACKS, ..look(2) }), None);
    }

    #[test]
    fn only_apps_in_use_that_were_not_in_front_count() {
        assert_eq!(give_back(&look(4)), None);
        assert_eq!(give_back(&Look { before: Some(2), ..look(2) }), None);
        assert_eq!(give_back(&Look { before: None, ..look(2) }), None);
        assert_eq!(give_back(&Look { now: None, ..look(2) }), None);
    }

    #[test]
    fn the_persons_window_stays_above_an_app_used_behind_it() {
        // A menu bar item of the used app and a window of a third app say nothing about the order.
        let stack = [(2, 20, false), (3, 30, true), (1, 10, true), (1, 11, true), (2, 21, true)];
        assert_eq!(above(&stack, 1, 2), [10, 11]);
        // The person had put that window over their own.
        assert_eq!(above(&stack, 1, 3), [0; 0]);
        // An app that shows no window yet may open one.
        assert_eq!(above(&stack, 1, 4), [10, 11]);
        assert_eq!(above(&stack, 5, 2), [0; 0]);
    }

    #[test]
    fn only_a_window_that_came_over_the_persons_is_put_back() {
        let were = [10, 11];
        let covers = |stack: &[Stacked]| covered(stack, 1, 2, &were);
        assert_eq!(covers(&[(1, 10, true), (1, 11, true), (2, 20, true)]), [0; 0]);
        assert_eq!(covers(&[(2, 20, true), (1, 10, true), (3, 30, true), (1, 11, true)]), [10, 11]);
        // A menu alone covers nothing for good.
        assert_eq!(covers(&[(2, 21, false), (1, 10, true), (2, 20, true)]), [0; 0]);
        // The person's window that is on top now counts, also a new one or another one than before.
        assert_eq!(covers(&[(2, 20, true), (1, 12, true), (1, 10, true)]), [12, 10]);
        assert_eq!(covers(&[(1, 11, true), (2, 20, true), (1, 10, true)]), [0; 0]);
        // They closed the windows that were above, or went to another Space.
        assert_eq!(covers(&[(2, 20, true), (1, 13, true)]), [0; 0]);
        assert_eq!(covers(&[(2, 20, true)]), [0; 0]);
        assert_eq!(covers(&[]), [0; 0]);
        // Another app is in front now, and the window over it was there before.
        assert_eq!(covered(&[(2, 20, true), (3, 30, true), (1, 10, true)], 3, 2, &were), [0; 0]);
    }

    #[test]
    fn a_drop_goes_to_the_nearest_part_that_shows() {
        let (row, at) = (Rect::new(100, 200, 400, 30), Point::new(300, 210));
        assert_eq!(in_the_open(at, row, &[]), Some(at));
        assert_eq!(in_the_open(at, row, &[Rect::new(250, 0, 900, 900)]), Some(Point::new(225, 210)));
        assert_eq!(in_the_open(at, row, &[Rect::new(0, 0, 900, 900)]), None);
        // A point given by itself has no other place to go.
        assert_eq!(in_the_open(at, Rect::new(300, 210, 1, 1), &[Rect::new(250, 0, 900, 900)]), None);
    }

    #[test]
    fn only_the_focus_action_asks_for_focus() {
        assert!(asks_focus(&ActionKind::WindowState { state: WindowStateOp::Focus }));
        assert!(!asks_focus(&ActionKind::WindowState { state: WindowStateOp::Minimize }));
        assert!(!asks_focus(&ActionKind::TypeText { text: "x".into() }));
    }

    #[test]
    fn a_bubble_beside_the_selection_is_not_the_window() {
        let (text, bubble, other) = ((7, 0, false, 586, 488), (7, 0, true, 53, 48), (8, 0, true, 53, 48));
        let all = [bubble, text, other];
        assert!(may_be_bubble(&bubble, &all));
        assert!(!may_be_bubble(&text, &all));
        // All that this app shows.
        assert!(!may_be_bubble(&other, &all));
        // A small window with a name, and a menu.
        assert!(!may_be_bubble(&(7, 0, false, 53, 48), &all));
        assert!(!may_be_bubble(&(7, 101, true, 60, 24), &all));
        // A pop-up list, and a bar as the only other window.
        assert!(!may_be_bubble(&(7, 0, true, 120, 60), &all));
        assert!(!may_be_bubble(&bubble, &[bubble, (7, 0, true, 120, 12)]));
    }
}
