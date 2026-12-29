//! Keeps the person's window on top while an app behind it is used.
//!
//! An app that shows a menu, a sheet or a new window brings the window it belongs to forward with it, over the one the
//! person works in, and may leave it there. No program can order the windows of another one, but the person's app can be
//! asked to raise its own. So the order is watched during an act and shortly after it, and put right at once.
//! Learned from Cua Driver (MIT).

use super::ax::{Ax, AxFailure};
use super::{input, screen};
use crate::front::{self, MAX_PUT_BACKS, Stacked};
use objc2::rc::autoreleasepool;
use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::time::{Duration, Instant};

/// How long after an act a window may still come up: a sheet or dialog that the act led to.
const TAIL: Duration = Duration::from_millis(1_500);
/// How often the order is looked at.
const BEAT: Duration = Duration::from_millis(3);
/// How long the person's app may take to answer.
const LIMIT: Duration = Duration::from_millis(250);
/// How long a click of the person may take to bring an app forward.
const CLICK: Duration = Duration::from_millis(500);

/// An app that an act uses.
struct Used {
    app: i32,
    /// The windows of the app in front that were above all of this app.
    under: Vec<u32>,
    until: Instant,
}

impl Used {
    fn see(&mut self, stack: &[Stacked], front: i32) {
        let new = front::above(stack, front, self.app);
        self.under.extend(new.into_iter().filter(|id| !self.under.contains(id)).collect::<Vec<_>>());
    }
}

struct Watch {
    /// The app in front, which is the person's as long as it is none of the used ones.
    front: i32,
    used: Vec<Used>,
    put_back: u8,
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
static STARTED: Condvar = Condvar::new();

fn watch() -> MutexGuard<'static, Option<Watch>> {
    WATCH.lock().unwrap_or_else(PoisonError::into_inner)
}

fn stack() -> Vec<Stacked> {
    screen::windows(false).iter().map(|w| (w.pid, w.id, w.ordinary())).collect()
}

/// An act on `app` begins, and ends by `deadline`: windows of `app` stay below the person's.
pub fn keep_below(app: i32, deadline: Instant) {
    let stack = stack();
    let Some(front) = screen::front_pid() else { return };
    let until = deadline + TAIL;
    let mut now = watch();
    let w = now.get_or_insert(Watch { front, used: Vec::new(), put_back: 0 });
    w.put_back = 0;
    w.used.retain(|u| u.app == app || Instant::now() < u.until);
    match w.used.iter_mut().find(|u| u.app == app) {
        // What was above before still counts: the last act may have brought a window up that is over it now.
        Some(known) => known.until = until,
        None => w.used.push(Used { app, under: Vec::new(), until }),
    }
    w.look(front, &stack);
    drop(now);
    static THREAD: Once = Once::new();
    THREAD.call_once(|| {
        std::thread::spawn(run);
    });
    STARTED.notify_one();
}

/// The act on these apps is over. What it led to may still come up.
pub fn acted(apps: &[i32]) {
    let until = Instant::now() + TAIL;
    let mut now = watch();
    now.iter_mut().flat_map(|w| &mut w.used).filter(|u| apps.contains(&u.app)).for_each(|u| u.until = u.until.min(until));
}

/// The agent was asked to bring something forward.
pub fn let_go() {
    *watch() = None;
}

/// The topmost window of the app in front, which the used apps have to stay below.
struct Top {
    app: i32,
    window: u32,
    /// Found before it is needed, because a covered window has to come back at once.
    el: Option<Ax>,
}

fn run() {
    let mut top = None;
    loop {
        let mut now = watch();
        while now.is_none() {
            top = None;
            now = STARTED.wait(now).unwrap_or_else(PoisonError::into_inner);
        }
        drop(now);
        // This thread never ends, so what the system leaves to a pool has to go after each look.
        let pause = autoreleasepool(|_| turn(&mut top));
        // The next act does not wait for the end of a long pause.
        drop(STARTED.wait_timeout(watch(), pause));
    }
}

