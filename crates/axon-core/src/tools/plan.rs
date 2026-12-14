//! `update_plan`: the model's plan for the work, a list of steps.

use axon_protocol::{Step, StepStatus};
use serde_json::Value;

/// The steps in `args`: the whole plan, replacing the last one.
pub(crate) fn parse(args: &Value) -> Result<Vec<Step>, String> {
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or("steps must be a list")?;
    let steps = steps
        .iter()
        .map(|item| -> Result<Step, String> {
            let step = item
                .get("step")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|step| !step.is_empty())
                .ok_or("each step needs a non-empty step text")?;
            let status = match item.get("status").and_then(Value::as_str) {
                Some("pending") => StepStatus::Pending,
                Some("in_progress") => StepStatus::InProgress,
                Some("completed") => StepStatus::Completed,
                _ => {
                    return Err(
                        "each step's status must be pending, in_progress or completed".into(),
                    );
                }
            };
            Ok(Step {
                step: step.into(),
                status,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let working = steps
        .iter()
        .filter(|s| s.status == StepStatus::InProgress)
        .count();
    if working > 1 {
        return Err("only one step can be in_progress at a time".into());
    }
    Ok(steps)
}

/// Starts the plan's text in a compaction summary.
pub(crate) const HEADER: &str = "[Your plan, as you last set it with update_plan]";

/// The plan as the model reads it again after compaction.
pub(crate) fn text(steps: &[Step]) -> String {
    let mut text = String::from(HEADER);
    for step in steps {
        let mark = match step.status {
            StepStatus::Pending => "[ ]",
            StepStatus::InProgress => "[>]",
            StepStatus::Completed => "[x]",
        };
        text.push_str(&format!("\n{mark} {}", step.step));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(step: &str, status: StepStatus) -> Step {
        Step {
            step: step.into(),
            status,
        }
    }

    #[test]
    fn the_steps_are_read_in_order() {
        let args = json!({"steps": [
            {"step": "read the store", "status": "completed"},
            {"step": " add the lock ", "status": "in_progress"},
            {"step": "test it", "status": "pending"},
        ]});

        assert_eq!(
            parse(&args).unwrap(),
            [
                step("read the store", StepStatus::Completed),
                step("add the lock", StepStatus::InProgress),
                step("test it", StepStatus::Pending),
            ]
        );
        assert_eq!(parse(&json!({"steps": []})).unwrap(), []);
    }

    #[test]
    fn a_bad_plan_says_what_is_wrong() {
        let error = |args: Value| parse(&args).unwrap_err();

        assert_eq!(error(json!({})), "steps must be a list");
        assert_eq!(
            error(json!({"steps": [{"step": " ", "status": "pending"}]})),
            "each step needs a non-empty step text"
        );
        assert_eq!(
            error(json!({"steps": [{"step": "a", "status": "done"}]})),
            "each step's status must be pending, in_progress or completed"
        );
        let two = json!({"steps": [
            {"step": "a", "status": "in_progress"},
            {"step": "b", "status": "in_progress"},
        ]});
        assert_eq!(error(two), "only one step can be in_progress at a time");
    }

    #[test]
    fn the_text_marks_each_steps_status() {
        let steps = [
            step("read", StepStatus::Completed),
            step("lock", StepStatus::InProgress),
            step("test", StepStatus::Pending),
        ];

        assert_eq!(
            text(&steps),
            "[Your plan, as you last set it with update_plan]\n[x] read\n[>] lock\n[ ] test"
        );
    }
}
