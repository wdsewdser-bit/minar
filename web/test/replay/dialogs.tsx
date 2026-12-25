import { createSignal, Show } from "solid-js";
import { render } from "solid-js/web";
import { Dialog } from "../../src/components/Dialog.tsx";
import { createLazyPage, LazyDialog } from "../../src/components/LazyPage.tsx";
import { Sheet } from "../../src/components/Sheet.tsx";
import "../../src/styles/index.css";

// A sheet over a page, and a dialog over the sheet.
const [sheet, setSheet] = createSignal(false);
const [dialog, setDialog] = createSignal(false);
const [busy, setBusy] = createSignal(false);

// A dialog whose code arrives when the test says so.
declare global {
  interface Window {
    download: { finish: () => void; fail: () => void };
  }
}
const [receipt, setReceipt] = createSignal(false);
const receiptPage = createLazyPage(
  () =>
    new Promise<{ Receipt: typeof Dialog }>((resolve, reject) => {
      window.download = { finish: () => resolve({ Receipt: Dialog }), fail: () => reject(new Error("offline")) };
    }),
);

render(
  () => (
    <>
      <button type="button" id="background" onClick={() => setSheet(true)}>
        List of sessions
      </button>
      <Show when={sheet()}>
        <Sheet title="Sessions" onClose={() => setSheet(false)}>
          <button type="button" id="logout" onClick={() => setDialog(true)}>
            Log out on this device
          </button>
        </Sheet>
      </Show>
      <Show when={dialog()}>
        <Dialog
          title="Log out"
          busy={busy()}
          onClose={() => setDialog(false)}
          footer={
            <button type="button" onClick={() => setDialog(false)}>
              Cancel
            </button>
          }
        >
          <button type="button" id="confirm" onClick={() => setBusy(true)}>
            Confirm
          </button>
        </Dialog>
      </Show>
      <button type="button" id="usage" onClick={() => setReceipt(true)}>
        Usage
      </button>
      <Show when={receipt()}>
        <LazyDialog name="Usage details" page={receiptPage} onClose={() => setReceipt(false)}>
          {({ Receipt }) => (
            <Receipt title="Usage details" onClose={() => setReceipt(false)}>
              <button type="button" id="copy">
                Copy
              </button>
            </Receipt>
          )}
        </LazyDialog>
      </Show>
    </>
  ),
  document.getElementById("root")!,
);
