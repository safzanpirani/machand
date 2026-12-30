//! Accessibility roles as the names agents already know from Windows, and what each control does.

use winhand_proto::geometry::Rect;
use winhand_proto::tree::{UiNode, norm_role};

/// What one press does to a control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// Its press action.
    Press,
    /// A row or item is selected, as a single click would.
    Select,
    /// Decoration: the press belongs to its parent.
    Parent,
    /// A press means something else here (a caret, a drag, the page).
    None,
}

/// The common name of an accessibility role. Unknown roles keep their own name without `AX`.
#[must_use]
pub fn common_role(role: &str, subrole: &str) -> String {
    let name = match (role, subrole) {
        ("AXRadioButton", "AXTabButton") => "TabItem",
        ("AXCheckBox", "AXSwitch" | "AXToggle") | ("AXSwitch", _) => "CheckBox",
        ("AXRow", "AXOutlineRow") => "TreeItem",
        ("AXTextField" | "AXTextArea" | "AXSearchField" | "AXSecureTextField", _) => "Edit",
        ("AXStaticText", _) => "Text",
        ("AXDisclosureTriangle" | "AXColorWell", _) => "Button",
        ("AXPopUpButton", _) => "PopUpButton",
        ("AXLink", _) => "Hyperlink",
        ("AXRow", _) => "ListItem",
        ("AXOutline", _) => "Tree",
        ("AXTabGroup", _) => "Tab",
        ("AXMenuBarItem", _) => "MenuItem",
        ("AXToolbar", _) => "ToolBar",
        ("AXSheet" | "AXDrawer", _) => "Window",
        ("AXScrollArea" | "AXSplitGroup" | "AXLayoutArea" | "AXLayoutItem", _) => "Pane",
        ("AXIncrementor", _) => "Spinner",
        ("AXWebArea", _) => "Document",
        ("AXProgressIndicator" | "AXBusyIndicator", _) => "ProgressBar",
        ("AXUnknown" | "", _) => "Custom",
        _ => role.strip_prefix("AX").unwrap_or(role),
    };
    name.to_string()
}

#[must_use]
pub fn press_of(role: &str) -> Press {
    match role {
        "Button" | "MenuButton" | "PopUpButton" | "CheckBox" | "RadioButton" | "TabItem"
        | "Hyperlink" | "MenuItem" | "DockItem" => Press::Press,
        "ListItem" | "TreeItem" => Press::Select,
        "Text" | "Image" | "Group" | "Pane" | "Custom" | "Cell" | "Heading" => Press::Parent,
        _ => Press::None,
    }
}

/// Whether a click opens something that takes the keyboard until it closes.
#[must_use]
pub fn opens_menu(role: &str) -> bool {
    matches!(role, "PopUpButton" | "MenuButton" | "MenuItem")
}

/// The class of a field for passwords. Clients keep its value to themselves.
pub const SECURE: &str = "AXSecureTextField";

/// What a field that takes text is: its subrole, else its own role. `None` when the app did not say, so that a client
/// can treat it as a field for passwords.
pub fn field_class(role: &str, own: &str, subrole: Option<&str>) -> Option<String> {
    if own == SECURE {
        return Some(SECURE.into());
    }
    let subrole = subrole.filter(|_| matches!(role, "Edit" | "ComboBox"))?;
    Some(if subrole.is_empty() { own } else { subrole }.to_string())
}

/// Redact before row naming and compact rendering, including for clients that ignore class_name.
pub fn protect_field(role: &str, class: &mut Option<String>, value: &mut Option<String>, secure_input: bool) {
    if !matches!(role, "Edit" | "ComboBox") {
        return;
    }
    if secure_input {
        *class = Some(SECURE.into());
    }
    if class.is_none() || class.as_deref() == Some(SECURE) {
        *value = None;
    }
}

/// Whether a listed control is the one that the client expects behind its token.
pub fn is_expected(role: &str, name: &str, want_role: Option<&str>, want_name: Option<&str>) -> bool {
    want_role.is_none_or(|r| norm_role(r) == norm_role(role)) && want_name.is_none_or(|n| n == name)
}

/// The most steps that a slider or stepper is moved to reach a value.
pub const STEPS: u8 = 40;

/// Whether a stepper cannot get to a value in time. Its first step led from `before` to `now`.
pub fn too_far(before: f64, now: f64, want: f64) -> bool {
    (want - now).abs() > (now - before).abs() * f64::from(STEPS - 1)
}

/// Chrome shows a control outside the part of a page or list that can be seen as a line at the edge, one point thin or less.
pub const fn is_line(width: i32, height: i32) -> bool {
    width <= 1 && height > 1 || height <= 1 && width > 1
}

