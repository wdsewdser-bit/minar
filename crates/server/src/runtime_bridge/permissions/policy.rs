//! When a call that changes something may run without asking.

/// The approval policy of a session. A name that is not known asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime_bridge) enum ApprovalPolicy {
    AutoApprove,
    AutoEdits,
    DenyUnapproved,
    Ask,
}

/// What happens to a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime_bridge) enum Gate {
    Allow,
    Ask,
    Deny,
}

impl From<&str> for ApprovalPolicy {
    fn from(stored: &str) -> Self {
        Self::named(stored).unwrap_or(Self::Ask)
    }
}

impl ApprovalPolicy {
    /// The policy that a client can choose by this name.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "auto_approve" => Self::AutoApprove,
            "auto_edits" => Self::AutoEdits,
            "deny_unapproved" => Self::DenyUnapproved,
            "default" => Self::Ask,
            _ => return None,
        })
    }

    /// The policy alone lets the call run, whatever the user has allowed before.
    pub fn allows(self, file_write: bool) -> bool {
        self == Self::AutoApprove || self == Self::AutoEdits && file_write
    }

    /// `ruled` looks for an "always allow" of the user. It is asked only when the policy leaves the call open.
    pub fn gate(self, file_write: bool, ruled: impl FnOnce() -> bool) -> Gate {
        if self.allows(file_write) || ruled() {
            Gate::Allow
        } else if self == Self::DenyUnapproved {
            Gate::Deny
        } else {
            Gate::Ask
        }
    }
}

/// What the model reads after `Gate::Deny`.
pub(in crate::runtime_bridge) fn denied(tool: &str) -> String {
    format!("PERMISSION_DENIED: policy 'deny_unapproved' forbids unapproved '{tool}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_of_the_user_beats_every_policy_and_only_one_policy_refuses() {
        use Gate::{Allow, Ask, Deny};
        for (stored, edit, command) in [
            ("auto_approve", Allow, Allow),
            ("auto_edits", Allow, Ask),
            ("deny_unapproved", Deny, Deny),
            ("default", Ask, Ask),
            ("from a later version", Ask, Ask),
        ] {
            let policy = ApprovalPolicy::from(stored);
            assert_eq!(policy.gate(true, || false), edit, "{stored}: a file change");
            assert_eq!(policy.gate(false, || false), command, "{stored}: a command");
            assert_eq!(policy.gate(false, || true), Allow, "{stored}: a command with a rule");
        }
    }
}
