//! LibreOffice, which needs its own ways, and what it shares with GTK apps such as GnuCash.
//!
//! Learned with LibreOffice 26.8 on macOS 27.2, partly from Hush (https://github.com/OgnjenAdzic28/hush), see
//! THIRD-PARTY-NOTICES.txt:
//! - Its window is named as the one with the keyboard while the app is in the background, but keys come through only after
//!   the app was told that the window is its active one.
//! - A posted click lands where the real pointer is, not where it was aimed.
//! - A cell takes no value from outside. It takes the focus, and the only place that tells at once which cell has it is
//!   the Name Box; `AXFocused` of a cell stays false, and `AXFocusedUIElement` names the cell of before.
//! - A cell shows what is typed only after Return or Tab. Until then the input line shows it.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use winhand_proto::protocol::{ErrorCode, RpcError};

use super::ax::{Ax, AxFailure};
use super::cf::Cf;
use super::engine::{Done, Target, fail, has_keyboard, out_of_time, take_keyboard, typing_error, unconfirmed, wait_for};
use super::{input, screen};
use crate::keys::{COMMAND, Chord, Typing};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kit {
    Office,
    Gtk,
    /// Browsers and other apps on Chromium.
    Chromium,
    Other,
}

/// What an app is built with, told by the libraries in its bundle: names and bundle ids differ between editions.
pub fn kit(pid: i32) -> Kit {
    thread_local!(static KNOWN: RefCell<Vec<(i32, PathBuf, Kit)>> = const { RefCell::new(Vec::new()) });
    let Some(bundle) = screen::bundle_path(pid) else { return Kit::Other };
    KNOWN.with_borrow_mut(|known| {
        if let Some((.., kit)) = known.iter().find(|(p, b, _)| *p == pid && *b == bundle) {
            return *kit;
        }
        let holds = |folder: &str, is: fn(&str) -> bool| {
            std::fs::read_dir(bundle.join(folder)).is_ok_and(|all| all.flatten().any(|f| is(&f.file_name().to_string_lossy())))
        };
        let gtk = |folder: &str| holds(folder, |name| name.starts_with("libgtk-"));
        let kit = if bundle.join("Contents/Frameworks/libvclplug_osxlo.dylib").exists() {
            Kit::Office
        } else if gtk("Contents/Resources/lib") || gtk("Contents/Frameworks") {
            Kit::Gtk
        } else if holds("Contents/Frameworks", |name| name.ends_with(" Framework.framework")) {
            Kit::Chromium
        } else {
            Kit::Other
        };
        known.retain(|(p, ..)| *p != pid);
        known.push((pid, bundle, kit));
        kit
    })
}

const RETURN: Chord = Chord { flags: 0, key: 36 };
const TAB: Chord = Chord { flags: 0, key: 48 };
const ESCAPE: Chord = Chord { flags: 0, key: 53 };
const BACKSPACE: Chord = Chord { flags: 0, key: 51 };
const FORWARD_DELETE: Chord = Chord { flags: 0, key: 117 };
const F2: Chord = Chord { flags: 0, key: 120 };
const PAGE_UP: Chord = Chord { flags: COMMAND, key: 116 };
const PAGE_DOWN: Chord = Chord { flags: COMMAND, key: 121 };
const SELECT_ALL: Chord = Chord { flags: COMMAND, key: 0 };

fn role(el: &Ax) -> String {
    el.text("AXRole").unwrap_or_default()
}

fn value(el: &Ax) -> String {
    el.text("AXValue").unwrap_or_default()
}

/// A cell of a sheet: a text field right inside a table.
pub fn is_cell(el: &Ax) -> bool {
    role(el) == "AXTextField" && el.element("AXParent").is_some_and(|p| role(&p) == "AXTable")
}

pub fn is_sheet_tab(el: &Ax) -> bool {
    el.text("AXSubrole").as_deref() == Some("AXTabButton") && el.element("AXParent").is_some_and(|p| role(&p) == "AXTabGroup")
}

