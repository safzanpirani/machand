//! Reads windows into listings and acts on their controls through accessibility, in the background.

use super::ax::{Ax, AxFailure, CGPoint, Fields, Watcher};
use super::cf::Cf;
use super::{input, keyboard, office, order, read, screen};
use crate::ending::{End, one_meant};
use crate::{boxes, front, keys, reading};
use crate::roles::{self, Press, common_role, opens_menu, press_of};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use winhand_proto::bad_uia::{AccessibilityStrategy, WindowToolkit};
use winhand_proto::geometry::{Point, Rect};
use winhand_proto::protocol::*;
use winhand_proto::select::{name_candidates, resolve_window};
use winhand_proto::tree::*;

/// Set in a window number that stands for an app's menu bar item instead of a window.
const MENU_BAR: u64 = 1 << 32;
/// How long a press waits for its app. A handler that opens a menu or dialog often never returns.
const PRESS_WAIT: Duration = Duration::from_millis(1_500);
/// How long a page that was never read before may take to build its accessibility tree. Meanwhile a
/// checkbox has no state and a slider no range.
const PAGE_WAIT: u64 = 3_000;
/// More children than this are asked for as a group which of them show. Asking each of thousands takes seconds.
const LONG: usize = 200;
/// Browsers that build web accessibility only after `AXEnhancedUserInterface` is set.
const BROWSERS: [&str; 12] = [
    "Google Chrome", "Chromium", "Brave Browser", "Microsoft Edge", "Arc", "Vivaldi", "Opera",
    "Helium", "Google Chrome Canary", "Google Chrome Beta", "Google Chrome Dev", "Google Chrome for Testing",
];

pub(super) type Done<T> = Result<T, RpcError>;

pub(super) fn fail<T>(code: ErrorCode, message: impl Into<String>) -> Done<T> {
    Err(RpcError::new(code, message))
}

fn read_error(e: AxFailure) -> RpcError {
    match e {
        AxFailure::NoAnswer => RpcError::new(ErrorCode::ProviderHung, "the app is not answering accessibility")
            .hint("it may be busy or have a menu open: capture the window, or press esc in it"),
        AxFailure::Gone => RpcError::new(ErrorCode::NotFound, "the window closed while it was read"),
        other => RpcError::new(ErrorCode::Internal, other.to_string()),
    }
}

/// A window (or menu bar item) and the elements that lead into it.
pub(super) struct Target {
    pub(super) hwnd: u64,
    pub(super) pid: i32,
    pub(super) app: Ax,
    pub(super) root: Ax,
    name: String,
    title: String,
    rect: Rect,
}

impl Target {
    pub(super) fn window(&self) -> Option<u32> {
        u32::try_from(self.hwnd).ok()
    }

    fn spot(&self, at: Point) -> Done<input::Spot> {
        let window = self.window().ok_or_else(|| {
            RpcError::new(ErrorCode::Unsupported, "a menu bar item takes presses, not clicks at a point")
        })?;
        if !self.rect.contains(at) || screen::window(window).is_none_or(|w| w.pid != self.pid || w.rect != self.rect) {
            return fail(ErrorCode::StaleCapture, "the point is no longer inside the same window; read it again");
        }
        Ok(input::Spot {
            pid: self.pid,
            window,
            screen: CGPoint { x: f64::from(at.x), y: f64::from(at.y) },
            inside: CGPoint { x: f64::from(at.x - self.rect.x), y: f64::from(at.y - self.rect.y) },
        })
    }
}

/// What appeared or came forward while a control was pressed.
/// The window an act opened last, and when.
static OPENED: Mutex<Option<(u32, Instant)>> = Mutex::new(None);

/// Browsers ignore presses on a dialog in its first half second, so that nobody confirms it by accident.
fn let_settle(hwnd: u64) {
    let opened = *OPENED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((id, at)) = opened
        && u64::from(id) == hwnd
    {
        std::thread::sleep(Duration::from_millis(650).saturating_sub(at.elapsed()));
    }
}

/// How long an app may take to list its windows before it counts as frozen.
const LIST_WAIT: Duration = Duration::from_millis(500);

/// The accessibility windows of the apps in one look. Each app is asked once, so a frozen one with many windows costs one wait.
type Asked = HashMap<i32, Vec<Ax>>;

fn ax_window(w: &screen::Win, asked: &mut Asked) -> Option<Ax> {
    let windows = asked.entry(w.pid).or_insert_with(|| {
        let app = Ax::app(w.pid);
        app.set_timeout(LIST_WAIT);
        app.elements("AXWindows").unwrap_or_default()
    });
    windows.iter().find(|a| a.window_id() == Some(w.id)).cloned()
}

/// The bubble beside a selection is no window that somebody means by the name of its app.
fn leave_out_bubbles(windows: &mut Vec<screen::Win>, asked: &mut Asked) {
    let shapes: Vec<_> = windows.iter().map(|w| (w.pid, w.layer, w.title.is_empty(), w.rect.width, w.rect.height)).collect();
    let mut each = shapes.iter();
    windows.retain(|w| !(each.next().is_some_and(|shape| front::may_be_bubble(shape, &shapes)) && offers_writing_tools(w, asked)));
}

/// Whether the button of Writing Tools is all that a window has. Its internal name is the same in every language.
fn offers_writing_tools(w: &screen::Win, asked: &mut Asked) -> bool {
    let inside = ax_window(w, asked).and_then(|a| a.elements("AXChildren").ok()).unwrap_or_default();
    inside.iter().any(|el| ["AXIdentifier", "AXTitle", "AXDescription"].iter().any(|name| el.text(name).as_deref() == Some("affordance")))
}

#[derive(Clone)]
struct Watch {
    pid: i32,
    before: HashSet<u32>,
}

impl Watch {
    fn new(pid: i32) -> Self {
        Self { pid, before: screen::windows(false).iter().map(|w| w.id).collect() }
    }

    fn opened(&self) -> Option<String> {
        let mut windows = screen::windows(false);
        windows.retain(|w| w.pid == self.pid);
        leave_out_bubbles(&mut windows, &mut Asked::new());
        let new = windows.into_iter().find(|w| !self.before.contains(&w.id) && w.rect.width > 20)?;
        *OPENED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((new.id, Instant::now()));
        // Menus are drawn in the pop-up layers.
        Some(if new.layer >= 101 {
            "opened a menu".into()
        } else {
            format!("opened {:?} hwnd {}", new.title, new.id)
        })
    }

    /// Everything worth adding to a receipt. The person's app goes back in front.
    fn report(&self, wait: Duration) -> String {
        // A wait follows in the same request, so what opens is seen then.
        let later = LATER.with_borrow(Option::is_some);
        let wait = if later { Duration::ZERO } else { wait };
        let until = Instant::now() + wait;
        let mut opened = self.opened();
        while opened.is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            opened = self.opened();
        }
        if later && opened.is_none() {
            LATER.set(Some(Some(self.clone())));
        }
        let mut text = opened.map_or(String::new(), |o| format!("; {o}"));
        match front_look() {
            Some(true) => text.push_str("; the app came to the front by itself, and the person's app was put back"),
            Some(false) => text.push_str("; the app came to the front by itself"),
            None => {}
        }
        text
    }
}

thread_local! {
    /// Set while one request also waits for its steps: the last step that has not opened anything yet.
    static LATER: RefCell<Option<Option<Watch>>> = const { RefCell::new(None) };
}

/// Whether steps leave it to a later `settle` of the same request to see what they opened.
pub fn leave_opened(later: bool) {
    LATER.set(later.then_some(None));
}

/// Waits for the first reaction to the steps before it, at most `first`, and then until nothing has happened for `quiet`.
/// `events` counts what the watched app announced since before those steps, `caret` the moves of a cursor or selection.
pub fn settle(watcher: Option<&Watcher>, [events, caret]: [&std::cell::Cell<u64>; 2], first: Duration, quiet: Duration, limit: Duration) -> serde_json::Value {
    let start = Instant::now();
    let (mut last, mut since, mut reacted) = (0, start, None);
    let reason = loop {
        let now = Instant::now();
        if events.get() + caret.get() != last {
            last = events.get() + caret.get();
            since = now;
            reacted.get_or_insert(now - start);
        }
        if reacted.is_none() && now - start >= first {
            break if watcher.is_some() { "no_reaction" } else { "not_watched" };
        }
        if reacted.is_some() && now - since >= quiet {
            break "quiet";
        }
        if now - start >= limit {
            break "limit";
        }
        let next = if reacted.is_some() { since + quiet } else { start + first }.min(start + limit);
        match watcher {
            Some(watcher) => watcher.wait(next),
            None => std::thread::sleep(next.saturating_duration_since(now)),
        }
    };
    let opened = LATER.with_borrow_mut(|l| l.as_mut().and_then(Option::take)).and_then(|w| w.opened());
    front_look();
    serde_json::json!({
        "kind": "settle", "satisfied": matches!(reason, "quiet" | "no_reaction"), "wake_reason": reason, "events_seen": events.get(),
        "only_caret": events.get() == 0 && caret.get() > 0, "first_event_ms": reacted.map(|t| t.as_millis() as u64), "opened": opened,
    })
}

/// The front app during one request: the person's app, the apps the request uses, how often the
/// front was given back, and when it was last looked at.
struct Front {
    /// When the request runs out.
    deadline: Instant,
    person: Option<i32>,
    used: Vec<i32>,
    given: u8,
    asks_focus: bool,
    since: Instant,
    /// The finds whose window was not read whole, by window and epoch.
    partial: Vec<(u64, u32)>,
}

/// The app a request was last asked to bring to the front, and when.
static FOCUSED: Mutex<Option<(i32, Instant)>> = Mutex::new(None);
/// How long an app may take to come forward after a click, a shortcut or a request.
const SWITCH: Duration = Duration::from_millis(500);

thread_local! {
    /// A request runs on one thread from start to end.
    static FRONT: RefCell<Option<Front>> = const { RefCell::new(None) };
}

/// Start a request: the app in front now is the person's.
pub fn front_begin(deadline: Instant) {
    let person = screen::front_pid();
    FRONT.set(Some(Front { deadline, person, used: Vec::new(), given: 0, asks_focus: false, since: Instant::now(), partial: Vec::new() }));
}

/// The finds since the last call whose window was not read whole. The shared format has no place for that in their answer.
pub fn partial_finds() -> Vec<(u64, u32)> {
    FRONT.with_borrow_mut(|f| f.as_mut().map(|f| std::mem::take(&mut f.partial))).unwrap_or_default()
}

/// Start a step. A step that asks for focus may bring its app forward.
pub fn front_step(asks_focus: bool) {
    FRONT.with_borrow_mut(|f| f.iter_mut().for_each(|f| f.asks_focus = asks_focus));
}

/// An app this request uses in the background.
fn front_use(pid: i32) {
    if FRONT.with_borrow(|f| f.as_ref().is_some_and(|f| !f.asks_focus)) {
        order::keep_below(pid, deadline());
    }
    FRONT.with_borrow_mut(|f| f.iter_mut().filter(|f| !f.used.contains(&pid)).for_each(|f| f.used.push(pid)));
}

/// The act that used apps in the background is over.
fn front_used() {
    FRONT.with_borrow(|f| f.iter().for_each(|f| order::acted(&f.used)));
}

/// Look at the front app. When an app in use came forward by itself, the person's app goes back in
/// front, at most twice per request. Some(true) if it was put back, Some(false) if it was not.
pub fn front_look() -> Option<bool> {
    FRONT.with_borrow_mut(|f| {
        let f = f.as_mut()?;
        let now = screen::front_pid();
        // An app takes a moment to come forward after the click that calls it.
        let person = input::person_acted(f.since.elapsed() + SWITCH);
        // Another request may have been asked to bring this app forward meanwhile.
        let asks_focus = f.asks_focus
            || FOCUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some_and(|(pid, at)| Some(pid) == now && at + SWITCH >= f.since);
        let look = front::Look { before: f.person, now, used: &f.used, person, asks_focus, given: f.given };
        let back = front::give_back(&look);
        f.since = Instant::now();
        if let Some(back) = back {
            f.given += 1;
            let there = || screen::front_pid() == Some(back);
            // The window that had the keyboard, which can be a dialog or a panel over the frontmost one.
            let app = Ax::app(back);
            app.set_timeout(Duration::from_millis(200));
            let key = app.element("AXFocusedWindow").and_then(|w| w.window_id());
            let window = screen::windows(false).into_iter().find(|w| w.pid == back && key.map_or(w.ordinary(), |key| w.id == key));
            let quick = window.is_some_and(|w| input::to_front(w.id)) && wait_for(150, there);
            return Some(quick || screen::activate(back) && wait_for(300, there));
        }
        let by_itself = now != f.person && now.is_some_and(|p| f.used.contains(&p)) && !person && !asks_focus;
        // Whatever is in front now and stays there is the person's app from here on.
        f.person = now;
        by_itself.then_some(false)
    })
}

/// A live element and the name it had by itself when it was listed.
struct Listed {
    el: Ax,
    own_name: String,
    /// The row that supplied an otherwise unnamed control's label.
    named_by: Option<usize>,
}

pub struct Engine {
    ledger: ElementLedger,
    /// The live elements of recent listings, by window and epoch.
    elements: VecDeque<(u64, u32, Vec<Listed>)>,
    /// Apps whose web accessibility was switched on.
    web: HashSet<i32>,
    menu_apps: Option<(Instant, Vec<(i32, String)>)>,
}

/// How long a display that fell asleep during a request may take to wake.
const WAKE: Duration = Duration::from_secs(2);

/// Wake a sleeping display, and refuse when the Mac is locked. Tells whether there was anything to wait for.
pub fn awake(deadline: Instant) -> Done<bool> {
    let waited = screen::wake(deadline);
    if waited && screen::locked() {
        return Err(RpcError::new(ErrorCode::Unsupported, "this Mac is locked, so apps cannot be read or driven")
            .hint("ask the person to unlock it"));
    }
    Ok(waited)
}

/// When the request of this thread runs out.
fn deadline() -> Instant {
    FRONT.with_borrow(|f| f.as_ref().map_or_else(Instant::now, |f| f.deadline))
}

/// Refuse once the request ran out. Nobody waits for the answer any more, so an act must not follow either.
fn in_time() -> Done<()> {
    if Instant::now() < deadline() {
        return Ok(());
    }
    Err(RpcError::new(ErrorCode::Timeout, "request expired while the window was read; nothing was done")
        .hint("the app answers slowly: allow more time (deadline_ms), or observe fewer max_nodes"))
}

/// Everything a name can refer to, including controls scrolled out of view.
fn whole(hwnd: u64) -> ObserveRequest {
    ObserveRequest { max_nodes: 5_000, max_depth: 64, include_offscreen: true, ..ObserveRequest::for_hwnd(hwnd) }
}

impl Engine {
    pub fn new() -> Self {
        Self { ledger: ElementLedger::new(8), elements: VecDeque::new(), web: HashSet::new(), menu_apps: None }
    }

    // ── windows ─────────────────────────────────────────────────────────────────────────────

    pub fn windows(&mut self, include_minimized: bool) -> Vec<WindowInfo> {
        let front = screen::front_pid();
        let mut front_seen = false;
        let own = std::process::id() as i32;
        let info = |id: u64, pid: i32, app: String, title: String, rect: Rect, min: bool, fg: bool| WindowInfo {
            hwnd: id,
            pid: pid as u32,
            class_name: String::new(),
            title,
            rect,
            visible_rect: rect,
            is_minimized: min,
            is_foreground: fg,
            is_hung: false,
            strategy: AccessibilityStrategy::NativeUia,
            toolkit: if BROWSERS.contains(&app.as_str()) { WindowToolkit::Chromium } else { WindowToolkit::Win32 },
            process_name: app,
        };
        let normal = |w: &screen::Win| {
            (0..=8).contains(&w.layer) && w.rect.width >= 40 && w.rect.height >= 40 && w.pid != own
        };
        let mut out = Vec::new();
        // Without Screen Recording the window list has no titles; accessibility still knows them.
        let titled = screen::can_record();
        let mut shown = screen::windows(false);
        let mut asked = Asked::new();
        leave_out_bubbles(&mut shown, &mut asked);
        for mut w in shown.into_iter().filter(normal) {
            if !titled && w.title.is_empty() {
                w.title = ax_window(&w, &mut asked).and_then(|a| a.text("AXTitle")).unwrap_or_default();
            }
            let fg = !front_seen && Some(w.pid) == front;
            front_seen |= fg;
            out.push(info(u64::from(w.id), w.pid, w.app, w.title, w.rect, false, fg));
        }
        if include_minimized {
            let hidden = screen::windows(true)
                .into_iter()
                .filter(|w| normal(w) && !w.on_screen && w.layer == 0 && !w.title.is_empty());
            out.extend(hidden.map(|w| info(u64::from(w.id), w.pid, w.app, w.title, w.rect, true, false)));
        }
        // An app without a window still takes menu commands, such as File > New.
        for (pid, name) in screen::apps(screen::REGULAR) {
            if pid != own && !out.iter().any(|w| w.pid == pid as u32) {
                let title = format!("{name} (no window)");
                out.push(info(MENU_BAR | pid as u64, pid, name, title, Rect::default(), false, false));
            }
        }
        for (pid, name) in self.menu_apps() {
            let title = format!("{name} (menu bar)");
            out.push(info(MENU_BAR | pid as u64, pid, name, title, Rect::default(), false, false));
        }
        out
    }

    /// Apps with a menu bar item. Asking every app takes a moment, so the answer is kept briefly.
    fn menu_apps(&mut self) -> Vec<(i32, String)> {
        if let Some((at, apps)) = &self.menu_apps
            && at.elapsed() < Duration::from_secs(30)
        {
            return apps.clone();
        }
        let apps = ask_menu_apps();
        self.menu_apps = Some((Instant::now(), apps.clone()));
        apps
    }

