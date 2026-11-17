const normalizeLines=(text:string)=>text.replace(/\r\n/g,"\n");

function unescapeExcerpt(text:string):string{
  // Decode a single JSON escaping layer; a literal backslash before “n” stays literal.
  return normalizeLines(text.replace(/\\(?:u([0-9a-fA-F]{4})|(["\\/bfnrt]))/g,(_,hex,escape)=>
    hex?String.fromCharCode(parseInt(hex,16)):JSON.parse('"\\'+escape+'"'),
  ));
}

function recoverToolExcerpt(json:string):string{
  let content:string|undefined;
  // Scan JSON string tokens so an escaped field name inside another value is not a key.
  for(const token of json.matchAll(/"(?:[^"\\]|\\[\s\S])*"?/g)){
    if(token[0]!=='"numbered_content"'&&token[0]!=='"content"')continue;
    const next=json.slice(token.index+token[0].length);
    const value=next.match(/^\s*:\s*"((?:[^"\\]|\\[\s\S])*)/);
    if(!value)continue;
    const body=unescapeExcerpt(value[1]);
    if(token[0]==='"numbered_content"')return body;
    content??=body;
  }
  return content??unescapeExcerpt(json);
}

/** 工具输出转成可读文本：读文件类只显示带行号的正文，其余 JSON 缩进展示 / Human-readable tool output. */
export function formatToolOutput(raw:unknown):string{
  let v:unknown=raw;
  if(typeof raw==="string"){const s=raw.trim();if(!(s.startsWith("{")||s.startsWith("[")))return normalizeLines(raw);try{v=JSON.parse(s);}catch{return recoverToolExcerpt(raw);}}
  if(v&&typeof v==="object"&&!Array.isArray(v)){
    const o=v as Record<string, unknown>;
    const body=typeof o.numbered_content==="string"?o.numbered_content:typeof o.content==="string"?o.content:null;
    if(body!==null){
      const path=o.path??o.file;const a=o.start_line,b=o.end_line;
      const head=[path?String(path):"",typeof a==="number"||typeof b==="number"?`第 ${a??1}–${b??"?"} 行`:""].filter(Boolean).join(" · ");
      const text=normalizeLines(body);
      return head?`${head}\n\n${text}`:text;
    }
  }
  if(typeof v==="string")return v;
  try{return JSON.stringify(v,null,2);}catch{return String(v);}
}