/// The first element below `el` that `is` accepts, without a look into sheets and combo boxes.
fn below(el: &Ax, depth: u8, is: &dyn Fn(&Ax, &str) -> bool) -> Option<Ax> {
    let children = el.elements("AXChildren").unwrap_or_default();
    let mut deeper = Vec::new();
    for child in children {
        let role = role(&child);
        if is(&child, &role) {
            return Some(child);
        }
        if depth > 0 && matches!(role.as_str(), "AXGroup" | "AXToolbar" | "AXSplitGroup") {
            deeper.push(child);
        }
    }
    deeper.iter().find_map(|child| below(child, depth - 1, is))
}

/// The bar above a sheet, which tells where the cell cursor is and what the cell really holds.
#[derive(Clone)]
struct Bar {
    bar: Ax,
    name_box: Ax,
    line: Ax,
}

impl Bar {
    fn of(t: &Target) -> Option<Self> {
        thread_local!(static KNOWN: RefCell<Option<(u64, Bar)>> = const { RefCell::new(None) });
        let known = KNOWN.with_borrow(|k| k.as_ref().filter(|(hwnd, _)| *hwnd == t.hwnd).map(|(_, bar)| bar.clone()));
        if let Some(bar) = known.filter(|bar| role(&bar.line) == "AXTextArea" && role(&bar.name_box) == "AXComboBox") {
            return Some(bar);
        }
        // Told by its shape and not by its name, which is translated: a tool bar with a box and a line of text of its own.
        let found = RefCell::new(None);
        below(&t.root, 4, &|bar, role| {
            if role != "AXToolbar" {
                return false;
            }
            let line = below(bar, 6, &|_, role| role == "AXTextArea");
            let name_box = line.as_ref().and_then(|_| below(bar, 6, &|_, role| role == "AXComboBox"));
            *found.borrow_mut() = name_box.zip(line).map(|(name_box, line)| Bar { bar: bar.clone(), name_box, line });
            found.borrow().is_some()
        });
        let bar = found.into_inner()?;
        KNOWN.set(Some((t.hwnd, bar.clone())));
        Some(bar)
    }

    fn functions(&self) -> Option<Ax> {
        self.bar.elements("AXChildren").unwrap_or_default().into_iter().find(|c| role(c) == "AXMenuButton")
    }

    fn cursor(&self) -> String {
        value(&self.name_box)
    }

    /// An open cell has buttons to accept and to cancel in place of the menu of functions.
    fn closed(&self) -> bool {
        self.functions().is_some()
    }

    /// Whether the Name Box still shows a text that was put there.
    fn asks_for(&self, text: &str) -> bool {
        let inside = || self.name_box.elements("AXChildren").unwrap_or_default();
        value(&self.name_box) == text || inside().iter().any(|c| role(c) == "AXTextArea" && value(c) == text)
    }

    /// Whether the keyboard is in a field of another tool bar, such as the one to find text.
    fn left(&self, t: &Target) -> bool {
        t.app.element("AXFocusedUIElement").is_some_and(|el| {
            el.flag("AXFocused") == Some(true)
                && crate::keys::is_text_field(&role(&el))
                && tool_bar(&el).is_some_and(|bar| bar != self.bar)
        })
    }

    /// The text of the Name Box or of the input line, when it has the keyboard instead of the sheet.
    fn field(&self) -> Option<Ax> {
        let name = self.name_box.elements("AXChildren").unwrap_or_default().into_iter().find(|c| role(c) == "AXTextArea");
        name.filter(|n| n.flag("AXFocused") == Some(true))
    }
}

/// Delete empties the cell with the cursor. The Mac's key of that name is the backspace of others, with which LibreOffice
/// asks in a dialog what to delete. Inside an open cell and in a field it stays what it is.
pub(super) fn delete_key(t: &Target, chord: Chord) -> Chord {
    let closed = |bar: &Bar| bar.closed() && bar.field().is_none() && !bar.left(t);
    if chord == BACKSPACE && Bar::of(t).as_ref().is_some_and(closed) { FORWARD_DELETE } else { chord }
}

fn press(t: &Target, chord: Chord) -> Done<()> {
    if out_of_time() {
        return Err(typing_error("the request ran out of time".into()));
    }
    input::press_keys(t.pid, chord).map_err(typing_error)
}

fn write(t: &Target, text: &str) -> Done<()> {
    let pid = || if out_of_time() { Err("the request ran out of time; some of the text may already have arrived".into()) } else { Ok(t.pid) };
    input::type_text(pid, text, false, Typing::Chunks).map_err(typing_error)
}