    /// The window a request names, and the other windows its selector also matched. `ends` tells what its acts end.
    pub fn resolve(&mut self, hwnd: u64, window: Option<&WindowSelector>, ends: &[End]) -> Done<(u64, Vec<WindowMatch>)> {
        if hwnd != 0 {
            return Ok((hwnd, Vec::new()));
        }
        let Some(selector) = window else {
            return Err(RpcError::new(ErrorCode::InvalidRequest, "the request names no window: pass hwnd or window")
                .hint(r#"add "window": {"title": "..."} or {"process": "App Name"}"#));
        };
        let mut windows = self.windows(true);
        one_meant(&mut windows, selector, ends)?;
        let (pick, others) = resolve_window(&windows, selector)?;
        Ok((pick.hwnd, others))
    }

    fn target(&self, hwnd: u64) -> Done<Target> {
        if hwnd & MENU_BAR != 0 {
            let pid = (hwnd & !MENU_BAR) as i32;
            let app = Ax::app(pid);
            let name = app.text("AXTitle").unwrap_or_default();
            if app.attr("AXRole").is_err() {
                return fail(ErrorCode::NotFound, "that app is no longer running");
            }
            let kind = if screen::apps(screen::REGULAR).iter().any(|(p, _)| *p == pid) { "no window" } else { "menu bar" };
            let title = format!("{name} ({kind})");
            return Ok(Target { hwnd, pid, root: app.clone(), app, name, title, rect: Rect::default() });
        }
        let win = u32::try_from(hwnd)
            .ok()
            .and_then(screen::window)
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, format!("no window has hwnd {hwnd}")).hint("list windows again"))?;
        let app = Ax::app(win.pid);
        let look = || -> Done<Option<Ax>> {
            let listed = app.elements("AXWindows").map_err(read_error)?;
            let focused = ["AXFocusedWindow", "AXMainWindow"].into_iter().filter_map(|a| app.element(a));
            // Some system prompts list no windows, but answer for what is at a point.
            let center = win.rect.center();
            let hit = || app.at(f64::from(center.x), f64::from(center.y))?.element("AXWindow");
            let root = listed.into_iter().chain(focused).find(|w| w.window_id() == Some(win.id));
            Ok(root.or_else(|| hit().filter(|w| w.window_id() == Some(win.id))))
        };
        let mut root = look()?;
        // While the display sleeps, macOS gives no accessibility window its number. It may have fallen asleep since the
        // request began. Nothing has been done to the window yet.
        let deadline = deadline();
        if root.is_none() && awake(deadline.min(Instant::now() + WAKE))? {
            if Instant::now() >= deadline {
                return fail(ErrorCode::Timeout, "request expired while the display woke; nothing was done");
            }
            root = look()?;
        }
        let Some(root) = root else {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                format!("{} does not show this window to accessibility", win.app),
            )
            .hint("it may be on another Space or belong to another window; focus_window brings it forward"));
        };
        let title = root.text("AXTitle").filter(|t| !t.is_empty()).unwrap_or(win.title);
        Ok(Target { hwnd, pid: win.pid, app, root, name: win.app, title, rect: win.rect })
    }

    // ── reading ─────────────────────────────────────────────────────────────────────────────

    /// Ask a web-based app to build its accessibility tree. Returns whether it is such an app.
    fn enable_web(&mut self, t: &Target) -> bool {
        if self.web.contains(&t.pid) {
            return true;
        }
        let name = if t.app.settable("AXManualAccessibility") {
            "AXManualAccessibility"
        } else if BROWSERS.contains(&t.name.as_str()) {
            "AXEnhancedUserInterface"
        } else {
            return false;
        };
        let _ = t.app.set(name, &Cf::bool(true));
        self.web.insert(t.pid)
    }

    /// Of a window that names nothing, add the text in its image to the listing. False: there may be text that is not in it
    /// or that was read wrong, so that a text is missing there says nothing.
    fn add_seen(&self, t: &Target, scope: ObserveScope, walked: &mut (Vec<UiNode>, Vec<Listed>, bool)) -> Done<bool> {
        let (nodes, elements, truncated) = walked;
        let Some(window) = t.window() else { return Ok(true) };
        if *truncated || self.web.contains(&t.pid) || !roles::names_nothing(nodes, &t.title) {
            return Ok(true);
        }
        // An app that draws its own fields cannot say which one is for a password. It protects the keyboard while one is typed.
        if !screen::can_record() || input::secure() && screen::front_pid() == Some(t.pid) {
            return Ok(false);
        }
        in_time()?;
        // Without an image the window stays as unnamed as it is.
        let Ok(reading) = read::window(window, t.rect, deadline()) else { return Ok(false) };
        // What a field keeps to itself is not told by the image either.
        let kept_back: Vec<Rect> = nodes
            .iter()
            .filter(|n| matches!(n.role.as_str(), "Edit" | "ComboBox") && matches!(n.class_name.as_deref(), None | Some(roles::SECURE)))
            .map(|n| n.rect)
            .collect();
        // What the app lists itself, such as the three buttons in the title bar.
        let listed: Vec<Rect> = nodes
            .iter()
            .filter(|n| n.depth > 0 && n.rect.height <= 64 && !matches!(n.role.as_str(), "Group" | "Pane" | "Custom" | "ToolBar"))
            .map(|n| n.rect)
            .collect();
        let is_in = |rects: &[Rect], r: Rect| rects.iter().any(|o| overlaps(*o, Rect::new(t.rect.x + r.x, t.rect.y + r.y, r.width, r.height)));
        let mut icons: Vec<_> = reading.icons.into_iter().filter(|i| !is_in(&listed, i.rect) && !is_in(&kept_back, i.rect)).collect();
        let mut texts: Vec<_> = reading.texts.into_iter().filter(|s| !is_in(&kept_back, s.rect)).collect();
        // The names quote what stands beside an icon, so they are made again without what is kept back.
        let names = boxes::names(&icons.iter().map(|i| i.rect).collect::<Vec<_>>(), &texts);
        icons.iter_mut().zip(names).for_each(|(icon, name)| icon.name = name);
        texts.retain(|s| !reading::is_of_title(s, &t.title));
        for seen in boxes::among(texts, &icons) {
            let is_icon = icons.iter().any(|i| i.id == seen.id);
            if nodes.len() >= scope.max_nodes {
                *truncated = true;
                break;
            }
            let node = seen_node(seen, is_icon, reading.rough, nodes.len(), t.rect);
            elements.push(Listed { el: t.root.clone(), own_name: node.name.clone(), named_by: None });
            nodes.push(node);
        }
        Ok(!reading.rough)
    }

    fn walk_from(t: &Target, scope: ObserveScope, row: Option<&Ax>) -> Done<(Vec<UiNode>, Vec<Listed>, bool)> {
        let mut nodes: Vec<UiNode> = Vec::new();
        let mut elements = Vec::new();
        let mut truncated = false;
        let mut probes = 200;
        let keyboard = t.app.element("AXFocusedUIElement");
        // The last field says the element is an item of a list, which some apps call a plain group.
        let mut stack = vec![(row.unwrap_or(&t.root).clone(), 0u16, t.rect, row.is_some())];
        while let Some((el, depth, clip, listed)) = stack.pop() {
            // The time limit of accessibility counts for one call. An app that is only slow can take minutes for a window.
            in_time()?;
            if nodes.len() >= scope.max_nodes {
                truncated = true;
                break;
            }
            let fields = match el.fields() {
                Ok(fields) => fields,
                Err(AxFailure::Gone) if depth > 0 => continue,
                Err(e) if depth == 0 || e == AxFailure::NoAnswer => return Err(read_error(e)),
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            let rect = fields.rect.unwrap_or_default();
            let offscreen = depth > 0 && !clip.is_empty() && !rect.is_empty() && !overlaps(clip, rect);
            if offscreen && !scope.include_offscreen {
                continue;
            }
            let children = if depth == 0 && row.is_none() && t.hwnd & MENU_BAR != 0 {
                // An app stands for its menu bar item: its own menu bar and windows are elsewhere.
                ["AXExtrasMenuBar"].into_iter().filter_map(|a| t.app.element(a)).collect()
            } else if matches!(fields.role.as_str(), "AXTable" | "AXOutline") && !scope.include_offscreen {
                fields.visible_rows.clone().filter(|r| !r.is_empty()).unwrap_or_else(|| fields.children.clone())
            } else if fields.children.len() > LONG && !scope.include_offscreen {
                let visible = el.elements("AXVisibleChildren").ok().filter(|c| !c.is_empty());
                visible.unwrap_or_else(|| fields.children.clone())
            } else {
                fields.children.clone()
            };
            // Columns repeat the cells their rows already hold.
            if fields.role == "AXColumn" {
                continue;
            }
            let is_document = fields.role == "AXWebArea";
            let is_list = matches!(fields.role.as_str(), "AXList" | "AXGrid");
            let clip = if rect.is_empty() {
                clip
            } else if matches!(fields.role.as_str(), "AXSheet" | "AXDrawer" | "AXPopover") {
                // A window of its own, often wider than the one it hangs on.
                rect
            } else if matches!(fields.role.as_str(), "AXScrollArea" | "AXWebArea") {
                intersect(clip, rect)
            } else {
                clip
            };
            let mut node = node_of(&el, fields, nodes.len(), depth, offscreen, children.is_empty(), &mut probes);
            node.focused = keyboard.as_ref() == Some(&el);
            // Without a keyboard owner, no field can be ruled out while secure input is on.
            let secure = (node.focused || keyboard.is_none()) && matches!(node.role.as_str(), "Edit" | "ComboBox") && input::secure();
            roles::protect_field(&node.role, &mut node.class_name, &mut node.value, secure);
            if listed && matches!(node.role.as_str(), "Group" | "Cell" | "Custom" | "Image") {
                node.role = "ListItem".into();
                node.actions = vec!["select".into()];
            }
            elements.push(Listed { el, own_name: node.name.clone(), named_by: None });
            nodes.push(node);
            if depth >= scope.max_depth || (is_document && !scope.traverse_document) {
                truncated |= !children.is_empty();
                continue;
            }
            stack.extend(children.into_iter().rev().map(|c| (c, depth + 1, clip, is_list)));
        }
        name_rows(&mut nodes, &mut elements);
        Ok((nodes, elements, truncated))
    }

    /// Internal reads need the ledger, not a second copy of every node and its printable listing.
    fn refresh(&mut self, req: &ObserveRequest) -> Done<(Target, WindowSnapshot, Option<WindowSnapshot>)> {
        let t = self.target(req.hwnd)?;
        let scope = ObserveScope {
            max_nodes: req.max_nodes.clamp(1, 5_000),
            max_depth: req.max_depth.min(64),
            include_offscreen: req.include_offscreen,
            traverse_document: req.traverse_document,
        };
        let web = self.enable_web(&t);
        let mut walked = Self::walk_from(&t, scope, None)?;
        let new = self.ledger.latest(req.hwnd).is_none();
        // Dialogs and pop-ups of a browser hold no page.
        if web && new && scope.traverse_document && t.root.text("AXSubrole").as_deref() == Some("AXStandardWindow") {
            // Of a short request, half the time is kept to tell what is there.
            let wait = deadline().saturating_duration_since(Instant::now()) / 2;
            let until = Instant::now() + wait.min(Duration::from_millis(PAGE_WAIT));
            while !walked.2 && lacks_page(&walked.0) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(150));
                walked = Self::walk_from(&t, scope, None)?;
                if !lacks_page(&walked.0) {
                    // A page lists its controls a moment before they react.
                    std::thread::sleep(Duration::from_millis(500));
                    walked = Self::walk_from(&t, scope, None)?;
                }
            }
        }
        // A web view inside another app lists its page only after somebody has asked for it.
        if !web && new && scope.traverse_document && !walked.2 {
            let wait = deadline().saturating_duration_since(Instant::now()) / 2;
            let until = Instant::now() + wait.min(Duration::from_millis(600));
            while roles::may_hold_page(&walked.0) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(40));
                walked = Self::walk_from(&t, scope, None)?;
            }
        }
        self.add_seen(&t, scope, &mut walked)?;
        let (snap, prev) = self.keep(&t, scope, walked);
        Ok((t, snap, prev))
    }

    pub fn observe(&mut self, req: &ObserveRequest) -> Done<ResponsePayload> {
        let (t, snap, prev) = self.refresh(req)?;
        let (total_nodes, truncated) = (snap.nodes.len(), snap.truncated);
        let payload = |diff: Option<TreeDiff>, nodes: Vec<AnnotatedNode>, compact_text: String| {
            ResponsePayload::Observe {
                hwnd: req.hwnd,
                epoch: snap.epoch,
                title: t.title.clone(),
                truncated,
                total_nodes,
                strategy: AccessibilityStrategy::NativeUia,
                diff,
                nodes,
                compact_text,
            }
        };
        if req.diff
            && let Some(prev) = prev
        {
            let diff = diff_snapshots(&prev, &snap, req.context);
            let text = if diff.unchanged {
                format!("unchanged ({total_nodes} nodes)\n")
            } else {
                format!(
                    "+{} ~{} -{}\n{}",
                    diff.added_indices.len(),
                    diff.changed_indices.len(),
                    diff.removed_ranges.join(","),
                    render_compact_nodes(&diff.nodes)
                )
            };
            return Ok(payload(Some(diff), Vec::new(), text));
        }
        let listed: Vec<AnnotatedNode> = if req.filter.is_some() || req.role.is_some() {
            project_context(&snap, req.filter.as_deref(), req.role.as_deref(), req.context)
        } else {
            snap.nodes
                .iter()
                .map(|n| AnnotatedNode {
                    token: SnapshotToken::new(snap.epoch, n.index).format(),
                    mark: "node".into(),
                    node: n.clone(),
                })
                .collect()
        };
        let text = render_compact_nodes(&listed);
        Ok(payload(None, listed, text))
    }

    /// Keep a listing, so that its tokens and labels can be acted on. It pushes out older ones.
    fn keep(&mut self, t: &Target, scope: ObserveScope, walked: (Vec<UiNode>, Vec<Listed>, bool)) -> (WindowSnapshot, Option<WindowSnapshot>) {
        let (nodes, elements, truncated) = walked;
        let (snap, prev) = self.ledger.publish(t.hwnd, t.pid as u32, t.title.clone(), truncated, scope, nodes);
        self.elements.push_back((t.hwnd, snap.epoch, elements));
        while self.elements.len() > 24 {
            self.elements.pop_front();
        }
        (snap, prev)
    }

    pub fn find(&mut self, req: &FindRequest) -> Done<ResponsePayload> {
        let role = req.role.as_deref().map(norm_role);
        let name = req.name.as_deref().map(str::to_lowercase);
        // A long table can fill the first reading before it comes to the rows that show now.
        let mut include_offscreen = true;
        loop {
            let (t, _, _) = self.refresh(&ObserveRequest { include_offscreen, ..whole(req.hwnd) })?;
            // A page does not say what shows, so the second reading would be the first one again.
            let web = self.enable_web(&t);
            let snap = self.ledger.latest(req.hwnd).expect("just published");
            let matches: Vec<UiNode> = snap
                .nodes
                .iter()
                .filter(|n| {
                    role.as_ref().is_none_or(|r| norm_role(&n.role) == *r)
                        && req.automation_id.as_ref().is_none_or(|a| n.automation_id.as_ref() == Some(a))
                        && name.as_ref().is_none_or(|want| {
                            let have = n.name.to_lowercase();
                            if req.exact { have == *want } else { have.contains(want) }
                        })
                })
                .take(req.limit.clamp(1, 200))
                .cloned()
                .collect();
            // The second reading leaves out what does not show.
            let partial = snap.truncated || !include_offscreen;
            if matches.is_empty() && partial && include_offscreen && !web {
                include_offscreen = false;
                continue;
            }
            if partial {
                FRONT.with_borrow_mut(|f| f.iter_mut().for_each(|f| f.partial.push((req.hwnd, snap.epoch))));
            }
            return Ok(ResponsePayload::Find { hwnd: req.hwnd, epoch: snap.epoch, matches });
        }
    }

    // ── finding the control an act names ────────────────────────────────────────────────────

    /// The live element of a listed node, unless it now shows another control. `fresh`: the listing was read for this act.
    fn live(&self, hwnd: u64, epoch: u32, node: &UiNode, fresh: bool) -> Done<Ax> {
        let stale = || {
            RpcError::new(ErrorCode::StaleToken, "that control changed or is gone; nothing was done")
                .retryable(true)
                .hint("observe the window again")
        };
        let listed = self.elements.iter().find(|(h, e, _)| *h == hwnd && *e == epoch);
        let all = &listed.ok_or_else(stale)?.2;
        let Listed { el, own_name, named_by } = all.get(node.index).ok_or_else(stale)?;
        let fields = el.fields().map_err(|e| match e {
            AxFailure::NoAnswer => read_error(e),
            _ => stale(),
        })?;
        let mut probes = 0;
        let now = node_of(el, fields, node.index, node.depth, false, false, &mut probes);
        // Rows are reused while scrolling: the same element can show another item.
        let promoted = node.role == "ListItem" && matches!(now.role.as_str(), "Group" | "Cell" | "Custom" | "Image");
        if (now.role != node.role && !promoted) || now.name != *own_name || now.automation_id != node.automation_id {
            return Err(stale());
        }
        if hwnd & MENU_BAR == 0 && let Some(window) = el.element("AXWindow")
            && window.window_id().is_some_and(|id| u64::from(id) != hwnd) {
            // Sheets can have their own number.
            if !window.element("AXParent").is_some_and(|p| p.window_id().map(u64::from) == Some(hwnd)) {
                return Err(stale());
            }
        }
        // Even a new listing can take seconds after reading this row. Recheck its label and that it still contains
        // the control. For an older listing, also check that the row still belongs to the window.
        if let Some(index) = *named_by {
            let t = self.target(hwnd)?;
            let row = fresh.then(|| &all[index].el);
            let found = |include_offscreen: bool| -> Done<bool> {
                let (nodes, elements, _) = Self::walk_from(&t, ObserveScope { max_nodes: 5_000, max_depth: 64, include_offscreen, traverse_document: true }, row)?;
                Ok(nodes.iter().zip(elements).any(|(n, live)| live.el == *el && n.name == node.name && n.role == node.role))
            };
            if !found(fresh || node.offscreen)? && (fresh || !found(!node.offscreen)?) {
                return Err(stale());
            }
        }
        in_time()?;
        Ok(el.clone())
    }

    fn locate(&mut self, t: &Target, target: &ElementTarget) -> Done<(Ax, UiNode)> {
        let hwnd = t.hwnd;
        match target {
            ElementTarget::Token { token, expect_role, expect_name } => {
                let parsed = SnapshotToken::parse(token).ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidRequest, format!("invalid element token: {token}"))
                })?;
                let node = self.ledger.resolve(hwnd, parsed).cloned().map_err(|_| {
                    RpcError::new(ErrorCode::StaleToken, format!("element token {token} is too old for this window"))
                        .retryable(true)
                        .hint("observe the window again")
                })?;
                if !roles::is_expected(&node.role, &node.name, expect_role.as_deref(), expect_name.as_deref()) {
                    return Err(RpcError::new(
                        ErrorCode::StaleToken,
                        format!("element token {token} is {} {:?}, not the expected control; nothing was done", node.role, node.name),
                    )
                    .retryable(true)
                    .hint("observe the window again"));
                }
                Ok((self.live(hwnd, parsed.epoch, &node, false)?, node))
            }
            ElementTarget::Locator { name, .. } => {
                // The latest listing may be old, partial or limited to what is on screen: when it
                // has no such control, or the control changed since, read the whole window once.
                let mut visible_first = name.as_deref().is_some_and(|n| !n.is_empty());
                if self.ledger.latest(hwnd).is_some() {
                    match self.locate_listed(hwnd, target, false) {
                        Ok(found) => return Ok(found),
                        // A smaller reading cannot resolve an ambiguity in the larger one.
                        Err(e) if e.code == ErrorCode::AmbiguousTarget => visible_first = false,
                        _ => {}
                    }
                }
                // A page does not say what shows, even on the first request before web accessibility was enabled.
                let web = self.enable_web(t);
                if visible_first && t.window().is_some() && !web {
                    self.refresh(&ObserveRequest { include_offscreen: false, ..whole(hwnd) })?;
                    match self.locate_listed(hwnd, target, true) {
                        Ok(found) if name.as_ref() == Some(&found.1.name) => return Ok(found),
                        Err(e) if e.code == ErrorCode::AmbiguousTarget => return Err(e),
                        _ => {}
                    }
                }
                self.refresh(&whole(hwnd))?;
                match self.locate_listed(hwnd, target, true) {
                    // A long table can fill that reading before it comes to the rows that show now.
                    Err(e) if e.code == ErrorCode::NotFound && !web && self.ledger.latest(hwnd).is_some_and(|s| s.truncated) => {
                        self.refresh(&ObserveRequest { include_offscreen: false, ..whole(hwnd) })?;
                        self.locate_listed(hwnd, target, true).map_err(|shown| if shown.code == ErrorCode::NotFound { e } else { shown })
                    }
                    done => done,
                }
            }
            _ => fail(ErrorCode::InvalidRequest, "this action needs a control: an element token or a label"),
        }
    }

    /// Where an act will land, by what is known already: no app is asked and nothing is listed.
    pub fn place(&self, hwnd: u64, target: &ElementTarget, kind: &ActionKind) -> Option<Rect> {
        if input::secure() {
            return None;
        }
        let window = screen::window(u32::try_from(hwnd).ok()?)?.rect;
        let (epoch, index) = match target {
            // The act itself refuses a point of an older image.
            ElementTarget::Point { expect_frame: Some(frame), .. } if *frame != window => return None,
            ElementTarget::Point { x, y, .. } => return Some(Rect::new(window.x.checked_add(*x)?, window.y.checked_add(*y)?, 0, 0)).filter(|r| window.contains(r.center())),
            ElementTarget::Focused => return matches!(kind, ActionKind::Scroll { .. }).then_some(window),
            ElementTarget::Token { token, .. } => SnapshotToken::parse(token).map(|t| (t.epoch, t.index))?,
            ElementTarget::Locator { .. } => self.pick_listed(hwnd, target).ok().map(|(epoch, node)| (epoch, node.index))?,
        };
        let listed = |index| {
            let node = self.ledger.resolve(hwnd, SnapshotToken { epoch, index }).ok()?;
            if matches!(node.role.as_str(), "Edit" | "ComboBox") && matches!(node.class_name.as_deref(), None | Some(roles::SECURE)) {
                return None;
            }
            Some(node.rect)
        };
        // The window may have moved since it was listed.
        let (at, before) = (listed(index)?, listed(0)?);
        let now = Rect::new(at.x + window.x - before.x, at.y + window.y - before.y, at.width, at.height);
        (!now.is_empty() && window.contains(now.center())).then_some(now)
    }

    fn locate_listed(&self, hwnd: u64, target: &ElementTarget, fresh: bool) -> Done<(Ax, UiNode)> {
        let (epoch, node) = self.pick_listed(hwnd, target)?;
        Ok((self.live(hwnd, epoch, &node, fresh)?, node))
    }

    /// The control of the latest listing that a label means.
    fn pick_listed(&self, hwnd: u64, target: &ElementTarget) -> Done<(u32, UiNode)> {
        let ElementTarget::Locator { automation_id, role, name } = target else {
            return fail(ErrorCode::InvalidRequest, "not a locator");
        };
        if automation_id.is_none() && role.is_none() && name.is_none() {
            return fail(ErrorCode::InvalidRequest, "a locator needs automation_id, role or name");
        }
        let snap = self.ledger.latest(hwnd).ok_or_else(|| RpcError::new(ErrorCode::NotFound, "not observed yet"))?;
        let pick = |same: &dyn Fn(&str, &str) -> bool| -> Vec<&UiNode> {
            snap.nodes
                .iter()
                .filter(|n| {
                    automation_id.as_deref().is_none_or(|a| n.automation_id.as_deref() == Some(a))
                        && role.as_deref().is_none_or(|r| norm_role(&n.role) == norm_role(r))
                        && name.as_deref().is_none_or(|want| same(&n.name, want))
                })
                .collect()
        };
        let mut found = pick(&|a, b| a == b);
        if found.is_empty() {
            found = pick(&|a, b| a.trim().to_lowercase() == b.trim().to_lowercase());
        }
        // A row, its text and its switch share one name. An act means the switch, else the row.
        for kind in [Press::Press, Press::Select] {
            if found.len() > 1 && role.is_none() {
                let controls: Vec<_> = found.iter().copied().filter(|n| press_of(&n.role) == kind).collect();
                if controls.len() == 1 {
                    found = controls;
                }
            }
        }
        // A field and the caption beside it share one too. Nobody acts on a caption.
        if found.len() > 1 && role.is_none() {
            let mut fields = found.iter().copied().filter(|n| !matches!(n.role.as_str(), "Text" | "Group" | "Cell" | "Image"));
            if let (Some(field), None) = (fields.next(), fields.next()) {
                found = vec![field];
            }
        }
        match found[..] {
            [node] => Ok((snap.epoch, node.clone())),
            [] => {
                let wanted = name.as_deref().or(automation_id.as_deref()).unwrap_or("");
                let (message, hint) = if snap.truncated {
                    ("the listing was incomplete, and no control in it has that name or role", "use a name from candidates, or scroll to where it should be and observe the window")
                } else {
                    ("no control in the window has that name or role", "use a name from candidates, or observe the window")
                };
                Err(RpcError::new(ErrorCode::NotFound, message)
                    .hint(hint)
                    .candidates(name_candidates(snap.nodes.iter().map(|n| n.name.as_str()), wanted)))
            }
            _ => Err(RpcError::new(ErrorCode::AmbiguousTarget, format!("{} controls match", found.len()))
                .hint("act on one candidate by its token")
                .candidates(
                    found
                        .iter()
                        .take(MAX_CANDIDATES)
                        .map(|n| {
                            let at = n.rect.center();
                            let token = SnapshotToken::new(snap.epoch, n.index).format();
                            format!("{token} {} {:?} at {},{}", n.role, n.name, at.x, at.y)
                        })
                        .collect(),
                )),
        }
    }

    /// Where a drag starts or ends.
    fn end_of_drag(&mut self, t: &Target, target: &ElementTarget) -> Done<DragEnd> {
        match *target {
            ElementTarget::Point { x, y, expect_frame } => Ok(DragEnd::Place(self.point(t, x, y, expect_frame)?)),
            ElementTarget::Focused => fail(ErrorCode::InvalidRequest, "a drag needs a control or a point at both ends"),
            _ => {
                let mut seen = self.seen_at(t, target)?;
                if seen.is_none() {
                    match self.reachable(t, target) {
                        Err(e) if self.turned_out_seen(t, target, &e) => seen = self.seen_at(t, target)?,
                        found => return found.map(|(el, node)| DragEnd::Control(el, format!("{:?}", node.name))),
                    }
                }
                match seen {
                    Some((ElementTarget::Point { x, y, expect_frame }, _)) => Ok(DragEnd::Place(self.point(t, x, y, expect_frame)?)),
                    _ => fail(ErrorCode::StaleToken, "that text is gone; nothing was done"),
                }
            }
        }
    }

    // ── acting ──────────────────────────────────────────────────────────────────────────────

    /// The app of a window, to watch it.
    pub fn app(&self, hwnd: u64) -> Done<Ax> {
        Ok(self.target(hwnd)?.app)
    }

    pub fn act(&mut self, req: &ActRequest) -> Done<ResponsePayload> {
        let t = self.target(req.hwnd)?;
        front_use(t.pid);
        let done = self.act_once(&t, req);
        front_used();
        let (tier, detail) = done?;
        Ok(ResponsePayload::Act {
            tier_used: tier.into(),
            resolved_point: None,
            refound: false,
            detail,
            focus_verified: false,
        })
    }

    fn act_once(&mut self, t: &Target, req: &ActRequest) -> Done<(&'static str, String)> {
        // A drag looks for both its ends itself.
        if matches!(req.kind, ActionKind::Drag { .. }) {
            return self.act_on(t, req);
        }
        let mut seen = self.seen_at(t, &req.target)?;
        if seen.is_none() {
            match self.act_on(t, req) {
                Err(e) if self.turned_out_seen(t, &req.target, &e) => seen = self.seen_at(t, &req.target)?,
                done => return done,
            }
        }
        match seen {
            Some((at, name)) => self.act_on_seen(t, req, at, &name),
            None => fail(ErrorCode::StaleToken, "that text is gone; nothing was done"),
        }
    }

    /// Whether an act found no control because the window had to be read for it, and the name turned out to be a text of the
    /// image. Nothing was done then.
    fn turned_out_seen(&self, t: &Target, target: &ElementTarget, e: &RpcError) -> bool {
        e.code == ErrorCode::StaleToken && matches!(target, ElementTarget::Locator { .. })
            && self.pick_listed(t.hwnd, target).is_ok_and(|(_, n)| is_seen(&n))
    }

    /// Where a text of the window's image stands that a target names. None: it names something else.
    fn seen_at(&mut self, t: &Target, target: &ElementTarget) -> Done<Option<(ElementTarget, String)>> {
        let Some(window) = t.window() else { return Ok(None) };
        let listed = match target {
            ElementTarget::Token { token, expect_role, expect_name } => SnapshotToken::parse(token)
                .and_then(|p| Some((p.epoch, self.ledger.resolve(t.hwnd, p).ok()?.clone())))
                .filter(|(_, n)| roles::is_expected(&n.role, &n.name, expect_role.as_deref(), expect_name.as_deref())),
            ElementTarget::Locator { .. } => match self.pick_listed(t.hwnd, target) {
                Ok(found) => Some(found),
                Err(e) if e.code == ErrorCode::NotFound && self.ledger.latest(t.hwnd).is_some_and(|s| s.nodes.iter().any(is_seen)) => {
                    self.refresh(&whole(t.hwnd))?;
                    self.pick_listed(t.hwnd, target).ok()
                }
                Err(_) => None,
            },
            _ => None,
        };
        let Some((epoch, node)) = listed.filter(|(_, n)| is_seen(n)) else { return Ok(None) };
        let stale = |why: &str| RpcError::new(ErrorCode::StaleToken, format!("{why}; nothing was done")).retryable(true).hint("observe the window again");
        // What lies under a sheet takes no click, and nothing would tell.
        not_covered(t, &t.root, &node.name)?;
        let listing: Vec<_> = (0..).map_while(|index| self.ledger.resolve(t.hwnd, SnapshotToken { epoch, index }).ok()).collect();
        let corner = listing.first().ok_or_else(|| stale("that listing is too old"))?.rect;
        let in_window = |r: Rect| Rect::new(r.x - corner.x, r.y - corner.y, r.width, r.height);
        let before: Vec<_> = listing.iter().filter(|n| is_seen(n) && !is_icon(n)).map(|n| reading::Seen::new(&n.name, in_window(n.rect))).collect();
        if let Some(place) = node.runtime_id.first().and_then(|id| read::unchanged(window, t.rect, *id)).filter(|r| *r == in_window(node.rect)) {
            in_time()?;
            let at = place.center();
            return Ok(Some((ElementTarget::Point { x: at.x, y: at.y, expect_frame: Some(t.rect) }, node.name.clone())));
        }
        let now = read::window(window, t.rect, deadline()).map_err(|e| stale(&format!("the window could not be looked at: {e}")))?;
        in_time()?;
        let there = if is_icon(&node) {
            now.icons.iter().find(|i| node.runtime_id == [i.id]).map(|i| (i.rect, node.name.clone()))
        } else {
            reading::find_again(&now.texts, &before, &node.name, in_window(node.rect)).map(|s| (s.rect, s.text.clone()))
        };
        let (rect, name) = there
            .ok_or_else(|| stale(&format!("the window no longer shows {:?} there", node.name)))?;
        let at = rect.center();
        Ok(Some((ElementTarget::Point { x: at.x, y: at.y, expect_frame: Some(t.rect) }, name)))
    }

    /// Act on a text of the window's image. The app names no control there, so nothing can be read back.
    fn act_on_seen(&mut self, t: &Target, req: &ActRequest, at: ElementTarget, name: &str) -> Done<(&'static str, String)> {
        let mut act = |target: ElementTarget, kind: ActionKind| self.act_on(t, &ActRequest { target, kind, ..req.clone() });
        let click = || ActionKind::Click { button: MouseButton::Left, count: 1 };
        let typed = |what: String| {
            let unproven = unproven(t);
            ("posted_keys", format!("clicked {name:?} and {}{unproven}", what.strip_suffix(&unproven).unwrap_or(&what)))
        };
        match &req.kind {
            ActionKind::Invoke | ActionKind::Toggle | ActionKind::Select => {
                let (tier, done) = act(at, click())?;
                // What else it says: that a window opened, or that the click may have been lost.
                Ok((tier, format!("clicked {name:?}{}", done.find("; ").map_or("", |from| &done[from..]))))
            }
            ActionKind::TypeText { text } | ActionKind::PasteText { text, .. } if text.is_empty() => {
                fail(ErrorCode::InvalidRequest, "nothing to type")
            }
            ActionKind::TypeText { .. } | ActionKind::PasteText { .. } | ActionKind::Hotkey { .. } => {
                act(at, click())?;
                let (_, done) = act(ElementTarget::Focused, req.kind.clone())?;
                Ok(typed(done))
            }
            ActionKind::SetValue { value, submit } => {
                let key = |keys: &[&str]| ActionKind::Hotkey { keys: keys.iter().map(ToString::to_string).collect() };
                // The shortcut for everything differs from one of these apps to the next.
                if office::kit(t.pid) == office::Kit::Gtk {
                    act(at, click())?;
                    act(ElementTarget::Focused, key(&["end"]))?;
                    act(ElementTarget::Focused, key(&["shift", "home"]))?;
                } else {
                    act(at, ActionKind::Click { button: MouseButton::Left, count: 3 })?;
                    std::thread::sleep(Duration::from_millis(60));
                }
                if value.is_empty() {
                    act(ElementTarget::Focused, key(&["delete"]))?;
                    if *submit {
                        act(ElementTarget::Focused, key(&["enter"]))?;
                    }
                } else {
                    act(ElementTarget::Focused, ActionKind::PasteText { text: value.clone(), submit: *submit })?;
                }
                Ok(typed(format!("typed {} chars over what was there", value.chars().count())))
            }
            ActionKind::Click { .. } | ActionKind::Scroll { .. } | ActionKind::Move => {
                let (tier, done) = act(at, req.kind.clone())?;
                Ok((tier, format!("{done} at {name:?}")))
            }
            _ => Err(RpcError::new(ErrorCode::Unsupported, format!("{name:?} is text in the window's image; nothing was done"))
                .hint("click it, or type at it")),
        }
    }

    /// The control that is meant, unless a sheet lies over it. A person could not reach it then either, and its app would still
    /// take the act: into the document that the sheet asks about.
    fn reachable(&mut self, t: &Target, target: &ElementTarget) -> Done<(Ax, UiNode)> {
        let (el, node) = self.locate(t, target)?;
        not_covered(t, &el, &node.name)?;
        Ok((el, node))
    }

    fn act_on(&mut self, t: &Target, req: &ActRequest) -> Done<(&'static str, String)> {
        let no_element = matches!(req.target, ElementTarget::Focused);
        match &req.kind {
            ActionKind::Invoke | ActionKind::Toggle => {
                if let ElementTarget::Point { x, y, expect_frame } = req.target {
                    let at = self.point(t, x, y, expect_frame)?;
                    if office::kit(t.pid) == office::Kit::Office {
                        return self.office_click(t, at, MouseButton::Left, 1);
                    }
                    return match self.press_at(t, at) {
                        Err(e) if e.code == ErrorCode::Unsupported && req.foreground_fallback => {
                            click(t, t.spot(at)?, MouseButton::Left, 1)
                        }
                        done => done,
                    };
                }
                let (el, node) = self.reachable(t, &req.target)?;
                if let Some(done) = office_press(t, &el, 1) {
                    return done;
                }
                match press(t, &el, &node.role, &format!("{:?}", node.name)) {
                    Err(e) if e.code == ErrorCode::Unsupported => {
                        click_on(t, &el, None, MouseButton::Left, 1)
                    }
                    Ok((_, said)) if matches!(req.kind, ActionKind::Toggle) && said.ends_with(SAME) => {
                        Err(unconfirmed(&format!("the change of {:?}", node.name)))
                    }
                    // A click into a field is for typing. A page in the background takes the press and moves no cursor.
                    Ok(done) if el.text("AXRole").as_deref().is_some_and(keys::is_text_field)
                        && !done.1.contains("; opened")
                        && t.app.element("AXFocusedUIElement").as_ref() != Some(&el) =>
                    {
                        let _ = keys_to(t, &el);
                        Ok(done)
                    }
                    done => done,
                }
            }
            ActionKind::Select => {
                let (el, node) = outer(t, self.reachable(t, &req.target)?, &["AXRow"])?;
                if let Some(done) = office_press(t, &el, 1) {
                    return done;
                }
                select(&el).map_err(|e| act_error(e, &node))?;
                Ok(("ax_select", format!("selected {:?}", node.name)))
            }
            ActionKind::Click { button, count } => match req.target {
                ElementTarget::Point { x, y, expect_frame } => {
                    let at = self.point(t, x, y, expect_frame)?;
                    if office::kit(t.pid) == office::Kit::Office {
                        return self.office_click(t, at, *button, *count);
                    }
                    click(t, t.spot(at)?, *button, *count)
                }
                _ => {
                    let (el, _) = self.reachable(t, &req.target)?;
                    if *button == MouseButton::Left && let Some(done) = office_press(t, &el, *count) {
                        return done;
                    }
                    click_on(t, &el, None, *button, *count)
                }
            },
            ActionKind::Drag { .. } if office::kit(t.pid) == office::Kit::Office => {
                Err(RpcError::new(ErrorCode::Unsupported, "LibreOffice takes a drag only from the real pointer; nothing was done")
                    .hint("to select cells, set the Name Box to a range such as A1:C5 and press Return"))
            }
            ActionKind::Drag { to } => {
                // What is picked up is looked at last: finding the other end may read the whole window, and lists use
                // their rows again for other items.
                let to = self.end_of_drag(t, to)?;
                let from = self.end_of_drag(t, &req.target)?;
                drag(t, &from, &to)
            }
            ActionKind::Expand | ActionKind::Collapse => {
                let open = matches!(req.kind, ActionKind::Expand);
                let (el, node) = outer(t, self.reachable(t, &req.target)?, &["AXRow", "AXComboBox"])?;
                let flags = ["AXDisclosing", "AXExpanded"];
                // Only what the element names is a state, and only what it lets one set can be set: Chrome answers for
                // every control, and both Chrome and AppKit accept a value that they then drop.
                let settable = flags.into_iter().find(|f| el.settable(f));
                let told = settable.or_else(|| flags.into_iter().find(|f| el.has(f)));
                let triangle = el.text("AXRole").as_deref() == Some("AXDisclosureTriangle");
                // A triangle says it like a box does. In a web page it may have only the flag.
                let state = || {
                    let boxed = if triangle { box_state(&el).map(|v| v != 0) } else { None };
                    boxed.or_else(|| el.flag(told?))
                };
                let before = state();
                if before == Some(open) {
                    return Ok(("ax_expand", format!("{:?} was already so", node.name)));
                }
                let lists = opens_menu(&node.role) || node.role == "ComboBox";
                let done = match settable.map_or(Err(AxFailure::Unsupported), |name| el.set(name, &Cf::bool(open))) {
                    Ok(()) => ("ax_expand", format!("{} {:?}", if open { "opened" } else { "closed" }, node.name)),
                    // A press turns it around, so it is only right when the state is the other one, or a list is to open.
                    Err(AxFailure::Unsupported) if before.is_some() || open && lists => {
                        press(t, &el, &node.role, &format!("{:?}", node.name))?
                    }
                    Err(AxFailure::Unsupported) => {
                        return Err(RpcError::new(ErrorCode::Unsupported, format!("{} {:?} does not say whether it is open; nothing was pressed", node.role, node.name))
                            .hint("look at the window, and invoke it if a press is what you want"));
                    }
                    Err(e) => return Err(act_error(e, &node)),
                };
                // What a page draws anew has no state for a moment, but it is no longer the old one.
                let took = || state().map_or(before.is_some(), |now| now == open);
                // An open list may hold its app, so what opened is taken from the press.
                let pressed = done.0 != "ax_expand" && before.is_none() || done.1.contains("; opened");
                if pressed || wait_for(600, took) {
                    return Ok(done);
                }
                Err(unconfirmed(&format!("that {:?} {}", node.name, if open { "opened" } else { "closed" })))
            }
            ActionKind::ScrollIntoView => {
                let (el, node) = self.locate(t, &req.target)?;
                el.perform("AXScrollToVisible").map_err(|e| act_error(e, &node))?;
                Ok(("ax_scroll", format!("scrolled {:?} into view", node.name)))
            }
            ActionKind::SetRangeValue { value } => {
                let (el, node) = self.reachable(t, &req.target)?;
                set_range(t, &el, &node, *value)
            }
            ActionKind::SetValue { value, submit } => {
                let (el, node) = self.reachable(t, &req.target)?;
                let (el, node) = outer(t, (only_field(&el).unwrap_or(el), node), &["AXComboBox"])?;
                if office::kit(t.pid) == office::Kit::Office && office::is_cell(&el) && office::in_sheet(t) {
                    return Ok(("posted_keys", office::fill(t, &el, value)?));
                }
                let done = set_value(t, &el, &node, value)?;
                if *submit && office::kit(t.pid) == office::Kit::Office {
                    office::go_where_asked(t, true)?;
                    office::submit(t)?;
                } else if *submit {
                    submit_field(t, &el)?;
                }
                Ok(("ax_value", format!("{done}{}", if *submit { " and pressed Return" } else { "" })))
            }
            ActionKind::TypeText { text } | ActionKind::PasteText { text, .. } => {
                if text.is_empty() {
                    return fail(ErrorCode::InvalidRequest, "nothing to type");
                }
                if office::kit(t.pid) == office::Kit::Office {
                    office::go_where_asked(t, false)?;
                    let cell = if no_element { None } else { Some(self.reachable(t, &req.target)?.0) };
                    let submit = matches!(req.kind, ActionKind::PasteText { submit: true, .. });
                    if cell.as_ref().is_none_or(office::is_cell)
                        && let Some(done) = office::type_text(t, cell.as_ref(), text, submit)?
                    {
                        return Ok(("posted_keys", done));
                    }
                }
                // Games and programs that draw their own fields are like that, too.
                let draws_its_own = || {
                    self.ledger.latest(t.hwnd).is_some_and(|s| s.nodes.iter().any(is_seen))
                        && t.app.element("AXFocusedUIElement").is_none_or(|el| el.text("AXRole").as_deref() == Some("AXWindow"))
                };
                if no_element && (office::kit(t.pid) == office::Kit::Gtk || draws_its_own()) {
                    office::type_blind(t, text, matches!(req.kind, ActionKind::PasteText { submit: true, .. }))?;
                    return Ok(("posted_keys", format!("typed {} chars{}", text.chars().count(), unproven(t))));
                }
                let (mut el, what) = if no_element {
                    take_keyboard(t)?;
                    let focused = || t.app.element("AXFocusedUIElement");
                    let mut el = focused();
                    // A name box opens a moment after the command for it. Until then its list has the keyboard.
                    let in_list = |el: &Ax| matches!(el.text("AXRole").as_deref(), Some("AXOutline" | "AXList" | "AXTable" | "AXBrowser"));
                    if el.as_ref().is_some_and(in_list) {
                        wait_for(600, || {
                            el = focused();
                            !el.as_ref().is_some_and(in_list)
                        });
                    }
                    // A browser that is not active has a window for the keyboard, and in it no field.
                    if el.is_none() && t.window().is_some() && screen::front_pid() != Some(t.pid) && make_key(t) {
                        wait_for(300, || {
                            el = focused();
                            el.is_some()
                        });
                    }
                    let el = el.ok_or_else(|| {
                        RpcError::new(ErrorCode::FocusNotVerified, "nothing in this app has the keyboard; nothing was typed")
                            .hint("name the field by label, element token or role")
                    })?;
                    keyboard_pid(t, Some(&el))?;
                    (el, "the focused field".to_string())
                } else {
                    let (el, node) = outer(t, self.reachable(t, &req.target)?, &["AXComboBox"])?;
                    (el, format!("{:?}", node.name))
                };
                let submit = matches!(req.kind, ActionKind::PasteText { submit: true, .. });
                let tier = type_into(t, &mut el, text, no_element, submit)?;
                if submit {
                    submit_field(t, &el)?;
                }
                Ok((tier, format!("typed {} chars into {what}", text.chars().count())))
            }
            ActionKind::Hotkey { keys } => {
                let mut chord = keys::chord(keys).map_err(|e| RpcError::new(ErrorCode::InvalidRequest, e))?;
                if office::kit(t.pid) == office::Kit::Office {
                    // Return, Tab and Escape.
                    office::go_where_asked(t, matches!(chord.key, 36 | 48 | 53))?;
                    if let Some(done) = office::sheet_keys(t, chord) {
                        return done.map(|()| ("ax_menu", format!("sent {} to {}", keys.join("+"), t.name)));
                    }
                }
                let field = if no_element {
                    None
                } else {
                    // The sheet has the keyboard, so a key meant for what lies under it would answer the sheet.
                    let (el, _) = self.reachable(t, &req.target)?;
                    if office::kit(t.pid) == office::Kit::Office && office::is_cell(&el) {
                        office::click_cell(t, &el, 1)?;
                        None
                    } else {
                        keys_to(t, &el)?;
                        Some(el)
                    }
                };
                if field.is_none() && office::kit(t.pid) == office::Kit::Office {
                    chord = office::delete_key(t, chord);
                }
                let combo = keys.join("+");
                // The command for it can bring the browser to the front. A click into the field selects the address as well.
                if chord == (keys::Chord { flags: keys::COMMAND, key: 37 })
                    && office::kit(t.pid) == office::Kit::Chromium
                    && screen::front_pid() != Some(t.pid)
                    && let Some(field) = address_field(t)
                {
                    keys_to(t, &field)?;
                    // The field may have had the cursor already, and what is typed next has to take the address's place.
                    let whole = || {
                        let length = field.text("AXValue").unwrap_or_default().encode_utf16().count();
                        length == 0 || field.selection() == Some((0, length)) || {
                            let _ = field.set_selection(0, length);
                            false
                        }
                    };
                    if wait_for(200, whole) {
                        return Ok(("posted_click", format!("the cursor is in the address field, as after {combo}")));
                    }
                }
                // An app in the background ignores many shortcuts, but its menu command still works.
                if chord.flags & keys::COMMAND != 0
                    && let Some(mut item) = menu_command(&t.app, chord)
                {
                    let name = item.text("AXTitle").unwrap_or_default();
                    enable_command(t, &item, &format!("{name:?} ({combo})"))?;
                    // The same trap as in `menu`: the command may have moved.
                    if item.text("AXTitle").as_deref() != Some(&name) {
                        item = menu_command(&t.app, chord)
                            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, format!("the menu command {combo} is gone")))?;
                    }
                    if field.is_some() {
                        keyboard_pid(t, field.as_ref())?;
                    }
                    // A browser comes to the front to put the cursor into its address field, unless it takes itself for active.
                    if office::kit(t.pid) == office::Kit::Chromium
                        && t.window().is_some()
                        && screen::front_pid() != Some(t.pid)
                        && t.app.flag("AXFrontmost") != Some(true)
                    {
                        make_key(t);
                        wait_for(150, || t.app.flag("AXFrontmost") == Some(true));
                    }
                    let (tier, done) = press(t, &item, "MenuItem", &format!("menu command {name:?} ({combo})"))?;
                    return Ok((tier, done));
                }
                if field.is_none() {
                    take_keyboard(t)?;
                }
                let watch = Watch::new(t.pid);
                input::press_keys(keyboard_pid(t, field.as_ref())?, chord).map_err(|e| RpcError::new(ErrorCode::Internal, e))?;
                Ok(("posted_keys", format!("sent {combo} to {}{}", t.name, watch.report(Duration::from_millis(60)))))
            }
            ActionKind::Scroll { delta_x, delta_y } => {
                let spot = match req.target {
                    ElementTarget::Focused => t.spot(t.rect.center())?,
                    ElementTarget::Point { x, y, expect_frame } => t.spot(self.point(t, x, y, expect_frame)?)?,
                    _ => {
                        let (el, _) = self.locate(t, &req.target)?;
                        aim(t, &el, None)?.0
                    }
                };
                if office::kit(t.pid) == office::Kit::Gtk {
                    input::enter(&spot);
                }
                input::scroll(spot, *delta_x, *delta_y).map_err(|e| RpcError::new(ErrorCode::Unsupported, e))?;
                Ok(("posted_scroll", format!("scrolled ({delta_x}, {delta_y})")))
            }
            ActionKind::WindowState { state } => window_state(t, *state),
            ActionKind::Place { x, y, width, height } => {
                let moved = t
                    .root
                    .set_point("AXPosition", f64::from(*x), f64::from(*y))
                    .and_then(|()| t.root.set_size("AXSize", f64::from(*width), f64::from(*height)))
                    // Growing past the screen edge is clamped, so place it again at its final size.
                    .and_then(|()| t.root.set_point("AXPosition", f64::from(*x), f64::from(*y)));
                moved.map_err(|e| RpcError::new(ErrorCode::Unsupported, format!("the window cannot be placed: {e}")))?;
                let r = t.root.rect().unwrap_or_default();
                Ok(("window_place", format!("window now at ({}, {}) {}x{}", r.x, r.y, r.width, r.height)))
            }
            ActionKind::Locate => {
                let (el, node) = self.locate(t, &req.target)?;
                let at = live_rect(&el)?.center();
                Ok(("locate", format!("{:?} at {},{}", node.name, at.x, at.y)))
            }
            ActionKind::Move => {
                let (spot, help) = if let ElementTarget::Point { x, y, expect_frame } = req.target {
                    (t.spot(self.point(t, x, y, expect_frame)?)?, None)
                } else {
                    let (el, _) = self.locate(t, &req.target)?;
                    (free_spot(t, &el, None)?, Some(el))
                };
                point_at(t, spot, help.as_ref(), Duration::from_millis(req.human_pause_ms))
            }
        }
    }

    /// A point of the window's image as a screen point, if the window is still where it was.
    fn point(&self, t: &Target, x: i32, y: i32, frame: Option<Rect>) -> Done<Point> {
        if frame.is_some_and(|f| f != t.rect) {
            return Err(RpcError::new(ErrorCode::StaleCapture, "the window moved or changed size; nothing was pressed")
                .retryable(true)
                .hint("capture the window again and read the point from the new image"));
        }
        let at = Point::new(t.rect.x + x, t.rect.y + y);
        if !t.rect.contains(at) {
            return fail(ErrorCode::OutOfBounds, format!("({x}, {y}) is outside the window"));
        }
        Ok(at)
    }

    /// LibreOffice takes a posted click at the real pointer, so what is at the point is pressed instead.
    fn office_click(&self, t: &Target, at: Point, button: MouseButton, count: u8) -> Done<(&'static str, String)> {
        // On a second display LibreOffice can answer with a control that lies elsewhere.
        let el = t.app.at(f64::from(at.x), f64::from(at.y)).filter(|el| {
            let window = el.window_id().or_else(|| el.element("AXWindow")?.window_id());
            window.is_some() && window == t.window() && el.rect().is_some_and(|r| r.contains(at))
        });
        let left = button == MouseButton::Left;
        if left && let Some(done) = el.as_ref().and_then(|el| office_press(t, el, count)) {
            return done;
        }
        let pressed = if left && count == 1 && el.is_some() { self.press_at(t, at) } else { fail(ErrorCode::Unsupported, "no press") };
        match pressed {
            Err(e) if e.code == ErrorCode::Unsupported => {
                Err(RpcError::new(ErrorCode::Unsupported, "LibreOffice takes a click at a point only from the real pointer; nothing was done")
                    .hint("name the cell or control, or use a menu command or a key"))
            }
            done => done,
        }
    }

    /// Press the control the app itself reports at a point. Other apps' windows do not matter.
    fn press_at(&self, t: &Target, at: Point) -> Done<(&'static str, String)> {
        let nothing = || RpcError::new(ErrorCode::Unsupported, "no pressable control is there");
        let mut el = t.app.at(f64::from(at.x), f64::from(at.y)).ok_or_else(nothing)?;
        let hit = el.window_id().or_else(|| el.element("AXWindow")?.window_id());
        if hit.is_none() || hit != t.window() {
            return Err(RpcError::new(
                ErrorCode::StaleCapture,
                "another window of the same app covers that point; nothing was pressed",
            )
            .hint("list windows: a dialog or menu may be open"));
        }
        not_covered(t, &el, &el.text("AXTitle").unwrap_or_default())?;
        for _ in 0..16 {
            let fields = el.fields().map_err(|_| nothing())?;
            let role = common_role(&fields.role, &fields.subrole);
            match press_of(&role) {
                Press::Press | Press::Select => {
                    let name = label(&role, &fields);
                    if fields.enabled == Some(false) {
                        return fail(ErrorCode::InvalidRequest, format!("{role} {name:?} is disabled"));
                    }
                    return press(t, &el, &role, &format!("{role} {name:?} at ({}, {})", at.x, at.y));
                }
                Press::Parent if el.actions().iter().any(|a| a == "AXPress") => {
                    return press(t, &el, &role, &format!("{role} at ({}, {})", at.x, at.y));
                }
                Press::Parent => el = el.element("AXParent").ok_or_else(nothing)?,
                Press::None => break,
            }
        }
        Err(nothing())
    }

    // ── images ──────────────────────────────────────────────────────────────────────────────

    /// The window whose image shows a target: for a menu bar item, its open menu or its icon.
    fn image_window(&self, hwnd: u64) -> Done<screen::Win> {
        if hwnd & MENU_BAR == 0 {
            return u32::try_from(hwnd)
                .ok()
                .and_then(screen::window)
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, format!("no window has hwnd {hwnd}")));
        }
        let pid = (hwnd & !MENU_BAR) as i32;
        screen::windows(false)
            .into_iter()
            .filter(|w| w.pid == pid)
            .max_by_key(|w| w.layer)
            .ok_or_else(|| {
                RpcError::new(ErrorCode::CaptureFailed, "this app shows no window or menu right now")
                    .hint("press its menu bar item first")
            })
    }

    pub fn capture(&mut self, req: &CaptureRequest) -> Done<(ResponsePayload, Vec<u8>)> {
        let hwnd = req.hwnd.unwrap_or(0);
        if hwnd == 0 {
            return fail(ErrorCode::Unsupported, "only windows can be captured: pass hwnd or window");
        }
        let win = self.image_window(hwnd)?;
        // A dialog that hangs on a window is a window of its own; with both in one image, no point of the image would be where
        // the agent takes it to be. A sheet, a drawer and a popover are part of the window, and are listed in it.
        let is_part = |role: &str| matches!(role, "AXSheet" | "AXDrawer" | "AXPopover");
        let has_part = self.ledger.latest(hwnd).is_some_and(|s| s.nodes.iter().any(|n| n.role == "Popover"))
            || self.target(hwnd).is_ok_and(|t| {
                t.root.elements("AXChildren").unwrap_or_default().iter().any(|c| c.text("AXRole").as_deref().is_some_and(is_part))
            });
        let image = screen::capture(win.id, !has_part)
            .map_err(|e| RpcError::new(ErrorCode::CaptureFailed, format!("could not capture the window: {e}")))?;
        let bytes = encode(&image, req.format, req.quality).map_err(|e| RpcError::new(ErrorCode::CaptureFailed, e))?;
        let payload = ResponsePayload::Capture {
            backend: "screencapturekit".into(),
            format: req.format,
            width: image.width,
            height: image.height,
            capture_origin: Point::new(win.rect.x, win.rect.y),
            physical_rect: win.rect,
            bytes: bytes.len(),
            hwnd: Some(hwnd),
        };
        Ok((payload, bytes))
    }

    pub fn focus_window(&mut self, hwnd: u64) -> Done<ResponsePayload> {
        let t = self.target(hwnd).or_else(|_| {
            // A window on another Space becomes readable once its app is in front.
            if let Some(w) = u32::try_from(hwnd).ok().and_then(screen::window) {
                order::let_go();
                screen::activate(w.pid);
                std::thread::sleep(Duration::from_millis(400));
            }
            self.target(hwnd)
        })?;
        window_state(&t, WindowStateOp::Focus)?;
        Ok(ResponsePayload::FocusWindow { hwnd, title: t.title })
    }

    /// Puts a window behind those of the app in front and above all others; the keyboard stays where it is. A window
    /// of the front app itself would cover what the person works in, so that one is left alone: false.
    pub fn raise(&mut self, hwnd: u64) -> Done<bool> {
        let t = self.target(hwnd)?;
        if screen::front_pid() == Some(t.pid) {
            return Ok(false);
        }
        t.root.perform("AXRaise").map_err(|e| RpcError::new(ErrorCode::Unsupported, format!("the window does not allow this: {e}")))?;
        Ok(true)
    }

    /// Run one of an app's menu commands by its titles, without opening the menu.
    pub fn menu(&mut self, hwnd: u64, path: &[String]) -> Done<String> {
        let t = self.target(hwnd)?;
        front_use(t.pid);
        let office = office::kit(t.pid) == office::Kit::Office;
        let done = if office { office::go_where_asked(&t, false).and_then(|()| menu(&t, path)) } else { menu(&t, path) };
        front_used();
        done
    }
}

