//! Trusted bytes from existing workspace/claimed-attachment read boundaries, not a blob in tool text.
use crate::{CancelToken, ToolGateway, ToolsError};
use harness_types::ToolImage;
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
                    let value = serde_json::json!({"path":image.path,"width":image.width,"height":image.height,"media_type":image.blob.media_type,"note":"Image bytes delivered separately to vision-capable models"});
                    return Ok((value, vec![image]));
                }
            }
        }
        self.call_tool_with_cancel(name, args, cancel)
            .map(|value| (value, vec![]))
    }
    pub(crate) fn read_image(&self, path: &str) -> Result<Option<ToolImage>, ToolsError> {
        if !matches!(
            std::path::Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("png" | "jpg" | "jpeg")
        ) {
            return Ok(None);
        }
        let resolved = match crate::files::resolve_workspace_path(&self.workspace_root, path) {
            Ok(path) => path.abs,
            Err(original) => {
                let mut owned = None;
                for session in [
                    self.attachment_session.as_deref(),
                    self.fallback_attachment_session.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    let ids = self.store.read_with(|c| {
                        let mut q = c.prepare(
                            "SELECT id FROM attachment WHERE session_id=?1 AND claimed=1",
                        )?;
                        let rows = q
                            .query_map([session], |r| r.get::<_, String>(0))?
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok(rows)
                    })?;
                    for id in ids {
                        if let Some(a) = self.store.attachment(session, &id)? {
                            let p = a.path(&self.store);
                            if p == std::path::Path::new(path) {
                                let expected = std::fs::canonicalize(self.store.root_dir())?
                                    .join(p.strip_prefix(self.store.root_dir()).unwrap());
                                if std::fs::canonicalize(&p)? == expected {
                                    owned = Some(p);
                                }
                                break;
                            }
                        }
                    }
                    if owned.is_some() {
                        break;
                    }
                }
                let Some(path) = owned else {
                    return Err(original);
                };
                path
            }
        };
        if std::fs::metadata(&resolved)?.len() > 5 * 1024 * 1024 {
            return Err(ToolsError::InvalidArgument(
                "image read exceeds 5 MiB".into(),
            ));
        }
        let bytes = std::fs::read(&resolved)?;
        let mime = if bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
            "image/png"
        } else if bytes.starts_with(&[255, 216, 255]) {
            "image/jpeg"
        } else {
            return Ok(None);
        };
        let Some((width, height)) = crate::browser::image_dimensions(&bytes) else {
            return Err(ToolsError::InvalidArgument("invalid image".into()));
        };
        let blob = self.store.put_blob(&bytes, mime)?;
        Ok(Some(ToolImage {
            blob,
            path: resolved.to_string_lossy().into_owned(),
            width,
            height,
        }))
    }
}