/// Put the cell cursor on a cell and see that it got there.
fn go_to(t: &Target, cell: &Ax) -> Done<Option<Bar>> {
    let bar = Bar::of(t);
    // What was put into the Name Box and not confirmed is given up, or a later step would confirm it from this cell.
    let asked = asked_for(t);
    if bar.as_ref().is_some_and(|b| b.field().is_some() || asked.is_some_and(|text| b.asks_for(&text))) {
        take_keyboard(t)?;
        press(t, ESCAPE)?;
    }
    let _ = cell.set("AXFocused", &Cf::bool(true));
    let name = cell.text("AXTitle").unwrap_or_default();
    let there = || match &bar {
        // A cell with a name of its own is shown by that name.
        Some(bar) => bar.cursor() == name,
        None => t.app.element("AXFocusedUIElement").as_ref() == Some(cell),
    };
    if wait_for(400, there) {
        return Ok(bar);
    }
    // A Name Box that is open for typing goes on showing what is typed there. Escape closes it, and does nothing in a sheet.
    take_keyboard(t)?;
    press(t, ESCAPE)?;
    let _ = cell.set("AXFocused", &Cf::bool(true));
    if wait_for(400, there) {
        return Ok(bar);
    }
    Err(RpcError::new(ErrorCode::FocusNotVerified, format!("the cell cursor did not come to {name}; nothing was typed")))
}

pub(super) fn click_cell(t: &Target, cell: &Ax, count: u8) -> Done<(&'static str, String)> {
    go_to(t, cell)?;
    if count > 1 {
        take_keyboard(t)?;
        press(t, F2)?;
    }
    Ok(("ax_focus", format!("the cell cursor is on {:?}{}", cell.text("AXTitle").unwrap_or_default(), if count > 1 { ", which is open for editing" } else { "" })))
}

/// The menu command for the next or the previous sheet. LibreOffice 26.8 crashes about every tenth time it gets the keys for
/// it while a program reads its controls (a DisposedException that nobody catches); by the command it does so less often.
/// It is told by its shortcut, since its name is translated: the two are the only ones with an empty character.
fn sheet_command(t: &Target, next: bool) -> Option<Ax> {
    let wanted = if next { 12 } else { 13 };
    let open = |item: &Ax| -> Vec<Ax> {
        item.elements("AXChildren").unwrap_or_default().iter().filter_map(|menu| menu.elements("AXChildren").ok()).flatten().collect()
    };
    let menus = t.app.element("AXMenuBar")?.elements("AXChildren").ok()?;
    // It is in the menu after the middle, so the search begins at the end.
    menus.iter().skip(1).rev().flat_map(open).flat_map(|sub| open(&sub)).find(|item| {
        item.text("AXMenuItemCmdChar").as_deref() == Some("\0") && item.attr("AXMenuItemCmdModifiers").ok().and_then(|m| m.as_i64()) == Some(wanted)
    })
}

/// The tool bar that an element is in.
fn tool_bar(el: &Ax) -> Option<Ax> {
    std::iter::successors(el.element("AXParent"), |e| e.element("AXParent")).take(8).find(|e| role(e) == "AXToolbar")
}

/// Whether the window shows a spreadsheet. Its bar can be hidden, and tables in texts and dialogs have cells as well.
pub(super) fn in_sheet(t: &Target) -> bool {
    Bar::of(t).is_some() || !sheet_tabs(t).is_empty()
}

/// Go one sheet on, by the menu command or else by the keys.
fn turn(t: &Target, command: Option<&Ax>, chord: Chord) -> Done<()> {
    let Some(item) = command else {
        take_keyboard(t)?;
        return press(t, chord);
    };
    let selected = || sheet_tabs(t).iter().position(|tab| tab.flag("AXSelected") == Some(true));
    let old = selected();
    // The command goes to the window of the app that has the keyboard, which can be another document.
    if !has_keyboard(t) {
        take_keyboard(t)?;
    }
    release(t);
    item.perform("AXPress").map_err(|_| unconfirmed("the change of the sheet"))?;
    // Questions while the old sheet goes away make LibreOffice crash more often.
    std::thread::sleep(Duration::from_millis(250));
    // The cells of the new sheet come a moment after its tab is marked. At the last sheet nothing changes.
    wait_for(300, || selected() != old);
    Ok(())
}