fn menu(t: &Target, path: &[String]) -> Done<String> {
    let what = format!("{:?}", path.join(" > "));
    enable_command(t, &menu_item(t, path)?, &what)?;
    // Taking the keyboard can make the app fill its menus. A command found before that may then
    // stand for its neighbour, so find it again.
    let item = menu_item(t, path)?;
    if item.flag("AXEnabled") == Some(false) {
        return Err(disabled(&what));
    }
    Ok(press(t, &item, "MenuItem", &format!("menu command {what}"))?.1)
}

/// The apps that have a menu bar item now.
fn ask_menu_apps() -> Vec<(i32, String)> {
    let asked: Vec<_> = screen::apps(screen::ACCESSORY)
        .into_iter()
        .map(|(pid, name)| {
            std::thread::spawn(move || {
                let app = Ax::app(pid);
                app.set_timeout(Duration::from_millis(200));
                let has = app.element("AXExtrasMenuBar").is_some_and(|bar| {
                    // A limit counts for one element only.
                    bar.set_timeout(Duration::from_millis(200));
                    bar.elements("AXChildren").is_ok_and(|items| !items.is_empty())
                });
                has.then_some((pid, name))
            })
        })
        .collect();
    asked.into_iter().filter_map(|t| t.join().ok().flatten()).collect()
}