/// Whether a program is one of those that draw views inside the windows of other apps.
pub fn is_view_service(path: &str) -> bool {
    path.contains(".xpc/Contents/MacOS/") || path.contains(".appex/Contents/MacOS/")
}

/// Whether a group that fills much of the window lists nothing inside. It may be a web view whose page is still to come.
pub fn may_hold_page(nodes: &[UiNode]) -> bool {
    let Some(window) = nodes.first().map(|w| w.rect) else { return false };
    let area = |r: Rect| i64::from(r.width) * i64::from(r.height);
    let empty = |i: usize| nodes.get(i + 1).is_none_or(|next| next.depth <= nodes[i].depth);
    !nodes.iter().any(|n| n.role == "Document")
        && nodes.iter().enumerate().skip(1).any(|(i, n)| n.role == "Group" && 4 * area(n.rect) >= area(window) && empty(i))
}

/// Whether a listing gives an agent next to nothing to work with, as in GTK apps, games and programs that draw their own
/// controls: nothing beside the buttons and the title of the window has a name, or at most two things have one that take up
/// little of a large window. A small dialog, or a window with one text field from edge to edge, says all there is.
pub fn names_nothing(nodes: &[UiNode], title: &str) -> bool {
    let area = |n: &UiNode| i64::from(n.rect.width.max(0)) * i64::from(n.rect.height.max(0));
    let named = |n: &&UiNode| {
        let held = n.value.as_deref().unwrap_or(&n.name);
        n.depth > 0 && (!held.is_empty() && held != title || matches!(n.role.as_str(), "Edit" | "Document"))
            && !(n.role == "Button" && ["Close window", "Zoom window", "Minimize window"].contains(&n.name.as_str()))
    };
    let few: Vec<_> = nodes.iter().filter(named).take(3).collect();
    let window = nodes.first().map_or(0, area);
    let mostly_silent = window >= 600 * 400 && few.iter().map(|n| area(n)).sum::<i64>() * 5 < window;
    few.len() < 3 && (mostly_silent || few.iter().all(|n| matches!(n.role.as_str(), "Group" | "Pane" | "Custom" | "Image")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_window_that_says_nothing_of_its_controls_names_nothing() {
        let node = |role: &str, name: &str, depth| UiNode {
            index: 0, role: role.into(), name: name.into(), value: None, automation_id: None, class_name: None, framework_id: None,
            runtime_id: Vec::new(), rect: Rect::new(0, 0, 10, 10), depth, enabled: true, focused: false, offscreen: false,
            selected: None, toggle_state: None, actions: Vec::new(),
        };
        let bare = vec![node("Window", "Ledger", 0), node("Button", "Close window", 1), node("Text", "Ledger", 1), node("Group", "", 1)];
        let with = |more: &[UiNode]| names_nothing(&[&bare[..], more].concat(), "Ledger");
        assert!(with(&[]));
        assert!(with(&[node("Group", "canvas", 1)]));
        // A small dialog, and a plain text that is still empty.
        assert!(!with(&[node("Text", "The file is saved.", 1), node("Button", "OK", 1)]));
        assert!(!with(&[node("Pane", "", 1), node("Edit", "", 2)]));
        // A search field and a slider in a large window, and nothing about the rest; then one thing more.
        let sized = |role: &str, name: &str, depth, width, height| UiNode { rect: Rect::new(0, 0, width, height), ..node(role, name, depth) };
        let mut drawn = vec![sized("Window", "Editor", 0, 1200, 800), sized("Edit", "", 1, 300, 24), sized("Slider", "Zoom", 1, 200, 20)];
        assert!(names_nothing(&drawn, "Editor"));
        drawn.push(sized("Button", "Import", 1, 60, 20));
        assert!(!names_nothing(&drawn, "Editor"));
        // A large window that is one text field.
        assert!(!names_nothing(&[sized("Window", "Notes", 0, 1200, 800), sized("Edit", "", 1, 1200, 770)], "Notes"));
    }

    #[test]
    fn a_token_that_stands_for_another_control_is_not_the_expected_one() {
        assert!(is_expected("PopUpButton", "Size", None, None));
        assert!(is_expected("PopUpButton", "Size", Some("pop_up_button"), Some("Size")));
        assert!(!is_expected("Button", "Delete", None, Some("Cancel")));
        assert!(!is_expected("Button", "Delete", Some("CheckBox"), Some("Delete")));
    }

    #[test]
    fn a_stepper_goes_as_far_as_its_steps_reach() {
        // A year from the beginning of its range, a font size, and an empty year whose first step is this year.
        assert!(too_far(1.0, 2.0, 2026.0));
        assert!(!too_far(12.0, 13.0, 14.0));
        assert!(!too_far(0.0, 2026.0, 2030.0));
        assert!(!too_far(0.0, 1.0, 40.0));
        assert!(too_far(0.0, 1.0, 41.0));
        assert!(too_far(0.0, -1.0, -41.0));
    }

    #[test]
    fn a_control_as_thin_as_a_line_is_out_of_sight_but_a_hidden_box_is_not() {
        // Rows above and below what a list shows, and a row that hangs out of its left side.
        assert!(is_line(200, 1));
        assert!(is_line(200, 0));
        assert!(is_line(1, 30));
        assert!(!is_line(57, 17));
        // Pages hide the box itself behind a switch that they draw.
        assert!(!is_line(1, 1));
        assert!(!is_line(0, 0));
    }

    #[test]
    fn file_panels_and_settings_panes_are_view_services_and_apps_are_not() {
        assert!(is_view_service("/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService"));
        assert!(is_view_service("/System/Library/ExtensionKit/Extensions/DesktopSettings.appex/Contents/MacOS/DesktopSettings"));
        assert!(!is_view_service("/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder"));
        assert!(!is_view_service("/Applications/Open and Save Panel Service.app/Contents/MacOS/openAndSavePanelService"));
    }

    #[test]
    fn roles_use_the_windows_names_and_unknown_ones_survive() {
        assert_eq!(common_role("AXRadioButton", "AXTabButton"), "TabItem");
        assert_eq!(common_role("AXRadioButton", ""), "RadioButton");
        assert_eq!(common_role("AXTextArea", ""), "Edit");
        assert_eq!(common_role("AXRow", "AXOutlineRow"), "TreeItem");
        assert_eq!(common_role("AXLevelIndicator", ""), "LevelIndicator");
        assert_eq!(common_role("", ""), "Custom");
    }

    #[test]
    fn a_press_selects_rows_and_never_lands_on_a_text_field() {
        assert_eq!(press_of("ListItem"), Press::Select);
        assert_eq!(press_of("Cell"), Press::Parent);
        assert_eq!(press_of("Edit"), Press::None);
        assert_eq!(press_of("Document"), Press::None);
    }

    #[test]
    fn a_field_that_was_not_judged_has_no_class() {
        assert_eq!(field_class("Edit", "AXTextField", Some(SECURE)).as_deref(), Some(SECURE));
        assert_eq!(field_class("Edit", "AXTextArea", Some("")).as_deref(), Some("AXTextArea"));
        assert_eq!(field_class("Edit", "AXTextField", None), None);
        assert_eq!(field_class("Button", "AXButton", Some("")), None);
    }

    #[test]
    fn only_a_judged_non_secure_field_can_supply_a_value_or_row_name() {
        for (own, subrole, secure_input, visible) in [
            (SECURE, Some("AXSearchField"), false, false),
            ("AXTextField", Some(SECURE), false, false),
            ("AXComboBox", None, false, false),
            ("AXTextArea", Some(""), true, false),
            ("AXTextField", None, true, false),
            ("AXTextField", Some(""), false, true),
        ] {
            let role = common_role(own, subrole.unwrap_or_default());
            let mut class = field_class(&role, own, subrole);
            let mut value = Some("example".to_string());
            protect_field(&role, &mut class, &mut value, secure_input);
            assert_eq!(value.is_some(), visible);
            if secure_input || own == SECURE {
                assert_eq!(class.as_deref(), Some(SECURE));
            }
        }
    }

    #[test]
    fn a_large_group_with_nothing_in_it_may_hold_a_page() {
        let node = |index, role: &str, depth, (width, height)| -> UiNode {
            serde_json::from_value(serde_json::json!({
                "index": index, "role": role, "name": "", "depth": depth, "enabled": true, "focused": false, "offscreen": false,
                "rect": {"x": 0, "y": 0, "width": width, "height": height}
            }))
            .unwrap()
        };
        let window = node(0, "Window", 0, (760, 560));
        let (view, button) = (node(1, "Group", 1, (760, 500)), node(2, "Button", 1, (80, 24)));
        assert!(may_hold_page(&[window.clone(), view.clone(), button.clone()]));
        assert!(may_hold_page(&[window.clone(), view.clone()]));
        // A box around controls, a small empty one, and a page that is there.
        assert!(!may_hold_page(&[window.clone(), view.clone(), node(2, "Button", 2, (80, 24))]));
        assert!(!may_hold_page(&[window.clone(), node(1, "Group", 1, (100, 100)), button]));
        assert!(!may_hold_page(&[window, view, node(2, "Document", 2, (760, 500))]));
        assert!(!may_hold_page(&[]));
    }
}