/// Tell the app that it is not the active one, as it was before it got keys. LibreOffice 26.8 crashes when it changes the
/// sheet while it believes that it is active and a program reads its controls (a DisposedException that nobody catches).
/// In the background it never did in 420 changes, so it is active only while keys go to it.
fn release(t: &Target) {
    if screen::front_pid() != Some(t.pid)
        && t.app.flag("AXFrontmost") == Some(true)
        && let Some(window) = t.window()
    {
        input::resign_key(window);
        wait_for(200, || t.app.flag("AXFrontmost") != Some(true));
    }
}

fn sheet_tabs(t: &Target) -> Vec<Ax> {
    below(&t.root, 6, &|_, role| role == "AXTabGroup")
        .and_then(|group| group.elements("AXChildren").ok())
        .unwrap_or_default()
        .into_iter()
        .filter(is_sheet_tab)
        .collect()
}

fn table(t: &Target) -> Option<Ax> {
    below(&t.root, 6, &|_, role| role == "AXTable")
}

/// The keys for the next and the previous sheet, by the command. None: other keys, or no such command.
pub(super) fn sheet_keys(t: &Target, chord: Chord) -> Option<Done<()>> {
    let next = match chord {
        PAGE_DOWN => true,
        PAGE_UP => false,
        _ => return None,
    };
    // In a text document the same keys and the same shortcuts mean something else.
    if sheet_tabs(t).is_empty() {
        return None;
    }
    if had_keys(t.pid) {
        let tabs = sheet_tabs(t);
        // Never by the keys then: they are what LibreOffice crashes at.
        let Some(at) = tabs.iter().position(|tab| tab.flag("AXSelected") == Some(true)) else {
            return Some(Err(unconfirmed("which sheet shows; no other was opened")));
        };
        // At the last sheet the keys do nothing either.
        let Some(tab) = (if next { tabs.get(at + 1) } else { at.checked_sub(1).and_then(|n| tabs.get(n)) }) else { return Some(Ok(())) };
        return Some(show_sheet(t, tab).map(|_| ()));
    }
    let item = sheet_command(t, next)?;
    Some(turn(t, Some(&item), chord))
}

/// The LibreOffice processes that were given keys in the background.
static KEYED: Mutex<Vec<i32>> = Mutex::new(Vec::new());

pub(super) fn gets_keys(pid: i32) {
    let mut keyed = KEYED.lock().unwrap_or_else(PoisonError::into_inner);
    if !keyed.contains(&pid) {
        keyed.push(pid);
    }
}

fn had_keys(pid: i32) -> bool {
    KEYED.lock().unwrap_or_else(PoisonError::into_inner).contains(&pid)
}

