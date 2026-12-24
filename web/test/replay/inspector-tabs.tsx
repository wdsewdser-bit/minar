import { render } from "solid-js/web";
import { InspectorTabs } from "../../src/features/inspector/InspectorTabs.tsx";
import "../../src/styles/base.css";
import "../../src/styles/studio-v2.css";

/** Clicks both ends and the middle of every label the way a pointer would and reports the targets something else covers. */
Object.assign(window, {
  probeInspectorTabs: (width: number) => {
    const root = document.querySelector<HTMLElement>("#root")!;
    const picked: string[] = [];
    const dispose = render(
      () => (
        <aside class="wb-inspector docked" style={{ width: `${width}px` }}>
          <InspectorTabs
            active="agents"
            counts={{ diff: 1234, context: 0, jobs: 88, agents: 120, ledger: 77, auto: 12 }}
            onTab={(tab) => picked.push(tab)}
            onClose={() => picked.push("close")}
          />
        </aside>
      ),
      root,
    );
    try {
      const missed: string[] = [];
      const strip = root.querySelector<HTMLElement>(".insp-tabs")!;
      for (const target of root.querySelectorAll<HTMLElement>("[role=tab], .insp-close")) {
        const name = target.dataset.inspTab ?? "close";
        const box = (target.querySelector(".insp-tab-label") ?? target).getBoundingClientRect();
        for (const x of [box.left + 1, box.left + box.width / 2, box.right - 1]) {
          const hit = document.elementFromPoint(x, box.top + box.height / 2);
          if (!hit || !target.contains(hit)) {
            missed.push(name);
            break;
          }
          hit.dispatchEvent(new MouseEvent("click", { bubbles: true }));
        }
      }
      return { missed, picked: [...new Set(picked)], scrolls: strip.scrollWidth > strip.clientWidth };
    } finally {
      dispose();
    }
  },
});
