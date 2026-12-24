//! Collect replies without losing earlier receipts when a later request fails.

use serde_json::{Value, json};
use std::io::{self, Write};
use winhand_proto::wire::MAX_HEADER_BYTES;

/// Count escaped JSON bytes without allocating another copy of a window listing.
struct Space(usize);

impl Write for Space {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or(io::ErrorKind::WriteZero)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

/// The iterator dispatches each request on demand. Stop before asking for the next one.
pub fn collect(answers: impl Iterator<Item = Value>) -> Vec<Value> {
    // Room for the envelope, 15 commas and the final error, even with 20-digit id and elapsed_ms.
    let mut space = Space(MAX_HEADER_BYTES - 512);
    let mut replies = Vec::with_capacity(answers.size_hint().0);
    for reply in answers {
        if serde_json::to_writer(&mut space, &reply).is_err() {
            replies.push(json!({"ok": false, "error": {"code": "internal", "retryable": false,
                "message": "this request ran but its reply did not fit; check the window before repeating it"}}));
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

#[cfg(test)]
mod tests {
    use super::*;
    use winhand_proto::wire::write_frame;

    #[test]
    fn a_failed_batch_or_wait_stops_the_next_action() {
        for result in [json!({"kind":"batch", "failed_step":0}), json!({"kind":"wait_change", "satisfied":false})] {
            let first = json!({"ok":true, "result":result});
            let replies = collect(std::iter::once(first).chain(std::iter::once_with(|| panic!("sent the next action"))));
            assert_eq!(replies[0]["result"], result);
        }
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
}
