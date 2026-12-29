//! Shows acts to a program that draws them, while it listens on `show.sock` beside the daemon's own socket.
//!
//! It hears of every act just before the act is carried out, and may take a moment to answer "go". It cannot
//! change anything: no socket, an error, silence or a late answer only mean that the request goes on alone.

use serde_json::{Value, json};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use winhand_proto::protocol::ActionKind;
use winhand_proto::geometry::Rect;

/// One act waits at most this long, and all acts of one request together.
const PER_ACT: Duration = Duration::from_millis(500);
const PER_REQUEST: Duration = Duration::from_secs(4);
/// Less time than this is not worth a drawing.
const LEAST: Duration = Duration::from_millis(80);

struct Hands {
    line: UnixStream,
    /// Acts that may still come, and the time left for showing them.
    acts: u32,
    left: Duration,
    /// Nothing is shown in the second half of a request's time.
    until: Instant,
}

thread_local! {
    /// A request runs on one thread from start to end.
    static HANDS: RefCell<Option<Hands>> = const { RefCell::new(None) };
}

/// Hangs up when the request is over.
pub struct Request;

impl Drop for Request {
    fn drop(&mut self) {
        HANDS.set(None);
    }
}

/// Starts a request that may take `time`. Costs one look at the disk when nobody draws.
pub fn begin(path: &Path, op: &Value, time: Duration, agent: impl FnOnce(&UnixStream) -> Option<i32>) -> Request {
    let hands = || {
        let info = std::fs::symlink_metadata(path).ok()?;
        if !info.file_type().is_socket() || info.uid() != unsafe { getuid() } {
            return None;
        }
        let until = Instant::now() + time / 2;
        let mut line = UnixStream::connect(path).ok()?;
        let agent = agent(&line)?;
        line.set_write_timeout(Some(LEAST)).ok()?;
        // Also without an act: a hand that plays while its agent rests stops now.
        tell(&mut line, &json!({"agent": agent}))?;
        Some(Hands { line, acts: acts(op), left: PER_REQUEST.min(time / 3), until })
    };
    HANDS.set(hands());
    Request
}

unsafe extern "C" {
    fn getuid() -> u32;
}

fn tell(line: &mut UnixStream, what: &Value) -> Option<()> {
    line.write_all(format!("{what}\n").as_bytes()).ok()
}

/// How many acts a request holds, so that the time can be shared out.
fn acts(op: &Value) -> u32 {
    let list = |name: &str| op[name].as_array().map_or(&[][..], Vec::as_slice);
    match op["method"].as_str() {
        Some("act") => 1,
        Some("batch") => list("steps").iter().filter(|s| s["step"] == "act").count() as u32,
        Some("multi") => list("requests").iter().map(acts).sum(),
        _ => 0,
    }
}

/// What a hand does for an act. Never what is typed, nor how much.
fn gesture(kind: &ActionKind) -> Option<&'static str> {
    Some(match kind {
        ActionKind::Invoke | ActionKind::Click { .. } | ActionKind::Drag { .. } | ActionKind::Select | ActionKind::Expand | ActionKind::Collapse | ActionKind::SetRangeValue { .. } => "press",
        ActionKind::Toggle => "toggle",
        ActionKind::SetValue { .. } | ActionKind::TypeText { .. } | ActionKind::PasteText { .. } => "type",
        // There is no gesture for sideways.
        ActionKind::Scroll { delta_y: 0, .. } => return None,
        ActionKind::Scroll { delta_y, .. } => if *delta_y > 0 { "scroll_up" } else { "scroll_down" },
        _ => return None,
    })
}

