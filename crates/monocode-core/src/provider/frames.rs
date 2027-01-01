//! Recovery is only for framing errors. Never retry an RPC or reinterpret a
//! provider rejection as noise, and never echo raw output in a diagnostic.
use serde_json::Value;

#[derive(Default)]
pub(super) struct Decoder {
    started: bool,
    skipped: usize,
    pending: Option<String>,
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
                return Ok(Some(value));
            }
            Ok(_) => "expected a protocol object".into(),
            Err(e) => e.to_string(),
        };
        // A broken approval or terminal/error response cannot be skipped:
        // its sender may be waiting for us, or a later 'done' could mask it.
        let prefix = String::from_utf8_lossy(&line[..line.len().min(4096)]).to_ascii_lowercase();
        let critical = [
            "\"error\"",
            "\"is_error\"",
            "\"failed\"",
            "\"control_request\"",
            "requestapproval",
            "request_permission",
            "\"turn/completed\"",
            "\"agent_end\"",
        ]
        .iter()
        .any(|marker| prefix.contains(marker))
            || prefix.starts_with("error:")
            || prefix.starts_with("fatal:");
        if critical {
            return Err(format!(
                "Invalid provider JSON: damaged error or control frame ({reason})"
            ));
        }
        // Some CLIs print several non-JSON startup banners.
        if !self.started && !line.starts_with(b"{") {
            return Ok(None);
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
        Ok(None)
    }

    pub(super) fn pending(&self) -> Option<&str> {
        self.pending.as_deref()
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
            "Fatal: private content",
        ] {
            let error = Decoder::default().decode(line.as_bytes()).unwrap_err();
            assert!(error.contains("error or control"));
            assert!(!error.contains("private"));
        }
    }
}