/// The menu command with these titles, from the menu bar down.
fn menu_item(t: &Target, path: &[String]) -> Done<Ax> {
    let mut here = t.app.element("AXMenuBar").ok_or_else(|| {
        RpcError::new(ErrorCode::Unsupported, format!("{} has no menu bar", t.name))
    })?;
    for (depth, want) in path.iter().enumerate() {
        let mut items = here.elements("AXChildren").map_err(read_error)?;
        // A menu bar item or submenu holds one menu, which holds the commands.
        if depth > 0 {
            items = items.iter().filter_map(|m| m.elements("AXChildren").ok()).flatten().collect();
        }
        let titles: Vec<String> = items.iter().map(|i| i.text("AXTitle").unwrap_or_default()).collect();
        let Some(next) = keys::titled(&titles, want) else {
            return Err(RpcError::new(ErrorCode::NotFound, format!("no menu item {want:?}"))
                .candidates(name_candidates(titles.iter().map(String::as_str), want)));
        };
        here = items.swap_remove(next);
    }
    // The press of a menu would open it, and an open menu takes the person's next key presses.
    let menus = here.elements("AXChildren").unwrap_or_default();
    if !menus.is_empty() {
        let commands = menus.iter().filter_map(|m| m.elements("AXChildren").ok()).flatten().filter_map(|i| i.text("AXTitle"));
        return Err(RpcError::new(ErrorCode::InvalidRequest, format!("{:?} is a menu, not a command; nothing was pressed", path.join(" > ")))
            .hint("end the path with one of the commands in it")
            .candidates(commands.filter(|c| !c.is_empty()).collect()));
    }
    Ok(here)
}

