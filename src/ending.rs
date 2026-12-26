//! Which window an act means that closes it or quits its app. Nobody can take that back, so a part of a title that
//! fits several is not enough for it.

use crate::keys::{self, COMMAND, Chord};
use winhand_proto::protocol::{ActionKind, ErrorCode, RpcError, WindowInfo, WindowSelector, WindowStateOp};
use winhand_proto::select::{resolve_window, window_label};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    App,
    Window,
}

/// What an act ends, if anything.
pub fn end_of(kind: &ActionKind) -> Option<End> {
    match kind {
        ActionKind::WindowState { state: WindowStateOp::Close } => Some(End::Window),
        ActionKind::Hotkey { keys } => match keys::chord(keys) {
            Ok(Chord { flags: COMMAND, key: 12 }) => Some(End::App),
            Ok(Chord { flags: COMMAND, key: 13 }) => Some(End::Window),
            _ => None,
        },
        _ => None,
    }
}

/// Leaves only the windows with exactly the title, if there are any: a longer title in front would be picked before them.
/// Without one, refuses when the acts could end something else than what was meant.
pub fn one_meant(windows: &mut Vec<WindowInfo>, selector: &WindowSelector, ends: &[End]) -> Result<(), RpcError> {
    let title = selector.title.as_deref().unwrap_or_default().trim().to_lowercase();
    if ends.is_empty() || title.is_empty() {
        return Ok(());
    }
    let exact = |w: &WindowInfo| w.title.trim().to_lowercase() == title && selector.matches(w);
    if windows.iter().any(exact) {
        windows.retain(exact);
        return Ok(());
    }
    // That nothing matches is told by who asks next.
    let Ok((pick, _)) = resolve_window(windows, selector) else { return Ok(()) };
    let others: Vec<&WindowInfo> = windows.iter().filter(|w| w.hwnd != pick.hwnd && selector.matches(w)).collect();
    // A number above 32 bits stands for an app, not for a window. Apps also keep closed windows as hidden ones.
    let counts = |w: &WindowInfo| w.hwnd >> 32 == 0 && !(w.is_minimized && w.pid == pick.pid && w.title == pick.title);
    let unclear = ends.iter().any(|end| match end {
        End::App => others.iter().any(|w| w.pid != pick.pid),
        End::Window => others.iter().any(|w| counts(w)),
    });
    if !unclear {
        return Ok(());
    }
    Err(RpcError::new(ErrorCode::AmbiguousTarget, format!("{} windows have {title:?} in their title; nothing was closed", others.len() + 1))
        .hint("pass the hwnd of the one you mean, from candidates, or its whole title")
        .candidates(std::iter::once(pick).chain(others).map(window_label).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use winhand_proto::bad_uia::{AccessibilityStrategy, WindowToolkit};
    use winhand_proto::geometry::Rect;

    const BROWSER: u32 = 1;
    const NOTES: u32 = 2;

    fn window(hwnd: u64, pid: u32, title: &str) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid,
            process_name: if pid == NOTES { "Notes" } else { "Browser" }.into(),
            class_name: String::new(),
            title: title.into(),
            rect: Rect::default(),
            visible_rect: Rect::default(),
            is_minimized: false,
            is_foreground: hwnd == 1,
            is_hung: false,
            strategy: AccessibilityStrategy::NativeUia,
            toolkit: WindowToolkit::Win32,
        }
    }

    /// The window that would be closed or quit, or the candidates of the refusal.
    fn meant(windows: &[WindowInfo], title: Option<&str>, process: Option<&str>, end: End) -> Result<u64, Vec<String>> {
        let selector = WindowSelector { title: title.map(Into::into), process: process.map(Into::into) };
        let mut windows = windows.to_vec();
        one_meant(&mut windows, &selector, &[end]).map_err(|e| {
            assert_eq!(e.code, ErrorCode::AmbiguousTarget);
            e.candidates
        })?;
        Ok(resolve_window(&windows, &selector).unwrap().0.hwnd)
    }

    #[test]
    fn a_part_of_a_title_that_fits_several_ends_nothing() {
        let windows = [window(1, BROWSER, "Release notes"), window(2, NOTES, "My notes")];
        for end in [End::App, End::Window] {
            let candidates = ["Release notes (Browser) hwnd=1", "My notes (Notes) hwnd=2"].map(String::from).to_vec();
            assert_eq!(meant(&windows, Some("notes"), None, end), Err(candidates));
            // One match is enough, however short the part.
            assert_eq!(meant(&windows, Some("my"), None, end), Ok(2));
            assert_eq!(meant(&windows, Some("notes"), Some("Notes"), end), Ok(2));
        }
    }

    #[test]
    fn the_exact_title_wins_over_a_longer_one_in_front() {
        let windows = [window(1, BROWSER, "Release notes"), window(2, NOTES, "Notes"), window(3, NOTES, "Notes")];
        assert_eq!(meant(&windows, Some("notes"), None, End::Window), Ok(2));
        assert_eq!(meant(&windows, Some(" Notes "), None, End::App), Ok(2));
    }

    #[test]
    fn what_ends_the_same_thing_is_not_refused() {
        let windows = [window(1, NOTES, "Shopping list"), window(2, NOTES, "Reading list")];
        // Any window of an app quits the same app.
        assert_eq!(meant(&windows, Some("list"), None, End::App), Ok(1));
        assert!(meant(&windows, Some("list"), None, End::Window).is_err());
        // No part of a title was given, so the front window is meant, as ever.
        assert_eq!(meant(&windows, None, Some("Notes"), End::Window), Ok(1));
        // Neither the app itself nor a window it hid is a second window to close.
        let hidden = WindowInfo { is_minimized: true, ..window(2, NOTES, "Shopping list") };
        let windows = [window(1, NOTES, "Shopping list"), hidden, window(1 << 32 | 2, NOTES, "Shopping (menu bar)")];
        assert_eq!(meant(&windows, Some("shopping"), None, End::Window), Ok(1));
    }

    #[test]
    fn only_close_quit_and_close_window_end_something() {
        let end = |kind: serde_json::Value| end_of(&serde_json::from_value(kind).unwrap());
        let keys = |keys: &[&str]| end(serde_json::json!({"action": "hotkey", "keys": keys}));
        assert_eq!(end(serde_json::json!({"action": "window_state", "state": "close"})), Some(End::Window));
        assert_eq!(end(serde_json::json!({"action": "window_state", "state": "minimize"})), None);
        assert_eq!(keys(&["cmd", "q"]), Some(End::App));
        assert_eq!(keys(&["Command+W"]), Some(End::Window));
        assert_eq!(keys(&["cmd", "s"]), None);
        assert_eq!(keys(&["w"]), None);
    }
}