/// Choose a sheet in the dialog "Go to Sheet" and confirm it. False: this LibreOffice has no such dialog.
fn by_dialog(t: &Target, name: &str) -> Done<bool> {
    // The command stands first among those for the next and the previous sheet, and like every one that opens a dialog it
    // ends with dots. In a LibreOffice without it something else stands there, which must not be pressed.
    let command = sheet_command(t, true)
        .and_then(|next| next.element("AXParent"))
        .and_then(|menu| menu.elements("AXChildren").ok())
        .and_then(|items| items.into_iter().next())
        .filter(|item| item.text("AXTitle").is_some_and(|title| title.ends_with('…') || title.ends_with("...")));
    let Some(command) = command else { return Ok(false) };
    let failed = |why: &str| {
        RpcError::new(ErrorCode::Timeout, format!("the sheet {name:?} was not opened: {why}. The other ways to it make LibreOffice crash"))
            .retryable(false)
            .hint("save the document, look at the window, and try again")
    };
    // The command goes to the window of the app that has the keyboard, which can be another document.
    take_keyboard(t)?;
    let Ok(before) = t.app.elements("AXWindows") else { return Err(failed("the app does not answer")) };
    if out_of_time() {
        return Err(failed("the request ran out of time"));
    }
    // An app that is slow to answer opens the dialog all the same.
    match command.perform("AXPress") {
        Ok(()) | Err(AxFailure::NoAnswer) => {}
        Err(_) => return Err(failed("its command took no press")),
    }
    // Another document can open at the same moment, and nothing may be pressed in that.
    let opened = || t.app.elements("AXWindows").unwrap_or_default().into_iter().filter(|w| !before.contains(w) && !has_tool_bar(w));
    let entry_in = |w: &Ax| inside(w, 6, &|el, role| role == "AXMenuItem" && el.text("AXTitle").as_deref() == Some(name));
    let mut found = None;
    wait_for(2_100, || {
        found = opened().find_map(|w| entry_in(&w).map(|entry| (w, entry)));
        found.is_some()
    });
    let button = |dialog: &Ax, attribute: &str, title: &str| {
        dialog.element(attribute).or_else(|| inside(dialog, 4, &|el, role| role == "AXButton" && el.text("AXTitle").as_deref() == Some(title)))
    };
    let Some((dialog, entry)) = found else {
        // Whether this is the dialog is not known, so it is only cancelled and never closed.
        if let Some(cancel) = opened().find_map(|w| button(&w, "AXCancelButton", "Cancel")) {
            let _ = cancel.perform("AXPress");
        }
        return Err(failed("its dialog did not come, or does not name the sheet"));
    };
    // The entry takes the selection without saying so. Whether the sheet came is seen by the sheet itself.
    let pressed = entry.set("AXSelected", &Cf::bool(true)).is_ok()
        && button(&dialog, "AXDefaultButton", "OK").is_some_and(|ok| matches!(ok.perform("AXPress"), Ok(()) | Err(AxFailure::NoAnswer)));
    if pressed {
        // Nothing is asked while the old sheet goes away.
        std::thread::sleep(Duration::from_millis(250));
    }
    // The app goes on naming the window for a while after it closed, so the screen is asked.
    let id = dialog.window_id();
    let gone = || id.is_none_or(|id| screen::window(id).is_none_or(|w| !w.on_screen));
    if pressed && wait_for(1_000, gone) {
        return Ok(true);
    }
    if let Some(cancel) = button(&dialog, "AXCancelButton", "Cancel").or_else(|| dialog.element("AXCloseButton")) {
        let _ = cancel.perform("AXPress");
    }
    Err(failed(if wait_for(600, gone) { "its dialog could not be confirmed" } else { "its dialog is still open" }))
}

/// The first element inside `el` that `is` accepts, nearest first.
fn inside(el: &Ax, depth: u8, is: &dyn Fn(&Ax, &str) -> bool) -> Option<Ax> {
    let children = el.elements("AXChildren").unwrap_or_default();
    children.iter().find(|child| is(child, &role(child))).cloned().or_else(|| {
        if depth == 0 { None } else { children.iter().find_map(|child| inside(child, depth - 1, is)) }
    })
}