/// Whether a web-based app has yet to list the page its window shows.
fn lacks_page(nodes: &[UiNode]) -> bool {
    let page = nodes.iter().position(|n| n.role == "Document");
    page.is_none_or(|p| nodes.get(p + 1).is_none_or(|next| next.depth <= nodes[p].depth))
}

/// Rows seldom have a name, and neither do the switches in them: what they mean is the text beside
/// them. Name both after the first text of the row.
fn name_rows(nodes: &mut [UiNode], elements: &mut [Listed]) {
    for row in 0..nodes.len() {
        if press_of(&nodes[row].role) != Press::Select {
            continue;
        }
        let end = (row + 1..nodes.len()).find(|&i| nodes[i].depth <= nodes[row].depth).unwrap_or(nodes.len());
        let text = nodes[row + 1..end].iter().find_map(|n| match n.role.as_str() {
            "Text" | "Heading" => Some(n.name.clone()),
            "Edit" => n.value.clone(),
            _ => None,
        });
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else { continue };
        for (i, node) in nodes[row..end].iter_mut().enumerate() {
            if node.name.is_empty() && (i == 0 || press_of(&node.role) == Press::Press) {
                node.name.clone_from(&text);
                elements[row + i].named_by = Some(row);
            }
        }
    }
}

// ── listings ────────────────────────────────────────────────────────────────────────────────

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
}

fn intersect(a: Rect, b: Rect) -> Rect {
    if a.is_empty() {
        return b;
    }
    Rect::from_ltrb(a.x.max(b.x), a.y.max(b.y), a.right().min(b.right()), a.bottom().min(b.bottom()))
}

fn number(v: f64) -> String {
    if v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v:.2}") }
}

fn label(role: &str, f: &Fields) -> String {
    match f.subrole.as_str() {
        "AXCloseButton" => return "Close window".into(),
        "AXMinimizeButton" => return "Minimize window".into(),
        "AXFullScreenButton" | "AXZoomButton" => return "Zoom window".into(),
        _ => {}
    }
    let value = || f.value.as_ref().and_then(Cf::as_string).unwrap_or_default();
    let extra = match role {
        "Edit" | "ComboBox" => f.placeholder.clone(),
        "Text" | "Heading" => value(),
        _ if press_of(role) == Press::Press => f.help.clone(),
        _ => String::new(),
    };
    [&f.title, &f.description, &extra].into_iter().find(|s| !s.trim().is_empty()).cloned().unwrap_or_default()
}

fn node_of(el: &Ax, f: Fields, index: usize, depth: u16, offscreen: bool, leaf: bool, probes: &mut u32) -> UiNode {
    let role = common_role(&f.role, &f.subrole);
    let mut name = label(&role, &f);
    // LibreOffice names its boxes by what is in them, so the Name Box would have the name of the current cell.
    if matches!(f.role.as_str(), "AXComboBox" | "AXTextArea")
        && !name.is_empty()
        && f.value.as_ref().and_then(Cf::as_string).as_ref() == Some(&name)
        && el.pid().is_some_and(|pid| office::kit(pid) == office::Kit::Office)
    {
        name.clear();
    }
    let raw = f.value.as_ref();
    let class_name = roles::field_class(&role, &f.role, f.judged.then_some(f.subrole.as_str()));
    let on = raw.and_then(toggle_value);
    let mut value = raw.and_then(|v| v.as_string().or_else(|| v.as_f64().map(number)));
    let (mut selected, mut toggle_state) = (f.selected, None);
    let mut actions: Vec<String> = Vec::new();
    match role.as_str() {
        "Text" | "Heading" => {
            // Static text says the same thing in its value.
            if let Some(v) = value.take()
                && !v.trim().is_empty()
            {
                name = v;
            }
        }
        "CheckBox" => {
            toggle_state = Some(match on { Some(0) => "off", Some(1) => "on", _ => "indeterminate" }.to_string());
            value = None;
            actions.push("toggle".into());
        }
        "RadioButton" | "TabItem" => {
            selected = Some(on == Some(1));
            value = None;
        }
        "Document" => value = f.url.clone(),
        "Edit" | "ComboBox" | "Slider" | "Spinner" => {
            if *probes > 0 {
                *probes -= 1;
                if el.settable("AXValue") {
                    actions.push("set_value".into());
                }
            }
        }
        _ => {}
    }
    match press_of(&role) {
        Press::Press if role != "CheckBox" => actions.push("invoke".into()),
        Press::Select => actions.push("select".into()),
        // Web pages put click handlers on plain groups and images.
        Press::Parent if leaf && matches!(role.as_str(), "Image" | "Group" | "Custom") && *probes > 0 => {
            *probes -= 1;
            if el.actions().iter().any(|a| a == "AXPress") {
                actions.push("invoke".into());
            }
        }
        _ => {}
    }
    if f.expanded.is_some() {
        actions.push("expand_collapse".into());
    }
    UiNode {
        index,
        name,
        value: value.filter(|v| !v.is_empty()),
        automation_id: f.identifier,
        class_name,
        framework_id: None,
        runtime_id: vec![el.identity()],
        rect: f.rect.unwrap_or_default(),
        depth,
        enabled: f.enabled != Some(false) || !matches!(press_of(&role), Press::Press) && role != "Edit",
        focused: f.focused,
        offscreen,
        selected: selected.filter(|s| *s),
        toggle_state,
        actions,
        role,
    }
}

// ── presses ─────────────────────────────────────────────────────────────────────────────────

fn act_error(e: AxFailure, node: &UiNode) -> RpcError {
    let what = format!("{} {:?}", node.role, node.name);
    match e {
        AxFailure::Gone => unconfirmed(&format!("the action on {what}")),
        AxFailure::NoAnswer => RpcError::new(ErrorCode::Timeout, format!("{what} did not answer; the outcome is unknown"))
            .retryable(false)
            .hint("look at the window before trying again"),
        AxFailure::Unsupported => RpcError::new(ErrorCode::Unsupported, format!("{what} does not support this")),
        AxFailure::Other(_) => RpcError::new(ErrorCode::Internal, format!("{what}: {e}")),
    }
}

/// Select a row the way a click does, and make sure it took. Rows that cannot be selected
/// themselves are selected through the list that holds them.
fn select(el: &Ax) -> Result<(), AxFailure> {
    let is_selected = || el.flag("AXSelected") == Some(true);
    match el.set("AXSelected", &Cf::bool(true)) {
        Ok(()) if wait_for(120, is_selected) => return Ok(()),
        Err(e @ (AxFailure::Gone | AxFailure::NoAnswer)) => return Err(e),
        _ => {}
    }
    let mut list = el.element("AXParent");
    for _ in 0..4 {
        let Some(holder) = list else { break };
        for name in ["AXSelectedRows", "AXSelectedChildren"] {
            if !holder.settable(name) {
                continue;
            }
            holder.set_elements(name, std::slice::from_ref(el))?;
            let took = || is_selected() || holder.elements(name).is_ok_and(|s| s.contains(el));
            return if wait_for(200, took) { Ok(()) } else { Err(AxFailure::Unsupported) };
        }
        list = holder.element("AXParent");
    }
    Err(AxFailure::Unsupported)
}

/// The end of a receipt when a box took the press and shows the same state as before.
const SAME: &str = "; its state did not change";

/// A row and the picture in it, or a box and its arrow, often share one name, and that name picks the inner one. This
/// goes from there to the holder, for acts that only the holder takes. A differently named button is not its holder.
fn outer(t: &Target, (el, node): (Ax, UiNode), roles: &[&str]) -> Done<(Ax, UiNode)> {
    let folds = |e: &Ax| e.has("AXDisclosing") || e.has("AXExpanded");
    if node.role == "Button" && !node.name.is_empty() && !folds(&el) {
        for holder in std::iter::successors(el.element("AXParent"), |e| e.element("AXParent")).take(3) {
            let role = holder.text("AXRole").unwrap_or_default();
            if roles.contains(&role.as_str()) && folds(&holder) {
                let scope = ObserveScope { max_nodes: 5_000, max_depth: 64, include_offscreen: true, traverse_document: true };
                let (nodes, elements, _) = Engine::walk_from(t, scope, Some(&holder))?;
                if let Some(parent) = nodes.into_iter().next().filter(|n| n.name == node.name)
                    && elements.iter().any(|child| child.el == el)
                {
                    return Ok((holder, parent));
                }
                break;
            }
        }
    }
    Ok((el, node))
}

/// The state of a box or a disclosure triangle. In a page that is still being built it has none.
fn box_state(el: &Ax) -> Option<i64> {
    toggle_value(&el.attr("AXValue").ok()?)
}

fn press(t: &Target, el: &Ax, role: &str, what: &str) -> Done<(&'static str, String)> {
    if el.flag("AXEnabled") == Some(false) {
        return fail(ErrorCode::InvalidRequest, format!("{what} is disabled"));
    }
    let_settle(t.hwnd);
    let watch = Watch::new(t.pid);
    el.set_timeout(PRESS_WAIT);
    let before = if role == "CheckBox" { box_state(el) } else { None };
    in_time()?;
    let _keyboard = if opens_menu(role) && !what.starts_with("menu command") { keyboard::Keep::from(t.pid, true) } else { None };
    let (tier, done, result) = if press_of(role) == Press::Select {
        match select(el) {
            // Rows in web pages and some lists take a press instead.
            Err(AxFailure::Unsupported) => ("ax_press", "pressed", el.perform("AXPress")),
            result => ("ax_select", "selected", result),
        }
    } else {
        ("ax_press", "pressed", el.perform("AXPress"))
    };
    match result {
        Ok(()) => {
            // Most presses open nothing: look briefly, longer where a menu is expected.
            let wait = if opens_menu(role) && !what.starts_with("menu command") { 250 } else { 120 };
            let mut text = watch.report(Duration::from_millis(wait));
            // Some boxes take the press and stay as they are. Others ask first, and may open their question late.
            if let Some(old) = before && !text.contains("; opened") && !wait_for(1_000, || box_state(el).is_some_and(|now| now != old)) {
                // A page that draws the box anew leaves this one without a state. Then nothing says that it stayed.
                let same = if box_state(el) == Some(old) { SAME } else { "" };
                text += &watch.opened().map_or(same.to_string(), |o| format!("; {o}"));
            }
            Ok((tier, format!("{done} {what}{text}")))
        }
        // The app is inside the press. An open menu or dialog holds it there, and that is success.
        Err(AxFailure::NoAnswer) => match watch.opened() {
            Some(_) => Ok((tier, format!("{done} {what}{}", watch.report(Duration::ZERO)))),
            None => Err(RpcError::new(ErrorCode::Timeout, format!("{what}: the app did not return from the press; the outcome is unknown"))
                .retryable(false)
                .hint("look at the window and any new dialog before pressing again")),
        },
        Err(AxFailure::Gone) => Err(unconfirmed(&format!("the press on {what}"))),
        Err(AxFailure::Unsupported) => Err(RpcError::new(ErrorCode::Unsupported, format!("{what} has no press action"))),
        Err(e) => fail(ErrorCode::Internal, format!("{what}: {e}")),
    }
}

fn out_of_sight() -> RpcError {
    RpcError::new(ErrorCode::OutOfBounds, "the control is scrolled out of sight; nothing was sent")
        .hint("use scroll_into_view on it, or scroll the list around it, then try again")
}

fn live_rect(el: &Ax) -> Done<Rect> {
    match el.rect() {
        Some(r) if roles::is_line(r.width, r.height) && in_page(el) => Err(out_of_sight()),
        Some(r) if !r.is_empty() => Ok(r),
        _ => Err(RpcError::new(ErrorCode::NotFound, "the control has no current position")),
    }
}

/// Where a click or scroll on a control goes, and the elements around the control: `at`, or else the middle of the part
/// that can be seen, in the window that holds it. A sheet or popover is a window of its own.
fn aim(t: &Target, el: &Ax, at: Option<Point>) -> Done<(input::Spot, Vec<Ax>)> {
    let rect = live_rect(el)?;
    // Another process draws file panels and the panes of System Settings, and its window for them is the one that hears
    // clicks. The app says which window that is; one of any other process is no longer the control's.
    let own = if let Some(id) = t.window().and_then(|main| el.window_id().filter(|id| *id != main)) {
        let window = screen::window(id).filter(|w| w.pid == t.pid || el.pid() == Some(w.pid) || screen::view_service(w.pid))
            .ok_or_else(|| RpcError::new(ErrorCode::StaleCapture, "the control's window changed; nothing was sent"))?;
        if !overlaps(window.rect, rect) {
            return Err(out_of_sight());
        }
        Some(window)
    } else {
        None
    };
    let mut seen = intersect(own.as_ref().map_or(t.rect, |w| w.rect), rect);
    let mut around: Vec<Ax> = Vec::new();
    let mut next = el.element("AXParent");
    while let Some(holder) = next.filter(|_| !seen.is_empty() && around.len() < 64) {
        in_time()?;
        let role = holder.text("AXRole").unwrap_or_default();
        if matches!(role.as_str(), "AXScrollArea" | "AXWebArea")
            && let Some(view) = holder.rect().filter(|r| !r.is_empty())
        {
            seen = intersect(seen, view);
        }
        // A popover hangs on a control, but nothing around that control hides a part of it.
        let top = matches!(role.as_str(), "AXWindow" | "AXSheet" | "AXDrawer" | "AXPopover");
        next = holder.element("AXParent").filter(|_| !top);
        around.push(holder);
    }
    let at = at.unwrap_or_else(|| seen.center());
    if !seen.contains(at) {
        return Err(out_of_sight());
    }
    let spot = match own {
        Some(w) => input::Spot {
            pid: w.pid,
            window: w.id,
            screen: CGPoint { x: f64::from(at.x), y: f64::from(at.y) },
            inside: CGPoint { x: f64::from(at.x - w.rect.x), y: f64::from(at.y - w.rect.y) },
        },
        None => t.spot(at)?,
    };
    Ok((spot, around))
}

/// The other control that a click at this spot would reach, such as a button in a toolbar that lies over a list. What
/// does nothing by itself is not meant: pages lay labels and layers over their own controls.
fn cover(t: &Target, el: &Ax, around: &[Ax], spot: input::Spot) -> Option<String> {
    let mut hit = t.app.at(spot.screen.x, spot.screen.y)?;
    // The click names its window, so the app's other windows are not in its way.
    if hit.window_id() != Some(spot.window) {
        return None;
    }
    let mut found = None;
    for _ in 0..64 {
        if out_of_time() || hit == *el {
            return None;
        }
        // Without an element around both, nothing is known about how they lie.
        if around.contains(&hit) {
            return found;
        }
        if found.is_none() {
            let fields = hit.fields().ok()?;
            let role = common_role(&fields.role, &fields.subrole);
            let acts = matches!(press_of(&role), Press::Press | Press::Select) || matches!(role.as_str(), "Edit" | "ComboBox" | "ToolBar");
            // Two controls at one place are one to the person.
            if acts && fields.rect != el.rect() {
                found = Some(format!("{role} {:?}", label(&role, &fields)));
            }
        }
        hit = hit.element("AXParent")?;
    }
    None
}

fn click_on(t: &Target, el: &Ax, at: Option<Point>, button: MouseButton, count: u8) -> Done<(&'static str, String)> {
    let (mut spot, mut around) = aim(t, el, at)?;
    // The middle of a link that goes over two lines can lie between or beside its words. Its last line starts at the left.
    if at.is_none() && el.text("AXRole").as_deref() == Some("AXLink")
        && let Ok(r) = live_rect(el)
        && r.height > 28
    {
        let (x, y) = (r.width.min(16) / 2, 8);
        let places = [spot.screen, CGPoint { x: f64::from(r.x + x), y: f64::from(r.bottom() - y) }, CGPoint { x: f64::from(r.right() - x), y: f64::from(r.y + y) }];
        let (mut confirmed, mut hole) = (None, false);
        for (n, place) in places.into_iter().enumerate() {
            in_time()?;
            let hit = || t.app.at(place.x, place.y);
            // The first answer of a browser is by the outline of the link, the next one by its lines.
            hit();
            std::thread::sleep(Duration::from_millis(60));
            let there = hit();
            hole |= n == 0 && there.as_ref().is_some_and(|e| around.contains(e));
            if std::iter::successors(there, |e| e.element("AXParent")).take(64).take_while(|_| !out_of_time()).any(|e| e == *el)
                && let Ok(found) = aim(t, el, Some(Point::new(place.x as i32, place.y as i32)))
            {
                confirmed = Some(found);
                break;
            }
        }
        match confirmed {
            Some(found) => (spot, around) = found,
            None if hole => {
                return Err(RpcError::new(ErrorCode::StaleCapture, "no point on the link could be confirmed; nothing was clicked")
                    .hint("invoke the link instead"));
            }
            // A card can lie over the link that it makes clickable. Whether that takes the click is judged below.
            None => {}
        }
    }
    uncovered(t, el, &around, spot, "clicked")?;
    click(t, spot, button, count)
}

