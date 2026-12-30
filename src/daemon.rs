//! The daemon: one owner-only socket, one request per connection turn, one engine.

use crate::mac::ax::{Ax, Watcher};
use crate::ending::{End, end_of};
use crate::{front, hands};
use crate::mac::engine::{Engine, awake, front_begin, front_look, front_step, launch, leave_opened, partial_finds, settle, wait_change};
use crate::mac::{input, screen};
use crate::socket_path;
use crate::turns::{Held, Turns};
use serde_json::{Value, json};
use std::cell::Cell;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use winhand_proto::protocol::*;
use winhand_proto::wire::read_frame_bounded;

static ENGINE: OnceLock<Turns<Engine>> = OnceLock::new();
static STARTED: OnceLock<Instant> = OnceLock::new();
static HANDS: OnceLock<std::path::PathBuf> = OnceLock::new();

type Done<T> = Result<T, RpcError>;

fn engine() -> &'static Turns<Engine> {
    ENGINE.get_or_init(|| Turns::new(Engine::new()))
}

/// Another request can hold the engine for as long as it types.
fn locked_engine(deadline: Instant) -> Done<Held<'static, Engine>> {
    engine().take(deadline).ok_or_else(|| {
        RpcError::new(ErrorCode::Timeout, "MacHand was busy with another request until the time ran out; this step was not started")
            .retryable(true)
            .hint("send it again, with a longer deadline")
    })
}

pub fn serve() -> Result<(), String> {
    let path = socket_path();
    let dir = path.parent().ok_or("no folder for the socket")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let info = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !info.is_dir() || info.mode() & 0o077 != 0 || info.uid() != unsafe { getuid() } {
        return Err(format!("{} must be a private directory owned by this user", dir.display()));
    }
    crate::clear_socket(&path)?;
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    crate::mac::read::get_ready();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    Ax::set_default_timeout();
    STARTED.get_or_init(Instant::now);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || client(stream));
        }
    });
    screen::run_app()
}

unsafe extern "C" {
    fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32;
    fn getuid() -> u32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut i32, size: *mut u32) -> i32;
}

fn same_user(stream: &UnixStream) -> bool {
    let (mut uid, mut gid) = (u32::MAX, 0);
    unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == getuid() }
}

/// The process at the other end of a socket.
fn peer(stream: &UnixStream) -> Option<i32> {
    const SOL_LOCAL: i32 = 0;
    const LOCAL_PEERPID: i32 = 2;
    let (mut pid, mut size) = (0, 4);
    (unsafe { getsockopt(stream.as_raw_fd(), SOL_LOCAL, LOCAL_PEERPID, &mut pid, &mut size) } == 0).then_some(pid)
}

fn client(mut stream: UnixStream) {
    if !same_user(&stream) {
        return;
    }
    while let Ok(Some((request, _))) = read_frame_bounded::<_, Value>(&mut stream, 0) {
        let (reply, body) = answer(request, &stream);
        if crate::multi::send(&mut stream, &reply, &body).is_err() {
            return;
        }
    }
}

fn in_time(deadline: Instant) -> Done<()> {
    if Instant::now() >= deadline {
        return Err(RpcError::new(ErrorCode::Timeout, "request expired before this step could start"));
    }
    Ok(())
}

fn answer(request: Value, client: &UnixStream) -> (Value, Vec<u8>) {
    let start = Instant::now();
    let time = Duration::from_millis(request["deadline_ms"].as_u64().unwrap_or(600_000).min(600_000));
    let deadline = start + time;
    let id = request["id"].as_u64().unwrap_or(0);
    let took = || start.elapsed().as_millis() as u64;
    front_begin(deadline);
    let path = HANDS.get_or_init(crate::hands_path);
    let _hands = hands::begin(path, &request["op"], time, |line| {
        let dir = std::fs::symlink_metadata(path.parent()?).ok()?;
        if !dir.is_dir() || dir.uid() != unsafe { getuid() } || dir.mode() & 0o022 != 0 || !same_user(line) {
            return None;
        }
        peer(client)
    });
    if request["op"]["method"] == "multi" {
        let reply = match multi(request, deadline) {
            Ok(replies) => {
                let mut reply = json!({"id": id, "ok": true, "elapsed_ms": took(), "result": {"kind": "multi"}});
                reply["result"]["replies"] = Value::Array(replies);
                reply
            }
            Err(e) => json!({"id": id, "ok": false, "elapsed_ms": took(), "error": e}),
        };
        return (reply, Vec::new());
    }
    one(request, start, deadline)
}

