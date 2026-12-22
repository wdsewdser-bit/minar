//! AGY multi-account management RPCs (all require Manage scope).

use crate::{auth::Device, runtime_bridge::RuntimeService, Error, Result};
use harness_providers::agy_accounts::AgyAccountError;
use serde_json::Value;

impl RuntimeService {
    pub async fn agy_accounts_command(
        &self,
        device: &Device,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let session = &self.registry.agy_accounts;
        let result: std::result::Result<Value, AgyAccountError> = match method {
            "agy.status" => Ok(session.status()),
            "agy.add" => match params["method"].as_str().unwrap_or("browser") {
                "browser" => session.browser_begin().await,
                "manual" => session.manual_begin().await,
                _ => return Err(Error::invalid()),
            },
            "agy.import" => {
                let raw_json = params["json"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(Error::invalid)?;
                session.import_credentials(raw_json).await
            }
            "agy.submit_code" => {
                let code = params["code"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(Error::invalid)?;
                session.submit_code(code).await
            }
            "agy.cancel_login" => Ok(session.cancel_login()),
            "agy.switch" => {
                let key = params["key"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(Error::invalid)?;
                session.switch_account(key)
            }
            "agy.delete" => {
                let key = params["key"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(Error::invalid)?;
                session.delete_account(key)
            }
            "agy.set_auto_rotate" => {
                let enabled = params["enabled"].as_bool().ok_or_else(Error::invalid)?;
                session.set_auto_rotate(enabled)
            }
            _ => return Err(Error::rpc(-32601, "METHOD_NOT_FOUND")),
        };
        result.map_err(|e| match e {
            AgyAccountError::AccountNotFound => Error::rpc(-32602, "AGY_ACCOUNT_NOT_FOUND"),
            AgyAccountError::InvalidArgument(_) => Error::rpc(-32602, "INVALID_PARAMS"),
            AgyAccountError::NoPendingManualLogin => Error::rpc(-32602, "AGY_NO_PENDING_MANUAL_LOGIN"),
            AgyAccountError::LoginFailed(_) => Error::rpc(-32019, "AGY_LOGIN_FAILED"),
            AgyAccountError::Storage(_) => Error::rpc(-32019, "AGY_STORAGE_ERROR"),
        })
    }
}
