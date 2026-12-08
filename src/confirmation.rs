use crate::config::Result;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU8, Ordering};

pub(crate) const UNAVAILABLE: &str =
    "That message has no active preview you can confirm. Ask me for a fresh preview.";
pub(crate) const CONFIRM_HINT: &str =
    "Reply to this message with `confirm` or `yes, send it` within 10 minutes.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Confirm,
    Retry,
}

pub fn approval(input: &str) -> Option<Approval> {
    let normalized = input
        .trim()
        .trim_end_matches(['.', '!'])
        .to_ascii_lowercase();
    match normalized.as_str() {
        "confirm" | "yes" | "send" | "send it" | "yes, send it" | "yes send it"
        | "yes, confirm" => Some(Approval::Confirm),
        "retry" => Some(Approval::Retry),
        _ => None,
    }
}

/// The provider's preview and write share business arguments. Receipt fields use the provider's exact response.
const PREVIEW_PAIRS: &[(&str, &str)] = &[
    ("preview_resource_payout", "post_resource_payout"),
    ("preview_journal_fines", "assign_journal_fines"),
    ("preview_member_cp_transfer", "post_member_cp_transfer"),
    ("preview_outside_cp_transfer", "post_outside_cp_transfer"),
    ("preview_cp_run", "post_cp_run"),
];

pub fn paired_write(preview: &str) -> Option<&'static str> {
    PREVIEW_PAIRS
        .iter()
        .find(|(name, _)| *name == preview)
        .map(|(_, write)| *write)
}

pub fn needs_preview(tool: &str) -> bool {
    PREVIEW_PAIRS.iter().any(|(_, write)| *write == tool)
}

pub fn requires_review(tool: &str) -> bool {
    tool.starts_with("send_") || needs_preview(tool)
}

pub struct Preview {
    pub connection: String,
    pub target: &'static str,
    pub args: Map<String, Value>,
    pub result: Value,
}

impl Preview {
    pub fn arguments(
        &self,
        schema: &Value,
        mut extras: Map<String, Value>,
    ) -> Result<Map<String, Value>> {
        let properties = &schema["properties"];
        extras.retain(|key, _| {
            self.target == "post_cp_run"
                && matches!(key.as_str(), "name" | "occurred_at")
                && properties.get(key).is_some()
        });
        // Additional write-only fields such as the CP run name may be supplied by the caller.
        for (key, value) in &self.args {
            if properties.get(key).is_some() {
                extras.insert(key.clone(), value.clone());
            }
        }
        let data = self.result.get("data").unwrap_or(&self.result);
        for (key, source) in [
            ("preview_id", "preview_id"),
            ("preview_receipt", "preview_receipt"),
            ("expected_preview_signature", "signature"),
            ("expected_balance", "expected_balance"),
        ] {
            if properties.get(key).is_some() {
                let value = data
                    .get(source)
                    .filter(|v| !v.is_null())
                    .ok_or("The preview omitted the required receipt")?;
                extras.insert(key.into(), value.clone());
            }
        }
        Ok(extras)
    }
}

pub struct Proposal {
    pub connection: String,
    pub endpoint: String,
    pub dashboard_id: Option<String>,
    pub tool: String,
    pub args: Map<String, Value>,
    state: AtomicU8,
}

impl Proposal {
    pub fn new(
        connection: String,
        endpoint: String,
        dashboard_id: Option<String>,
        tool: String,
        args: Map<String, Value>,
    ) -> Self {
        Self {
            connection,
            endpoint,
            dashboard_id,
            tool,
            args,
            state: AtomicU8::new(0),
        }
    }

