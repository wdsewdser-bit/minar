//! h.image_gen: images on the ChatGPT subscription, saved as PNG files in the workspace.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use harness_providers::chatgpt::session::{ChatGptSession, GeneratedImage, ImageRequest, MAX_REFERENCES};
use harness_tools::files::{atomic_write_bytes, resolve_workspace_path, WorkspacePath};
use harness_types::ProviderError;

const MAX_IMAGES: u64 = 4;
const MAX_REFERENCE_BYTES: u64 = 20 * 1024 * 1024;

fn invalid(message: impl std::fmt::Display) -> ToolsError {
    ToolsError::InvalidArgument(format!("image_gen: {message}"))
}

/// Everything that can be refused is refused here, before any quota is spent.
fn plan(root: &Path, args: &Value) -> std::result::Result<(ImageRequest, Vec<WorkspacePath>), ToolsError> {
    let known = ["prompt", "path", "refs", "n", "force"];
    if let Some(key) = args.as_object().and_then(|o| o.keys().find(|k| !known.contains(&k.as_str()))) {
        return Err(invalid(format!(
            "unknown option '{key}'; options are {}. Describe the shape (square, wide, tall) in the prompt",
            known.join(", ")
        )));
    }
    let prompt = args["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid("'prompt' is required"))?;
    let path = args["path"].as_str().ok_or_else(|| invalid("'path' is required"))?;
    let stem =
        path.strip_suffix(".png").filter(|stem| !stem.is_empty()).ok_or_else(|| invalid("'path' must end in .png"))?;
    let n = match &args["n"] {
        Value::Null => 1,
        n => n
            .as_u64()
            .filter(|n| (1..=MAX_IMAGES).contains(n))
            .ok_or_else(|| invalid(format!("'n' must be 1 to {MAX_IMAGES}")))?,
    };
    let names = if n == 1 { vec![path.to_owned()] } else { (1..=n).map(|i| format!("{stem}-{i}.png")).collect() };
    let mut targets = Vec::new();
    for name in names {
        let target = resolve_workspace_path(root, &name)?;
        if args["force"] != true && target.abs.exists() {
            return Err(invalid(format!("{} already exists; choose another path or pass force: true", target.display)));
        }
        targets.push(target);
    }
    let refs = match &args["refs"] {
        Value::Null => Vec::new(),
        Value::Array(refs) if refs.len() <= MAX_REFERENCES && refs.iter().all(Value::is_string) => {
            refs.iter().filter_map(Value::as_str).collect()
        }
        _ => return Err(invalid(format!("'refs' must be an array of at most {MAX_REFERENCES} image paths"))),
    };
    let references = refs
        .into_iter()
        .map(|name| {
            let file = resolve_workspace_path(root, name)?;
            let size =
                std::fs::metadata(&file.abs).map_err(|_| ToolsError::NotFound { path: file.display.clone() })?.len();
            if size > MAX_REFERENCE_BYTES {
                return Err(invalid(format!("{} is larger than 20 MiB", file.display)));
            }
            let bytes = std::fs::read(&file.abs)?;
            let mime = match bytes.as_slice() {
                [0x89, b'P', b'N', b'G', ..] => "image/png",
                [0xff, 0xd8, 0xff, ..] => "image/jpeg",
                [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
                _ => return Err(invalid(format!("{} is not a PNG, JPEG or WebP image", file.display))),
            };
            Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
        })
        .collect::<std::result::Result<_, _>>()?;
    Ok((ImageRequest { prompt: prompt.to_owned(), references }, targets))
}

pub(super) async fn generate(
    root: &Path,
    session: Option<&ChatGptSession>,
    args: &Value,
    cancel: &CancellationToken,
) -> std::result::Result<Value, ToolsError> {
    let (request, targets) = {
        let (root, args) = (root.to_owned(), args.clone());
        off_worker(move || plan(&root, &args)).await?
    };
    let session = session.ok_or_else(|| {
        ToolsError::CapabilityUnsupported(
            "CAPABILITY_UNSUPPORTED: image_gen is only available in the main session".into(),
        )
    })?;
    let results =
        futures_util::future::join_all(targets.iter().map(|_| session.generate_image(&request, cancel))).await;
    off_worker(move || save(&targets, results)).await
}

/// An image that was paid for is kept even when another one failed.
fn save(
    targets: &[WorkspacePath],
    results: Vec<std::result::Result<GeneratedImage, ProviderError>>,
) -> std::result::Result<Value, ToolsError> {
    let (mut images, mut failures) = (Vec::new(), Vec::new());
    for (target, result) in targets.iter().zip(results) {
        match result {
            Ok(image) => match atomic_write_bytes(&target.abs, &image.bytes) {
                Ok(_) => images.push(json!({"path": target.display, "bytes": image.bytes.len(), "size": image.size, "accounts_tried": image.accounts_tried})),
                Err(error) => failures.push((format!("{} could not be saved: {error}", target.display), error)),
            },
            Err(error) => failures.push((error.to_string(), generation_error(error))),
        }
    }
    let failed = failures.len();
    let Some((reason, error)) = failures.into_iter().next() else {
        return Ok(json!({"images": images}));
    };
    if images.is_empty() {
        return Err(error);
    }
    Ok(json!({"images": images, "failed": failed, "error": reason}))
}

fn generation_error(error: ProviderError) -> ToolsError {
    match error {
        ProviderError::Cancelled => ToolsError::Cancelled("CANCELLED: image_gen".into()),
        ProviderError::RateLimited { message, .. } => {
            ToolsError::RunCode { code: "IMAGE_QUOTA_EXHAUSTED".into(), message }
        }
        other => ToolsError::RunCode { code: "IMAGE_GEN_FAILED".into(), message: other.to_string() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_that_cannot_be_saved_does_not_cost_the_others() {
        let dir = tempfile::tempdir().unwrap();
        // Something took the name of the first image while it was generated.
        std::fs::create_dir(dir.path().join("fox-1.png")).unwrap();
        let targets: Vec<_> =
            ["fox-1.png", "fox-2.png"].iter().map(|name| resolve_workspace_path(dir.path(), name).unwrap()).collect();
        let image = |bytes: &[u8]| Ok(GeneratedImage { bytes: bytes.to_vec(), size: None, accounts_tried: 1 });
        let saved = save(&targets, vec![image(b"one"), image(b"two")]).unwrap();
        assert_eq!((&saved["images"][0]["path"], &saved["failed"]), (&json!("fox-2.png"), &json!(1)));
        assert!(saved["error"].as_str().unwrap().contains("fox-1.png"), "{saved}");
        assert_eq!(std::fs::read(dir.path().join("fox-2.png")).unwrap(), b"two");
        assert!(save(&targets[..1], vec![image(b"one")]).is_err(), "nothing was saved");
    }

    #[test]
    fn bad_requests_are_refused_before_spending_quota() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("old.png"), b"x").unwrap();
        std::fs::write(root.join("ref.png"), b"\x89PNG\r\n").unwrap();
        for (args, why) in [
            (json!({"path": "a.png"}), "'prompt' is required"),
            (json!({"prompt": "fox", "path": "a.jpg"}), "must end in .png"),
            (json!({"prompt": "fox", "path": "../a.png"}), "escapes workspace"),
            (json!({"prompt": "fox", "path": "old.png"}), "already exists"),
            (json!({"prompt": "fox", "path": "a.png", "n": 5}), "1 to 4"),
            (json!({"prompt": "fox", "path": "a.png", "size": "1024x1024"}), "unknown option 'size'"),
            (json!({"prompt": "fox", "path": "a.png", "refs": ["none.png"]}), "not found"),
            (json!({"prompt": "fox", "path": "a.png", "refs": ["old.png"]}), "not a PNG"),
        ] {
            let error = plan(root, &args).unwrap_err().to_string();
            assert!(error.contains(why), "{args}: {error}");
        }
        let (request, targets) =
            plan(root, &json!({"prompt": " fox ", "path": "art/a.png", "n": 2, "refs": ["ref.png"]})).unwrap();
        assert_eq!(request.prompt, "fox");
        assert!(request.references[0].starts_with("data:image/png;base64,"));
        assert_eq!(targets.iter().map(|t| t.display.as_str()).collect::<Vec<_>>(), ["art/a-1.png", "art/a-2.png"]);
        assert!(plan(root, &json!({"prompt": "fox", "path": "old.png", "force": true})).is_ok());
    }
}
