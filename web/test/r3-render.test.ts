import test,{after} from "node:test";import assert from "node:assert/strict";import {createServer} from "vite";import solid from "vite-plugin-solid";import {renderToString} from "solid-js/web";import {modelChoices} from "../src/providerCore.ts";import {TimelineFollow} from "../src/followScroll.ts";
const vite=await createServer({configFile:false,plugins:[solid({ssr:true})],server:{middlewareMode:true},appType:"custom"});after(()=>vite.close());const {ModelChoice}=await vite.ssrLoadModule("/src/ModelChoice.tsx");
const p={provider_id:"claude-bridge",kind:"claude-bridge",base_url:"cli://claude",api_key_env:"",available:true,reason:"ready",checked_at_ms:1,key_set:true,models_source:"sdk",models:["claude-fable-5-1","claude-fable-5-2","claude-opus-4-6","claude-opus-5-5","custom-version"],models_supplemental:["claude-fable-5-2"]};
test("real dropdown option keeps the supplemental badge and saved old models remain selectable",()=>{const html=renderToString(()=>ModelChoice({target:{provider_id:p.provider_id,model_id:"claude-opus-4-6",default_thinking:"high"},providers:[p],onChange:()=>{},onConfigure:()=>{},onRecheck:async()=>{}})).replace(/<!--.*?-->/g,"");assert.match(html,/Fable 5.2[^<]*列表未收录，按已知可用加入/);assert.match(html,/Opus 4.6[^<]*当前保存值/);assert(!html.includes("Fable 5.1"));assert.deepEqual(modelChoices(p),["claude-fable-5-2","claude-opus-5-5","custom-version"]);});
test("timeline follows only while the user was already at bottom",()=>{const follow=new TimelineFollow();const view={scrollTop:900,scrollHeight:1000,clientHeight:100};follow.onScroll(view);view.scrollHeight=1200;follow.onGrowth(view);assert.equal(view.scrollTop,1200);view.scrollTop=300;follow.onScroll(view);view.scrollHeight=1600;follow.onGrowth(view);assert.equal(view.scrollTop,300);view.scrollTop=1500;follow.onScroll(view);view.scrollHeight=1800;follow.onGrowth(view);assert.equal(view.scrollTop,1800);});
test("a queued bottom scroll event cannot detach on the next streamed part",()=>{
 const follow=new TimelineFollow();const view={scrollTop:900,scrollHeight:1000,clientHeight:100};
 follow.onScroll(view);follow.onGrowth(view);view.scrollHeight=1300;
 follow.onScroll(view);assert.equal(follow.following,true);
 view.scrollTop=250;follow.onScroll(view);follow.onGrowth(view);assert.equal(view.scrollTop,250);
 // The user returns to the old bottom while a new chunk grows the layout.
 view.scrollTop=1200;view.scrollHeight=1550;follow.onGrowth(view);
 assert.equal(follow.following,true);assert.equal(view.scrollTop,1550);
});
test("a programmatic jump releases bottom-follow even when it moves down toward a stale bottom",()=>{const follow=new TimelineFollow();const view={scrollTop:0,scrollHeight:1000,clientHeight:100};follow.onGrowth(view);view.scrollTop=1000;view.scrollHeight=3000;follow.release();view.scrollTop=880;follow.onGrowth(view);assert.equal(view.scrollTop,880);view.scrollTop=2900;follow.onScroll(view);view.scrollHeight=3200;follow.onGrowth(view);assert.equal(view.scrollTop,3200);});
