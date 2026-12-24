// Run from web/: node test/review-browser.mjs [path-to-Chrome-or-Edge] [--home-send-only]
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { createServer } from "vite";
import { verifyHomeSend } from "./home-send-browser.mjs";

const homeSendOnly = process.argv.includes("--home-send-only");
// 可选：--shots=<目录> 把关键界面截图存下来自查 / Optional --shots=<dir> saves screenshots of key views.
const shotsDir = process.argv.find((arg) => arg.startsWith("--shots="))?.slice("--shots=".length);
const executable =
  process.argv.slice(2).find((arg) => arg !== "--home-send-only" && !arg.startsWith("--shots=")) ??
  process.env.CHROME_PATH ??
  (process.platform === "win32" ? "C:/Program Files/Google/Chrome/Application/chrome.exe" : "chromium");
const profile = await mkdtemp(join(tmpdir(), "minar-web-test-"));
const vite = await createServer({ logLevel: "silent", server: { host: "127.0.0.1", port: 0, hmr: false } });
let chrome, exited, socket;
async function until(fn) {
  for (let i = 0; i < 100; i++) {
    const result = await fn();
    if (result) return result;
    await delay(50);
  }
  throw new Error("Condition timed out: " + fn);
}
// biome-ignore lint/suspicious/noConfusingLabels: leaves the checks early while finally still cleans up
browserChecks: try {
  await vite.listen();
  chrome = spawn(
    executable,
    [
      "--headless=new",
      "--disable-gpu",
      "--no-first-run",
      "--no-default-browser-check",
      "--remote-debugging-port=0",
      "--user-data-dir=" + profile,
      "about:blank",
    ],
    { stdio: "ignore" },
  );
  let launchError;
  exited = new Promise((resolve) => {
    chrome.once("exit", resolve);
    chrome.once("error", (error) => {
      launchError = error;
      resolve();
    });
  });
  const port = await until(async () => {
    if (launchError) throw launchError;
    return (await readFile(join(profile, "DevToolsActivePort"), "utf8").catch(() => "")).split("\n")[0];
  });
  const pages = await (await fetch("http://127.0.0.1:" + port + "/json/list")).json();
  socket = new WebSocket(pages.find((page) => page.type === "page").webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", reject, { once: true });
  });
  const pending = new Map();
  let seq = 0;
  socket.addEventListener("message", (event) => {
    const message = JSON.parse(event.data);
    const task = pending.get(message.id);
    if (!task) return;
    pending.delete(message.id);
    if (message.error) task.reject(new Error(JSON.stringify(message.error)));
    else task.resolve(message.result);
  });
  const cdp = (method, params = {}) =>
    new Promise((resolve, reject) => {
      pending.set(++seq, { resolve, reject });
      socket.send(JSON.stringify({ id: seq, method, params }));
    });
  const js = async (expression) => {
    const result = await cdp("Runtime.evaluate", { expression, returnByValue: true });
    if (result.exceptionDetails)
      throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    return result.result.value;
  };
  const text = (text) => JSON.stringify(text);
  const button = (name, container = "document") =>
    "[..." + container + '.querySelectorAll("button")].find(b=>b.textContent.trim()===' + text(name) + ")";
  const select = (selector) => "document.querySelector(" + text(selector) + ")";
  const field = (label) => select('[aria-label="' + label + '"]');
  const fill = (label, value) =>
    js(
      "{const field=" +
        field(label) +
        ";field.value=" +
        text(value) +
        ';field.dispatchEvent(new Event("input",{bubbles:true}));}',
    );
  const value = (label) => js(field(label) + "?.value");
  const appShot = async (name) => {
    if (!shotsDir) return;
    await mkdir(shotsDir, { recursive: true });
    await delay(400);
    const { data } = await cdp("Page.captureScreenshot", { format: "png" });
    await writeFile(join(shotsDir, name + ".png"), Buffer.from(data, "base64"));
  };
  await verifyHomeSend({ cdp, js, until, fill, value, url: vite.resolvedUrls.local[0], shot: appShot });
  if (homeSendOnly) break browserChecks;
  const key = async (key, modifiers = 0, autoRepeat = false) => {
    const windowsVirtualKeyCode = key === "Tab" ? 9 : 27;
    await cdp("Input.dispatchKeyEvent", {
      type: "rawKeyDown",
      key,
      code: key,
      windowsVirtualKeyCode,
      modifiers,
      autoRepeat,
    });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key, code: key, windowsVirtualKeyCode, modifiers });
  };
  const setMode = (mode) => js("probe.setMode(" + text(mode) + ")");
  const shot = async (name) => {
    if (!shotsDir) return;
    await mkdir(shotsDir, { recursive: true });
    const { data } = await cdp("Page.captureScreenshot", { format: "png" });
    await writeFile(join(shotsDir, name + ".png"), Buffer.from(data, "base64"));
  };
  // 换主题后等过渡结束再截图 / Let color transitions settle before a screenshot.
  const theme = async (t) => {
    await js("document.documentElement.dataset.theme=" + text(t));
    if (shotsDir) await delay(400);
  };
  const context = "全局默认上下文上限";
  for (const [width, height] of [
    [1366, 880],
    [390, 844],
  ]) {
    await cdp("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: width < 500 });
    await cdp("Page.navigate", { url: vite.resolvedUrls.local[0] + "test/review-browser.html" });
    await until(() => js("!!" + field("主会话次数上限")));
    await fill(context, "128k");
    const geometry = await js(
      '(()=>{const s=document.querySelector(".settings-scroll"), b=s.getBoundingClientRect(), max=s.scrollHeight-s.clientHeight;return {x:b.left+b.width/2,y:b.top+b.height/2,max}})()',
    );
    assert.ok(geometry.max > 100, "long settings overflow the scroll container");
    await cdp("Input.dispatchMouseEvent", {
      type: "mouseWheel",
      x: geometry.x,
      y: geometry.y,
      deltaX: 0,
      deltaY: geometry.max + 250,
    });
    await until(() =>
      js(
        '(()=>{const s=document.querySelector(".settings-scroll");return Math.abs(s.scrollHeight-s.clientHeight-s.scrollTop)<=1})()',
      ),
    );
    const saveBtn = button("保存", 'document.querySelector(".savebar")');
    const point = await js(
      "(()=>{const b=" +
        saveBtn +
        ";const r=b.getBoundingClientRect(),x=r.left+r.width/2,y=r.top+r.height/2;return {x,y,bottom:r.bottom,hit:b.contains(document.elementFromPoint(x,y)),enabled:!b.disabled}})()",
    );
    assert.ok(point.hit && point.enabled && point.bottom <= height, JSON.stringify(point));
    await cdp("Input.dispatchMouseEvent", {
      type: "mousePressed",
      button: "left",
      clickCount: 1,
      x: point.x,
      y: point.y,
    });
    await cdp("Input.dispatchMouseEvent", {
      type: "mouseReleased",
      button: "left",
      clickCount: 1,
      x: point.x,
      y: point.y,
    });
    await until(() => js("!!probe.release"));
    await fill(context, "64k");
    await js("probe.release()");
    await until(() => js('document.querySelector(".savebar").textContent.includes("已保存 1 项")'));
    assert.equal(await value(context), "64k");
    assert.equal(await js("probe.dirty"), true);
    assert.deepEqual(await js("probe.saves"), [128000]);
    console.log(
      width + "x" + height + ": scrolled to bottom, clicked Save at y=" + Math.round(point.y) + ", retained 64k draft",
    );
    for (const t of ["dark", "light"]) {
      await theme(t);
      await js('document.querySelector(".settings-scroll").scrollTop=0');
      await shot("settings-" + width + "-" + t);
    }
    await theme("dark");
  }

  await js(button("放弃") + ".click()");
  await fill(context, "invalid");
  await js(button("保存") + ".click()");
  assert.ok(await js('document.querySelector(".settings-window [role=alert]").textContent.length > 0'));
  assert.ok(await js('document.querySelector(".savebar").textContent.includes("全局默认上下文上限")'));
  assert.deepEqual(await js("probe.saves"), [128000]);
  await js(button("放弃") + ".click()");
  await js(button("设备与配对") + ".click()");
  await until(() => js("!!" + button("生成配对码")));
  assert.equal(await js("probe.pairRequests"), 0);
  await js(button("生成配对码") + ".click()");
  assert.equal(await js("probe.pairRequests"), 1);
  await js(button("功能与实验") + ".click()");
  await js(button("设备与配对") + ".click()");
  assert.equal(await js("probe.pairRequests"), 1);
  await js(button("功能与实验") + ".click()");
  console.log("invalid context shows an alert and opening devices never creates a pair code");
  await js(button("自动化") + ".click()");
  await fill("决策 API 新密钥", "mock-key");
  await js(button("保存") + ".click()");
  await until(() => js('document.querySelector(".savebar").textContent.includes("保存失败")'));
  assert.equal(await value("决策 API 新密钥"), "mock-key");
  await js(button("保存") + ".click()");
  await until(() => js("probe.keyAttempts === 2 && !probe.dirty"));
  assert.equal(await value("决策 API 新密钥"), "");
  await js(button("MCP 服务器") + ".click()");
  await until(() => js("!!" + button("添加 Anode 默认示例")));
  await js(button("添加 Anode 默认示例") + ".click()");
  await js(field("启用 MCP 服务器 anode") + ".click()");
  assert.equal(await js("probe.mcpWrites"), 0);
  await js(button("功能与实验") + ".click()");
  assert.equal(await js("probe.dirty"), true);
  await js(button("保存") + ".click()");
  await until(() => js("probe.mcpWrites === 1 && !probe.dirty"));
  console.log("decision key retained through failure; MCP draft survives navigation and saves once");
  await fill("主会话次数上限", "8");
  await fill("额度使用阈值（%）", "55");
  await js(button("外观与通用") + ".click()");
  await js(button("功能与实验") + ".click()");
  assert.equal(await value("主会话次数上限"), "8");
  assert.equal(await value("额度使用阈值（%）"), "55");
  assert.equal(await js("probe.dirty"), true);
  await js(button("保存") + ".click()");
  await until(() => js("!probe.dirty"));
  assert.deepEqual(await js("[probe.keep, probe.quota]"), [[8], [55]]);
  console.log("keepalive and quota drafts survived navigation and saved together");

  await js(button("模型与档位") + ".click()");
  const scope = select('[aria-label="作用范围"]');
  const project = '[...document.querySelectorAll("[role=option]")].find(b=>b.textContent.includes("当前项目"))';
  await js(scope + ".click()");
  assert.equal(await js(project + ".disabled"), true);
  await js(scope + ".click(); probe.setWorkspaceId('workspace-1')");
  await js(scope + ".click()");
  assert.equal(await js(project + ".disabled"), false);
  await js(project + ".click()");
  await js(button("添加备选", select('[data-tier="low"]')) + ".click()");
  await js(button("保存") + ".click()");
  await until(() => js("probe.tierWrites.length === 1 && !probe.dirty"));
  assert.deepEqual(await js("probe.tierWrites.map(({scope,id,tier})=>[scope,id,tier])"), [
    ["project", "workspace-1", "low"],
  ]);
  console.log("project tier scope is disabled without a workspace and submits the active workspace ID");

  await js(field("管理可用模型") + ".click()");
  await until(() => js("!!" + field("启用 mock-model")));
  await js(field("启用 mock-model") + ".click()");
  await fill("mock-model 上下文上限", "32k");
  await js(field("mock-model 上下文上限") + '.dispatchEvent(new FocusEvent("blur"))');
  await js(field("管理可用模型") + ".click()");
  await js(button("供应商与账户") + ".click()");
  await js(select('[aria-label="ChatGPT 订阅登录"] input[type=checkbox]') + ".click()");
  assert.deepEqual(await js("[probe.modelWrites,probe.rotationWrites]"), [[], []]);
  await js(button("功能与实验") + ".click()");
  await js(button("保存") + ".click()");
  await until(() => js("!probe.dirty"));
  assert.deepEqual(await js("probe.modelWrites"), [
    ["mock", "mock-model", false],
    ["mock", "mock-model", 32000],
  ]);
  assert.deepEqual(await js("probe.rotationWrites"), [{ enabled: false }]);
  console.log("model and subscription changes wait for a single Save");

  await setMode("modal");
  await js('document.querySelector("#background").focus(); document.querySelector("#background").click()');
  await until(() => js('document.activeElement.getAttribute("aria-label")==="关闭"'));
  await key("Tab", 8);
  assert.equal(await js("document.activeElement.id"), "logout");
  await key("Tab");
  assert.equal(await js('document.activeElement.getAttribute("aria-label")'), "关闭");
  await js('document.querySelector("#logout").focus(); document.querySelector("#logout").click()');
  await until(() => js('document.activeElement.id==="confirm"'));
  await js('document.querySelector("#background").focus()');
  assert.equal(await js("document.activeElement.id"), "confirm");
  await key("Escape");
  assert.equal(await js("document.querySelectorAll(" + text('[role="dialog"]') + ").length"), 1);
  assert.equal(await js("document.activeElement.id"), "logout");
  await key("Escape", 0, true);
  assert.equal(await js("document.querySelectorAll(" + text('[role="dialog"]') + ").length"), 1);
  await key("Escape");
  assert.equal(await js("document.querySelectorAll(" + text('[role="dialog"]') + ").length"), 0);
  assert.equal(await js("document.activeElement.id"), "background");
  console.log("mobile nested modals trap focus, close one per Esc and restore each trigger");
  // 返回键关弹层：每按一次只关最上面一层，页面不离开 / Back closes one layer at a time and never leaves the page.
  const href = await js("location.href");
  await js('document.querySelector("#background").click()');
  await until(() => js('document.querySelectorAll("[role=dialog]").length===1'));
  await js('document.querySelector("#logout").click()');
  await until(() => js('document.querySelectorAll("[role=dialog]").length===2'));
  await js("history.back()");
  await until(() => js('document.querySelectorAll("[role=dialog]").length===1'));
  await js("history.back()");
  await until(() => js('document.querySelectorAll("[role=dialog]").length===0'));
  assert.equal(await js("location.href"), href);
  // 界面里关掉的弹层退掉自己的历史条目，不留下要多按几次的空条目 / A UI close pops its own entry.
  await js('document.querySelector("#background").click()');
  await until(() => js('document.querySelectorAll("[role=dialog]").length===1'));
  await key("Escape");
  await until(() => js('document.querySelectorAll("[role=dialog]").length===0'));
  await delay(100);
  assert.equal(await js("history.state && history.state.minarModal ? 'modal' : 'base'"), "base");
  console.log("Back closes one modal layer per press; UI-closed modals leave no stale entry");

  // 长会话窗口化 / Windowed long session.
  for (const [w, hgt] of [
    [1366, 880],
    [375, 812],
  ]) {
    await cdp("Emulation.setDeviceMetricsOverride", { width: w, height: hgt, deviceScaleFactor: 1, mobile: w < 500 });
    await setMode("settings");
    await js("probe.resetLong()");
    await setMode("long");
    await until(() => js('!!document.querySelector("#long-scroll .msg-slot")'));
    await js('(()=>{const s=document.querySelector("#long-scroll");s.scrollTop=s.scrollHeight})()');
    await until(() => js('document.querySelectorAll("#long-scroll .msg-slot-idle").length>0'));
    const counts = await js(
      '({slots:document.querySelectorAll("#long-scroll .msg-slot").length,live:document.querySelectorAll("#long-scroll .msg-slot[data-slot=live]").length})',
    );
    assert.ok(counts.slots >= 599 && counts.live < 120, JSON.stringify(counts));
    // 跟随到底部：最后一回合（工具时间线、截断提示）在视口里 / The tail is in view.
    assert.ok(
      await js(
        '(()=>{const s=document.querySelector("#long-scroll");return s.scrollHeight-s.clientHeight-s.scrollTop<=2})()',
      ),
    );
    assert.match(await js('document.querySelector(".turn-truncated").textContent'), /截断/);
    const continues = await js("probe.continues");
    await js(button("继续") + ".click()");
    assert.equal(await js("probe.continues"), continues + 1);
    assert.equal(await js('document.querySelectorAll("#long-scroll .flow-group .tl-mark").length'), 4);
    for (const t of ["dark", "light"]) {
      await theme(t);
      await shot("timeline-tail-" + w + "-" + t);
    }
    await theme("dark");
    // 展开工具组：高度变化后仍贴底 / Expanding the group keeps the bottom pinned.
    // 折叠状态是全局记忆的，上一个视口可能已经展开 / Fold state is remembered across the previous viewport.
    await js(
      '(()=>{const d=document.querySelector("#long-scroll .flow-group");if(!d.open)d.querySelector(":scope > summary").click()})()',
    );
    await until(() => js('!!document.querySelector("#long-scroll .flow-group[open] .flow-group-body")'));
    await until(() =>
      js(
        '(()=>{const s=document.querySelector("#long-scroll");s.scrollTop=s.scrollHeight;return s.scrollHeight-s.clientHeight-s.scrollTop<=2})()',
      ),
    );
    await shot("timeline-group-open-" + w);
    // 贴底跟随：追加一个长回合后仍在底部（上方槽位的挂载补偿不打断跟随）/ Following survives appends and slot mounts above.
    await js('(()=>{const s=document.querySelector("#long-scroll");s.scrollTop=s.scrollHeight})()');
    await delay(100);
    await js("probe.appendTurn()");
    await until(() => js('!!document.querySelector("#long-scroll [data-message-id^=nu]")'));
    await delay(200);
    assert.ok(
      await js(
        '(()=>{const s=document.querySelector("#long-scroll");return s.scrollHeight-s.clientHeight-s.scrollTop<=2})()',
      ),
      "still following after an append",
    );
    // 强制挂载跳转：占位同步变成真正的消息 / revealMessage renders a placeholder synchronously.
    assert.equal(await js('!!document.querySelector("#long-scroll .msg-slot-idle[data-message-id=u120]")'), true);
    assert.equal(await js('probe.reveal("u120")'), "ARTICLE");
    // 中段工具组：展开 → 滚远卸载 → 滚回，仍是展开的 / Mid-session fold survives unmount and remount.
    await js('document.querySelector("#long-scroll [data-message-id=u100]").scrollIntoView({block:"start"})');
    await until(() =>
      js(
        '!!document.querySelector("#long-scroll .msg-slot[data-slot=live] [data-message-id=u100]") && !!document.querySelector("#long-scroll .flow-group")',
      ),
    );
    await js(
      '(()=>{const g=[...document.querySelectorAll("#long-scroll .flow-group")].find(d=>d.textContent.includes("中段"));if(!g.open)g.querySelector(":scope > summary").click()})()',
    );
    await until(() =>
      js(
        '[...document.querySelectorAll("#long-scroll .flow-group[open]")].some(d=>d.textContent.includes("中段搜索"))',
      ),
    );
    await js('document.querySelector("#long-scroll").scrollTop=document.querySelector("#long-scroll").scrollHeight');
    await until(() => js('!!document.querySelector("#long-scroll .msg-slot-idle[data-message-id=u100]")'));
    await js('document.querySelector("#long-scroll [data-message-id=u100]").scrollIntoView({block:"start"})');
    await until(() =>
      js(
        '[...document.querySelectorAll("#long-scroll .flow-group[open]")].some(d=>d.textContent.includes("中段搜索"))',
      ),
    );
    // 跳到中间一条（此刻是占位）/ Jump to a message that is currently a placeholder.
    assert.equal(await js('!!document.querySelector("#long-scroll .msg-slot-idle[data-message-id=u150]")'), true);
    await js('document.querySelector("#long-scroll [data-message-id=u150]").scrollIntoView({block:"center"})');
    await until(() =>
      js(
        '(()=>{const el=document.querySelector("#long-scroll article[data-message-id=u150]");if(!el)return false;const r=el.getBoundingClientRect();return r.bottom>0&&r.top<innerHeight})()',
      ),
    );
    // 回到顶部：最早的消息渲染出来，位置不乱跳 / Scrolling to the top renders the first message without jumping away.
    await js('document.querySelector("#long-scroll").scrollTop=0');
    await until(() => js('!!document.querySelector("#long-scroll article[data-message-id=u0]")'));
    await delay(150);
    assert.ok((await js('document.querySelector("#long-scroll").scrollTop')) < 600);
    console.log(
      w +
        "px: long session renders " +
        counts.live +
        "/" +
        counts.slots +
        " slots, follows the tail, jumps to placeholders and scrolls to the top",
    );
  }
  await cdp("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });

  await setMode("list");
  assert.match(await js("document.body.innerText"), /列表加载失败.*timeout/);
  assert.match(await js("document.body.innerText"), /服务端记录了 2/);
  assert.doesNotMatch(await js("document.body.innerText"), /暂无子代理记录/);
  await js(button("重试") + ".click()");
  assert.equal(await js("probe.retries"), 1);
  await setMode("child");
  await js(button("加载完整正文") + ".click()");
  await until(() => js('document.body.innerText.includes("正文加载失败")'));
  assert.match(await js("document.body.innerText"), /REPORT-PREVIEW/);
  await js(button("重试加载完整正文") + ".click()");
  await until(() => js('document.body.innerText.includes("the full conclusion")'));
  assert.doesNotMatch(await js("document.body.innerText"), /加载完整正文/);
  await setMode("thinking");
  await js('document.querySelector("summary").click()');
  await until(() => js("probe.reasoning > 0"));
  assert.equal(await js("probe.reasoning"), 1);
  console.log("child list retry, child full text retry and single reasoning load passed");
} finally {
  socket?.close();
  chrome?.kill();
  await exited;
  await vite.close();
  await rm(profile, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
}
