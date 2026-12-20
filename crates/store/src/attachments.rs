//! Session-owned uploads. No caller-controlled filesystem paths; blob identity is authoritative.
use crate::{session_cleanup::delete_unreferenced_blob_in_tx, Store, StoreError};
use harness_types::events::BlobRef;
use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_SESSION_USER_ATTACHMENTS: i64 = 200;
pub const MAX_SESSION_USER_ATTACHMENT_BYTES: i64 = 200 * 1024 * 1024;
pub const UNCLAIMED_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub blob: BlobRef,
    pub created_at_ms: i64,
    pub claimed: bool,
}
impl Attachment {
    pub fn is_image(&self) -> bool {
        self.blob.media_type.starts_with("image/")
    }
    pub fn path(&self, store: &Store) -> PathBuf {
        store
            .root_dir()
            .join("attachments")
            .join(blake3::hash(self.session_id.as_bytes()).to_hex().as_str())
            .join(&self.id)
            .join(safe_name(&self.name))
    }
}
fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    format!("file_{}", name)
}
fn invalid(s: &str) -> StoreError {
    StoreError::InvalidArgument(s.into())
}
pub fn validate_upload(name: &str, mime: &str, bytes: &[u8]) -> Result<(), StoreError> {
    if name.is_empty()
        || name.len() > 512
        || name.chars().any(char::is_control)
        || name.contains('/')
        || name.bytes().any(|b| b == 92)
    {
        return Err(invalid("invalid attachment name"));
    }
    if bytes.is_empty() || bytes.len() > MAX_FILE_BYTES {
        return Err(invalid("file size must be 1..20 MiB"));
    }
    if mime.starts_with("image/") {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(invalid("image exceeds 5 MiB"));
        }
        let valid = match mime {
            "image/png" => {
                bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10])
                    && bytes.len() >= 24
                    && u32::from_be_bytes(bytes[16..20].try_into().unwrap()) <= 16384
                    && u32::from_be_bytes(bytes[20..24].try_into().unwrap()) <= 16384
            }
            "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
            "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
            "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
            _ => false,
        };
        if !valid {
            return Err(invalid(
                "unsupported image or MIME/signature mismatch (PNG/JPEG/GIF/WebP only)",
            ));
        }
    } else if mime.len() > 128 || !mime.contains('/') || !mime.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(invalid("invalid MIME type"));
    }
    Ok(())
}
impl Store {
    pub fn put_attachment(
        &self,
        session: &str,
        id: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
        now: i64,
    ) -> Result<Attachment, StoreError> {
        validate_upload(name, mime, bytes)?;
        if !id.starts_with("att_") || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(invalid("invalid attachment id"));
        }
        self.expire_attachments(now)?;
        self.ensure_writable()?;
        let staged = crate::blobs::stage_blob_outside_tx(
            self.root_dir(),
            bytes,
            mime,
            self.disk_budget(),
        )?;
        let sid = session.to_owned();
        let aid = id.to_owned();
        let name = name.to_owned();
        let is_image = mime.starts_with("image/");
        let file_bytes = (!is_image).then(|| bytes.to_vec());
        let byte_len = bytes.len() as i64;
        let store = self.clone();
        let attachment = self.write_with_config(move |tx, cfg, created| {
            let total: (i64, i64) = tx.query_row(
                "SELECT count(*), coalesce(sum(bytes),0) FROM attachment WHERE session_id=?1 AND substr(id, 1, 9) != 'att_tool_'",
                [&sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if total.0 >= MAX_SESSION_USER_ATTACHMENTS
                || total.1 + byte_len > MAX_SESSION_USER_ATTACHMENT_BYTES
            {
                return Err(invalid(
                    "session attachment quota exceeded (200 files / 200 MiB)",
                ));
            }
            let blob = crate::blobs::commit_staged_blob_in_tx(
                tx,
                &cfg.root_dir,
                staged,
                now,
                created,
            )?;
            let a = Attachment {
                id: aid,
                session_id: sid,
                name,
                blob,
                created_at_ms: now,
                claimed: false,
            };
            tx.execute(
                "INSERT INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                (
                    &a.id,
                    &a.session_id,
                    &a.blob.blake3,
                    &a.name,
                    &a.blob.media_type,
                    a.blob.bytes as i64,
                    now,
                ),
            )?;
            if let Some(ref raw) = file_bytes {
                use std::io::Write;
                let path = a.path(&store);
                std::fs::create_dir_all(path.parent().unwrap())?;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                created.push(path);
                file.write_all(raw)?;
                file.flush()?;
            }
            Ok(a)
        })?;
        if !attachment.is_image() {
            if let Ok(file) = std::fs::OpenOptions::new()
                .write(true)
                .open(attachment.path(self))
            {
                let _ = file.sync_all();
            }
        }
        Ok(attachment)
    }
    pub fn attachment(&self, session: &str, id: &str) -> Result<Option<Attachment>, StoreError> {
        self.read_with(|c|c.query_row("SELECT id,session_id,name,blob_hash,media_type,bytes,created_at_ms,claimed FROM attachment WHERE session_id=?1 AND id=?2",(session,id),|r|{
   let hash:String=r.get(3)?; Ok(Attachment{id:r.get(0)?,session_id:r.get(1)?,name:r.get(2)?,blob:BlobRef{rev_short:hash.chars().take(8).collect(),blake3:hash,media_type:r.get(4)?,bytes:r.get::<_,i64>(5)? as u64},created_at_ms:r.get(6)?,claimed:r.get(7)?})
  }).optional().map_err(StoreError::from))
    }
    pub fn expire_attachments(&self, now: i64) -> Result<(), StoreError> {
        let (paths, blobs) = self.write_with(move |tx, root| {
            let mut stmt = tx.prepare(
                "SELECT session_id, id, blob_hash FROM attachment WHERE claimed = 0 AND created_at_ms <= ?1",
            )?;
            let rows = stmt
                .query_map([now - UNCLAIMED_TTL_MS], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut paths = Vec::new();
            let mut blobs = Vec::new();
            for (sid, id, hash) in rows {
                tx.execute("DELETE FROM attachment WHERE id = ?1", [&id])?;
                paths.push(root.join("attachments").join(blake3::hash(sid.as_bytes()).to_hex().as_str()).join(id));
                delete_unreferenced_blob_in_tx(tx, root, hash, &mut blobs)?;
            }
            Ok((paths, blobs))
        })?;
        self.remove_unreferenced_blob_files(blobs);
        for path in paths {
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }
}
pub fn claim_in_tx(tx: &Transaction<'_>, session: &str, ids: &[String]) -> Result<(), StoreError> {
    for id in ids {
        if tx.execute(
            "UPDATE attachment SET claimed=1 WHERE session_id=?1 AND id=?2",
            (session, id),
        )? != 1
        {
            return Err(invalid("attachment missing or belongs to another session"));
        }
    }
    Ok(())
}
