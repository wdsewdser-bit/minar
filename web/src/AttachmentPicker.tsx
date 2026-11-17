import {For,Show,createSignal,onCleanup} from "solid-js";
import {randomUuid} from "./uuid.ts";
import {fileError,uploadFile,attachmentUrl,type AttachmentDraft,type UploadedAttachment} from "./attachmentsCore.ts";
import "./attachments.css";
export function createAttachmentDrafts(session:()=>string|undefined,csrf:()=>string,notice:(s:string)=>void){
 const [all,setAll]=createSignal<AttachmentDraft[]>([]);const aborters=new Map<string,()=>void>();
 const items=()=>all().filter(a=>a.session===session());
 const patch=(key:string,value:Partial<AttachmentDraft>)=>setAll(a=>a.map(x=>x.key===key?{...x,...value}:x));
 const upload=(a:AttachmentDraft)=>{
  patch(a.key,{status:"uploading",error:undefined,progress:0});
  const task=uploadFile(a.session,a.file,csrf(),n=>patch(a.key,{progress:n}));aborters.set(a.key,task.abort);
  void task.promise.then(uploaded=>patch(a.key,{uploaded,status:"ready",progress:100}),e=>patch(a.key,{status:"failed",error:String(e.message??e)})).finally(()=>aborters.delete(a.key));
 };
 const add=(files:File[])=>{
  const sid=session();if(!sid){notice("请先新建会话，再添加附件");return;}
  for(const file of files){const error=fileError(file);if(error){notice(error);continue;}
   if(items().length>=20){notice("每条消息最多 20 个附件");break;}
   const a:AttachmentDraft={key:randomUuid(),session:sid,file,status:"uploading",progress:0,preview:file.type.startsWith("image/")?URL.createObjectURL(file):undefined};
   setAll(v=>[...v,a]);upload(a);
  }
 };
 const remove=(key:string)=>{const a=all().find(a=>a.key===key);aborters.get(key)?.();aborters.delete(key);if(a?.preview)URL.revokeObjectURL(a.preview);setAll(v=>v.filter(a=>a.key!==key));};
 const clear=()=>{for(const a of items())remove(a.key);};
 onCleanup(()=>{for(const f of aborters.values())f();for(const a of all())if(a.preview)URL.revokeObjectURL(a.preview);});
 return {items,add,remove,retry:upload,clear,ready:()=>items().every(a=>a.status==="ready"),ids:()=>items().flatMap(a=>a.uploaded?[a.uploaded.id]:[])};
}
export function AttachmentPicker(props:{items:AttachmentDraft[];onFiles:(f:File[])=>void;onRemove:(k:string)=>void;onRetry:(a:AttachmentDraft)=>void;notice?:string}){
 let input:HTMLInputElement|undefined;
 return <><button class="attachment-add" type="button" aria-label="添加图片或文件" title="添加图片或文件（也可粘贴或拖入）" onClick={()=>input?.click()}>＋</button>
 <input ref={input} hidden type="file" multiple aria-label="选择图片或文件" onChange={e=>{props.onFiles(Array.from(e.currentTarget.files??[]));e.currentTarget.value="";}} />
 <Show when={props.items.length}><div class="attachment-drafts"><For each={props.items}>{a=><div class="attachment-card">
 <Show when={a.preview}><img src={a.preview} alt={a.file.name}/></Show><span class="attachment-name">{a.file.name}</span>
 <Show when={a.status==="uploading"}><progress max="100" value={a.progress}/><span>{a.progress}%</span></Show>
 <Show when={a.status==="failed"}><span role="alert">{a.error}</span><button type="button" onClick={()=>props.onRetry(a)}>重试</button></Show>
 <button type="button" aria-label={"移除 "+a.file.name} onClick={()=>props.onRemove(a.key)}>×</button>
 </div>}</For></div></Show><Show when={props.notice&&props.items.some(a=>a.file.type.startsWith("image/"))}><div class="attachment-notice" role="status">{props.notice}</div></Show></>;
}
export function MessageAttachments(props:{items?:UploadedAttachment[];delivery?:string}){
 return <div class="message-attachments"><For each={props.items}>{a=><a href={attachmentUrl(a)} target="_blank" rel="noopener noreferrer" download={!a.blob.media_type.startsWith("image/")?a.name:undefined}>
 <Show when={a.blob.media_type.startsWith("image/")}><img src={attachmentUrl(a)} alt={a.name} loading="lazy"/></Show><span>{a.name}</span>
 <Show when={a.blob.media_type.startsWith("image/")&&props.delivery==="skipped"}><span class="attachment-notice">图片未送达</span></Show>
 </a>}</For></div>;
}
