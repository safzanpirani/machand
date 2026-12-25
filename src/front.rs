//! Whether the person's app gets the front back from an app that took it during a request, and which windows count.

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