/// Shows an act and waits for the "go". `place` tells the window and the control; without them nobody is asked.
pub fn show(kind: &ActionKind, place: impl FnOnce() -> Option<(u64, Rect)>) {
    HANDS.with_borrow_mut(|slot| {
        let Some(hands) = slot else { return };
        let share = (hands.left / hands.acts.max(1)).clamp(LEAST, PER_ACT);
        hands.acts = hands.acts.saturating_sub(1);
        if hands.left < share || Instant::now() + share > hands.until {
            return;
        }
        let Some((act, (window, at))) = gesture(kind).and_then(|act| Some((act, place()?))) else { return };
        let start = Instant::now();
        if start + share > hands.until {
            return;
        }
        let mut go = || {
            let center = at.center();
            tell(&mut hands.line, &json!({"act": act, "window": window, "x": center.x, "y": center.y, "width": at.width, "ms": share.as_millis() as u64}))?;
            hands.line.set_read_timeout(Some(share.checked_sub(start.elapsed())?)).ok()?;
            // One byte, whatever it is. An answer to an earlier act cannot be among them: who is late once is not asked again.
            (hands.line.read(&mut [0]).ok()? == 1).then_some(())
        };
        let went = go().is_some();
        let took = start.elapsed();
        hands.left = hands.left.saturating_sub(took);
        if !went || took > share {
            *slot = None;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::{Receiver, channel};

    const TIME: Duration = Duration::from_secs(30);

    fn path() -> std::path::PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        std::env::temp_dir().join(format!("mh-{}-{}.sock", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
    }

    /// What somebody who draws may do with the n-th act he hears of.
    #[derive(Clone, Copy)]
    enum Does { Go, Late, Silent, Hangs }

    /// Draws for any number of requests, and passes on what it heard.
    fn draw(path: &Path, does: impl Fn(usize) -> Does + Send + Copy + 'static) -> Receiver<Value> {
        let door = UnixListener::bind(path).unwrap();
        let (tell, heard) = channel();
        std::thread::spawn(move || {
            for mut line in door.incoming().flatten() {
                let tell = tell.clone();
                std::thread::spawn(move || {
                    use std::io::BufRead;
                    let lines = std::io::BufReader::new(line.try_clone().unwrap()).lines();
                    for (n, text) in lines.map_while(Result::ok).enumerate() {
                        let _ = tell.send(serde_json::from_str(&text).unwrap());
                        match if n == 0 { Does::Silent } else { does(n) } {
                            Does::Go => {}
                            Does::Late => std::thread::sleep(PER_ACT + Duration::from_millis(150)),
                            Does::Silent => continue,
                            Does::Hangs => return,
                        }
                        let _ = line.write_all(b"\n");
                    }
                });
            }
        });
        heard
    }

    /// A MacHand that only counts: `n` acts in one request. Returns what it did, and how long it took.
    fn carry_out(path: &Path, n: u32, time: Duration) -> (Vec<u32>, Duration) {
        let op = json!({"method": "multi", "requests": [{"method": "observe"}, {"method": "batch", "steps": vec![json!({"step": "act"}); n as usize]}]});
        let start = Instant::now();
        let _hands = begin(path, &op, time, |_| Some(7));
        let mut done = Vec::new();
        for i in 0..n {
            show(&ActionKind::Invoke, || Some((9, Rect::new(10 * i as i32, 20, 4, 6))));
            done.push(i);
        }
        (done, start.elapsed())
    }

    fn all(n: u32) -> Vec<u32> { (0..n).collect() }

    #[test]
    fn without_a_socket_nothing_waits_and_no_place_is_looked_up() {
        let none = path();
        let start = Instant::now();
        for _ in 0..1_000 {
            let _hands = begin(&none, &json!({"method": "act"}), TIME, |_| panic!("nobody is there"));
            show(&ActionKind::Invoke, || panic!("nobody asks for a place"));
        }
        assert!(start.elapsed() < Duration::from_millis(100), "{:?} for 1000 requests", start.elapsed());
    }

    #[test]
    fn a_refusing_socket_a_link_and_a_plain_file_count_as_none() {
        let left = path();
        drop(UnixListener::bind(&left).unwrap()); // the file stays, nobody listens
        let file = path();
        std::fs::write(&file, "").unwrap();
        let (real, link) = (path(), path());
        let heard = draw(&real, |_| Does::Go);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for at in [&left, &file, &link] {
            let (done, took) = carry_out(at, 3, TIME);
            assert_eq!(done, all(3));
            assert!(took < LEAST, "{took:?}");
        }
        assert!(heard.try_recv().is_err());
        for at in [left, file, real, link] { std::fs::remove_file(at).unwrap(); }
    }

    #[test]
    fn every_act_is_told_before_it_happens() {
        let at = path();
        let heard = draw(&at, |_| Does::Go);
        let (done, took) = carry_out(&at, 3, TIME);
        assert_eq!(done, all(3));
        assert!(took < PER_ACT, "{took:?}");
        assert_eq!(heard.recv().unwrap(), json!({"agent": 7}));
        for i in 0..3 {
            assert_eq!(heard.recv().unwrap(), json!({"act": "press", "window": 9, "x": 10 * i + 2, "y": 23, "width": 4, "ms": 500}));
        }
        std::fs::remove_file(at).unwrap();
    }

    #[test]
    fn whoever_is_silent_late_or_gone_is_not_asked_again() {
        // Who hangs up is noticed at once.
        for (does, waits) in [(Does::Silent, 1), (Does::Late, 1), (Does::Hangs, 0)] {
            for from in [1, 2] {
                let at = path();
                let heard = draw(&at, move |n| if n == from { does } else { Does::Go });
                let (done, took) = carry_out(&at, 5, TIME);
                assert_eq!(done, all(5));
                assert!(took >= PER_ACT * waits && took < PER_ACT * waits + Duration::from_millis(200), "{took:?}");
                std::thread::sleep(PER_ACT);
                assert_eq!(heard.try_iter().count(), from + 1, "the agent and {from} acts");
                std::fs::remove_file(at).unwrap();
            }
        }
    }

    #[test]
    fn forty_slow_acts_wait_at_most_four_seconds_together_and_a_short_request_a_third_of_its_time() {
        for (time, most) in [(TIME, PER_REQUEST), (Duration::from_secs(3), Duration::from_secs(1))] {
            let at = path();
            let door = UnixListener::bind(&at).unwrap();
            // Takes nearly all the time it is given, every time.
            let slow = std::thread::spawn(move || {
                use std::io::BufRead;
                let mut line = door.accept().unwrap().0;
                let lines = std::io::BufReader::new(line.try_clone().unwrap()).lines();
                for text in lines.map_while(Result::ok).skip(1) {
                    let act: Value = serde_json::from_str(&text).unwrap();
                    std::thread::sleep(Duration::from_millis(act["ms"].as_u64().unwrap() * 8 / 10));
                    let _ = line.write_all(b"\n");
                }
            });
            let (done, took) = carry_out(&at, 40, time);
            assert_eq!(done, all(40));
            // On a busy machine one answer may come late, and then nobody waits any more: only the most is certain.
            assert!(took <= most + Duration::from_millis(100), "{took:?}");
            slow.join().unwrap();
            std::fs::remove_file(at).unwrap();
        }
    }

    #[test]
    fn two_requests_do_not_wait_for_each_other() {
        let at = path();
        let heard = draw(&at, |_| Does::Silent);
        let start = Instant::now();
        let both = [1, 2].map(|n| {
            let at = at.clone();
            std::thread::spawn(move || assert_eq!(carry_out(&at, n, TIME).0, all(n)))
        });
        for one in both { one.join().unwrap(); }
        assert!(start.elapsed() < PER_ACT + Duration::from_millis(200), "{:?}", start.elapsed());
        assert_eq!(heard.try_iter().count(), 4);
        std::fs::remove_file(at).unwrap();
    }

    #[test]
    fn an_act_without_a_place_or_a_gesture_is_not_told() {
        let at = path();
        let heard = draw(&at, |_| Does::Silent);
        let start = Instant::now();
        let hands = begin(&at, &json!({"method": "act"}), TIME, |_| Some(7));
        show(&ActionKind::Invoke, || None);
        show(&ActionKind::Hotkey { keys: vec!["enter".into()] }, || panic!("has no place"));
        show(&ActionKind::Scroll { delta_x: 5, delta_y: 0 }, || panic!("is no scroll up or down"));
        assert!(start.elapsed() < LEAST);
        drop(hands);
        assert_eq!(heard.recv().unwrap(), json!({"agent": 7}));
        assert!(heard.try_recv().is_err());
        std::fs::remove_file(at).unwrap();
    }

    #[test]
    fn nothing_typed_leaves_in_any_form() {
        let told = |text: &str| {
            let at = path();
            let heard = draw(&at, |_| Does::Go);
            let _hands = begin(&at, &json!({"method": "act", "kind": {"value": text}}), TIME, |_| Some(7));
            for kind in [
                ActionKind::SetValue { value: text.into(), submit: false },
                ActionKind::TypeText { text: text.into() },
            ] {
                show(&kind, || Some((9, Rect::new(0, 0, 200, 20))));
            }
            std::fs::remove_file(at).unwrap();
            (0..3).map(|_| heard.recv().unwrap().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(told("a"), told("correct horse battery staple"));
    }

    #[test]
    fn a_peer_that_never_reads_or_sends_extra_bytes_cannot_hold_the_request() {
        for flood in [false, true] {
            let at = path();
            let door = UnixListener::bind(&at).unwrap();
            let peer = std::thread::spawn(move || {
                let mut line = door.accept().unwrap().0;
                if flood {
                    let _ = line.write_all(&[0xff; 4096]);
                }
                line
            });
            let (done, took) = carry_out(&at, 64, TIME);
            assert_eq!(done, all(64));
            assert!(took < PER_ACT + Duration::from_millis(200), "{took:?}");
            drop(peer.join().unwrap());
            std::fs::remove_file(at).unwrap();
        }
    }
}