/// Look at the order once, put it right, and tell how long to wait until the next look.
fn turn(top: &mut Option<Top>) -> Duration {
    // Nothing slow happens while the watch is locked, because acts wait for it.
    let used: Vec<i32> = watch().iter().flat_map(|w| &w.used).map(|u| u.app).collect();
    let front = screen::front_pid();
    if let Some(top) = &*top
        && Some(top.app) == front
        && !screen::above(top.window).iter().any(|w| w.ordinary() && used.contains(&w.pid))
        && watch().as_ref().is_some_and(|w| w.used.iter().all(|u| Instant::now() < u.until))
    {
        return BEAT;
    }
    let stack = stack();
    let mut now = watch();
    let Some(w) = now.as_mut() else { return Duration::ZERO };
    w.used.retain(|u| Instant::now() < u.until);
    if w.used.is_empty() {
        *now = None;
        return Duration::ZERO;
    }
    let mut windows = front.map_or_else(Vec::new, |front| w.look(front, &stack));
    let mut pause = BEAT;
    if !windows.is_empty() {
        // An app that is busy raises its window late, and one that insists is not fought until the next act. What was
        // above is still known then.
        pause *= 1 << w.put_back;
        if w.put_back < MAX_PUT_BACKS {
            w.put_back += 1;
        } else {
            windows.clear();
        }
    }
    drop(now);
    if let (Some(app), Some(first)) = (front, windows.first()) {
        // The person may have gone on to another window of the app since this one was found.
        let ready = top.as_mut().filter(|top| top.app == app && top.window == *first);
        match ready.as_ref().and_then(|top| top.el.as_ref()).map(|el| el.perform("AXRaise")) {
            // One that did not answer in time does it later.
            Some(Ok(()) | Err(AxFailure::NoAnswer)) => {}
            _ => {
                if let Some(top) = ready {
                    top.el = None;
                }
                raise(app, &windows);
            }
        }
    }
    let first = front.and_then(|app| Some((app, stack.iter().find(|w| w.2 && w.0 == app)?.1)));
    if top.as_ref().map(|top| (top.app, top.window)) != first {
        *top = first.map(|(app, window)| {
            let el = if used.contains(&app) { None } else { focused(app).filter(|el| el.window_id() == Some(window)) };
            Top { app, window, el }
        });
    }
    pause
}

/// The window of an app that has the keyboard. The app may be busy, and the order is not watched while it is asked.
fn focused(app: i32) -> Option<Ax> {
    let app = Ax::app(app);
    app.set_timeout(LIMIT);
    let window = app.element("AXFocusedWindow")?;
    window.set_timeout(LIMIT);
    Some(window)
}

impl Watch {
    /// The person's windows that a used app came over and that have to go back on top now.
    fn look(&mut self, front: i32, stack: &[Stacked]) -> Vec<u32> {
        // The person went to an app in use, or it took the front by itself. Then that is given back elsewhere, and the
        // order counts again after it.
        if self.used.iter().any(|u| u.app == front) {
            return Vec::new();
        }
        // The person went on to another app during the act, or a system dialog was in front for a moment. What was above
        // of the first app is kept for its return.
        if self.front != front {
            self.front = front;
            self.put_back = 0;
        }
        // All of them first: a window of one that is put back must not hide what is above the next one.
        self.used.iter_mut().for_each(|used| used.see(stack, front));
        for used in &mut self.used {
            let windows = front::covered(stack, front, used.app, &used.under);
            if windows.is_empty() {
                continue;
            }
            // A click of the person may just now be bringing that window up. Its app is in front a moment later, or the
            // window stays to be put back.
            if input::person_acted(CLICK) {
                used.until = used.until.max(Instant::now() + 2 * CLICK);
                continue;
            }
            return windows;
        }
        Vec::new()
    }
}

/// Bring one of these windows of an app over those of others: the one with the keyboard, else the topmost.
fn raise(app: i32, windows: &[u32]) {
    let is_in = |w: &Ax| w.window_id().is_some_and(|id| windows.contains(&id));
    let found = focused(app).filter(is_in).or_else(|| {
        let app = Ax::app(app);
        app.set_timeout(LIMIT);
        let all = app.elements("AXWindows").unwrap_or_default();
        windows.iter().find_map(|id| all.iter().find(|w| w.window_id() == Some(*id)).cloned())
    });
    if let Some(found) = found {
        found.set_timeout(LIMIT);
        let _ = found.perform("AXRaise");
    }
}