    pub fn claim(&self, approval: Approval) -> Result<Claim<'_>> {
        let expected = if approval == Approval::Retry { 3 } else { 0 };
        if approval == Approval::Retry && !self.replayable() {
            return Err(
                "This tool has no replay key. Check the original outcome before making another request.",
            );
        }
        self.state
            .compare_exchange(expected, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|status| match status {
                1 => "This preview is already being submitted.",
                2 => "This preview was already submitted.",
                3 => self.uncertain(),
                _ => "Reply with confirm to submit this preview.",
            })?;
        Ok(Claim(self))
    }

    fn replayable(&self) -> bool {
        ["idempotency_key", "action_id"].iter().any(|k| {
            self.args
                .get(*k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
    }

    pub fn uncertain(&self) -> &'static str {
        if self.replayable() {
            "I couldn’t verify the outcome. Check the provider receipt, or reply `retry` to the original preview to reuse the same request key."
        } else {
            "I couldn’t verify the outcome. Check the provider before submitting a new request."
        }
    }

    pub fn review(&self, preview: Option<&Value>) -> String {
        let mut displayed = Value::Object(self.args.clone());
        hide_receipts(&mut displayed);
        let mut text = format!(
            "**Review `{}` on `{}`**\n{}",
            self.tool,
            self.connection,
            display_json(&displayed)
        );
        if let Some(preview) = preview {
            let mut data = preview.get("data").unwrap_or(preview).clone();
            hide_receipts(&mut data);
            text.push_str(&format!("\n**Provider preview**\n{}", display_json(&data)));
        }
        format!("{text}\n{CONFIRM_HINT}")
    }
}

pub fn display_json(value: &Value) -> String {
    let text = serde_json::to_string_pretty(value).expect("JSON value");
    format!("```json\n{}\n```", text.replace('`', "\\u0060"))
}

fn hide_receipts(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.retain(|k, _| {
                !matches!(
                    k.as_str(),
                    "_meta"
                        | "preview_id"
                        | "preview_receipt"
                        | "signature"
                        | "expected_preview_signature"
                        | "idempotency_key"
                        | "action_id"
                )
            });
            object.values_mut().for_each(hide_receipts);
        }
        Value::Array(values) => values.iter_mut().for_each(hide_receipts),
        _ => {}
    }
}

pub struct Claim<'a>(&'a Proposal);
impl Claim<'_> {
    pub fn complete(&self) {
        self.0.state.store(2, Ordering::Release);
    }
}
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .state
            .compare_exchange(1, 3, Ordering::AcqRel, Ordering::Acquire);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_preview_fields_override_generated_fields_and_receipts_remain_private() {
        let preview = Preview {
            connection: "runekist".into(),
            target: "assign_journal_fines",
            args: json!({"clan_id":"12","mode":"sliding_scale"})
                .as_object()
                .unwrap()
                .clone(),
            result: json!({"data":{"preview_receipt":"opaque-original","total":10}}),
        };
        let args = preview
            .arguments(
                &json!({"properties":{"clan_id":{},"mode":{},"preview_receipt":{}}}),
                json!({"clan_id":"13","preview_receipt":"invented"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        assert_eq!(args["clan_id"], "12");
        assert_eq!(args["preview_receipt"], "opaque-original");
        let p = Proposal::new(
            "runekist".into(),
            "url".into(),
            None,
            preview.target.into(),
            args,
        );
        let text = p.review(Some(&preview.result));
        assert!(text.contains("sliding_scale") && text.contains("total"));
        assert!(!text.contains("opaque-original"));
        let claim = p.claim(Approval::Confirm).unwrap();
        assert!(p.claim(Approval::Confirm).is_err());
        drop(claim);
        assert!(p.claim(Approval::Retry).is_err());
    }

    #[test]
    fn only_a_keyed_unknown_outcome_can_be_retried() {
        let args = json!({"idempotency_key":"same-key"})
            .as_object()
            .unwrap()
            .clone();
        let p = Proposal::new("runekist".into(), "url".into(), None, "send".into(), args);
        assert!(p.claim(Approval::Retry).is_err());
        drop(p.claim(Approval::Confirm).unwrap());
        assert!(p.claim(Approval::Confirm).is_err());
        let claim = p.claim(Approval::Retry).unwrap();
        assert_eq!(p.args["idempotency_key"], "same-key");
        claim.complete();
        drop(claim);
        assert!(p.claim(Approval::Retry).is_err());
    }
}
