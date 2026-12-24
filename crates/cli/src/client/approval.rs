//! Questions about a permission and the answers to them.

use super::{one_line, rpc::Rpc, string, Result};
use serde_json::{json, Value};

// Some(None) reserves malformed /approve commands; they must never become prompts.
pub(super) fn approval_command(line: &str) -> Option<Option<&'static str>> {
    let mut words = line.split_whitespace();
    if words.next()? != "/approve" {
        return None;
    }
    let choice = words.next().and_then(decision);
    Some(if words.next().is_none() { choice } else { None })
}
pub(super) fn decision(line: &str) -> Option<&'static str> {
    match line.trim().to_ascii_lowercase().as_str() {
        "1" | "once" => Some("once"),
        "2" | "always" => Some("always"),
        "3" | "reject" | "deny" => Some("reject"),
        _ => None,
    }
}
pub(super) fn approval_prompt(data: &Value) {
    eprintln!(
        "[approval: {} {}] /approve once | always | reject [1/2/3]:",
        one_line(&string(data, "action")),
        one_line(&data["resources"].to_string())
    );
}
pub(super) async fn reply(rpc: &mut Rpc, data: &Value, decision: &str) -> Result<bool> {
    let accepted =
        rpc.mutate("permission.reply", json!({"permission_id":data["permission_id"],"decision":decision})).await?;
    Ok(accepted["decision"] == "reject")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_approval_command_reserves_chat_input() {
        for text in ["1", "reject", "once", "always", "deny"] {
            assert_eq!(approval_command(text), None, "must be ordinary chat: {text}");
        }
        assert_eq!(approval_command("/approve 1"), Some(Some("once")));
        assert_eq!(approval_command("/approve reject"), Some(Some("reject")));
        assert_eq!(approval_command("/approve"), Some(None));
        assert_eq!(approval_command("/approve once extra"), Some(None));
    }

    #[test]
    fn approvals_and_terminal_safety() {
        assert_eq!(decision(" 2 "), Some("always"));
        assert_eq!(decision("yes"), None);
        assert_eq!(one_line("a\n\x1bb"), "a b");
    }
}