/// Refuse if another control lies over this one at the spot.
fn uncovered(t: &Target, el: &Ax, around: &[Ax], spot: input::Spot, done: &str) -> Done<()> {
    let mut over = None;
    // A browser answers at once from what it knew before, and correctly a moment later.
    if wait_for(150, || {
        over = cover(t, el, around, spot);
        over.is_none()
    }) {
        return Ok(());
    }
    Err(RpcError::new(ErrorCode::StaleCapture, format!("{} lies over the control; nothing was {done}", over.unwrap_or_default()))
        .hint("scroll the control to a free place, or act on what lies over it"))
}

fn click(t: &Target, spot: input::Spot, button: MouseButton, count: u8) -> Done<(&'static str, String)> {
    let at = spot.screen;
    let watch = Watch::new(t.pid);
    in_time()?;
    if office::kit(t.pid) == office::Kit::Office {
        return Err(RpcError::new(ErrorCode::Unsupported, "LibreOffice takes a click only from the real pointer; nothing was clicked")
            .hint("use a menu command or a key"));
    }
    // GTK takes the first click in an app that is not active as the wish to bring the app to the front, and does nothing
    // else with it. In an active one it gives the keyboard to the window itself, and going from window to window for it
    // would make the app inactive for a moment.
    let active = || t.app.flag("AXFrontmost") == Some(true);
    let mut ignored = "";
    if office::kit(t.pid) == office::Kit::Gtk && t.window().is_some() && screen::front_pid() != Some(t.pid) && !active() {
        make_key(t);
        if !wait_for(300, active) {
            ignored = "; the window did not become active, so the app may have ignored it";
        }
    }
    if office::kit(t.pid) == office::Kit::Gtk {
        input::enter(&spot);
    }
    front_use(spot.pid);
    input::click(spot, button, count).map_err(|e| RpcError::new(ErrorCode::Unsupported, e))?;
    Ok((
        "posted_click",
        format!("clicked {button:?} x{count} at ({}, {}){ignored}{}", at.x, at.y, watch.report(Duration::from_millis(120))),
    ))
}

/// Point at something, for what shows only then. Apps ask the system where the real pointer is, so nothing else will do.
/// It belongs to the person: it moves only over the window in front, and not while they use it.
fn point_at(t: &Target, spot: input::Spot, el: Option<&Ax>, pause: Duration) -> Done<(&'static str, String)> {
    if screen::front_pid() != Some(t.pid) {
        return Err(RpcError::new(ErrorCode::FocusNotVerified, "pointing takes the real pointer, so the window has to be in front; nothing was moved")
            .hint("bring the window to the front first, if the person can be interrupted"));
    }
    // A batch sends no pause of its own, and the mouse in the person's hand is not taken in any case.
    if input::since_person() < pause.max(Duration::from_millis(1_000)) {
        return Err(RpcError::new(ErrorCode::HumanInterrupted, "the person is using the mouse or the keyboard; nothing was moved"));
    }
    let at = Point::new(spot.screen.x as i32, spot.screen.y as i32);
    if screen::above(spot.window).iter().any(|w| w.ordinary() && w.rect.contains(at)) {
        return fail(ErrorCode::StaleCapture, "another window covers that place; nothing was moved");
    }
    in_time()?;
    let before: HashSet<u32> = screen::windows(false).iter().map(|w| w.id).collect();
    input::point_at(spot.screen).map_err(|e| RpcError::new(ErrorCode::Unsupported, e))?;
    // A tooltip is a small window above the others, and comes after about a second.
    let mut shown = None;
    wait_for(1_800, || {
        shown = screen::windows(false).into_iter().find(|w| w.pid == t.pid && w.layer > 0 && !before.contains(&w.id));
        shown.is_some()
    });
    let text = el.filter(|_| shown.is_some()).and_then(|el| el.text("AXHelp")).filter(|text| !text.is_empty());
    Ok(("real_pointer", format!("pointed at ({}, {}){}", spot.screen.x, spot.screen.y, match text {
        Some(text) => format!("; tooltip \"{text}\""),
        // Its words are in a window of its own, which can be captured.
        None => shown.map_or(String::new(), |w| format!("; tooltip window {}", w.id)),
    })))
}

/// One end of a drag: a point on the screen, or a control and what it is called.
enum DragEnd {
    Place(Point),
    Control(Ax, String),
}

impl DragEnd {
    fn name(&self) -> String {
        match self {
            Self::Place(at) => format!("({}, {})", at.x, at.y),
            Self::Control(_, name) => name.clone(),
        }
    }

    /// The row of a list that holds the control.
    fn row(&self) -> Option<Ax> {
        let Self::Control(el, _) = self else { return None };
        std::iter::successors(Some(el.clone()), |e| e.element("AXParent"))
            .take(6)
            .find(|e| e.text("AXRole").as_deref() == Some("AXRow"))
    }

    fn spot(&self, t: &Target) -> Done<input::Spot> {
        match self {
            Self::Place(at) => t.spot(*at),
            Self::Control(el, _) => free_spot(t, el, None),
        }
    }
}

/// The middle of the part of a control that shows, or `at`, if the mouse would reach the control there.
fn free_spot(t: &Target, el: &Ax, at: Option<Point>) -> Done<input::Spot> {
    let (spot, around) = aim(t, el, at)?;
    uncovered(t, el, &around, spot, "dragged")?;
    Ok(spot)
}

/// Lists put a dropped row above or below the one it is dropped on, by the half it is over. To take the place of that
/// row, one that goes down has to land below it, and one that goes up above it. The height from the top of the row.
fn takes_place(height: i32, goes_down: bool) -> i32 {
    let edge = (height / 4).max(1);
    if goes_down { height - edge } else { edge }
}

fn drag(t: &Target, from: &DragEnd, to: &DragEnd) -> Done<(&'static str, String)> {
    let (start, mut end) = (from.spot(t)?, to.spot(t)?);
    if start.window != end.window {
        return fail(ErrorCode::Unsupported, "both ends of a drag have to be in the same window");
    }
    if let (Some(moved), Some(place)) = (from.row(), to.row())
        && moved != place
        && moved.element("AXParent") == place.element("AXParent")
    {
        let (a, b) = (live_rect(&moved)?, live_rect(&place)?);
        if a.y != b.y {
            // A row at the edge of a list may show only in part, and beside the list is something else.
            end = free_spot(t, &place, Some(Point::new(end.screen.x as i32, b.y + takes_place(b.height, b.y > a.y))))?;
        }
    }
    // An item that the system carries drops into the window that shows at that place.
    let others: Vec<Rect> = screen::above(end.window).into_iter().filter(|w| w.ordinary() && w.pid != end.pid).map(|w| w.rect).collect();
    let at = Point::new(end.screen.x as i32, end.screen.y as i32);
    let place = match to {
        DragEnd::Place(_) => None,
        DragEnd::Control(el, _) => Some(to.row().unwrap_or_else(|| el.clone())),
    };
    let wide = place.as_ref().map_or(Ok(Rect::new(at.x, at.y, 1, 1)), live_rect)?;
    match front::in_the_open(at, intersect(t.rect, wide), &others) {
        Some(open) if open == at => {}
        Some(open) if place.is_some() => end = free_spot(t, place.as_ref().unwrap_or(&t.root), Some(open))?,
        _ => {
            return Err(RpcError::new(ErrorCode::Unsupported, format!("a window of another app covers {}, so nothing can be dropped there; nothing was sent", to.name()))
                .hint("move this window to a free place (place), or drop on a part of it that shows"));
        }
    }
    // The system shows an item that it carries for an app in a window of that app on this layer.
    const CARRIED: i64 = 500;
    let carried = || -> HashSet<u32> {
        screen::windows(false).into_iter().filter(|w| w.layer == CARRIED && w.pid == start.pid).map(|w| w.id).collect()
    };
    let before = carried();
    let watch = Watch::new(t.pid);
    in_time()?;
    front_use(start.pid);
    // A press makes an app active that is not, and brings it forward. One that takes itself for active just starts to drag.
    let active = || t.app.flag("AXFrontmost") == Some(true) && has_keyboard(t);
    if t.window().is_some() && screen::front_pid() != Some(t.pid) && !active() {
        make_key(t);
        wait_for(300, active);
    }
    let _keyboard = keyboard::Keep::from(start.pid, false);
    let done = input::drag(start, end, || !carried().is_subset(&before))
        .map_err(|e| RpcError::new(ErrorCode::Unsupported, e).retryable(false))?;
    let (from, to) = (from.name(), to.name());
    if done == input::Dropped::Held {
        return Err(RpcError::new(ErrorCode::Unsupported, format!("{from} was picked up, but the system did not drop it on {to}"))
            .retryable(false)
            .hint("look at the window before trying again"));
    }
    Ok(("posted_drag", format!("dragged {from} to {to}{}", watch.report(Duration::from_millis(120)))))
}

// ── text ────────────────────────────────────────────────────────────────────────────────────

pub(super) fn wait_for(limit_ms: u64, mut ready: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + Duration::from_millis(limit_ms);
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn unconfirmed(what: &str) -> RpcError {
    RpcError::new(ErrorCode::Timeout, format!("could not confirm {what}; read the field before trying again")).retryable(false)
}

/// Give a field its app's keyboard focus. The app itself stays in the background.
fn focus(el: &Ax) -> Done<()> {
    let _ = el.set("AXFocused", &Cf::bool(true));
    if wait_for(300, || el.flag("AXFocused") == Some(true)) {
        return Ok(());
    }
    Err(RpcError::new(ErrorCode::FocusNotVerified, "the field did not take the keyboard; nothing was typed")
        .hint("focus_window first, or set its value instead"))
}

/// Add text at the end of a field and confirm that it arrived.
/// Whether an element belongs to a web page.
fn in_page(el: &Ax) -> bool {
    el.attr("AXDOMClassList").is_ok()
}

/// Text fields take text in chunks; any other control hears one key per character. A selected range
/// alone does not make a text field: web pages give one to every element.
fn typing_for(el: &Ax) -> keys::Typing {
    let role = el.text("AXRole").unwrap_or_default();
    keys::typing(&role, el.attr("AXSelectedTextRange").is_ok())
}

/// `over`: the text takes the place of what is selected in the field, as typing does. Else it goes to the end.
fn type_into(t: &Target, el: &mut Ax, text: &str, over: bool, submit: bool) -> Done<&'static str> {
    let secret = el.text("AXSubrole").as_deref() == Some("AXSecureTextField");
    let before = el.text("AXValue");
    // Editors in web pages accept a new value without telling the page: they need keys.
    let page_editor = in_page(el) && el.text("AXRole").as_deref() == Some("AXTextArea");
    if let Some(old) = &before
        && !page_editor
        && !secret
        // Finder shows a value set from outside in its name box, and drops it.
        && !is_name_box(t, el)
        && el.flag("AXEnabled") != Some(false)
    {
        let picked = if over { el.selection().filter(|(_, length)| *length > 0) } else { None };
        let want = keys::put_in(old, text, picked);
        // A text view takes an insertion, which keeps its styling and undo history.
        if el.text("AXRole").as_deref() == Some("AXTextArea") && el.settable("AXSelectedText") {
            let end = old.encode_utf16().count();
            if picked.is_some() || el.set_caret(end).is_ok() {
                match el.set("AXSelectedText", &Cf::string(text)) {
                    Ok(()) if wait_for(400, || el.text("AXValue").as_deref() == Some(&want)) => return Ok("ax_insert"),
                    Err(AxFailure::Unsupported) => {}
                    _ => return Err(unconfirmed("the insertion")),
                }
            }
        }
        if !text.contains(['\n', '\t']) && el.settable("AXValue") {
            match el.set("AXValue", &Cf::string(&want)) {
                Ok(()) if wait_for(400, || el.text("AXValue").as_deref() == Some(&want)) => return Ok("ax_value"),
                Err(AxFailure::Unsupported) => {}
                _ => return Err(unconfirmed("the typed text")),
            }
        }
    }
    // A field can select all it holds when it gets the keyboard, and the text would replace that. A field that had the
    // keyboard before keeps its caret and selection, which may be meant.
    let had = el.flag("AXFocused") == Some(true);
    keys_to(t, el)?;
    let typing = typing_for(el);
    if let Some(old) = &before
        && !had
        && !secret
        && typing == keys::Typing::Chunks
        && !is_name_box(t, el)
    {
        let _ = el.set_caret(old.encode_utf16().count());
    }
    // A Tab can change both the destination and how it takes keys. Confirm each field before leaving it.
    let mut remaining = text;
    let (mut old, mut secure, mut soft, mut mode) = (before, secret, page_editor, typing);
    loop {
        let split = remaining.split_once('\t');
        let part = split.map_or(remaining, |(part, _)| part);
        if !part.is_empty() {
            input::type_text(|| typing_pid(t, el), part, soft, mode).map_err(typing_error)?;
            if !secure && let Some(value) = old.take() && el.text("AXRole").as_deref().is_some_and(keys::is_text_field) {
                confirm_typed(el, &value, part)?;
            }
        }
        let Some((_, rest)) = split else { break };
        let editor = if el.text("AXRole").as_deref() == Some("AXTextArea") { el.text("AXValue") } else { None };
        let tab = keys::Chord { flags: 0, key: 48 };
        typing_pid(t, el).and_then(|pid| input::press_keys(pid, tab)).map_err(typing_error)?;
        if rest.is_empty() && !submit {
            break;
        }
        *el = follow_tab(t, el, editor.as_deref())?;
        remaining = rest;
        secure = el.text("AXSubrole").as_deref() == Some("AXSecureTextField");
        old = if secure { None } else { el.text("AXValue") };
        soft = in_page(el) && el.text("AXRole").as_deref() == Some("AXTextArea");
        mode = typing_for(el);
    }
    Ok("posted_keys")
}

fn confirm_typed(el: &Ax, old: &str, text: &str) -> Done<()> {
    // As long as the field changes, its app is still taking in the keys.
    let (mut now, mut cut) = (old.to_string(), None);
    while wait_for(600, || match el.text("AXValue") {
        Some(value) if value != now => {
            now = value;
            true
        }
        _ => false,
    }) {
        cut = keys::cut_off(old, &now, text);
        if cut.is_none() {
            return Ok(());
        }
        if out_of_time() {
            break;
        }
    }
    let Some(came) = cut else { return Err(unconfirmed("the typed text")) };
    Err(RpcError::new(ErrorCode::Timeout, format!("only the beginning of the text is in the field: {came} characters, spaces not counted"))
        .retryable(false)
        .hint("the field may allow no more; read it before typing the rest"))
}

/// The one text field inside a named group, which is what a name such as "Name Box" means.
fn only_field(el: &Ax) -> Option<Ax> {
    /// False: too many controls to look at, so nobody knows whether a field is the only one.
    fn collect(el: &Ax, depth: u8, found: &mut Vec<Ax>) -> bool {
        let children = el.elements("AXChildren").unwrap_or_default();
        children.len() <= 20
            && children.into_iter().all(|child| match child.text("AXRole").as_deref() {
                Some(role) if keys::is_text_field(role) => {
                    found.push(child);
                    true
                }
                Some("AXGroup") if depth > 0 => collect(&child, depth - 1, found),
                _ => true,
            })
    }
    if el.text("AXRole").as_deref() != Some("AXGroup") {
        return None;
    }
    let mut found = Vec::new();
    if collect(el, 4, &mut found) && found.len() == 1 { found.pop() } else { None }
}

/// The field for the address in a browser's own bar.
fn address_field(t: &Target) -> Option<Ax> {
    let mut queue: VecDeque<(Ax, u8)> = [(t.root.clone(), 0)].into();
    while let Some((el, depth)) = queue.pop_front() {
        for child in el.elements("AXChildren").unwrap_or_default() {
            match child.text("AXRole").as_deref() {
                Some("AXTextField") if !in_page(&child) => return Some(child),
                Some("AXGroup" | "AXToolbar" | "AXSplitGroup") if depth < 9 && !in_page(&child) => queue.push_back((child, depth + 1)),
                _ => {}
            }
        }
    }
    None
}

/// A press on a cell or a sheet's tab in LibreOffice. None: a press like any other.
fn office_press(t: &Target, el: &Ax, count: u8) -> Option<Done<(&'static str, String)>> {
    if office::kit(t.pid) != office::Kit::Office {
        return None;
    }
    if office::is_cell(el) {
        return Some(office::click_cell(t, el, count));
    }
    if office::is_sheet_tab(el) {
        return Some(office::show_sheet(t, el));
    }
    // A button is meant for the cells whose address waits in the Name Box.
    office::go_where_asked(t, false).err().map(Err)
}

fn toggle_value(value: &Cf) -> Option<i64> {
    value.as_i64().or_else(|| value.as_bool().map(i64::from))
}

fn set_value(t: &Target, el: &Ax, node: &UiNode, value: &str) -> Done<String> {
    let name = format!("{:?}", node.name);
    if node.role == "PopUpButton" {
        return choose(t, el, &name, value);
    }
    if matches!(node.role.as_str(), "CheckBox" | "RadioButton") {
        let kind = if node.role == "CheckBox" { "checkbox" } else { "radio button" };
        let on = match value.trim().to_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => true,
            "off" | "false" | "0" | "no" => false,
            _ => return fail(ErrorCode::InvalidRequest, format!("a {kind} takes on or off")),
        };
        if !on && kind == "radio button" {
            return fail(ErrorCode::InvalidRequest, "a radio button turns off when another one is turned on");
        }
        let state = || box_state(el);
        let mut current = None;
        if !wait_for(PAGE_WAIT, || {
            current = state();
            current.is_some()
        }) {
            return Err(unconfirmed(&format!("the {kind} state")));
        }
        if current != Some(i64::from(on)) {
            press(t, el, &node.role, &name)?;
            if !wait_for(400, || state() == Some(i64::from(on))) {
                return Err(unconfirmed(&format!("the {kind} change")));
            }
        }
        return Ok(format!("{name} is {}", if on { "on" } else { "off" }));
    }
    if takes_number(&node.role) {
        // Not every box with steps is for numbers, but nothing else moves a slider.
        match value.trim().parse().ok().filter(|n: &f64| n.is_finite()) {
            Some(n) => return Ok(set_range(t, el, node, n)?.1),
            None if node.role == "Spinner" => {}
            None => return fail(ErrorCode::InvalidRequest, format!("{} {name} takes a plain number, not {value:?}", node.role)),
        }
    }
    if office::kit(t.pid) == office::Kit::Office && keys::is_text_field(&el.text("AXRole").unwrap_or_default()) && office::is_field(t, el) {
        office::type_over(t, el, value)?;
        return Ok(format!("typed over {name}"));
    }
    if !el.settable("AXValue") {
        return Err(RpcError::new(ErrorCode::Unsupported, format!("{} {name} takes no value", node.role))
            .hint("type into it, or press it"));
    }
    let before = el.attr("AXValue").ok();
    let page_editor = in_page(el) && el.text("AXRole").as_deref() == Some("AXTextArea");
    if !page_editor {
        el.set("AXValue", &Cf::string(value)).map_err(|e| act_error(e, node))?;
    }
    let secret = el.text("AXSubrole").as_deref() == Some("AXSecureTextField");
    // Only a field for text must show what it was given.
    let shows = |now: String| now == value || node.role != "Edit" && keys::shows(&now, value);
    if !secret && !wait_for(if page_editor { 0 } else { 400 }, || el.text("AXValue").is_some_and(shows)) {
        // Editors in web pages ignore a new value: replace what they hold by typing over it.
        if page_editor && let Some(old) = before.as_ref().and_then(Cf::as_string) {
            keys_to(t, el)?;
            el.set_selection(0, old.encode_utf16().count()).map_err(|e| act_error(e, node))?;
            if value.is_empty() {
                let backspace = keys::Chord { flags: 0, key: 51 };
                typing_pid(t, el).and_then(|pid| input::press_keys(pid, backspace)).map_err(typing_error)?;
            } else {
                input::type_text(|| typing_pid(t, el), value, page_editor, typing_for(el)).map_err(typing_error)?;
            }
            // An editor may keep an empty line.
            if wait_for(600, || el.text("AXValue").is_some_and(|v| v == value || value.is_empty() && v.trim().is_empty())) {
                return Ok(format!("{} {name}", if value.is_empty() { "cleared" } else { "typed over" }));
            }
        }
        // A date is no text, and a box may write a value in a way of its own.
        if node.role != "Edit" && el.attr("AXValue").is_ok_and(|now| before != Some(now)) {
            return Ok(format!("set {name}; it changed, but does not show the value as it was given, so read it"));
        }
        let error = unconfirmed(&format!("the value of {name}"));
        return Err(if node.role == "DateField" { error.hint("type the numbers into its day, month and year, one by one") } else { error });
    }
    Ok(format!("set {name}"))
}

