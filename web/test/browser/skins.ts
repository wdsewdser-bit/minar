import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import test from "node:test";
import { inApp, inBrowser, SCENARIO_MS, until } from "../helpers/browser.ts";

const output = process.env.MINAR_SKIN_SCREENSHOTS;
async function capture(name: string, png: Buffer) {
  if (!output) return;
  await mkdir(output, { recursive: true });
  await writeFile(join(output, name + ".png"), png);
}

for (const [skin, label] of [
  ["claude", "Claude style"],
  ["chatgpt", "ChatGPT style"],
] as const) {
  test(`${skin} skin retains stock model customization and account rotation`, { timeout: SCENARIO_MS }, async (t) => {
    await inBrowser(t, "test/replay/settings-page.tsx", async (evaluate, _keyboard, tab) => {
      await tab.resize(1366, 880);
      const seen = (expression: string) => until(() => evaluate(expression), expression);
      const button = (text: string, within = "document") =>
        `[...${within}.querySelectorAll('button')].find(b => b.textContent.trim() === ${JSON.stringify(text)})`;
      const labelled = (label: string) =>
        `document.querySelector('[aria-label="${label}"],[aria-label^="${label}: "]')`;
      const click = async (expression: string) => {
        await seen(expression);
        await evaluate(expression + ".click()");
      };
      const section = (id: string) => click(`document.querySelector('.nav-item[data-section=${id}]')`);
      const fill = async (label: string, value: string) => {
        await seen(labelled(label));
        await evaluate(
          `((field) => { field.value = ${JSON.stringify(value)}; field.dispatchEvent(new Event("input", {bubbles: true})); })(${labelled(label)})`,
        );
      };
      const save = () => click(button("Save", "document.querySelector('.savebar')"));
      await section("appearance");
      assert.equal(await evaluate("document.documentElement.dataset.skin"), "classic");
      await click(button(label));
      assert.equal(await evaluate("document.documentElement.dataset.skin"), skin);
      assert.equal(await evaluate("localStorage.getItem('minar.skin')"), null);
      await click(button("Discard"));
      await seen("document.documentElement.dataset.skin === 'classic'");
      await click(button(label));
      await click("document.querySelector('input[name=settings-accent][value=palette]')");
      await save();
      await seen("!probe.dirty");
      assert.equal(await evaluate("localStorage.getItem('minar.skin')"), skin);
      // Tab.reload intentionally clears all site storage; exercise an ordinary page reload
      // on this same tab instead, so the persisted preference can be verified.
      await evaluate("window.moduleDone = false; setTimeout(() => location.reload(), 10); true");
      await until(
        () => evaluate(`window.moduleDone && document.documentElement.dataset.skin === '${skin}'`).catch(() => false),
        "skin restored after reload",
      );
      assert.equal(await evaluate("localStorage.getItem('minar.skin')"), skin);
      assert.equal(await evaluate("localStorage.getItem('minar.accent')"), "palette");
      await section("tiers");
      await click(labelled("Manage available models"));
      await seen("document.querySelector('.pool-panel')");
      await capture(`${skin}-stock-model-pool`, await tab.screenshot());
      await click(labelled("Switch on mock-model"));
      await fill("mock-model Context limit", "32k");
      await evaluate(`${labelled("mock-model Context limit")}.dispatchEvent(new FocusEvent("blur"))`);
      await click(labelled("Manage available models"));
      await section("providers");
      for (const card of ["ChatGPT subscription login", "AGY account pool"])
        await click(`document.querySelector('[aria-label="${card}"] input[type=checkbox]')`);
      await capture(`${skin}-stock-account-pools`, await tab.screenshot());
      await save();
      await seen("!probe.dirty");
      assert.deepEqual(await evaluate("probe.modelWrites"), [
        ["mock", "mock-model", false],
        ["mock", "mock-model", 32000],
      ]);
      assert.deepEqual(await evaluate("probe.rotationWrites"), [
        { method: "chatgpt.set_auto_rotate", enabled: false },
        { method: "agy.set_auto_rotate", enabled: false },
      ]);
      await click(button("Edit"));
      await fill("Model ID", "fixture-custom-model");
      await click(button("Add", "document.querySelector('.custom-models')"));
      await fill("Extra request parameters for all models", '{"temperature":0.4}');
      await evaluate("document.querySelector('.custom-models').scrollIntoView({block: 'center'}); true");
      await capture(`${skin}-stock-custom-provider`, await tab.screenshot());
      await click(button("Save and check"));
      await seen("probe.providerWrites.length");
      const payload = await evaluate("probe.providerWrites[0]");
      assert.deepEqual(payload.custom_models, ["fixture-custom-model"]);
      assert.deepEqual(payload.extra_body, { temperature: 0.4 });
    });
  });
}

test("stock skin keeps the grouped ledger and chat controls in all palettes", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, tab, seen, start }) => {
    await tab.resize(1366, 880);
    for (const [skin, theme] of [
      ["classic", "dark"],
      ["claude", "light"],
      ["claude", "dark"],
      ["chatgpt", "light"],
      ["chatgpt", "dark"],
    ] as const) {
      await start(`
        localStorage.setItem("minar.skin", "${skin}");
        localStorage.setItem("minar.theme", "${theme}");
        localStorage.setItem("minar.accent", "palette");
        localStorage.setItem("minar.inspectorOpen", "true");
        localStorage.setItem("minar.inspectorTab", "ledger");
        backend.addSession("skin-demo", "Refine context handling");
        backend.emit("skin-demo", "note.recorded", {note_id:"active", task_key:"active", status:"in_progress", content:JSON.stringify({task_id:"active", title:"Current task", text:"Review rendered context.", status:"in_progress"})});
        backend.emit("skin-demo", "note.recorded", {note_id:"closed", task_key:"closed", status:"done", content:JSON.stringify({task_id:"closed", title:"Archived research", text:"Completed report.", status:"done"})});
        backend.emit("skin-demo", "input.enqueued", {input_id:"i1", message_id:"u1", role:"user", text:"Compare the new interface and keep every feature."});
        backend.emit("skin-demo","run.started",{input_ids:["i1"]},"r1");
        backend.emit("skin-demo","message.part",{message_id:"a1",kind:"text",text:${JSON.stringify("## Checked the interface\n\nThe original model controls, account pool, context settings and archived ledger still work.\n\n- Preserve every existing interaction.\n- Change only the visual skin.\n\nUse `cargo test` for a deterministic check.")}},"r1");
        backend.emit("skin-demo","run.finished",{reason:"completed"},"r1");`);
      await seen("document.querySelector('.lg-closed')", "closed task group");
      assert.equal(await evaluate("document.querySelector('.lg-closed').open"), false);
      assert.equal(await evaluate("document.body.innerText.includes('Archived research')"), false);
      await seen("document.querySelector('.composer textarea')", "composer");
      await capture(`${skin}-${theme}-stock-chat`, await tab.screenshot());
      await evaluate("document.querySelector('.lg-closed > summary').click()");
      await seen("document.body.innerText.includes('Archived research')", "closed task reachable");
    }
  });
});
