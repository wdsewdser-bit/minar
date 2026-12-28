//! Trusted bytes from existing workspace/claimed-attachment read boundaries, not a blob in tool text.
use std::path::Path;

use harness_types::ToolImage;

use crate::attachment_reads::claimed_path;
use crate::files::resolve_workspace_path;
use crate::images::sniff_image;
use crate::{CancelToken, ToolGateway, ToolsError};

impl ToolGateway {
    pub fn call_tool_with_images(
        &mut self,
        name: &str,
        args: serde_json::Value,
        cancel: Option<CancelToken>,
    ) -> Result<(serde_json::Value, Vec<ToolImage>), ToolsError> {
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(ToolsError::Cancelled("image read cancelled".into()));
        }
        if matches!(name, "read" | "h.read") {
            if let Some(path) = args["path"].as_str() {
                if let Some(image) = self.read_image(path)? {
                    // Like the read of a text file: relative to the workspace; an attachment has no such path.
                    let shown = resolve_workspace_path(&self.workspace_root, path).map(|path| path.display);
                    let shown = shown.unwrap_or_else(|_| image.path.clone());
                    let value = serde_json::json!({"path":shown,"width":image.width,"height":image.height,"media_type":image.blob.media_type,"note":"Image bytes delivered separately to vision-capable models"});
                    return Ok((value, vec![image]));
                }
            }
        }
        self.call_tool_with_cancel(name, args, cancel).map(|value| (value, vec![]))
    }
    pub(crate) fn read_image(&self, path: &str) -> Result<Option<ToolImage>, ToolsError> {
        let extension = Path::new(path).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        if !matches!(extension.as_deref(), Some("png" | "jpg" | "jpeg" | "webp" | "gif")) {
            return Ok(None);
        }
        let resolved = match resolve_workspace_path(&self.workspace_root, path) {
            Ok(path) => path.abs,
            Err(outside) => self.uploaded_file(Path::new(path))?.ok_or(outside)?,
        };
        let size = std::fs::metadata(&resolved).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ToolsError::NotFound { path: path.to_owned() },
            _ => error.into(),
        })?;
        if size.len() > 5 * 1024 * 1024 {
            return Err(ToolsError::InvalidArgument("image read exceeds 5 MiB".into()));
        }
        let bytes = std::fs::read(&resolved)?;
        let Some((media_type, width, height)) = sniff_image(&bytes) else {
            return Ok(None);
        };
        let blob = self.store.put_blob(&bytes, media_type)?;
        Ok(Some(ToolImage { blob, path: resolved.to_string_lossy().into_owned(), width, height, drawn: None }))
    }

    fn uploaded_file(&self, path: &Path) -> Result<Option<std::path::PathBuf>, ToolsError> {
        for session in [&self.attachment_session, &self.fallback_attachment_session].into_iter().flatten() {
            if let Some(path) = claimed_path(&self.store, session, path)? {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }
}
