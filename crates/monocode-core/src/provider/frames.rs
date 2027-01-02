//! Recovery is only for framing errors. Never retry an RPC or reinterpret a
//! provider rejection as noise, and never echo raw output in a diagnostic.
use serde_json::Value;
use std::time::{Duration, Instant};

/// Bounded wait for a valid frame after skipping an isolated malformed line, so
/// a truncated request that leaves the provider awaiting a reply cannot hang.
pub(super) const RECOVERY_GRACE: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct Decoder {
    started: bool,
    skipped: usize,
    pending: Option<String>,
    pending_since: Option<Instant>,
}

impl Decoder {
    pub(super) fn decode(&mut self, line: &[u8]) -> Result<Option<Value>, String> {
        let line = line.trim_ascii();
        if line.is_empty() {
            return Ok(None);
        }
        let reason = match serde_json::from_slice::<Value>(line) {
            Ok(value) if value.is_object() => {
                self.started = true;
                self.pending = None;
                self.pending_since = None;
                return Ok(Some(value));
            }
            Ok(_) => "expected a protocol object".into(),
            Err(e) => e.to_string(),
        };
        let prefix = String::from_utf8_lossy(&line[..line.len().min(4096)]).to_ascii_lowercase();
        // Every frame is an object. Banners, hooks and extensions print plain
        // text between frames, perhaps before a long quiet tool call: nobody
        // waits for an answer to it, and it does not prove the stream damaged.
        if !line.starts_with(b"{") {
            if !self.started && (prefix.starts_with("error:") || prefix.starts_with("fatal:")) {
                return Err(format!(
                    "Invalid provider JSON: damaged error or control frame ({reason})"
                ));
            }
            return Ok(None);
        }
        // A broken interactive request or terminal/error response cannot be
        // skipped: its sender may be waiting for us, or a later 'done' could
        // mask it.
        let critical = [
            "\"error\"",
            "\"is_error\"",
            "\"failed\"",
            "\"control_request\"",
            "requestapproval",
            "request_permission",
            "requestuserinput",
            "elicitation/request",
            "extension_ui_request",
            "ask_question",
            "ask_user_question",
            "\"turn/completed\"",
            "\"turn/aborted\"",
            "\"agent_end\"",
        ]
        .iter()
        .any(|marker| prefix.contains(marker));
        if critical {
            return Err(format!(
                "Invalid provider JSON: damaged error or control frame ({reason})"
            ));
        }
        self.started = true;
        if self.pending.is_some() {
            return Err(format!(
                "Invalid provider JSON: two consecutive malformed frames ({reason})"
            ));
        }
        self.skipped += 1;
        self.pending = Some(format!(
            "Invalid provider JSON: skipped malformed frame {} ({reason})",
            self.skipped
        ));
        self.pending_since = Some(Instant::now());
        Ok(None)
    }

    pub(super) fn pending(&self) -> Option<&str> {
        self.pending.as_deref()
    }

    pub(super) fn pending_timed_out(&self, now: Instant, grace: Duration) -> Option<&str> {
        let since = self.pending_since?;
        if now.saturating_duration_since(since) >= grace {
            self.pending.as_deref()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_error_and_approval_are_not_treated_as_banners() {
        for line in [
            r#"{"error":{"message":"private"#,
            r#"{"method":"item/commandExecution/requestApproval","params":"#,
            r#"{"id":"q1","method":"item/tool/requestUserInput","params":{"questions":[{"id":"private"#,
            r#"{"id":"ui1","type":"extension_ui_request","method":"select","title":"private"#,
            r#"{"id":"e1","method":"mcpServer/elicitation/request","params":{"mode":"private"#,
            r#"{"id":"c1","method":"cursor/ask_question","params":{"private"#,
            r#"{"id":"g1","method":"x.ai/ask_user_question","params":{"private"#,
            r#"{"method":"turn/aborted","params":{"private"#,
            "Fatal: private content",
        ] {
            let error = Decoder::default().decode(line.as_bytes()).unwrap_err();
            assert!(
                error.contains("error or control"),
                "line={line} err={error}"
            );
            assert!(!error.contains("private"), "line={line} leaked private");
        }
    }

    #[test]
    fn plain_text_between_frames_neither_ends_nor_times_out_a_turn() {
        let mut decoder = Decoder::default();
        for line in [
            "Loaded extension ask_user_question",
            r#"{"method":"turn/started"}"#,
            "a hook prints one line",
            "and another",
            "Error: an extension failed, the turn goes on",
            "42",
        ] {
            decoder.decode(line.as_bytes()).unwrap();
        }
        assert!(decoder.pending().is_none());
        let later = Instant::now() + RECOVERY_GRACE * 40;
        assert!(decoder.pending_timed_out(later, RECOVERY_GRACE).is_none());

        // A truncated frame stays damage, whatever text follows it.
        assert_eq!(decoder.decode(br#"{"id":"truncated""#).unwrap(), None);
        assert_eq!(decoder.decode(b"more text").unwrap(), None);
        assert!(decoder.pending_timed_out(later, RECOVERY_GRACE).is_some());
    }

    #[test]
    fn isolated_malformed_frame_times_out_if_provider_goes_silent_and_clears_on_recovery() {
        let mut decoder = Decoder::default();
        assert_eq!(decoder.decode(br#"{"id":"truncated""#).unwrap(), None);
        assert!(decoder.pending().is_some());
        let since = decoder.pending_since.expect("pending timestamp recorded");
        assert!(decoder
            .pending_timed_out(
                since + RECOVERY_GRACE - Duration::from_millis(1),
                RECOVERY_GRACE
            )
            .is_none());
        let timed_out = decoder
            .pending_timed_out(since + RECOVERY_GRACE, RECOVERY_GRACE)
            .expect("silent malformed frame must time out after recovery grace");
        assert!(timed_out.contains("skipped malformed frame 1"));

        // A subsequent valid JSON object clears the pending timeout cleanly.
        assert!(decoder
            .decode(br#"{"method":"item/delta"}"#)
            .unwrap()
            .is_some());
        assert!(decoder.pending().is_none());
        assert!(decoder
            .pending_timed_out(since + RECOVERY_GRACE, RECOVERY_GRACE)
            .is_none());
    }
}
