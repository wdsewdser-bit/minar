//! Classes of tools by name. A script writes `h.<name>` for a tool; both spellings mean the same one.

use super::*;

/// The name of a tool without the prefix that scripts use.
pub(in crate::runtime_bridge) fn canonical_permission_action(name: &str) -> &str {
    name.strip_prefix("h.").unwrap_or(name)
}

/// Patches exist in scripts only, so the bare name is not a tool.
fn is_patch(name: &str) -> bool {
    name == "h.apply_patch"
}

pub(in crate::runtime_bridge) fn is_supported_gateway_tool(name: &str) -> bool {
    is_patch(name)
        || matches!(
            canonical_permission_action(name),
            "read"
                | "grep"
                | "glob"
                | "edit"
                | "write"
                | "bash"
                | "daemon_start"
                | "daemon_logs"
                | "daemon_stop"
                | "session_logs"
                | "evidence_slice"
                | "makefun_deliver"
                | "image_gen"
                | "web_search"
                | "web_open"
                | "verify_targets"
                | "patch_proof"
                | "browser"
        )
}

pub(in crate::runtime_bridge) fn is_file_write_tool(name: &str) -> bool {
    is_patch(name) || matches!(canonical_permission_action(name), "edit" | "write")
}

/// Whether a call can change something, so that it needs an approval.
pub(in crate::runtime_bridge) fn is_mutating_tool(name: &str) -> bool {
    is_file_write_tool(name)
        || matches!(
            canonical_permission_action(name),
            "bash" | "daemon_start" | "daemon_stop" | "verify_targets" | "makefun_deliver" | "image_gen"
        )
}

/// Why a tool that exists cannot be used under these settings.
pub(in crate::runtime_bridge) fn switched_off(name: &str, features: &HarnessFeatures) -> Option<String> {
    let (tool, feature) = match canonical_permission_action(name) {
        "patch_proof" if !features.proof_carrying_patch => ("patch_proof", "proof_carrying_patch"),
        "verify_targets" if !features.targeted_verify => ("verify_targets", "targeted_verify"),
        "web_search" | "web_open" if !features.enable_web_search => ("web_search", "enable_web_search"),
        _ => return None,
    };
    Some(format!("CAPABILITY_UNSUPPORTED: tool '{tool}' is disabled (HarnessFeatures::{feature} = false)"))
}

pub(super) fn tool_effect_class(name: &str) -> &'static str {
    match canonical_permission_action(name) {
        "read" | "grep" | "glob" | "daemon_logs" | "session_logs" | "evidence_slice" | "patch_proof" | "web_search"
        | "web_open" => "read",
        _ if is_file_write_tool(name) => "mutate",
        _ => "exec",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_is_open_to_readers_until_it_is_switched_off() {
        let mut features = HarnessFeatures::default();
        for tool in ["h.web_search", "h.web_open"] {
            assert!(!is_mutating_tool(tool) && tool_effect_class(tool) == "read");
            assert!(harness_types::features::readonly_tool_allowed(canonical_permission_action(tool), false));
            assert_eq!(switched_off(tool, &features), None);
        }
        features.enable_web_search = false;
        assert!(switched_off("h.web_open", &features).unwrap().contains("enable_web_search"));
    }

    #[test]
    fn both_spellings_of_a_tool_are_in_the_same_classes() {
        for name in [
            "read",
            "grep",
            "edit",
            "write",
            "bash",
            "daemon_start",
            "daemon_logs",
            "image_gen",
            "browser",
            "web_search",
        ] {
            let script = format!("h.{name}");
            assert!(is_supported_gateway_tool(name) && is_supported_gateway_tool(&script), "{name}");
            assert_eq!(is_mutating_tool(name), is_mutating_tool(&script), "{name}");
            assert_eq!(is_file_write_tool(name), is_file_write_tool(&script), "{name}");
            assert_eq!(tool_effect_class(name), tool_effect_class(&script), "{name}");
        }
        assert!(is_file_write_tool("h.apply_patch") && is_supported_gateway_tool("h.apply_patch"));
        assert!(!is_file_write_tool("apply_patch") && !is_supported_gateway_tool("apply_patch"));
        assert!(!is_supported_gateway_tool("h.run_code") && !is_mutating_tool("subagent"));
    }
}