fn takes_number(role: &str) -> bool {
    matches!(role, "Slider" | "Spinner" | "ScrollBar")
}

/// Move a slider, and check that it moved: sliders in web pages accept a value and ignore it.
fn set_range(t: &Target, el: &Ax, node: &UiNode, want: f64) -> Done<(&'static str, String)> {
    let number = |name: &str| el.attr(name).ok().and_then(|v| v.as_f64());
    let now = || number("AXValue");
    let range = || (number("AXMinValue").unwrap_or(0.0), number("AXMaxValue").unwrap_or(100.0));
    let stepper = node.role == "Spinner";
    // A number box in a page may have no limits, and says 0 for both.
    let free = || stepper && range() == (0.0, 0.0) && in_page(el) && el.actions().iter().any(|a| a == "AXIncrement");
    wait_for(PAGE_WAIT, || range().0 < range().1 || free());
    let (low, high) = if free() { (f64::NEG_INFINITY, f64::INFINITY) } else { range() };
    if want < low || want > high {
        return fail(ErrorCode::InvalidRequest, format!("{:?} goes from {low} to {high}", node.name));
    }
    let close = |slack: f64| now().is_some_and(|v| (v - want).abs() <= slack);
    // Years go from 1 to 275760, and near is not enough there. A stepper comes to the value or it does not.
    let fine = if stepper { 1e-6 } else { (high - low) / 1_000.0 };
    let done = |tier| Ok((tier, format!("set {:?} to {}", node.name, now().unwrap_or(want))));
    let start = now();
    // A box in a page takes a number as empty text.
    let value = if in_page(el) { Cf::string(&want.to_string()) } else { Cf::number(want) };
    let set = el.set("AXValue", &value);
    match set {
        // A stepper may take steps and no value.
        Err(e) if e != AxFailure::Unsupported || !takes_number(&node.role) => return Err(act_error(e, node)),
        _ => {}
    }
    if wait_for(if set.is_ok() { 200 } else { 0 }, || close(fine)) {
        return done("ax_value");
    }
    // A stepper has no track to click on.
    if let Some(rect) = el.rect().filter(|r| !stepper && !r.is_empty() && high > low && r.width > r.height) {
        // The middle of the knob, which is about as wide as the track is tall, marks the value.
        let knob = f64::from(rect.height).min(f64::from(rect.width) / 4.0);
        let along = (want - low) / (high - low) * (f64::from(rect.width) - knob) + knob / 2.0;
        let at = Point { x: rect.x + along.round() as i32, y: rect.center().y };
        // A slider that cannot be clicked, because it is out of sight or covered, may still take steps.
        if click_on(t, el, Some(at), MouseButton::Left, 1).is_ok() {
            wait_for(300, || close(fine));
        }
    }
    for n in 0..roles::STEPS {
        let Some(before) = now().filter(|_| !close(fine) && !out_of_time()) else { break };
        let step = if before < want { "AXIncrement" } else { "AXDecrement" };
        if el.perform(step).is_err() || !wait_for(150, || now() != Some(before)) {
            break;
        }
        if stepper && n == 0 && let Some(v) = now().filter(|v| roles::too_far(before, *v, want)) {
            let _ = el.perform(if before < want { "AXDecrement" } else { "AXIncrement" });
            return Err(RpcError::new(ErrorCode::Unsupported, format!("{:?} goes in steps of {}, too many from {before} to {want}", node.name, (v - before).abs()))
                .hint("type the value into it, or into the field beside it"));
        }
        // One step past the value: the slider has no closer position on this side.
        if now().is_some_and(|v| (v - want).abs() >= (before - want).abs()) {
            break;
        }
    }
    // What was close before did not take the value either, when it has not moved.
    let moved = now() != start;
    if moved && close(if stepper { fine } else { (high - low) / 25.0 }) {
        return done("posted_click");
    }
    if let (false, Err(e)) = (moved, set) {
        return Err(act_error(e, node).hint("type into it, or press it"));
    }
    Err(unconfirmed(&format!("the value of {:?}, which shows {}", node.name, now().unwrap_or(f64::NAN))))
}

/// Pick an option of a pop-up button and close its menu again.
fn choose(t: &Target, el: &Ax, name: &str, option: &str) -> Done<String> {
    let items = || -> Vec<Ax> {
        el.elements("AXChildren")
            .unwrap_or_default()
            .iter()
            .filter_map(|menu| menu.elements("AXChildren").ok())
            .flatten()
            .collect()
    };
    if el.text("AXValue").as_deref() == Some(option) {
        return Ok(format!("{name} already shows {option:?}"));
    }
    // A closed list in a web page picks the option whose name is typed. Nothing opens on screen.
    let shows = || el.text("AXValue").is_some_and(|v| v.trim().eq_ignore_ascii_case(option.trim()));
    if in_page(el) {
        keys_to(t, el)?;
        // A page adds keys to what was spelled a moment ago, so a second try starts a new word.
        for pause in [0, 1_100] {
            std::thread::sleep(Duration::from_millis(pause));
            input::spell(|| typing_pid(t, el), option).map_err(typing_error)?;
            if wait_for(350, shows) {
                return Ok(format!("chose {option:?} in {name}"));
            }
        }
        let now = el.text("AXValue").unwrap_or_default();
        return fail(ErrorCode::NotFound, format!("{name} has no option {option:?}; it shows {now:?}"));
    }
    let before = el.text("AXValue");
    if items().is_empty() && choose_closed(t, el, option) {
        return Ok(format!("chose {option:?} in {name}"));
    }
    // Typing may have chosen another option with the same first word. Then the menu has to put that right.
    let typed = el.text("AXValue") != before;
    if typed && out_of_time() {
        return Err(unconfirmed(&format!("the choice in {name}")));
    }
    press(t, el, "PopUpButton", name)?;
    let mut options = Vec::new();
    wait_for(800, || {
        options = items();
        !options.is_empty()
    });
    let title = |i: &Ax| i.text("AXTitle").unwrap_or_default();
    let pick = options.iter().find(|i| title(i) == option).or_else(|| {
        options.iter().find(|i| title(i).trim().to_lowercase() == option.trim().to_lowercase())
    });
    // Never leave a menu open: it takes the person's next key presses.
    let close_menu = || {
        for menu in el.elements("AXChildren").unwrap_or_default() {
            let _ = menu.perform("AXCancel");
        }
    };
    let Some(pick) = pick else {
        let old = options.iter().find(|i| typed && before.as_ref() == Some(&title(i)));
        if old.is_none_or(|old| old.perform("AXPress").is_err()) {
            close_menu();
        }
        if options.is_empty() && has_keyboard(t) {
            let _ = input::press_keys(t.pid, keys::Chord { flags: 0, key: 53 });
        }
        let names: Vec<String> = options.iter().map(title).collect();
        return Err(RpcError::new(ErrorCode::NotFound, format!("{name} has no option {option:?}"))
            .candidates(name_candidates(names.iter().map(String::as_str), option)));
    };
    pick.set_timeout(PRESS_WAIT);
    let chosen = title(pick);
    let _ = pick.perform("AXPress");
    if wait_for(600, || el.text("AXValue").is_some_and(|v| v.trim() == option.trim() || v == chosen)) {
        return Ok(format!("chose {option:?} in {name}"));
    }
    close_menu();
    Err(unconfirmed(&format!("the choice in {name}")))
}

/// Pick an option of a closed pop-up button by typing its first word, and tell whether it shows it now. In a window behind
/// others an opened menu would bring that window over the one in front and take the person's keyboard for a moment.
fn choose_closed(t: &Target, el: &Ax, option: &str) -> bool {
    // The list takes the letters once they have stopped for about a second.
    const TAKES: Duration = Duration::from_millis(1_800);
    let word = keys::first_word(option);
    // The menu needs time as well, if typing does not choose the option.
    let in_front = || screen::front_pid() == Some(t.pid);
    if word.is_empty() || t.window().is_none() || Instant::now() + 2 * TAKES > deadline() || in_front() {
        return false;
    }
    let had = t.app.element("AXFocusedUIElement").filter(|had| had != el);
    let caret = had.as_ref().and_then(Ax::selection);
    let shows = || el.text("AXValue").is_some_and(|v| v.trim().to_lowercase() == option.trim().to_lowercase());
    let chosen = keys_to(t, el).is_ok()
        && input::spell(|| typing_pid(t, el), word).is_ok()
        && wait_for(TAKES.as_millis() as u64, shows);
    if let Some(had) = had {
        let _ = had.set("AXFocused", &Cf::bool(true));
        // A field selects all of its text when it gets the keyboard, and what is typed next would replace that.
        if let Some((start, length)) = caret {
            let _ = had.set_selection(start, length);
        }
    }
    chosen
}

fn submit_field(t: &Target, el: &Ax) -> Done<()> {
    match el.perform("AXConfirm") {
        Ok(()) => return Ok(()),
        Err(AxFailure::Unsupported) => {}
        Err(_) => return Err(unconfirmed("submission")),
    }
    keys_to(t, el)?;
    let enter = keys::Chord { flags: 0, key: 36 };
    input::press_keys(keyboard_pid(t, Some(el))?, enter).map_err(|e| RpcError::new(ErrorCode::Internal, e))
}

// ── menus and windows ───────────────────────────────────────────────────────────────────────

/// What the listing says of a text that was read from the image.
const SEEN: &str = "picture";
const SEEN_ROUGHLY: &str = "picture, read roughly";

fn is_seen(n: &UiNode) -> bool {
    matches!(n.class_name.as_deref(), Some(SEEN | SEEN_ROUGHLY))
}

/// What is said of keys that went to an app that names no controls.
fn unproven(t: &Target) -> String {
    format!("; {} names no controls, so look at a picture of it", t.name)
}

/// Found in the image and without a text, so its name only says where it is.
fn is_icon(n: &UiNode) -> bool {
    is_seen(n) && n.role == "Image"
}

fn seen_node(seen: reading::Seen, is_icon: bool, rough: bool, index: usize, window: Rect) -> UiNode {
    UiNode {
        index,
        role: if is_icon { "Image" } else { "Text" }.into(),
        name: seen.text,
        value: None,
        automation_id: None,
        class_name: Some(if rough && !is_icon { SEEN_ROUGHLY } else { SEEN }.into()),
        framework_id: None,
        runtime_id: vec![seen.id],
        rect: Rect::new(window.x + seen.rect.x, window.y + seen.rect.y, seen.rect.width, seen.rect.height),
        depth: 1,
        enabled: true,
        focused: false,
        offscreen: false,
        selected: None,
        toggle_state: None,
        actions: Vec::new(),
    }
}

/// Whether keys sent to the app reach this window.
pub(super) fn has_keyboard(t: &Target) -> bool {
    match t.app.element("AXFocusedWindow") {
        Some(window) => is_window(t, &window),
        None => t.app.element("AXFocusedUIElement").is_some_and(|el| is_name_box(t, &el)),
    }
}

/// Whether a field is the box in which Finder renames an item. It floats over the app's main window
/// as a window of its own, outside that window's tree.
fn is_name_box(t: &Target, el: &Ax) -> bool {
    el.text("AXRole").as_deref() == Some("AXTextField")
        && el.element("AXParent").is_some_and(|p| p.text("AXRole").as_deref() == Some("AXApplication"))
        && t.app.element("AXMainWindow").is_some_and(|w| is_window(t, &w))
}

/// Whether `window` is the target or a sheet on it. A sheet has a number of its own.
fn is_window(t: &Target, window: &Ax) -> bool {
    let is_target = |w: &Ax| w.window_id().is_some_and(|id| u64::from(id) == t.hwnd);
    is_target(window) || window.text("AXRole").as_deref() == Some("AXSheet") && window.element("AXParent").is_some_and(|p| is_target(&p))
        || is_box_on(t, window)
}

/// Whether a window is only a part of another one that its app draws on top: the field in which a name is changed, or the
/// list below a box. It has no title and no button to close it, and lies within the other one.
fn is_box_on(t: &Target, window: &Ax) -> bool {
    let within = |r: Rect| {
        let place = intersect(r, t.rect);
        !r.is_empty() && place.width * 10 >= r.width * 9 && place.height * 10 >= r.height * 9 && r.width * 2 < t.rect.width * 3 / 2
    };
    window.window_id().is_some_and(|id| u64::from(id) != t.hwnd)
        && window.text("AXTitle").is_none_or(|title| title.is_empty())
        && window.element("AXCloseButton").is_none()
        && window.rect().is_some_and(within)
}

/// Make the window the one that gets keys inside its app, without bringing the app forward.
pub(super) fn take_keyboard(t: &Target) -> Done<()> {
    let behind = t.window().is_some() && screen::front_pid() != Some(t.pid);
    // These name a window that has the keyboard and still drop every key as long as they are not active.
    let active = || t.app.flag("AXFrontmost") == Some(true);
    let deaf = behind && !active() && matches!(office::kit(t.pid), office::Kit::Office | office::Kit::Gtk);
    if !deaf && has_keyboard(t) || behind && make_key(t) && wait_for(300, || has_keyboard(t) && (!deaf || active())) {
        if behind && office::kit(t.pid) == office::Kit::Office {
            office::gets_keys(t.pid);
        }
        return Ok(());
    }
    let other = t.app.element("AXFocusedWindow").filter(|w| !is_window(t, w)).and_then(|w| w.text("AXTitle")).filter(|w| !w.is_empty());
    fail(ErrorCode::FocusNotVerified, match other {
        Some(other) => format!("the requested window does not have the keyboard in this app; its window {other:?} has it and may want an answer first"),
        None => "the requested window does not have the keyboard in this app".into(),
    })
}

/// Refuse what lies under a sheet of its window.
fn not_covered(t: &Target, el: &Ax, name: &str) -> Done<()> {
    let is_sheet = |el: &Ax| el.text("AXRole").as_deref() == Some("AXSheet");
    // An app can keep a sheet that it no longer shows.
    let shown = |sheet: &Ax| match sheet.window_id().filter(|id| Some(*id) != t.window()).and_then(screen::window) {
        Some(own) => own.on_screen || !t.window().and_then(screen::window).is_some_and(|w| w.on_screen),
        None => sheet.rect().is_some_and(|r| !r.is_empty()),
    };
    let children = t.root.elements("AXChildren").unwrap_or_default();
    let Some(sheet) = children.into_iter().find(|child| is_sheet(child) && shown(child)) else { return Ok(()) };
    // Only what leads up to the window without a sheet in between lies under it. The content of a file panel belongs to
    // another process, and its parents may lead nowhere.
    let end = std::iter::successors(Some(el.clone()), |e| e.element("AXParent")).take(200).find(|e| is_sheet(e) || *e == t.root);
    if end.is_none_or(|end| is_sheet(&end)) {
        return Ok(());
    }
    let texts = sheet.elements("AXChildren").unwrap_or_default();
    let asks = texts
        .iter()
        .filter(|c| c.text("AXRole").as_deref() == Some("AXStaticText"))
        .find_map(|c| c.text("AXValue").filter(|v| !v.trim().is_empty()));
    fail(ErrorCode::InvalidRequest, match asks {
        Some(asks) => format!("a dialog lies over {name:?} and has to be answered first: {asks:?}; nothing was done"),
        None => format!("a dialog lies over {name:?} and has to be answered first; nothing was done"),
    })
}

fn make_key(t: &Target) -> bool {
    let before = t.app.element("AXFocusedWindow").and_then(|w| w.window_id());
    let Ok(window) = u32::try_from(t.hwnd) else { return false };
    if office::kit(t.pid) == office::Kit::Office {
        office::gets_keys(t.pid);
    }
    // When a dialog closed, an app in the background can count itself as active and have no window with the keyboard. It
    // gives it to one only when it becomes active, so it stops being so first.
    if before.is_none() && t.app.flag("AXFrontmost") == Some(true) && screen::front_pid() != Some(t.pid) {
        input::resign_key(window);
    }
    input::make_key(window, before)
}

/// Give a control the keys of its window. In the background the window becomes its app's key window
/// first: some fields take the focus or hear keys only then. It keeps its place on the screen.
fn keys_to(t: &Target, el: &Ax) -> Done<()> {
    let ready = || has_keyboard(t) && el.flag("AXFocused") == Some(true);
    if t.window().is_some() && screen::front_pid() != Some(t.pid) {
        // An app that holds itself active already hears keys. Activating it again could end an edit.
        if t.app.flag("AXFrontmost") == Some(true) && ready() {
            return Ok(());
        }
        if make_key(t) {
            // A browser brings itself to the front when its address field is given the focus, but not for a click into it.
            let own_field = office::kit(t.pid) == office::Kit::Chromium && keys::is_text_field(&el.text("AXRole").unwrap_or_default()) && !in_page(el);
            if own_field {
                let active = || t.app.flag("AXFrontmost") == Some(true);
                // The first click after the browser became active can take a while, or be lost.
                for again in [false, true] {
                    if again && !active() {
                        make_key(t);
                    }
                    // A click that comes before the browser knows that it is active makes it come to the front for real.
                    wait_for(1_000, active);
                    let done = ready() || click_on(t, el, None, MouseButton::Left, 1).is_ok() && wait_for(700, ready);
                    // Before a second try as well, or what the person types meanwhile goes into the browser.
                    front_look();
                    if done {
                        return Ok(());
                    }
                }
                return Err(RpcError::new(ErrorCode::FocusNotVerified, "the field did not take the keyboard; nothing was typed").retryable(true));
            }
            let _ = el.set("AXFocused", &Cf::bool(true));
            let done = wait_for(300, ready);
            front_look();
            if done {
                return Ok(());
            }
        }
    }
    focus(el)?;
    take_keyboard(t)
}