/// Show another sheet. Its tab takes no press, so the keys for the next and the previous sheet go there.
pub(super) fn show_sheet(t: &Target, tab: &Ax) -> Done<(&'static str, String)> {
    asked_for(t);
    let name = tab.text("AXTitle").unwrap_or_default();
    let tabs: Vec<Ax> = tab.element("AXParent").and_then(|p| p.elements("AXChildren").ok()).unwrap_or_default().into_iter().filter(is_sheet_tab).collect();
    let shown = |tab: &Ax| tab.flag("AXSelected") == Some(true);
    let (Some(to), Some(from)) = (tabs.iter().position(|x| x == tab), tabs.iter().position(shown)) else {
        return Err(unconfirmed(&format!("which sheet shows; {name:?} was not opened")));
    };
    if to == from {
        return Ok(("posted_keys", format!("{name:?} was already the sheet that shows")));
    }
    // LibreOffice 26.8 that was given keys crashes at nearly every change of the sheet by the commands below (6 of 7). When its
    // dialog for going to a sheet was confirmed about a second before, it did not in 280 changes. Why is not known, and
    // cancelling the dialog does not help. The dialog may or may not change the sheet itself, so that is looked at.
    let mut from = from;
    if had_keys(t.pid) {
        let by_dialog = by_dialog(t, &name);
        release(t);
        // Asked also when the dialog left in doubt what came of it: a step by the commands from there would go too far. The
        // tabs are late to tell, so the name of the sheet counts too: it ends with the word on the tab. "Old Q1" ends with
        // "Q1" as well, so the longest name that fits is the one.
        let names: Vec<String> = tabs.iter().filter_map(|tab| tab.text("AXTitle")).collect();
        let named = |title: &str| names.iter().filter(|n| title == n.as_str() || title.ends_with(&format!(" {n}"))).max_by_key(|n| n.len()) == Some(&name);
        let there = || {
            table(t).and_then(|sheet| sheet.text("AXTitle")).is_some_and(|title| named(&title))
                || sheet_tabs(t).iter().any(|tab| shown(tab) && tab.text("AXTitle").as_deref() == Some(name.as_str()))
        };
        if wait_for(1_000, there) {
            return Ok(("ax_press", format!("the sheet {name:?} shows")));
        }
        // Without the dialog the commands below would most likely end LibreOffice and what is not saved in it.
        by_dialog?;
        let Some(now) = tabs.iter().position(shown) else {
            return Err(unconfirmed(&format!("which sheet shows; {name:?} was not opened")));
        };
        from = now;
    }
    let command = sheet_command(t, to > from);
    for _ in 0..to.abs_diff(from) {
        turn(t, command.as_ref(), if to > from { PAGE_DOWN } else { PAGE_UP })?;
    }
    if wait_for(1_000, || shown(tab)) {
        return Ok(("posted_keys", format!("the sheet {name:?} shows")));
    }
    Err(unconfirmed(&format!("that the sheet {name:?} shows")))
}

/// LibreOffice puts other quotation marks in place of the straight ones.
fn plain(text: &str) -> String {
    text.trim_end().replace(['\u{201c}', '\u{201d}', '\u{201e}'], "\"").replace(['\u{2018}', '\u{2019}'], "'")
}

/// Type into the cell that has the cursor. A word of the same column that begins alike is offered while one types, and
/// Return would take it, so it is dropped. `open`: the cell was open for editing, so the text is added to what it holds.
fn enter(t: &Target, bar: Option<&Bar>, text: &str, open: bool) -> Done<()> {
    let before = bar.map(|bar| value(&bar.line)).unwrap_or_default();
    write(t, text)?;
    let Some(bar) = bar else { return Ok(()) };
    let typed = plain(text);
    let arrived = || {
        let now = value(&bar.line);
        if open { now != before && plain(&now).contains(&typed) } else { plain(&now).starts_with(&typed) }
    };
    if !wait_for(600, arrived) {
        return Err(unconfirmed("the typed text"));
    }
    if !open && value(&bar.line).chars().count() > text.chars().count() {
        press(t, FORWARD_DELETE)?;
        wait_for(300, || value(&bar.line).chars().count() <= text.chars().count());
    }
    Ok(())
}

/// Whether a cell shows what was typed into it. A leading ' marks text and does not show; a formula shows its result.
fn shows(cell: &Ax, text: &str) -> bool {
    value(cell) == text.strip_prefix('\'').unwrap_or(text)
}

/// Give a cell a value: the cursor goes there, the value is typed and Return takes it.
pub(super) fn fill(t: &Target, cell: &Ax, text: &str) -> Done<String> {
    let done = fill_in(t, cell, text);
    release(t);
    done
}

