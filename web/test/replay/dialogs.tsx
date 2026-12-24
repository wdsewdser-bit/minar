import { createSignal, Show } from "solid-js";
import { render } from "solid-js/web";
import { Dialog, Sheet } from "../../src/ui.tsx";
import "../../src/styles.css";

// A sheet over a page, and a dialog over the sheet.
const [sheet, setSheet] = createSignal(false);
const [dialog, setDialog] = createSignal(false);

render(
  () => (
    <>
      <button type="button" id="background" onClick={() => setSheet(true)}>
        会话列表
      </button>
      <Show when={sheet()}>
        <Sheet title="会话" onClose={() => setSheet(false)}>
          <button type="button" id="logout" onClick={() => setDialog(true)}>
            注销
          </button>
        </Sheet>
      </Show>
      <Show when={dialog()}>
        <Dialog
          title="确认注销"
          onClose={() => setDialog(false)}
          footer={
            <button type="button" onClick={() => setDialog(false)}>
              取消
            </button>
          }
        >
          <button type="button" id="confirm">
            确认
          </button>
        </Dialog>
      </Show>
    </>
  ),
  document.getElementById("root")!,
);
