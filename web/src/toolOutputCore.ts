/** 工具输出转成可读文本：读文件类只显示带行号的正文，其余 JSON 缩进展示 / Human-readable tool output. */
export function formatToolOutput(raw:unknown):string{
  let v:unknown=raw;
  if(typeof raw==="string"){const s=raw.trim();if(!(s.startsWith("{")||s.startsWith("[")))return raw.replace(/\r\n/g,"\n");try{v=JSON.parse(s);}catch{return raw.replace(/\r\n/g,"\n");}}
  if(v&&typeof v==="object"&&!Array.isArray(v)){
    const o=v as Record<string, unknown>;
    const body=typeof o.numbered_content==="string"?o.numbered_content:typeof o.content==="string"?o.content:null;
    if(body!==null){
      const path=o.path??o.file;const a=o.start_line,b=o.end_line;
      const head=[path?String(path):"",typeof a==="number"||typeof b==="number"?`第 ${a??1}–${b??"?"} 行`:""].filter(Boolean).join(" · ");
      const text=body.replace(/\r\n/g,"\n");
      return head?`${head}\n\n${text}`:text;
    }
  }
  if(typeof v==="string")return v;
  try{return JSON.stringify(v,null,2);}catch{return String(v);}
}
