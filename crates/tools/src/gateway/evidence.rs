//! Slices of output that was too long for a result.

use harness_store::{EvidenceAnchor, EvidenceSlice, EvidenceSliceRequest, HandleEvidenceSlice, StoreError};
use serde_json::Value;

use super::ToolGateway;
use crate::ToolsError;

impl ToolGateway {
    pub fn evidence_read_meter(&self) -> Result<Option<Value>, ToolsError> {
        let Some(sid) = self.attachment_session.as_deref() else {
            return Ok(None);
        };
        Ok(self.store.evidence_read_meter(sid)?)
    }

    /// h.evidence_slice: a part of the stored output of a tool call of this session, at most 8192 bytes, cut at characters.
    /// Takes the opaque handle, or a blob ref.
    /// h.evidence_slice: read an on-demand UTF-8-safe byte slice via session handle or session-owned ref.
    pub fn evidence_slice(
        &self,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<EvidenceSlice, ToolsError> {
        let Some(session_id) = self.attachment_session.as_deref() else {
            return Err(ToolsError::PermissionDenied(
                "PERMISSION_DENIED: evidence ref is not accessible in the current session".to_owned(),
            ));
        };
        self.evidence_slice_for_session(session_id, blob_hash, offset, limit, "gateway")
    }

    pub fn evidence_slice_for_session(
        &self,
        session_id: &str,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
        caller: &str,
    ) -> Result<EvidenceSlice, ToolsError> {
        self.store.read_evidence_slice_metered(session_id, blob_hash, offset, limit, caller, None).map_err(|err| {
            match err {
                StoreError::InvalidArgument(msg)
                    if msg.starts_with("PERMISSION_DENIED:") || msg.starts_with("QUOTA_EXCEEDED:") =>
                {
                    ToolsError::PermissionDenied(msg)
                }
                StoreError::InvalidArgument(msg) => ToolsError::InvalidArgument(msg),
                StoreError::NotFound { entity, id } => ToolsError::InvalidArgument(format!(
                    "EVIDENCE_BLOB_MISSING: {entity} not found for evidence ref '{id}'"
                )),
                other => ToolsError::Store(other),
            }
        })
    }

    pub fn evidence_slice_by_handle_for_session(
        &self,
        session_id: &str,
        handle: &str,
        anchor: EvidenceAnchor,
        offset: usize,
        limit: Option<usize>,
        caller: &str,
    ) -> Result<HandleEvidenceSlice, ToolsError> {
        self.store
            .read_evidence_slice_by_handle(EvidenceSliceRequest {
                session_id,
                handle,
                anchor,
                offset,
                limit,
                caller,
                max_handle_bytes: None,
                max_session_bytes: None,
            })
            .map_err(|err| match err {
                StoreError::InvalidArgument(msg)
                    if msg.starts_with("PERMISSION_DENIED:") || msg.starts_with("QUOTA_EXCEEDED:") =>
                {
                    ToolsError::PermissionDenied(msg)
                }
                StoreError::InvalidArgument(msg) => ToolsError::InvalidArgument(msg),
                other => ToolsError::Store(other),
            })
    }

    pub fn evidence_slice_from_args_with_caller(
        &self,
        session_override: Option<&str>,
        args: &Value,
        caller: &str,
    ) -> Result<Value, ToolsError> {
        let Some(obj) = args.as_object() else {
            return Err(ToolsError::InvalidArgument(
                "INVALID_ARGUMENT: evidence_slice requires an object argument".to_owned(),
            ));
        };

        let offset = match obj.get("offset") {
            None | Some(Value::Null) => 0usize,
            Some(v) => {
                if let Some(i) = v.as_i64() {
                    if i < 0 {
                        return Err(ToolsError::InvalidArgument(format!(
                            "OUT_OF_BOUNDS: evidence_slice offset {i} must be non-negative"
                        )));
                    }
                    usize::try_from(i).map_err(|_| {
                        ToolsError::InvalidArgument(format!("OUT_OF_BOUNDS: evidence_slice offset {i} overflow"))
                    })?
                } else if let Some(u) = v.as_u64() {
                    usize::try_from(u).map_err(|_| {
                        ToolsError::InvalidArgument(format!("OUT_OF_BOUNDS: evidence_slice offset {u} overflow"))
                    })?
                } else {
                    return Err(ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'offset' must be an integer".to_owned(),
                    ));
                }
            }
        };

        let limit = match obj.get("limit") {
            None | Some(Value::Null) => None,
            Some(v) => {
                if let Some(i) = v.as_i64() {
                    if i < 0 {
                        return Err(ToolsError::InvalidArgument(format!(
                            "INVALID_ARGUMENT: evidence_slice limit {i} must be non-negative"
                        )));
                    }
                    Some(usize::try_from(i).unwrap_or(usize::MAX))
                } else if let Some(u) = v.as_u64() {
                    Some(usize::try_from(u).unwrap_or(usize::MAX))
                } else {
                    return Err(ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'limit' must be an integer".to_owned(),
                    ));
                }
            }
        };

        let sid = match session_override {
            Some(s) => s,
            None => match self.attachment_session.as_deref() {
                Some(s) => s,
                None => {
                    return Err(ToolsError::PermissionDenied(
                        "PERMISSION_DENIED: evidence ref is not accessible in the current session".to_owned(),
                    ));
                }
            },
        };

        if obj.contains_key("handle") {
            let handle = obj
                .get("handle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice requires a non-empty 'handle' string".to_owned(),
                    )
                })?;

            let anchor = match obj.get("anchor") {
                None | Some(Value::Null) => EvidenceAnchor::Head,
                Some(Value::String(s)) => match s.trim() {
                    "head" => EvidenceAnchor::Head,
                    "tail" => EvidenceAnchor::Tail,
                    other => {
                        return Err(ToolsError::InvalidArgument(format!(
                            "INVALID_ARGUMENT: evidence_slice 'anchor' must be 'head' or 'tail', got '{other}'"
                        )));
                    }
                },
                Some(_) => {
                    return Err(ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'anchor' must be 'head' or 'tail'".to_owned(),
                    ));
                }
            };

            let res = self.evidence_slice_by_handle_for_session(sid, &handle, anchor, offset, limit, caller)?;
            return Ok(serde_json::to_value(res)?);
        }

        let blob_hash = match obj.get("ref") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            Some(Value::Object(ref_obj)) => ref_obj
                .get("blake3")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'ref' object must contain a non-empty 'blake3' string"
                            .to_owned(),
                    )
                })?,
            _ => {
                return Err(ToolsError::InvalidArgument(
                    "INVALID_ARGUMENT: evidence_slice requires 'handle' or 'ref' (BlobRef or blake3 string)".to_owned(),
                ));
            }
        };

        let res = self.evidence_slice_for_session(sid, &blob_hash, offset, limit, caller)?;
        Ok(serde_json::to_value(res)?)
    }
}
