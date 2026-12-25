import { createSignal, Show } from "solid-js";
import { render } from "solid-js/web";
import { InspectorShell } from "../../src/features/inspector/InspectorShell.tsx";
import "../../src/styles/index.css";

const [open, setOpen] = createSignal(false);
const [docked, setDocked] = createSignal(false);
const [detail, setDetail] = createSignal(false);

render(
  () => (
    <>
      <button type="button" id="opener" onClick={() => setOpen(true)}>
        open
      </button>
      <button type="button" id="behind">
        behind
      </button>
      <Show when={open()}>
        <InspectorShell
          docked={docked()}
          active="agents"
          counts={{}}
          onTab={() => {}}
          approvals={0}
          onApprovals={() => {}}
          onClose={() => setOpen(false)}
          onBack={() => detail() && !setDetail(false)}
        >
          <button type="button" id="inside">
            {detail() ? "detail" : "list"}
          </button>
        </InspectorShell>
      </Show>
    </>
  ),
  document.querySelector("#root")!,
);

Object.assign(window, { drawer: { open, setOpen, setDocked, detail, setDetail } });
