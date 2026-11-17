//! Only the attached session's claimed, exact upload paths may bypass the workspace read boundary.
use std::path::Path;
use harness_store::Store;
use crate::{files::{read_file_with_cancel, ReadOptions, ReadResult}, CancelToken, ToolsError};
pub fn read_attachment(store:&Store,session:Option<&str>,path:&str,opts:ReadOptions,cancel:Option<&CancelToken>)->Option<Result<ReadResult,ToolsError>>{
 let session=session?;
 let ids=match store.read_with(|c|{let mut q=c.prepare("SELECT id FROM attachment WHERE session_id=?1 AND claimed=1")?;let rows=q.query_map([session],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;Ok(rows)}){Ok(ids)=>ids,Err(e)=>return Some(Err(ToolsError::InvalidArgument(e.to_string())))};
 for id in ids {
  let a=match store.attachment(session,&id){Ok(Some(a))=>a,_=>continue};
  let owned=a.path(store);
  if Path::new(path)!=owned {continue;}
  // Canonical containment in the single upload directory prevents symlink escapes.
  return Some(read_file_with_cancel(owned.parent().unwrap(),owned.file_name().unwrap().to_str().unwrap(),opts,cancel));
 }
 None
}
