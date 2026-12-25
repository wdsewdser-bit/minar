//! One request that moves from account to account until one of them serves it.

use std::collections::HashSet;
use std::sync::Arc;

use harness_types::ProviderError;

use super::{now_ms, AgyAccountSession, AgyRotateOutcome, SelectedAgyAccount};
use crate::quota_reset::quota_reset_from_message;

const ACCOUNT_HEADER: &str = "x-harness-agy-account";

/// The account has no quota left. A busy gateway answers with the same status, but that says nothing about the account.
pub(crate) fn account_is_out_of_quota(err: &ProviderError) -> bool {
    matches!(err, ProviderError::RateLimited { message, .. } if !message.contains("[BUSY]"))
}

pub(crate) struct AgyRotation {
    accounts: Arc<AgyAccountSession>,
    account: SelectedAgyAccount,
    asked: HashSet<String>,
}

pub(crate) enum AfterRefusal {
    /// The next account sends the request.
    NextAccount,
    /// No account is left that could serve it.
    GiveUp(ProviderError),
    /// The refusal is not about the account, so the usual retries decide.
    SameAccount(ProviderError),
}

impl AgyRotation {
    /// `None` without accounts of our own: the gateway then uses the login of this computer.
    pub(crate) fn start(accounts: Option<&Arc<AgyAccountSession>>) -> Result<Option<Self>, ProviderError> {
        let Some(accounts) = accounts else { return Ok(None) };
        let Some(account) = accounts.select_account()? else { return Ok(None) };
        let asked = HashSet::from([account.key.clone()]);
        Ok(Some(Self { accounts: Arc::clone(accounts), account, asked }))
    }

    /// Tells the gateway which account sends the request.
    pub(crate) fn set_account_header(&self, headers: &mut Vec<(String, String)>) {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case(ACCOUNT_HEADER));
        headers.push((ACCOUNT_HEADER.to_owned(), self.account.slot.clone()));
    }

    pub(crate) fn served(&self) {
        self.accounts.record_success(&self.account.key);
    }

    pub(crate) fn refused(&mut self, err: ProviderError) -> AfterRefusal {
        self.refused_at(err, now_ms())
    }

    /// The clock is read once: a very short wait would otherwise be over before it is noted, and count as an unknown one.
    pub(super) fn refused_at(&mut self, err: ProviderError, now: i64) -> AfterRefusal {
        let outcome = match &err {
            ProviderError::RateLimited { message, retry_after_ms } if account_is_out_of_quota(&err) => {
                let after_wait = |ms: u64| now.saturating_add(i64::try_from(ms).unwrap_or(i64::MAX));
                let reset_at_ms = quota_reset_from_message(message, now).or(retry_after_ms.map(after_wait));
                self.accounts.handle_rate_limit(&self.account.key, reset_at_ms, message, now)
            }
            ProviderError::AuthRequired { message } => {
                self.accounts.handle_auth_failure(&self.account.key, message, now)
            }
            _ => return AfterRefusal::SameAccount(err),
        };
        match outcome {
            AgyRotateOutcome::Rotated(next) if self.asked.insert(next.key.clone()) => {
                self.account = next;
                AfterRefusal::NextAccount
            }
            AgyRotateOutcome::Rotated(_) => AfterRefusal::GiveUp(err),
            AgyRotateOutcome::NoAlternate(err) => AfterRefusal::GiveUp(err),
        }
    }
}
