export interface ScrollView {scrollTop:number;scrollHeight:number;clientHeight:number;}
/** Keep the pre-growth follow intent, never infer it from the new height. */
export class TimelineFollow {
 following=true;
 onScroll(view:ScrollView){this.following=view.scrollHeight-view.clientHeight-view.scrollTop<=48;}
 onGrowth(view:ScrollView){if(this.following)view.scrollTop=view.scrollHeight;}
}
export function followTimeline(container:HTMLElement,content:HTMLElement):()=>void {
 const follow=new TimelineFollow();let frame=0;
 const onScroll=()=>follow.onScroll(container);container.addEventListener("scroll",onScroll,{passive:true});
 const observer=new ResizeObserver(()=>{cancelAnimationFrame(frame);frame=requestAnimationFrame(()=>follow.onGrowth(container));});observer.observe(content);
 return ()=>{observer.disconnect();container.removeEventListener("scroll",onScroll);cancelAnimationFrame(frame);};
}
