import {For,Show,createSignal} from "solid-js";
import "./tool-images.css";
export interface ToolPreview {url:string;width:number;height:number}
export function toolPreviews(value:unknown):ToolPreview[]{
 if(!Array.isArray(value))return [];
 return value.filter((v):v is ToolPreview=>!!v&&typeof v==="object"&&typeof v.url==="string"&&/^\/api\/sessions\/[^/]+\/attachments\/att_tool_[a-f0-9]{64}$/.test(v.url)&&typeof v.width==="number"&&typeof v.height==="number");
}
export function ToolImages(props:{images:unknown}){
 const [selected,setSelected]=createSignal<ToolPreview|null>(null);
 return <><div class="tool-image-thumbs"><For each={toolPreviews(props.images)}>{image=><button type="button" class="tool-image-thumb" aria-label={"放大截图 "+image.width+"×"+image.height} onClick={()=>setSelected(image)}><img src={image.url} alt="工具截图" loading="lazy"/><span>{image.width}×{image.height}</span></button>}</For></div>
 <Show when={selected()}>{image=><div class="tool-image-backdrop" role="dialog" aria-modal="true" aria-label="截图预览" onClick={()=>setSelected(null)} onKeyDown={e=>{if(e.key==="Escape")setSelected(null);}} tabindex="-1"><div class="tool-image-view" onClick={e=>e.stopPropagation()}><button type="button" autofocus aria-label="关闭截图预览" onClick={()=>setSelected(null)}>关闭</button><a href={image().url} target="_blank" rel="noopener noreferrer">原图</a><img src={image().url} alt={"截图 "+image().width+"×"+image().height}/></div></div>}</Show></>;
}