fn fill_in(t: &Target, cell: &Ax, text: &str) -> Done<String> {
    if text.contains(['\n', '\t']) {
        return fail(ErrorCode::InvalidRequest, "a cell takes one line; type the text instead, where Tab and Return go to the next cell");
    }
    let name = cell.text("AXTitle").unwrap_or_default();
    let bar = go_to(t, cell)?;
    let held = bar.as_ref().map(|b| value(&b.line)).unwrap_or_default();
    let before = value(cell);
    take_keyboard(t)?;
    if text.is_empty() {
        press(t, FORWARD_DELETE)?;
        return if wait_for(600, || value(cell).is_empty()) { Ok(format!("cleared {name}")) } else { Err(unconfirmed(&format!("that {name} is empty"))) };
    }
    let was = if held.starts_with('=') { format!("; it held the formula {held} before") } else { String::new() };
    // A cell that is left open would take the next step's keys as well.
    let give_up = |e| {
        let _ = press(t, ESCAPE);
        e
    };
    enter(t, bar.as_ref(), text, false).map_err(give_up)?;
    press(t, RETURN)?;
    if text.starts_with('=') {
        // A formula with a mistake stays open under a question about it.
        if !wait_for(300, || value(cell) != before) && bar.as_ref().is_some_and(|b| !wait_for(300, || b.closed())) {
            return Err(unconfirmed(&format!("that {name} took the formula; a dialog may ask about it")));
        }
        return Ok(format!("set {name} to a formula, which shows {:?}{was}", value(cell)));
    }
    if wait_for(500, || shows(cell, text)) {
        return Ok(format!("set {name}{was}"));
    }
    // What looks like a number or a time in a cell of text was kept as text by a leading ', and is again.
    if held.starts_with('\'') && !text.starts_with('\'') {
        let quoted = format!("'{text}");
        let bar = go_to(t, cell)?;
        enter(t, bar.as_ref(), &quoted, false).map_err(give_up)?;
        press(t, RETURN)?;
        if wait_for(500, || shows(cell, text)) {
            return Ok(format!("set {name}, as text like before{was}"));
        }
    }
    let now = value(cell);
    // What a cell shows is rounded, so when that is the same as before, only its content tells whether it took the value.
    let refused = now == before && text != held
        && !go_to(t, cell).ok().flatten().is_some_and(|bar| wait_for(200, || value(&bar.line) != held));
    if now.is_empty() || now == held || refused {
        return Err(unconfirmed(&format!("the value of {name}, which shows {now:?}")));
    }
    Ok(format!("set {name}, which shows it as {now:?}; a leading ' keeps it as written{was}"))
}

/// Type where the cell cursor is, or into `cell`. Tab and Return take what was typed and go to the next cell, as for a person.
/// None: the keyboard is not in a sheet.
pub(super) fn type_text(t: &Target, cell: Option<&Ax>, text: &str, submit: bool) -> Done<Option<String>> {
    let bar = match cell {
        Some(cell) => go_to(t, cell)?,
        None => Bar::of(t),
    };
    take_keyboard(t)?;
    let Some(bar) = bar else { return Ok(None) };
    if cell.is_none() && (bar.field().is_some() || bar.left(t)) {
        return Ok(None);
    }
    let cells = table(t).and_then(|t| t.elements("AXChildren").ok()).unwrap_or_default();
    let cell_named = |name: &str| cells.iter().find(|c| c.text("AXTitle").as_deref() == Some(name));
    let whole = if submit { format!("{text}\n") } else { text.to_string() }.replace("\r\n", "\n");
    let mut done: Vec<String> = Vec::new();
    let mut rest = whole.as_str();
    // A cell that was opened before is added to, up to the first Return or Tab.
    let mut open = cell.is_none() && !bar.closed();
    while !rest.is_empty() {
        let end = rest.find(['\n', '\t']);
        let (part, key) = (&rest[..end.unwrap_or(rest.len())], end.map(|at| if rest[at..].starts_with('\t') { TAB } else { RETURN }));
        rest = end.map_or("", |at| &rest[at + 1..]);
        let name = bar.cursor();
        // Only while the cell is closed does the line show what it holds, and typing takes its place.
        let into = if part.is_empty() { None } else { cell_named(&name) };
        if !part.is_empty() {
            enter(t, Some(&bar), part, open)?;
        }
        let Some(key) = key else {
            done.push(format!("{name}, which takes it with Return or Tab"));
            break;
        };
        press(t, key)?;
        open = false;
        // The last row or column keeps the cursor.
        wait_for(300, || bar.cursor() != name);
        if part.is_empty() {
            continue;
        }
        let shown = into.filter(|_| !part.starts_with('=')).filter(|cell| !wait_for(400, || shows(cell, part))).map(value);
        done.push(match shown {
            Some(now) if now.is_empty() => return Err(unconfirmed(&format!("the text typed into {name}, which is empty"))),
            Some(now) => format!("{name}, which shows {now:?}"),
            None => name,
        });
    }
    if done.is_empty() {
        return Ok(Some(format!("moved to {}", bar.cursor())));
    }
    Ok(Some(format!("typed into {}", done.join("; "))))
}