// A Tab, Return or a change in the app can move focus between chunks of one request.
fn typing_pid(t: &Target, el: &Ax) -> Result<i32, String> {
    // Nobody waits for the answer any more, and others wait for the engine.
    if out_of_time() {
        return Err("the request ran out of time; some of the text may already have arrived".into());
    }
    keyboard_pid(t, Some(el)).map_err(|_| "keyboard focus changed; some of the text may already have arrived".into())
}

/// The next field, when a Tab has given it the keyboard. Keys that press a button or tick a box are no text.
fn follow_tab(t: &Target, here: &Ax, editor: Option<&str>) -> Done<Ax> {
    let next = || t.app.element("AXFocusedUIElement").filter(|e| e != here);
    // Pages move the keyboard late when the Mac is busy. What is no field for text seldom gives it away at all.
    let text = here.text("AXRole").as_deref().is_some_and(keys::is_text_field);
    let (mut moved, mut kept) = (None, false);
    wait_for(if text { 800 } else { 150 }, || {
        moved = next();
        kept = editor.is_some_and(|old| here.text("AXValue").is_some_and(|now| now != old));
        moved.is_some() || kept
    });
    let next = moved.unwrap_or_else(|| here.clone());
    let window = |e: &Ax| e.element("AXWindow").and_then(|w| w.window_id()).or_else(|| e.window_id());
    let role = next.text("AXRole").unwrap_or_default();
    if !keys::tab_target(&role, next == *here, window(here), window(&next)) {
        return Err(typing_error("Tab did not reach another field in this window; some text may already have arrived".into()));
    }
    typing_pid(t, &next).map_err(typing_error)?;
    Ok(next)
}

pub(super) fn typing_error(e: String) -> RpcError {
    RpcError::new(if out_of_time() { ErrorCode::Timeout } else { ErrorCode::Internal }, e).retryable(false)
}

pub(super) fn out_of_time() -> bool {
    FRONT.with_borrow(|f| f.as_ref().is_some_and(|f| Instant::now() >= f.deadline))
}

/// The process that gets keys: file pickers and some web views run in one of their own.
fn keyboard_pid(t: &Target, expected: Option<&Ax>) -> Done<i32> {
    let focused = t.app.element("AXFocusedUIElement");
    if !has_keyboard(t) || expected.is_some_and(|el| focused.as_ref() != Some(el)) {
        return fail(ErrorCode::FocusNotVerified, "keyboard focus changed; no keys were sent");
    }
    let Some(el) = focused else { return Ok(t.pid) };
    let window = el.element("AXWindow").filter(|_| !is_name_box(t, &el));
    let pid = el.pid().ok_or_else(|| RpcError::new(ErrorCode::FocusNotVerified, "no process owns the keyboard focus"))?;
    if window.map_or(pid != t.pid && el.window_id() != t.window(), |w| !is_window(t, &w)) {
        return fail(ErrorCode::FocusNotVerified, "the focused control belongs to another window");
    }
    Ok(pid)
}

/// An app in the background has no active window, so it turns off the commands that act on one.
fn enable_command(t: &Target, item: &Ax, what: &str) -> Done<()> {
    let enabled = || item.flag("AXEnabled") != Some(false);
    if t.hwnd & MENU_BAR == 0 && screen::front_pid() != Some(t.pid) && (!enabled() || !has_keyboard(t)) {
        make_key(t);
        wait_for(250, || enabled() && has_keyboard(t));
        // An app that was never in front takes longer to turn its commands on.
        wait_for(700, enabled);
    }
    if t.window().is_some() && !has_keyboard(t) {
        return fail(ErrorCode::FocusNotVerified, "the requested window is not the app's key window; no menu command was sent");
    }
    if enabled() {
        return Ok(());
    }
    Err(disabled(what))
}

fn disabled(what: &str) -> RpcError {
    RpcError::new(ErrorCode::Unsupported, format!("the menu command {what} is disabled right now"))
        .hint("it may need a selection first; some apps enable it only while they are in front (focus the window)")
}

/// The menu command a shortcut stands for.
fn menu_command(app: &Ax, chord: keys::Chord) -> Option<Ax> {
    // Menus describe a shortcut by its character and its modifiers besides Command.
    let extra = i64::from(chord.flags & keys::SHIFT != 0)
        | i64::from(chord.flags & keys::OPTION != 0) << 1
        | i64::from(chord.flags & keys::CONTROL != 0) << 2;
    let mut menus = app.element("AXMenuBar")?.elements("AXChildren").ok()?;
    // The first menu is the system's Apple menu.
    menus.drain(..menus.len().min(1));
    let mut queue: VecDeque<(Ax, u8)> = menus.into_iter().map(|m| (m, 0)).collect();
    while let Some((el, depth)) = queue.pop_front() {
        for child in el.elements("AXChildren").unwrap_or_default() {
            let shortcut = child.text("AXMenuItemCmdChar").unwrap_or_default().to_lowercase();
            if !shortcut.is_empty()
                && keys::chord(&[shortcut]).is_ok_and(|c| c.key == chord.key)
                // A plain Command shortcut may have no modifier field at all.
                && child.attr("AXMenuItemCmdModifiers").ok().and_then(|m| m.as_i64()).unwrap_or(0) == extra
            {
                return Some(child);
            }
            if depth < 5 {
                queue.push_back((child, depth + 1));
            }
        }
    }
    None
}

fn window_state(t: &Target, state: WindowStateOp) -> Done<(&'static str, String)> {
    let refuse = |e: AxFailure| RpcError::new(ErrorCode::Unsupported, format!("the window does not allow this: {e}"));
    match state {
        WindowStateOp::Focus => {
            // Here and not when the request begins: another one may use the app until this one has the engine.
            order::let_go();
            let _ = t.root.set("AXMinimized", &Cf::bool(false));
            let _ = t.root.perform("AXRaise");
            *FOCUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((t.pid, Instant::now()));
            screen::activate(t.pid);
            if !wait_for(1_000, || screen::front_pid() == Some(t.pid) && has_keyboard(t)) {
                return fail(ErrorCode::FocusNotVerified, format!("{} did not come to the front", t.name));
            }
        }
        WindowStateOp::Minimize => t.root.set("AXMinimized", &Cf::bool(true)).map_err(refuse)?,
        WindowStateOp::Restore => t.root.set("AXMinimized", &Cf::bool(false)).map_err(refuse)?,
        // The green button would switch to full screen, on a Space of its own, and the next press back again.
        WindowStateOp::Maximize => return maximize(t),
        WindowStateOp::Close => close(t)?,
    }
    Ok(("window_state", format!("window {state:?}")))
}

/// Fill what the menu bar and the Dock leave free on the window's display.
fn maximize(t: &Target) -> Done<(&'static str, String)> {
    if t.root.flag("AXFullScreen") == Some(true) {
        return Ok(("window_state", "the window is in full screen already".into()));
    }
    let cannot = |why: String| RpcError::new(ErrorCode::Unsupported, format!("the window cannot be maximized: {why}"));
    if !t.root.settable("AXSize") {
        return Err(cannot("its size is fixed".into()));
    }
    if t.root.flag("AXMinimized") == Some(true) {
        t.root.set("AXMinimized", &Cf::bool(false)).map_err(|e| cannot(e.to_string()))?;
    }
    let area = screen::work_area(t.rect);
    let corner = || t.root.set_point("AXPosition", f64::from(area.x), f64::from(area.y));
    // Placed again at its final size, as `Place` does.
    corner()
        .and_then(|()| t.root.set_size("AXSize", f64::from(area.width), f64::from(area.height)))
        .and_then(|()| corner())
        .map_err(|e| cannot(e.to_string()))?;
    // Some windows grow by whole lines of text, and end a little smaller.
    let full = |r: Rect| area.width - r.width < 40 && area.height - r.height < 40;
    wait_for(500, || t.root.rect().is_some_and(full));
    let now = t.root.rect().unwrap_or(t.rect);
    // One that can grow only one way, like System Settings, may fill the screen that way already.
    let filled = area.width - now.width < 40 || area.height - now.height < 40;
    if !filled && (now.width, now.height) == (t.rect.width, t.rect.height) {
        return Err(cannot("it kept its size".into()));
    }
    Ok(("window_state", format!("window now at ({}, {}) {}x{}", now.x, now.y, now.width, now.height)))
}

/// Press the close button, and look whether the window went.
fn close(t: &Target) -> Done<()> {
    let on_screen = || t.window().and_then(screen::window).map(|w| w.on_screen);
    let shown = on_screen() == Some(true);
    // Some apps keep a closed window as a hidden one. A minimized window is hidden too, but its app still lists it.
    let unlisted = || t.app.elements("AXWindows").is_ok_and(|all| all.iter().all(|w| w.window_id() != t.window()));
    let gone = || on_screen().is_none_or(|now| !now && (shown || unlisted()));
    let watch = Watch::new(t.pid);
    let button = t.root.element("AXCloseButton").ok_or(AxFailure::Unsupported);
    // An app that ends with its last window can be gone before it answers, and one that asks first may
    // answer only after its question. So the window tells what happened, not the answer.
    if let Err(e @ AxFailure::Unsupported) = button.and_then(|b| b.perform("AXPress")) {
        return Err(RpcError::new(ErrorCode::Unsupported, format!("the window does not allow this: {e}")));
    }
    let mut opened = None;
    wait_for(1_000, || gone() || {
        opened = watch.opened();
        opened.is_some()
    });
    // What opened may also be a window that takes the place of the closed one.
    if wait_for(if opened.is_some() { 400 } else { 0 }, gone) {
        return Ok(());
    }
    let opened = opened.map_or(String::new(), |o| format!("; it {o}"));
    Err(RpcError::new(ErrorCode::Timeout, format!("the close button was pressed, but the window is still open{opened}"))
        .retryable(false)
        .hint("the app may be asking whether to save: observe the window and answer it"))
}

// ── requests that wait without holding the engine ───────────────────────────────────────────

pub fn wait_change(engine: &Mutex<Engine>, req: &WaitChangeRequest) -> Done<ResponsePayload> {
    let lock = || engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let start = Instant::now();
    let deadline = start + Duration::from_millis(req.timeout_ms.min(600_000));
    let app = lock().target(req.hwnd)?.app;
    let (events, caret) = (std::cell::Cell::new(0u64), std::cell::Cell::new(0u64));
    let watcher = Watcher::new(&app, &events, &caret);
    let seen = || events.get() + caret.get();
    let mut quiet_since = Instant::now();
    let mut last = 0;
    loop {
        let met = match &req.condition {
            WaitCondition::Changed => seen() > 0,
            WaitCondition::Stable => quiet_since.elapsed() >= Duration::from_millis(req.quiet_ms),
            WaitCondition::TextPresent { text } | WaitCondition::TextGone { text } => {
                let present = holds_text(&mut lock(), req.hwnd, text, matches!(req.condition, WaitCondition::TextGone { .. }));
                match (&req.condition, present) {
                    (WaitCondition::TextPresent { .. }, Ok(found)) => found,
                    (_, Ok(found)) => !found,
                    // A window that closed no longer holds the text.
                    (WaitCondition::TextGone { .. }, Err(e)) if e.code == ErrorCode::NotFound
                        && u32::try_from(req.hwnd).is_ok_and(|id| screen::window(id).is_none()) => true,
                    // The request ran out during this look, and with it the wait.
                    (_, Err(e)) if e.code == ErrorCode::Timeout => false,
                    (_, Err(e)) => return Err(e),
                }
            }
        };
        let result = |satisfied: bool, reason: &str| {
            Ok(ResponsePayload::WaitChange { satisfied, events_seen: seen(), wake_reason: reason.into() })
        };
        if met {
            return result(true, match req.condition {
                WaitCondition::Changed => "changed",
                WaitCondition::Stable => "stable",
                WaitCondition::TextPresent { .. } => "text_present",
                WaitCondition::TextGone { .. } => "text_gone",
            });
        }
        if Instant::now() >= deadline {
            return result(false, "timeout");
        }
        // Not every app announces every change, so look again now and then without one.
        let step = if matches!(req.condition, WaitCondition::Stable) { 30 } else { 250 };
        let until = deadline.min(Instant::now() + Duration::from_millis(step));
        match &watcher {
            Some(watcher) => watcher.wait(until),
            None => std::thread::sleep(until.saturating_duration_since(Instant::now())),
        }
        if seen() != last {
            last = seen();
            quiet_since = Instant::now();
        }
    }
}

fn holds_text(engine: &mut Engine, hwnd: u64, text: &str, gone: bool) -> Done<bool> {
    let want = text.to_lowercase();
    let look = |nodes: &[UiNode], truncated: bool| {
        let found = nodes.iter().any(|n| {
            n.name.to_lowercase().contains(&want) || n.value.as_deref().is_some_and(|v| v.to_lowercase().contains(&want))
        });
        if gone && !found && truncated {
            return fail(ErrorCode::Unsupported, "the listing was incomplete; cannot confirm that text is absent");
        }
        Ok(found)
    };
    // The first look at a window waits for its page, and a large one is not read twice for it.
    if engine.ledger.latest(hwnd).is_none() {
        engine.refresh(&whole(hwnd))?;
        let snap = engine.ledger.latest(hwnd).expect("just published");
        let found = look(&snap.nodes, snap.truncated)?;
        let read_roughly = |n: &UiNode| n.class_name.as_deref() == Some(SEEN_ROUGHLY);
        if found || !gone || !(roles::names_nothing(&snap.nodes, &snap.title) || snap.nodes.iter().any(read_roughly)) {
            return Ok(found);
        }
    }
    let t = engine.target(hwnd)?;
    let scope = ObserveScope { max_nodes: 5_000, max_depth: 64, include_offscreen: true, traverse_document: true };
    let mut walked = Engine::walk_from(&t, scope, None)?;
    let sure = engine.add_seen(&t, scope, &mut walked)?;
    let found = look(&walked.0, walked.2)?;
    // Not to find a text in an image that could not be read well does not mean that it is gone.
    if gone && !found && !sure {
        return Ok(true);
    }
    // Only the look that ends the wait is kept, for the labels of the next step. A listing for each look would soon push
    // out those whose tokens agents still hold, of other windows too.
    if found != gone {
        engine.keep(&t, scope, walked);
    }
    Ok(found)
}

/// Start or reuse an app, file or URL without bringing it to the front.
pub fn launch(engine: &Mutex<Engine>, step: &LaunchStep, request_deadline: Instant) -> Done<ResponsePayload> {
    let list = || engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner).windows(true);
    let before = list();
    let is_file = step.path.contains('/');
    let mut open = Command::new("/usr/bin/open");
    open.arg("-g");
    if !(is_file || step.path.contains(':')) {
        open.arg("-a");
    }
    open.arg(&step.path);
    if !step.args.is_empty() {
        open.arg("--args").args(&step.args);
    }
    if Instant::now() >= request_deadline {
        return fail(ErrorCode::Timeout, "request expired before launching");
    }
    let out = open.output().map_err(|e| RpcError::new(ErrorCode::Internal, format!("could not run open: {e}")))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(RpcError::new(ErrorCode::NotFound, format!("could not open {:?}: {why}", step.path))
            .hint("pass an app name (TextEdit), a full path or a URL"));
    }
    // An app is named by its bundle; a file or URL opens in whatever app owns it.
    let stem = step.path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let app = stem.strip_suffix(".app").unwrap_or(stem);
    let document = is_file && !stem.ends_with(".app") || step.path.contains(':');
    let handler = if document { screen::handler(&step.path) } else { None };
    let known = |w: &WindowInfo| before.iter().any(|b| b.hwnd == w.hwnd);
    let found = |w: WindowInfo, new_window: bool| ResponsePayload::Launch {
        new_window,
        pid: Some(w.pid),
        hwnd: Some(w.hwnd),
        title: Some(w.title),
        process_name: Some(w.process_name),
    };
    let start = Instant::now();
    let deadline = request_deadline.min(start + Duration::from_millis(step.timeout_ms.min(60_000)));
    let give_back = |opened: u32| {
        front_use(opened as i32);
        front_used();
        front_look();
    };
    // A file or link belongs to the app that opens its kind, whatever that app is called. An app is known by the
    // file name of its bundle: the process of "Visual Studio Code" is called "Code".
    let ours = |pid: i32| match (&handler, document) {
        (Some(url), true) => screen::bundle_url(pid).as_ref() == Some(url),
        (None, true) => false,
        _ => screen::bundle_name(pid).is_some_and(|name| name.to_lowercase() == format!("{}.app", app.to_lowercase())),
    };
    let named = WindowSelector { title: None, process: Some(app.into()) };
    let bare_after = Duration::from_secs(3);
    let wanted = |w: &WindowInfo| match &step.wait_window {
        Some(selector) => selector.matches(w),
        None => !document && named.matches(w) || ours(w.pid as i32),
    };
    let mut asked = start;
    loop {
        // The list of menu bar apps is kept for a while, and an app that just started is not in it. Others go on using
        // the engine while all are asked.
        if step.wait_window.is_none() && start.elapsed() > bare_after && asked.elapsed() > Duration::from_secs(1) {
            let apps = ask_menu_apps();
            asked = Instant::now();
            engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner).menu_apps = Some((asked, apps));
        }
        let windows = list();
        // The app may come forward long before its window, or without one.
        if let Some(pid) = screen::front_pid().filter(|&pid| ours(pid)) {
            give_back(pid as u32);
        }
        if let Some(w) = windows.iter().find(|w| !known(w) && w.hwnd & MENU_BAR == 0 && !w.is_minimized && wanted(w)) {
            give_back(w.pid);
            return Ok(found(w.clone(), true));
        }
        // A running app may simply show the window it already had.
        // One that starts in the background may open none until it gets a command.
        let old = windows.iter().find(|w| known(w) && w.hwnd & MENU_BAR == 0 && wanted(w));
        // Who names a window to wait for is not helped by an app without one.
        let bare = windows.iter().find(|w| w.hwnd & MENU_BAR != 0 && step.wait_window.is_none() && wanted(w));
        let waited = start.elapsed();
        if let Some(w) = old.filter(|_| waited > Duration::from_millis(1_200)).or(bare.filter(|_| waited >= bare_after)) {
            give_back(w.pid);
            return Ok(found(w.clone(), false));
        }
        if Instant::now() >= deadline {
            return Ok(ResponsePayload::Launch { new_window: false, pid: None, hwnd: None, title: None, process_name: None });
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn encode(image: &screen::Image, format: ImageFormat, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match format {
        ImageFormat::Jpeg => {
            let side = |n: u32| u16::try_from(n).map_err(|_| "the window is too large for a JPEG".to_string());
            jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100))
                .encode(&image.rgba, side(image.width)?, side(image.height)?, jpeg_encoder::ColorType::Rgba)
                .map_err(|e| format!("could not encode the image: {e}"))?;
        }
        ImageFormat::Png => {
            // The fourth byte is padding, not transparency.
            let rgb: Vec<u8> = image.rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
            let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_compression(png::Compression::Fast);
            encoder
                .write_header()
                .and_then(|mut w| w.write_image_data(&rgb))
                .map_err(|e| format!("could not encode the image: {e}"))?;
        }
    }
    Ok(out)
}
