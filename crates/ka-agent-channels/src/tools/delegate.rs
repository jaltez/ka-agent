//! `delegate`: one supervised, write-capable child, started by the runtime
//! and running on after the call returns (`ka-agent-runtime`'s
//! `runtime/delegate.rs`).

use serde_json::{Value, json};

use super::{Effect, ToolCtx, ToolFuture, turn_principal};

pub(crate) fn task_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task": {"type": "string",
                     "description": "the one task the child completes inside the workspace; it sees nothing else of this conversation (max 4000 chars)"},
            "tools": {"type": "array",
                      "items": {"type": "string", "enum": ["bash"]},
                      "description": "tools to add to the child's read/write set — only \"bash\"; the role's own toolset still applies"}
        },
        "required": ["task"]
    })
}

pub(crate) fn run<'a>(ctx: &'a ToolCtx, args: Value) -> ToolFuture<'a> {
    Box::pin(async move {
        let _ = Effect::Spawn;
        let Some(task) = args["task"].as_str() else {
            return Err("missing 'task'".into());
        };
        let mut tools = Vec::new();
        match &args["tools"] {
            Value::Null => {}
            Value::Array(list) => {
                for entry in list {
                    let Some(name) = entry.as_str() else {
                        return Err("'tools' entries must be tool names".into());
                    };
                    tools.push(name.to_string());
                }
            }
            _ => return Err("'tools' must be a list of tool names".into()),
        }
        let who = turn_principal(ctx);
        // The runtime owns the limits (the task's length, what `tools` may
        // name, the role's toolset) and refuses by name.
        ctx.runtime
            .start_delegate(&who, task, &tools)
            .await
            .map_err(|e| format!("delegate: {e}"))
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::super::{BUILTINS, Effect, auto_allowed};

    #[test]
    fn spawn_asks_and_the_row_is_registered() {
        // A delegate spends model turns and a worker slot and may write:
        // ask mode must raise the card, so it never joins the auto-allow
        // profile.
        assert!(!auto_allowed(Effect::Spawn));
        let row = BUILTINS
            .iter()
            .find(|tool| tool.name == "delegate")
            .expect("delegate row");
        assert_eq!(row.effect, Effect::Spawn);
        let schema = (row.schema)();
        assert_eq!(schema["required"][0], "task");
        assert_eq!(schema["properties"]["tools"]["items"]["enum"][0], "bash");
    }
}
