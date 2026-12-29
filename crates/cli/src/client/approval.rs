//! Questions about a permission and the answers to them.

use super::{
    one_line,
    rpc::Rpc,
    string,
    style::{notice, Paint},
    text::shown,
    Result,
};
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
/// What the permission is for: paths, a command.
pub(super) fn resources(approval: &Value) -> String {
    let names = approval["resources"].as_array().into_iter().flatten().map(|name| match name {
        // Windows writes a whole path with this in front.
        Value::String(name) => name.trim_start_matches(r"\\?\").to_owned(),
        other => other.to_string(),
    });
    names.collect::<Vec<_>>().join(", ")
}

pub(super) fn approval_prompt(data: &Value) {
    let plain = format!(
        "[approval: {} {}] /approve once | always | reject [1/2/3]:",
        one_line(&string(data, "action")),
        one_line(&data["resources"].to_string())
    );
    notice(&plain, |paint| approval_card(data, paint));
}

pub(super) fn approval_resolved(data: &Value) {
    let decision = one_line(&string(data, "decision"));
    let plain = format!("[approval resolved: {} ({decision})]", one_line(&string(data, "permission_id")));
    notice(&plain, |paint| match decision.as_str() {
        "reject" => paint.bad("  ✗ Rejected"),
        "timeout" => paint.bad("  ✗ Rejected: nobody answered in time"),
        "always" => paint.good("  ✓ Always allowed"),
        _ => paint.good("  ✓ Allowed once"),
    });
}

fn approval_card(data: &Value, paint: Paint) -> String {
    const MOST: usize = 24;
    let preview = shown(&string(data, "preview"));
    let about = one_line(&resources(data));
    let mut card =
        format!("\n{} {}", paint.attention("! Permission needed:"), paint.bold(&one_line(&string(data, "action"))));
    if !preview.contains(&about) {
        card += &format!(" {about}");
    }
    let lines: Vec<&str> = preview.trim_end().lines().collect();
    for line in lines.iter().take(MOST) {
        card += &format!("\n    {line}");
    }
    if lines.len() > MOST {
        card += &paint.dim(&format!("\n    … {} more lines; the web interface shows all", lines.len() - MOST));
    }
    card + &format!(
        "\n  {}",
        ["/approve once", "/approve always", "/approve reject"].map(|c| paint.accent(c)).join("   ")
    )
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
    fn a_terminal_shows_what_the_permission_is_for() {
        let edit =
            json!({"action": "edit", "resources": [r"\\?\C:\a.rs", "文档.md"], "preview": "-old\n+new\u{1b}[2J\n"});
        assert_eq!(
            approval_card(&edit, Paint::plain()),
            "\n! Permission needed: edit C:\\a.rs, 文档.md\n    -old\n    +new[2J\n  /approve once   /approve always   /approve reject"
        );
        let command = json!({"action": "bash", "resources": ["echo 0"], "preview": "echo 0\n".repeat(30)});
        let card = approval_card(&command, Paint::plain());
        assert!(card.contains("needed: bash\n    echo 0\n") && card.contains("… 6 more lines"), "{card}");
    }

    #[test]
    fn approvals_and_terminal_safety() {
        assert_eq!(decision(" 2 "), Some("always"));
        assert_eq!(decision("yes"), None);
        assert_eq!(one_line("a\n\x1bb"), "a b");
    }
}
