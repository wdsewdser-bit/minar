export interface UploadedAttachment {
 id:string; session_id:string; name:string; blob:{blake3:string;bytes:number;media_type:string}; url?:string;
}
export interface AttachmentDraft {key:string;session:string;file:File;preview?:string;progress:number;status:"uploading"|"ready"|"failed";uploaded?:UploadedAttachment;error?:string}
export function fileError(file:Pick<File,"size"|"type"|"name">):string|undefined {
 if(file.size===0)return "不能上传空文件";
 const image=file.type.startsWith("image/");
 if(image&&!['image/png','image/jpeg','image/gif','image/webp'].includes(file.type))return "图片仅支持 PNG、JPEG、GIF、WebP";
 if(file.size>(image?5:20)*1024*1024)return image?"图片不能超过 5 MiB":"文件不能超过 20 MiB";
 return undefined;
}
export function visionNotice(kind:string,_model:string,supports?:boolean):string|undefined {
 if(kind==="agy")return "图片未送达：AGY 当前会跳过图片（文字和文件仍可发送）";
 if(supports===false)return "当前模型不支持看图，请更换支持视觉的模型后再发送";
 return undefined;
}
export function attachmentUrl(a:UploadedAttachment):string {return "/api/sessions/"+encodeURIComponent(a.session_id)+"/attachments/"+encodeURIComponent(a.id);}
/** 磁盘不足要直说原因，其他失败保留状态码 / Name a full disk explicitly; keep the status code otherwise. */
export function uploadError(status:number,body:string):string {
 let code="";try{code=String(JSON.parse(body)?.error?.message??"");}catch{/* 非 JSON 响应 / non-JSON body */}
 if(code==="STORAGE_FULL")return "服务端磁盘空间不足（数据盘需保留至少 1 GB），请清理后重试";
 return "上传失败（"+status+"），请检查登录、文件类型与配额后重试";
}
export function uploadFile(session:string,file:File,csrf:string,onProgress:(n:number)=>void):{promise:Promise<UploadedAttachment>;abort:()=>void}{
 const xhr=new XMLHttpRequest();
 const promise=new Promise<UploadedAttachment>((resolve,reject)=>{
  xhr.open("POST","/api/sessions/"+encodeURIComponent(session)+"/attachments/upload/"+encodeURIComponent(file.name));
  xhr.withCredentials=true;xhr.setRequestHeader("Content-Type",file.type||"application/octet-stream");xhr.setRequestHeader("X-Harness-CSRF",csrf);
  xhr.upload.onprogress=e=>{if(e.lengthComputable)onProgress(Math.round(e.loaded/e.total*100));};
  xhr.onerror=()=>reject(new Error("网络错误，点击重试"));xhr.onabort=()=>reject(new Error("上传已取消"));
  xhr.onload=()=>{if(xhr.status>=200&&xhr.status<300){try{resolve(JSON.parse(xhr.responseText));}catch{reject(new Error("上传响应无效"));}}else reject(new Error(uploadError(xhr.status,xhr.responseText)));};
  xhr.send(file);
 });return {promise,abort:()=>xhr.abort()};
}
