//! Approval / proposal cards for the terminal clients: printed as permanent
//! blocks in the transcript (the card's one-letter shortcuts are handled by
//! the chat loop: y allow · n deny · s allow for this session; memory and
//! skill proposals: y keep · n discard).

use super::paint;
use ka_agent_core::approval::is_permission_ask;
use ka_agent_runtime::{AgentEvent, Envelope};

/// The card an envelope carries, as the rows both terminal clients print;
/// nothing without one.
pub fn lines(env: &Envelope) -> Vec<String> {
    match &env.ev {
        AgentEvent::Approval {
            id,
            question,
            detail,
            options,
            expires_at_ms,
        } => {
            let left = (expires_at_ms - ka_agent_core::now_ms()).max(0) / 60_000;
            let mut rows = vec![
                format!(
                    "{} approval {} {}",
                    paint::dim("┌"),
                    ka_agent_core::ids::short_id(id),
                    paint::dim(&format!("(expires in {left}m)"))
                ),
                format!("│ {question}"),
            ];
            if let Some(detail) = detail
                && !detail.is_empty()
            {
                rows.push(paint::dim(&format!("│ {detail}")));
            }
            // A permission ask has the engine's fixed `allow · always ·
            // deny` triple; any other ask (MCP elicitation) has its own
            // options, where `y` takes the first and `n` declines.
            let hint = if is_permission_ask(options) {
                "└ y allow · n deny · s allow for this session · a always"
            } else {
                "└ y accept the first option · n decline"
            };
            rows.push(paint::dim(hint));
            rows
        }
        AgentEvent::MemoryProposal { id, text } => vec![
            format!(
                "{} remember this? {}",
                paint::dim("┌"),
                paint::dim(ka_agent_core::ids::short_id(id))
            ),
            format!("│ {text}"),
            paint::dim("└ y keep · n discard").to_string(),
        ],
        AgentEvent::SkillProposal {
            id,
            name,
            description,
        } => vec![
            format!(
                "{} skill proposal {} · {name}",
                paint::dim("┌"),
                ka_agent_core::ids::short_id(id)
            ),
            format!("│ {description}"),
            paint::dim("└ y install · n discard").to_string(),
        ],
        _ => Vec::new(),
    }
}