/// Type into an app that names no controls, so that nothing can be read back.
pub(super) fn type_blind(t: &Target, text: &str, submit: bool) -> Done<()> {
    take_keyboard(t)?;
    write(t, text)?;
    if submit { press(t, RETURN) } else { Ok(()) }
}

/// Return, wherever the keyboard is.
pub(super) fn submit(t: &Target) -> Done<()> {
    take_keyboard(t)?;
    press(t, RETURN)
}

/// The window whose Name Box holds an address that `set` put there and that nobody has confirmed yet, and the address.
static ASKED_FOR: Mutex<Option<(u64, String)>> = Mutex::new(None);

/// Take the address that waits in the Name Box of a window.
fn asked_for(t: &Target) -> Option<String> {
    ASKED_FOR.lock().unwrap_or_else(PoisonError::into_inner).take().filter(|(hwnd, _)| *hwnd == t.hwnd).map(|(_, text)| text)
}

/// An address was put into the Name Box, and something else than Return follows: it is meant for the cells there, so the
/// cursor goes to them first. `confirms`: the step is what ends the entry.
pub(super) fn go_where_asked(t: &Target, confirms: bool) -> Done<()> {
    let asked = asked_for(t);
    // Once the box shows something else the cursor has moved on, and Return would put it one cell further.
    if !confirms && asked.is_some_and(|text| Bar::of(t).is_some_and(|bar| bar.asks_for(&text))) {
        take_keyboard(t)?;
        press(t, RETURN)?;
        std::thread::sleep(Duration::from_millis(60));
    }
    Ok(())
}

/// Whether the window is a document's and not a dialog.
fn is_document(t: &Target) -> bool {
    has_tool_bar(&t.root)
}

fn has_tool_bar(window: &Ax) -> bool {
    below(window, 4, &|_, role| role == "AXToolbar").is_some()
}

/// Whether a field can be typed over. The text of a document cannot: to select all there means all of the document.
pub(super) fn is_field(t: &Target, el: &Ax) -> bool {
    Bar::of(t).is_some() || tool_bar(el).is_some() || !is_document(t)
}

/// Any other field takes no value from outside either; it is typed over as a person does it.
pub(super) fn type_over(t: &Target, el: &Ax, text: &str) -> Done<()> {
    asked_for(t);
    let inner = el.elements("AXChildren").unwrap_or_default().into_iter().find(|c| matches!(role(c).as_str(), "AXTextArea" | "AXTextField"));
    let field = inner.as_ref().unwrap_or(el);
    let bar = Bar::of(t);
    let document = is_document(t);
    if text.is_empty() && value(field).is_empty() {
        return Ok(());
    }
    take_keyboard(t)?;
    let _ = field.set("AXFocused", &Cf::bool(true));
    // The field of a sheet's window does not say that it has the keyboard. If it has not, the text lands in a cell that is
    // open for editing, and Escape below takes it back. In a text document it would take the place of the whole text.
    let has_it = || field.flag("AXFocused") == Some(true) || t.app.element("AXFocusedUIElement").is_some_and(|now| now == *field || now == *el);
    if document && bar.is_none() && !wait_for(300, has_it) {
        return fail(ErrorCode::FocusNotVerified, "the field did not take the keyboard; nothing was typed");
    }
    press(t, SELECT_ALL)?;
    if !text.is_empty() {
        write(t, text)?;
    } else if document {
        // Delete would empty every cell if the sheet had the keyboard. A space shows first where the keys go.
        write(t, " ")?;
        if !wait_for(600, || value(field) == " ") {
            let _ = press(t, ESCAPE);
            return Err(unconfirmed("that the field is empty"));
        }
        press(t, BACKSPACE)?;
    } else {
        press(t, FORWARD_DELETE)?;
    }
    if wait_for(600, || value(field) == text) {
        let named = |bar: &Bar| bar.name_box == *el || bar.name_box.elements("AXChildren").is_ok_and(|c| c.contains(field));
        if !text.is_empty() && bar.as_ref().is_some_and(named) {
            *ASKED_FOR.lock().unwrap_or_else(PoisonError::into_inner) = Some((t.hwnd, text.to_string()));
        }
        return Ok(());
    }
    let _ = press(t, ESCAPE);
    std::thread::sleep(Duration::from_millis(20));
    Err(unconfirmed("the typed text"))
}
