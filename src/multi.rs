//! Collect and send replies without losing earlier receipts when a later request fails.

use serde_json::{Value, json};
use std::io::{self, Write};
use winhand_proto::protocol::{BatchStep, ErrorCode, ResponsePayload, RpcError};
use winhand_proto::wire::{MAX_HEADER_BYTES, WireError, write_frame};

/// Count escaped JSON bytes without allocating another copy of a window listing.
struct Space(usize);

impl Write for Space {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or(io::ErrorKind::WriteZero)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn too_long() -> Value {
    json!({"code": "internal", "retryable": false,
        "message": "this request ran but its reply did not fit; check the window before repeating it",
        "hint": "ask for less in one request: fewer steps that read, or a smaller max_nodes"})
}

/// Send a reply. One that is too long fails before its first byte, so a short one can still tell what happened.
pub fn send(to: &mut impl Write, reply: &Value, body: &[u8]) -> Result<(), WireError> {
    match write_frame(to, reply, body) {
        Err(WireError::HeaderTooLarge(_) | WireError::BodyTooLarge(_)) => {
            write_frame(to, &json!({"id": reply["id"], "ok": false, "elapsed_ms": reply["elapsed_ms"], "error": too_long()}), &[])
        }
        done => done,
    }
}

/// The iterator dispatches each request on demand. Stop before asking for the next one.
pub fn collect(answers: impl Iterator<Item = Value>) -> Vec<Value> {
    // Room for the envelope, 15 commas and the final error, even with 20-digit id and elapsed_ms.
    let mut space = Space(MAX_HEADER_BYTES - 512);
    let mut replies = Vec::with_capacity(answers.size_hint().0);
    for reply in answers {
        if serde_json::to_writer(&mut space, &reply).is_err() {
            replies.push(json!({"ok": false, "error": too_long()}));
            break;
        }
        // A batch and a timed-out wait both have successful envelopes. A settle limit,
        // in contrast, is a reason to read the window as it stands.
        let result = &reply["result"];
        let failed = reply["ok"] != true || !result["failed_step"].is_null()
            || (result["kind"] == "wait_change" && result["satisfied"] == false);
        replies.push(reply);
        if failed {
            break;
        }
    }
    replies
}

/// Why a batch step that ran has failed all the same: what it was told to wait for did not come.
pub fn unmet(step: &BatchStep, result: &ResponsePayload) -> Option<RpcError> {
    match (step, result) {
        (_, ResponsePayload::WaitChange { satisfied: false, .. }) => {
            Some(RpcError::new(ErrorCode::Timeout, "the condition was not met in time"))
        }
        // Without wait_window an app may well start and show nothing.
        (BatchStep::Launch(launch), ResponsePayload::Launch { hwnd: None, .. }) if launch.wait_window.is_some() => Some(
            RpcError::new(ErrorCode::Timeout, format!("opened {:?}, but no window matching wait_window appeared in time", launch.path))
                .hint("list the windows: an app that runs without one is among them and takes menu commands, such as File > New; else correct wait_window or give a longer timeout_ms"),
        ),
        _ => None,
    }
}

/// Says `truncated` in the answer of a find whose window was not read whole, as `observe` does: what is not among its
/// matches may still be there.
pub fn mark_partial(result: &mut Value, partial: &[(u64, u32)]) {
    if result["kind"] == "find" && partial.iter().any(|(hwnd, epoch)| result["hwnd"] == *hwnd && result["epoch"] == *epoch) {
        result["truncated"] = true.into();
    }
    for step in result.get_mut("steps").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(result) = step.get_mut("result") {
            mark_partial(result, partial);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winhand_proto::wire::read_frame;

    #[test]
    fn a_failed_batch_or_wait_stops_the_next_action() {
        for result in [json!({"kind":"batch", "failed_step":0}), json!({"kind":"wait_change", "satisfied":false})] {
            let first = json!({"ok":true, "result":result});
            let replies = collect(std::iter::once(first).chain(std::iter::once_with(|| panic!("sent the next action"))));
            assert_eq!(replies[0]["result"], result);
        }
    }

    #[test]
    fn a_find_that_did_not_see_the_whole_window_says_so_and_goes_on() {
        let find = |epoch: u32| json!({"kind":"find", "hwnd":7, "epoch":epoch, "matches":[]});
        let mut alone = find(2);
        mark_partial(&mut alone, &[(7, 2)]);
        assert_eq!(alone["truncated"], true);
        let mut batch = json!({"kind":"batch", "failed_step":null, "steps":[{"error":{}}, {"result":find(1)}, {"result":find(2)}]});
        mark_partial(&mut batch, &[(7, 2)]);
        assert_eq!(batch["steps"][1]["result"], find(1));
        assert_eq!(batch["steps"][2]["result"]["truncated"], true);
        let replies = collect([json!({"ok":true, "result":alone}), json!({"ok":true})].into_iter());
        assert_eq!(replies.len(), 2);
    }

    #[test]
    fn a_large_listing_cannot_lose_the_press_or_overflow_the_frame() {
        let act = json!({"ok":true,"result":{"kind":"act"}});
        let view = json!({"ok":true,"result":{"kind":"observe","compact_text":"\n".repeat(MAX_HEADER_BYTES / 3)}});
        let replies = collect([act, view.clone(), view].into_iter());
        assert_eq!(replies[0]["result"]["kind"], "act");
        assert_eq!(replies[1]["ok"], true);
        assert_eq!(replies[2]["error"]["retryable"], false);
        let frame = json!({"ok":true,"id":u64::MAX,"elapsed_ms":u64::MAX,"result":{"kind":"multi","replies":replies}});
        write_frame(&mut io::sink(), &frame, &[]).unwrap();
    }

    #[test]
    fn a_launch_fails_only_when_the_window_it_was_told_to_wait_for_is_missing() {
        let launch = |step: Value, result: Value| {
            unmet(&serde_json::from_value(step).unwrap(), &serde_json::from_value(result).unwrap()).map(|e| e.code)
        };
        let named = json!({"step":"launch","path":"Notes","wait_window":{"title":"Shopping"}});
        let none = json!({"kind":"launch","new_window":false});
        assert_eq!(launch(named.clone(), none.clone()), Some(ErrorCode::Timeout));
        assert_eq!(launch(named, json!({"kind":"launch","new_window":false,"hwnd":7})), None);
        assert_eq!(launch(json!({"step":"launch","path":"Notes"}), none), None);
    }

    #[test]
    fn a_reply_that_does_not_fit_is_still_answered() {
        let mut line = Vec::new();
        let view = "a".repeat(MAX_HEADER_BYTES);
        send(&mut line, &json!({"ok":true,"id":7,"elapsed_ms":30,"result":{"kind":"observe","compact_text":view}}), &[]).unwrap();
        send(&mut line, &json!({"ok":true,"id":8}), b"picture").unwrap();
        let mut line = line.as_slice();
        let (short, _) = read_frame::<_, Value>(&mut line).unwrap().unwrap();
        assert_eq!((&short["id"], &short["ok"], &short["error"]["retryable"]), (&json!(7), &json!(false), &json!(false)));
        let (next, body) = read_frame::<_, Value>(&mut line).unwrap().unwrap();
        assert_eq!((&next["id"], body.as_slice()), (&json!(8), b"picture".as_slice()));
    }
}