/// The most requests in one `multi`.
const MULTI: usize = 16;

/// Several requests in one, in order, until one fails. A `settle` among them waits for the reaction to those before it.
fn multi(mut request: Value, deadline: Instant) -> Done<Vec<Value>> {
    let bad = |what: &str| RpcError::new(ErrorCode::InvalidRequest, format!("multi {what}; nothing was sent"));
    let requests = request["op"]["requests"].take();
    let ops = requests.as_array().filter(|a| (1..=MULTI).contains(&a.len())).ok_or_else(|| bad("needs 1 to 16 requests"))?;
    if ops.iter().any(|op| matches!(op["method"].as_str(), None | Some("multi" | "capture"))) {
        return Err(bad("takes no capture and no multi"));
    }
    let settles = |ops: &[Value]| ops.iter().any(|op| op["method"] == "settle");
    if ops.iter().any(|op| op["method"] == "settle" && !op["hwnd"].is_u64()) {
        return Err(bad(r#"needs "hwnd": N in every settle, the number that windows or observe gave"#));
    }
    // Watching starts before the first step, so that no reaction is missed. An app is watched once, for all its windows.
    let mut apps: Vec<(Ax, [Cell<u64>; 2])> = Vec::new();
    let mut watched = vec![None; ops.len()];
    if settles(ops) {
        ready(deadline)?;
        let engine = locked_engine(deadline)?;
        for (op, watched) in ops.iter().zip(&mut watched).filter(|(op, _)| op["method"] == "settle") {
            in_time(deadline)?;
            let Some(app) = op["hwnd"].as_u64().and_then(|hwnd| engine.app(hwnd).ok()) else { continue };
            *watched = apps.iter().position(|(known, _)| *known == app).or_else(|| {
                apps.push((app, Default::default()));
                Some(apps.len() - 1)
            });
        }
    }
    let watchers: Vec<_> = apps.iter().map(|(app, [events, caret])| Watcher::new(app, events, caret)).collect();
    let nothing = Default::default();
    leave_opened(settles(ops));
    let replies = crate::multi::collect(ops.iter().enumerate().map(|(i, op)| {
        let start = Instant::now();
        // What an earlier request asked for is no leave for this one to take the front.
        front_step(false);
        if let Err(e) = in_time(deadline) {
            return json!({"ok": false, "error": e});
        }
        if op["method"] == "settle" {
            let ms = |name: &str, default: u64| Duration::from_millis(op[name].as_u64().unwrap_or(default).min(60_000));
            let limit = ms("timeout_ms", 1_200).min(deadline.saturating_duration_since(start));
            let (watcher, [events, caret]) = watched[i].map_or((None, &nothing), |app: usize| (watchers[app].as_ref(), &apps[app].1));
            let result = settle(watcher, [events, caret], ms("first_ms", 800), ms("quiet_ms", 120), limit);
            leave_opened(settles(&ops[i + 1..]));
            json!({"ok": true, "result": result})
        } else {
            // The settles just before this request have told of these events. The next one must not take them for its own.
            for settled in (0..i).rev().take_while(|&s| ops[s]["method"] == "settle").filter_map(|s| watched[s]) {
                apps[settled].1.iter().for_each(|count| count.set(0));
            }
            let mut single = request.clone();
            single["op"] = op.clone();
            one(single, start, deadline).0
        }
    }));
    leave_opened(false);
    Ok(replies)
}

fn one(request: Value, start: Instant, deadline: Instant) -> (Value, Vec<u8>) {
    let id = request["id"].as_u64().unwrap_or(0);
    let took = || start.elapsed().as_millis() as u64;
    // Two requests the shared format does not have.
    if let Some(reply) = own_request(&request["op"], deadline) {
        let value = match reply {
            Ok(result) => json!({"id": id, "ok": true, "elapsed_ms": took(), "result": result}),
            Err(e) => json!({"id": id, "ok": false, "elapsed_ms": took(), "error": e}),
        };
        return (value, Vec::new());
    }
    let mut others = Vec::new();
    let (mut reply, body) = match serde_json::from_value::<RequestEnvelope>(request) {
        Err(e) => (ResponseEnvelope::err(id, took(), RpcError::new(ErrorCode::InvalidRequest, format!("bad request: {e}"))), Vec::new()),
        Ok(request) => match run(&request.op, &mut others, deadline) {
            Ok((payload, body)) => (ResponseEnvelope::ok(id, took(), payload), body),
            Err(e) => (ResponseEnvelope::err(id, took(), e), Vec::new()),
        },
    };
    reply.other_matches = others;
    let mut value = serde_json::to_value(&reply).unwrap_or_else(|e| json!({"id": id, "ok": false, "error": {"code": "internal", "message": e.to_string()}}));
    let partial = partial_finds();
    if let Some(result) = value.get_mut("result").filter(|_| !partial.is_empty()) {
        crate::multi::mark_partial(result, &partial);
    }
    (value, body)
}

fn own_request(op: &Value, deadline: Instant) -> Option<Done<Value>> {
    match op["method"].as_str()? {
        "permissions" => {
            let ask = op["request"].as_bool() == Some(true);
            let accessibility = Ax::trusted(ask);
            let recording = screen::can_record() || (ask && screen::request_recording());
            Some(Ok(json!({"kind": "permissions", "accessibility": accessibility, "screen_recording": recording, "locked": screen::locked()})))
        }
        "raise" => Some((|| {
            ready(deadline)?;
            let window: Option<WindowSelector> = serde_json::from_value(op["window"].clone()).unwrap_or(None);
            let mut engine = locked_engine(deadline)?;
            let (hwnd, _) = engine.resolve(op["hwnd"].as_u64().unwrap_or(0), window.as_ref(), &[])?;
            in_time(deadline)?;
            let raised = engine.raise(hwnd)?;
            Ok(json!({"kind": "raise", "hwnd": hwnd, "raised": raised}))
        })()),
        "menu" => Some((|| {
            ready(deadline)?;
            let path: Vec<String> = serde_json::from_value(op["path"].clone())
                .map_err(|_| RpcError::new(ErrorCode::InvalidRequest, r#"menu needs "path": ["File", "New"]"#))?;
            let window: Option<WindowSelector> = serde_json::from_value(op["window"].clone()).unwrap_or(None);
            let mut engine = locked_engine(deadline)?;
            let (hwnd, _) = engine.resolve(op["hwnd"].as_u64().unwrap_or(0), window.as_ref(), &[])?;
            in_time(deadline)?;
            let detail = engine.menu(hwnd, &path);
            drop(engine);
            front_look();
            let detail = detail?;
            Ok(json!({"kind": "act", "tier_used": "ax_menu", "refound": false, "detail": detail, "resolved_point": null}))
        })()),
        _ => None,
    }
}

/// Refuse early, and say exactly what a person has to do.
fn ready(deadline: Instant) -> Done<()> {
    in_time(deadline)?;
    awake(deadline)?;
    in_time(deadline)?;
    if !Ax::trusted(false) {
        return Err(RpcError::new(ErrorCode::Unauthorized, "MacHand has no Accessibility permission")
            .hint("System Settings > Privacy & Security > Accessibility: turn on MacHand"));
    }
    Ok(())
}

fn run(op: &RequestOp, others: &mut Vec<WindowMatch>, deadline: Instant) -> Done<(ResponsePayload, Vec<u8>)> {
    let plain = |payload| Ok((payload, Vec::new()));
    match op {
        RequestOp::Ping => plain(ResponsePayload::Pong {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").into(),
            instance_nonce: String::new(),
            pid: std::process::id(),
            session_id: 0,
            worker_pid: None,
            dpi_aware: true,
            uptime_ms: STARTED.get().map_or(0, |s| s.elapsed().as_millis() as u64),
            integrity_level: None,
        }),
        RequestOp::Status => plain(ResponsePayload::Status {
            pid: std::process::id(),
            session_id: 0,
            worker_pid: None,
            worker_restarts: 0,
            last_human_input_ms_ago: Some(input::since_person().as_millis() as u64),
            degraded_capture_backends: if screen::can_record() { Vec::new() } else { vec!["screen_recording not granted".into()] },
            wgc_border_control_supported: false,
            integrity_level: None,
        }),
        RequestOp::Displays => {
            let (virtual_desktop, displays) = screen::displays();
            plain(ResponsePayload::Displays { virtual_desktop, displays })
        }
        RequestOp::Shutdown => Err(RpcError::new(ErrorCode::Unsupported, "launchd owns this daemon: use launchctl")),
        RequestOp::FocusedRuntimeId => Err(RpcError::new(ErrorCode::InvalidRequest, "not a public request")),
        _ => {
            ready(deadline)?;
            match op {
                RequestOp::Windows { include_minimized } => {
                    plain(ResponsePayload::Windows { windows: locked_engine(deadline)?.windows(*include_minimized) })
                }
                RequestOp::Capture(req) => {
                    if !screen::can_record() {
                        return Err(RpcError::new(ErrorCode::Unauthorized, "MacHand has no Screen Recording permission")
                            .hint("System Settings > Privacy & Security > Screen & System Audio Recording: turn on MacHand"));
                    }
                    let mut engine = locked_engine(deadline)?;
                    let hwnd = pick(&mut engine, req.hwnd.unwrap_or(0), req.window.as_ref(), &[], others)?;
                    engine.capture(&CaptureRequest { hwnd: Some(hwnd), ..req.clone() })
                }
                RequestOp::Batch(batch) => plain(run_batch(batch, others, deadline)?),
                RequestOp::Observe(r) => plain(step(&BatchStep::Observe(r.clone()), 0, others, deadline)?),
                RequestOp::Find(r) => plain(step(&BatchStep::Find(r.clone()), 0, others, deadline)?),
                RequestOp::WaitChange(r) => plain(step(&BatchStep::Wait(r.clone()), 0, others, deadline)?),
                RequestOp::Act(r) => {
                    let mut engine = locked_engine(deadline)?;
                    let hwnd = pick(&mut engine, r.hwnd, r.window.as_ref(), end_of(&r.kind).as_slice(), others)?;
                    let mut engine = before_act(engine, hwnd, &r.target, &r.kind, deadline)?;
                    in_time(deadline)?;
                    front_step(front::asks_focus(&r.kind));
                    let done = engine.act(&ActRequest { hwnd, window: None, ..r.clone() });
                    drop(engine);
                    front_look();
                    plain(done?)
                }
                _ => unreachable!("handled above"),
            }
        }
    }
}

fn pick(engine: &mut Engine, hwnd: u64, window: Option<&WindowSelector>, ends: &[End], others: &mut Vec<WindowMatch>) -> Done<u64> {
    let (hwnd, more) = engine.resolve(hwnd, window, ends)?;
    others.extend(more);
    Ok(hwnd)
}

/// Pick the window only once. Release the engine before any socket I/O, then let act find the control as usual.
fn before_act(engine: Held<'static, Engine>, hwnd: u64, target: &ElementTarget, kind: &ActionKind, deadline: Instant) -> Done<Held<'static, Engine>> {
    let mut held = Some(engine);
    hands::show(kind, || {
        let at = held.as_ref()?.place(hwnd, target, kind)?;
        drop(held.take());
        Some((hwnd, at))
    });
    held.map_or_else(|| locked_engine(deadline), Ok)
}

/// Run one step, and give the front back if an app in use took it by itself.
fn step(step: &BatchStep, default: u64, others: &mut Vec<WindowMatch>, deadline: Instant) -> Done<ResponsePayload> {
    front_step(match step {
        BatchStep::FocusWindow(_) => true,
        BatchStep::Act(a) => front::asks_focus(&a.kind),
        _ => false,
    });
    let done = run_step(step, default, others, deadline);
    front_look();
    done
}

/// `default` is the window of steps that name none.
fn run_step(step: &BatchStep, default: u64, others: &mut Vec<WindowMatch>, deadline: Instant) -> Done<ResponsePayload> {
    in_time(deadline)?;
    let mut window = |hwnd: u64, selector: Option<&WindowSelector>, ends: &[End]| {
        let hwnd = if hwnd == 0 && selector.is_none() { default } else { hwnd };
        pick(&mut *locked_engine(deadline)?, hwnd, selector, ends, others)
    };
    match step {
        BatchStep::Observe(r) => {
            let hwnd = window(r.hwnd, r.window.as_ref(), &[])?;
            locked_engine(deadline)?.observe(&ObserveRequest { hwnd, window: None, ..r.clone() })
        }
        BatchStep::Find(r) => {
            let hwnd = window(r.hwnd, r.window.as_ref(), &[])?;
            locked_engine(deadline)?.find(&FindRequest { hwnd, window: None, ..r.clone() })
        }
        BatchStep::Wait(r) => {
            let hwnd = window(r.hwnd, r.window.as_ref(), &[])?;
            let timeout_ms = r.timeout_ms.min(deadline.saturating_duration_since(Instant::now()).as_millis() as u64);
            wait_change(&engine().bare, &WaitChangeRequest { hwnd, window: None, timeout_ms, ..r.clone() })
        }
        BatchStep::FocusWindow(r) => {
            let hwnd = window(r.hwnd, r.window.as_ref(), &[])?;
            let mut engine = locked_engine(deadline)?;
            in_time(deadline)?;
            engine.focus_window(hwnd)
        }
        BatchStep::Launch(r) => launch(&engine().bare, r, deadline),
        BatchStep::Act(a) => {
            let hwnd = window(a.hwnd, a.window.as_ref(), end_of(&a.kind).as_slice())?;
            let mut engine = before_act(locked_engine(deadline)?, hwnd, &a.target, &a.kind, deadline)?;
            in_time(deadline)?;
            let done = engine.act(&ActRequest {
                hwnd,
                window: None,
                target: a.target.clone(),
                kind: a.kind.clone(),
                foreground_fallback: a.foreground_fallback,
                refind_stale_tokens: false,
                human_pause_ms: 0,
            });
            drop(engine);
            std::thread::sleep(Duration::from_millis(a.delay_after_ms.min(2_000)).min(deadline.saturating_duration_since(Instant::now())));
            done
        }
    }
}

fn run_batch(batch: &BatchRequest, others: &mut Vec<WindowMatch>, deadline: Instant) -> Done<ResponsePayload> {
    if batch.steps.is_empty() || batch.steps.len() > 64 {
        return Err(RpcError::new(ErrorCode::InvalidRequest, "batch requires 1..=64 steps"));
    }
    let named = batch.hwnd != 0 || batch.window.is_some();
    // A step that closes the window of the batch is refused before the first one runs.
    let ends: Vec<End> = batch.steps.iter().filter_map(|s| match s {
        BatchStep::Act(a) if a.hwnd == 0 && a.window.is_none() => end_of(&a.kind),
        _ => None,
    }).collect();
    let mut default = if named { pick(&mut *locked_engine(deadline)?, batch.hwnd, batch.window.as_ref(), &ends, others)? } else { 0 };
    let mut results = Vec::with_capacity(batch.steps.len());
    let mut failed_step = None;
    for (index, s) in batch.steps.iter().enumerate() {
        // A launch that fails must not leave later steps aimed at an earlier window.
        if !named && matches!(s, BatchStep::Launch(_)) {
            default = 0;
        }
        let done = step(s, default, others, deadline);
        if let (false, Ok(ResponsePayload::Launch { new_window: true, hwnd: Some(hwnd), .. } | ResponsePayload::FocusWindow { hwnd, .. })) =
            (named, &done)
        {
            default = *hwnd;
        }
        let (result, error) = match done {
            Ok(payload) => {
                let unmet = crate::multi::unmet(s, &payload);
                (Some(payload), unmet)
            }
            Err(e) => (None, Some(e)),
        };
        let ok = error.is_none();
        results.push(BatchStepResult { index, kind: s.tag().into(), ok, result, error });
        if !ok {
            failed_step.get_or_insert(index);
            if batch.stop_on_error {
                break;
            }
        }
    }
    let completed = results.iter().filter(|r| r.ok).count();
    Ok(ResponsePayload::Batch { completed, total: batch.steps.len(), failed_step, steps: results, final_diff: None })
}
