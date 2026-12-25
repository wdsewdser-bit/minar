import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, SCENARIO_MS, until } from "../helpers/browser.ts";

test("the settings page", { timeout: SCENARIO_MS }, async (t) => {
  await inBrowser(t, "test/replay/settings-page.tsx", async (evaluate, keyboard, tab) => {
    const seen = (expression: string, label: string) => until(() => evaluate(expression), label);
    const button = (text: string, within = "document") =>
      `[...${within}.querySelectorAll('button')].find((b) => b.textContent.trim() === '${text}')`;
    /** A button that opens a list adds what it shows to its label: "label: value". */
    const labelled = (label: string) => `document.querySelector('[aria-label="${label}"], [aria-label^="${label}: "]')`;
    const click = async (element: string) => {
      await seen(element, element);
      await evaluate(`${element}.click()`);
    };
    const section = (id: string) => click(`document.querySelector('.nav-item[data-section=${id}]')`);
    const fill = async (label: string, value: string) => {
      await seen(labelled(label), label);
      await evaluate(`((field) => {
        field.value = "${value}";
        field.dispatchEvent(new Event("input", { bubbles: true }));
      })(${labelled(label)})`);
    };
    const fieldValue = (label: string) => evaluate(`${labelled(label)}.value`);
    const save = () => click(button("Save", "document.querySelector('.savebar')"));
    const saved = () => seen("!probe.dirty", "everything is saved");
    const restart = async () => {
      await tab.reload();
      await seen(labelled("Limit for the main session"), "the settings");
    };
    const contextLimit = "Global default of the context limit";

    for (const [width, height] of [
      [1366, 880],
      [390, 844],
    ]) {
      await t.test(`Save is in reach at the end of a long page and keeps later edits, at ${width} px`, async () => {
        await tab.resize(width, height);
        await restart();
        await fill(contextLimit, "128k");
        const scroller = "document.querySelector('.settings-scroll')";
        assert.ok(await evaluate(`${scroller}.scrollHeight > ${scroller}.clientHeight + 100`), "a long page");
        await evaluate(`${scroller}.scrollTop = ${scroller}.scrollHeight`);
        const reach = `((b, { left, right, top, bottom } = b.getBoundingClientRect()) =>
          bottom <= innerHeight && b.contains(document.elementFromPoint((left + right) / 2, (top + bottom) / 2))
        )(${button("Save", "document.querySelector('.savebar')")})`;
        assert.equal(await evaluate(reach), true, "nothing covers the button");
        await save();
        await seen("probe.release", "the request");
        await fill(contextLimit, "64k");
        await evaluate("probe.release()");
        await seen("document.querySelector('.savebar').textContent.includes('1 setting saved')", "the result");
        assert.equal(await fieldValue(contextLimit), "64k");
        assert.deepEqual(await evaluate("[probe.dirty, probe.saves]"), [true, [128_000]]);
      });
    }

    await t.test("a value that cannot be read is reported and not sent", async () => {
      await tab.resize(1366, 880);
      await restart();
      await fill(contextLimit, "invalid");
      await save();
      await seen("document.querySelector('.settings-window [role=alert]')?.textContent", "the alert");
      assert.equal(await evaluate(`document.querySelector('.savebar').textContent.includes('${contextLimit}')`), true);
      assert.deepEqual(await evaluate("probe.saves"), []);
      await click(button("Discard"));
      await saved();
    });

    await t.test("drafts of all sections survive a change of the section and are saved together", async () => {
      await restart();
      await fill("Limit for the main session", "8");
      await section("decision");
      await fill("Limit for the used quota (%)", "55");
      await section("advanced");
      assert.equal(await fieldValue("Limit for the main session"), "8");
      await section("decision");
      assert.equal(await fieldValue("Limit for the used quota (%)"), "55");
      await section("tiers");
      await click(labelled("Manage available models"));
      await click(labelled("Switch on mock-model"));
      await fill("mock-model Context limit", "32k");
      await evaluate(`${labelled("mock-model Context limit")}.dispatchEvent(new FocusEvent("blur"))`);
      await click(labelled("Manage available models"));
      await section("providers");
      for (const card of ["ChatGPT subscription login", "AGY account pool"])
        await click(`document.querySelector('[aria-label="${card}"] input[type=checkbox]')`);
      assert.deepEqual(
        await evaluate("[probe.dirty, probe.keep, probe.quota, probe.modelWrites, probe.rotationWrites]"),
        [true, [], [], [], []],
      );
      await section("appearance");
      await save();
      await saved();
      assert.deepEqual(await evaluate("[probe.keep, probe.quota, probe.modelWrites, probe.rotationWrites]"), [
        [8],
        [55],
        [
          ["mock", "mock-model", false],
          ["mock", "mock-model", 32_000],
        ],
        [
          { method: "chatgpt.set_auto_rotate", enabled: false },
          { method: "agy.set_auto_rotate", enabled: false },
        ],
      ]);
    });

    await t.test(
      "a field of the model pool is read on Enter, and a text that is no value can be corrected",
      async () => {
        await restart();
        await section("tiers");
        await click(labelled("Manage available models"));
        const lifetime = "mock-model Cache lifetime";
        const enter = async (text: string) => {
          await seen(labelled(lifetime), lifetime);
          await evaluate(`${labelled(lifetime)}.select()`);
          await keyboard.type(text);
          await keyboard.press("Enter");
        };
        const alert = "document.querySelector('.pool-panel [role=alert]')";
        await enter("soon");
        await seen(`${alert}?.textContent.includes("mock-model")`, "the reason");
        assert.deepEqual([await fieldValue(lifetime), await evaluate("probe.dirty")], ["soon", false]);
        await enter("600");
        await seen(`probe.dirty && !${alert}`, "the value");
        assert.equal(await fieldValue(lifetime), "10m");
        await save();
        await saved();
        assert.deepEqual(await evaluate("probe.lifetimes"), [{ mock: { "mock-model": 600 } }]);
      },
    );

    await t.test("the list of usable models stays open while a phone shows its keyboard", async () => {
      await tab.resize(390, 844);
      await restart();
      await section("tiers");
      await click(labelled("Manage available models"));
      const search = `document.querySelector('.pool-panel [type=search]')`;
      await seen(search, "the list");
      await tab.resize(390, 420);
      await evaluate("new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))");
      const box = await evaluate(`(({ top, bottom }) => ({ top, bottom }))(${search}.getBoundingClientRect())`);
      assert.ok(box.top >= 0 && box.bottom <= 420, JSON.stringify(box));
      await tab.resize(1366, 880);
    });

    await t.test("a tier can be set for a project only while one is open", async () => {
      await restart();
      await section("tiers");
      const project =
        "[...document.querySelectorAll('[role=option]')].find((o) => o.textContent.includes('The current project'))";
      await click(labelled("Where it counts"));
      await seen(project, "the choices");
      assert.equal(await evaluate(`${project}.disabled`), true);
      await click(labelled("Where it counts"));
      await evaluate("setWorkspaceId('workspace-1')");
      await click(labelled("Where it counts"));
      await seen(`${project} && !${project}.disabled`, "the project can be chosen");
      await click(project);
      await click(button("Add a second model", "document.querySelector('[data-tier=low]')"));
      await click(labelled("Where it counts"));
      await click(
        "[...document.querySelectorAll('[role=option]')].find((o) => o.textContent.includes('This computer'))",
      );
      await save();
      await saved();
      assert.deepEqual(await evaluate("probe.tierWrites.map(({ scope, id, tier }) => [scope, id, tier])"), [
        ["project", "workspace-1", "low"],
      ]);
    });

    await t.test("the model of a tier has room for its name at every width", async () => {
      await restart();
      await section("tiers");
      const fields = "[...document.querySelectorAll('.tier-v .mc-model')]";
      await seen(`${fields}.length === 4`, "the tiers");
      for (const width of [390, 1024, 1440]) {
        await tab.resize(width, 900);
        const narrowest = await evaluate(`Math.min(...${fields}.map((field) => field.offsetWidth))`);
        assert.ok(narrowest >= 190, `${narrowest} px at ${width} px`);
      }
    });

    await t.test("a key that could not be saved stays in its field", async () => {
      await restart();
      await section("decision");
      await fill("New keys for the decision API", "mock-key");
      await save();
      await seen(
        "probe.keyAttempts === 1 && document.querySelector('.savebar').textContent.includes('Not saved')",
        "the failure",
      );
      assert.equal(await fieldValue("New keys for the decision API"), "mock-key");
      await save();
      await seen("probe.keyAttempts === 2 && !probe.dirty", "the second try");
      assert.equal(await fieldValue("New keys for the decision API"), "", "a saved key is not shown");
    });

    await t.test("a pairing code is made only on request", async () => {
      await restart();
      await section("devices");
      await seen(button("Create a pairing code"), "the devices");
      assert.deepEqual(await evaluate("[probe.deviceReads, probe.pairRequests]"), [1, 0]);
      await click(button("Create a pairing code"));
      await seen("probe.pairRequests === 1", "the request");
      await seen("document.querySelector('.pair-code')", "the code");
      assert.equal(
        await evaluate(
          "document.querySelector('.device-panel').innerText.split('Phones cannot connect yet').length - 1",
        ),
        1,
      );
      assert.equal(
        await evaluate("!document.querySelector('.device-panel .qr-box svg')"),
        true,
        "no picture to scan before the phone can reach this page",
      );
      assert.ok(await evaluate("parseFloat(getComputedStyle(document.querySelector('.pair-code')).fontSize) >= 32"));
      await tab.resize(390, 844);
      const lines = `((text) => {
        text.selectNodeContents(${button("New code")});
        return new Set([...text.getClientRects()].map((box) => box.top)).size;
      })(document.createRange())`;
      assert.equal(await evaluate(lines), 1, "the button keeps its text in one line");
      await tab.resize(1440, 900);
      await section("advanced");
      await section("devices");
      await seen(button("Create a pairing code"), "the devices again");
      assert.equal(await evaluate("probe.pairRequests"), 1);
    });

    await t.test("the bar names an unsaved provider form, does not save it, and can close it", async () => {
      await restart();
      await section("providers");
      await click(button("Edit"));
      await fill("Address of the provider", "http://localhost:9");
      const bar = (text: string) => `document.querySelector('.savebar').textContent.includes('${text}')`;
      await seen(bar("Form of the provider"), "the form in the bar");
      await save();
      await seen(bar("This form is saved on its own: use “Save and check” in the form"), "where to save it");
      assert.equal(await fieldValue("Address of the provider"), "http://localhost:9", "the form stays open");
      await click(button("Discard"));
      await saved();
      assert.equal(await evaluate(`!${labelled("Address of the provider")}`), true, "the form is closed");
    });

    await t.test("the appearance is a preview until it is saved", async () => {
      await restart();
      const appearance = () =>
        evaluate(`[
          document.documentElement.dataset.theme, document.documentElement.dataset.accent,
          localStorage.getItem("minar.theme"), localStorage.getItem("minar.accent"),
        ]`);
      const choose = async () => {
        await click("document.querySelector('[aria-label=Theme] button:nth-child(2)')");
        await click("document.querySelector('input[name=settings-accent][value=indigo]')");
      };
      await section("appearance");
      const before = await appearance();
      await choose();
      assert.deepEqual(await appearance(), ["light", "indigo", null, null]);
      await click(button("Discard"));
      assert.deepEqual(await appearance(), before);
      await choose();
      await save();
      assert.deepEqual(await appearance(), ["light", "indigo", "light", "indigo"]);
    });
  });
});
