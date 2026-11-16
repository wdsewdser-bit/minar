import {For} from "solid-js";
import type {JSX} from "solid-js";
function safeLink(href:string):string|undefined {
 if(/[\u0000-\u0020\u007f]/.test(href))return;
 return /^(https?:|mailto:)/i.test(href)||/^(#|\/|\.\.?\/)/.test(href)?href:undefined;
}
function inline(text:string,depth=0):JSX.Element {
 if(depth>8)return text;
 const pieces:JSX.Element[]=[];const pattern=/(\x60[^\x60\n]+\x60|\*\*[^*\n]+\*\*|\[[^\]\n]+\]\([^\s)]+\))/g;let at=0;
 for(const match of text.matchAll(pattern)){
  const n=match.index??0;pieces.push(text.slice(at,n));const token=match[0];
  if(token.startsWith("\x60"))pieces.push(<code>{token.slice(1,-1)}</code>);
  else if(token.startsWith("**"))pieces.push(<strong>{inline(token.slice(2,-2),depth+1)}</strong>);
  else {const split=token.indexOf("](");const label=token.slice(1,split),url=safeLink(token.slice(split+2,-1));pieces.push(url?<a href={url} target="_blank" rel="noopener noreferrer">{inline(label,depth+1)}</a>:token);}
  at=n+token.length;
 }pieces.push(text.slice(at));return pieces;
}
type Block={kind:"code"|"paragraph"|"ul"|"ol";text?:string;items?:string[]};
function blocks(source:string):Block[]{
 const lines=source.replace(/\r\n?/g,"\n").split("\n"),out:Block[]=[];let n=0;
 while(n<lines.length){
  if(!lines[n].trim()){n++;continue;}
  if(/^\s*\x60{3}/.test(lines[n])){n++;const code:string[]=[];while(n<lines.length&&!/^\s*\x60{3}/.test(lines[n]))code.push(lines[n++]);if(n<lines.length)n++;out.push({kind:"code",text:code.join("\n")});continue;}
  const list=lines[n].match(/^\s*(?:([-+*])|([0-9]+)[.)])\s+(.+)$/);
  if(list){const ordered=!!list[2],items:string[]=[];while(n<lines.length){const m=lines[n].match(/^\s*(?:([-+*])|([0-9]+)[.)])\s+(.+)$/);if(!m||!!m[2]!==ordered)break;items.push(m[3]);n++;}out.push({kind:ordered?"ol":"ul",items});continue;}
  const paragraph:string[]=[lines[n++]];while(n<lines.length&&lines[n].trim()&&!/^\s*(\x60{3}|[-+*]\s|[0-9]+[.)]\s)/.test(lines[n]))paragraph.push(lines[n++]);out.push({kind:"paragraph",text:paragraph.join("\n")});
 }return out;
}
/** Raw HTML is always a text node; never use innerHTML for model/user output. */
export function Markdown(props:{text:string}){
 return <div class="markdown-body"><For each={blocks(props.text)}>{block=>
  block.kind==="code"?<pre><code>{block.text}</code></pre>:block.kind==="ul"?<ul><For each={block.items}>{item=><li>{inline(item)}</li>}</For></ul>:block.kind==="ol"?<ol><For each={block.items}>{item=><li>{inline(item)}</li>}</For></ol>:<p>{inline(block.text??"")}</p>
 }</For></div>;
}
