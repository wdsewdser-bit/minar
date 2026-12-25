/**
 * What the server says: it writes only English. {} stands for any text, {n} for a number, and {1} for the first of them.
 * A text that starts with a comma, a semicolon or a line break follows another one.
 */
export const server: Record<string, string> = {
  // bridge/claude
  "The separate configuration of the CLI does not have this session. Switch back to the channel it began on, or start a new session.":
    "找不到独立 CLI 配置中的旧会话。请切回原通道或新建会话。",
  "The interactive CLI cannot list its models. The built-in list is used; the SDK is not called.":
    "交互式 CLI 无法列出模型，改用内置列表，不调用 SDK。",
  "Log in to the separate Claude configuration in PowerShell: {}": "请在 PowerShell 登录独立 Claude 配置：{1}",
  // crates/cli
  "[Deployment {}] Switched to {}. You can check the version that is running.":
    "[部署 {1}] 已切换到 {2}。可验证当前服务版本。",
  "[Deployment {}] Not switched: {}. Still running {}.": "[部署 {1}] 未切换：{2}；当前仍为 {3}。",
  "[Deployment {}] The new version is listening, but has not confirmed that the sessions were taken over. Check it; do not deploy again.":
    "[部署 {1}] 监听已就绪，恢复确认未到；请核对，不要重复部署。",
  // crates/providers
  "failed: the list of accounts could not be read; the file was not changed: {}":
    "failed: 账号列表读取失败，原文件没有改动：{1}",
  "The credentials JSON is empty": "凭证 JSON 为空",
  "The credentials are not valid JSON: {}": "凭证 JSON 格式错误: {1}",
  "The credentials JSON must be an object": "凭证 JSON 顶层必须是对象",
  "The credentials JSON has no refresh_token / access_token": "凭证 JSON 缺少 refresh_token / access_token",
  "The credentials are not valid or have expired": "凭证无效或已过期",
  "AGY did not accept the credentials: {}": "AGY 凭证校验失败: {1}",
  "The check of the AGY credentials timed out": "校验 AGY 凭证超时",
  "agy could not be started ({}): {}": "无法启动 agy ({1}): {2}",
  "The login timed out (5 minutes)": "登录超时（5 分钟）",
  "Waiting for agy login failed: {}": "等待 agy login 失败: {1}",
  "agy login ended with an error ({})": "agy login 退出异常 ({1})",
  "agy login failed: {}": "agy login 失败: {1}",
  "No AGY OAuth credentials were found in the separate directory (antigravity-oauth-token)":
    "未在隔离目录中找到 AGY OAuth 凭据文件（antigravity-oauth-token）",
  none: "无",
  "AGY_TIMEOUT: {}; it can be tried again": "AGY_TIMEOUT: {1}，可重试",
  "no output, or the time limit of the turn was reached": "没有输出，或已到回合时限",
  "AGY_RESIDENT_FALLBACK: the resident mode had not delivered the message yet ({}); AGY runs once with -p instead":
    "AGY_RESIDENT_FALLBACK: 常驻交互模式尚未投递消息（{1}），回退至 -p 单次模式",
  "AGY_RESIDENT_NOT_REPLAYED: the resident turn failed after the message was delivered, or its delivery is not known; it is not sent again ({})":
    "AGY_RESIDENT_NOT_REPLAYED: 常驻回合投递后失败或投递状态不明，未重发（{1}）",
  "AGY is signed out; sign in under Settings": "AGY 未登录，请在设置里登录 AGY 账号",
  "The version check of AGY timed out": "AGY 版本检测超时",
  "AGY is not installed, or its version check failed": "AGY 未安装或版本检测失败",
  "AGY has no credentials; run agy login": "AGY 登录凭证不存在，请运行 agy login",
  "Reading the AGY models timed out; check the AGY service or the network":
    "AGY 模型列表拉取超时，请检查 AGY 服务或网络",
  "AGY is not available, agy models could not run: {}": "AGY 不可用，无法执行 agy models：{1}",
  "AGY is not available, agy models failed (exit code {})": "AGY 不可用，agy models 执行失败（退出码 {1}）",
  "The AGY model list is empty (no gemini-4 model); the earlier list is kept":
    "AGY 模型列表为空，未发现 gemini-4 模型，已保留现有列表",
  "bridge/claude/models.mjs is missing from the installation": "安装目录里没有 bridge/claude/models.mjs",
  "The SDK could not list its models": "SDK 模型发现失败",
  "The model list of the SDK has a wrong format": "SDK 模型列表格式错误",
  "The model list of the SDK is empty": "SDK 模型列表为空",
  "The CLI check timed out; check the installation and the login": "CLI 检测超时，请检查安装和登录",
  "The CLI check could not run": "CLI 检测任务失败",
  "The CLI could not be started": "CLI 启动失败",
  "The CLI check failed": "CLI 检测失败",
  "{}; it is not confirmed that all its processes have ended": "{1}；进程树清理未确认",
  "{} is not logged in, or the command failed; run {} auth login": "{1} 未登录或命令失败，请运行 {1} auth login",
  "The output of the CLI is not UTF-8": "CLI 输出不是 UTF-8",
  "AGY is installed and has credentials": "AGY 已安装且登录凭证存在",
  "AGY is installed and has credentials; models read: {}": "AGY 已安装且登录凭证存在，已同步 {1} 个模型",
  "The AGY models could not be read again: {}": "AGY 模型列表刷新失败：{1}",
  "The interactive CLI cannot list its models; this is a fixed list, the SDK was not called":
    "交互式 CLI 不支持动态模型发现；显示静态清单，未调用 SDK",
  "The separate CLI profile is logged in (experimental)": "独立 CLI 配置已登录（实验）",
  "The self-check of the interactive CLI failed or timed out": "交互式 CLI 自检失败或超时",
  "Claude is not logged in; run claude auth login": "Claude 未登录，请运行 claude auth login",
  "Signed in with a Claude subscription": "Claude 订阅已登录",
  "Signed in": "已登录",
  "Fallback list: {}": "回退列表：{1}",
  "The key stored on this computer is missing or cannot be read; enter it again":
    "本机密钥未设置或无法读取，请重新填写密钥",
  "The key is missing: import it, or set {}": "缺密钥：请导入或设置 {1}",
  "Not available: the workbuddy bridge is not running": "不可用：workbuddy 桥接未启动",
  "The connection timed out; start the local bridge or check the network": "连接超时，请启动本地桥接或检查网络",
  "The connection failed; start the local bridge or check the address": "连接失败，请启动本地桥接或检查地址",
  "The models could not be read": "未取得模型列表",
  "The model list was not found (404); the compatible address at the root of the same site was tried too":
    "模型列表接口未找到（404），已尝试同一站点根路径的兼容接口",
  "The model list was not found, so no model can be chosen automatically; the first real request shows whether you may chat":
    "模型列表接口未找到，无法自动选模；对话权限待首次真实请求验证",
  "The connection check failed ({}); check the address, the key or the provider":
    "连通检测失败（{1}），请检查地址、密钥或上游状态",
  "The provider has an error (HTTP {}); check the address or the state of the provider":
    "上游服务异常（HTTP {1}），请检查地址或上游状态",
  "Reachable (models are not listed automatically); the first real conversation shows whether you may chat":
    "可连通（已关闭自动获取模型列表），对话权限待首次真实对话验证",
  "The connection check failed; check the address or the network": "连通检测失败，请检查地址或网络",
  "The Anthropic model catalogue is incomplete: the cursor of the next page is missing":
    "Anthropic 模型目录不完整：缺少分页游标",
  "The Anthropic model catalogue is incomplete: too many pages, or a repeated cursor":
    "Anthropic 模型目录不完整：已达分页上限或游标重复",
  "The Anthropic model catalogue is incomplete: the next page could not be loaded":
    "Anthropic 模型目录不完整：续页失败",
  "Reachable; whether you may chat is not known until the first real conversation":
    "可连通，对话权限未验证（首次真实对话后更新）",
  "The model list is empty or has an unknown format": "模型列表为空或格式不支持",
  "The models could not be read, so none can be chosen automatically; start a conversation with a configured model to see whether you may chat":
    "未取得模型列表，无法自动选模；可用已配置模型发起对话验证权限",
  "This ChatGPT account was added already. Use a private window or a device code to add another one.":
    "此 ChatGPT 账号已添加。请使用无痕窗口或设备码登录另一个账号。",
  "This native conversation belongs to another Claude profile; go back to the earlier channel or start a new session":
    "旧会话属于另一 Claude 配置目录；请切回原通道或新建 Harness 会话",
  "The packages of the Claude bridge are not installed: run npm ci in bridge/claude":
    "Claude 桥依赖未安装：在 bridge/claude 下运行 npm ci",
  "The rewind check of Claude failed: no automatic rewind, only new windows; chat still works":
    "Claude 闪回自检未通过：自动闪回折叠不可用，已降级为仅换窗；仍可正常对话",
  "The check for removing trailing thinking failed: the transcript is kept as it is":
    "Claude 思考尾部剥离自检未通过：已保留原转写，不会声称剥离成功",
  "used up for today": "今日已用完",
  "cooling down": "冷却中",
  available: "可用",
  "No key: the decision API is not set up": "没有 key，决策 API 未配置",
  "The decision API cannot be reached": "决策连接不可用",
  "The warm-up timed out": "预热超时",
  "The warm-up could not connect": "预热连接失败",
  "The decision API gave an unusable yes/no answer": "决策是否题响应无效",
  "The decision API gave a wrong number of choices": "决策选项数量无效",
  "The decision API gave an unusable choice": "决策选择题响应无效",
  "The decision API gave an unusable score": "决策打分题响应无效",
  "The call timed out": "调用超时",
  "The response of the decision API has a wrong format": "决策响应格式无效",
  "The decision API refused the input": "决策输入被服务拒绝",
  "The response of the decision API has no answers": "决策响应缺少答案",
  "The key is not valid": "key 无效",
  "The connection to the decision API failed": "决策连接失败",
  "The response of the decision API is too large": "决策响应超出上限",
  "The response of the decision API could not be read": "决策响应读取失败",
  "The call was cancelled or timed out": "调用取消或超时",
  "The settings of the decision API are not valid": "决策 API 配置无效",
  "The request to the decision API is too large": "决策请求超出上限",
  "The decision API failed ({})": "决策 API 请求失败（{1}）",
  "The state of the decision API keys could not be saved; it is not used this time": "决策 key 状态保存失败，已回退",
  "The key is not valid ({})": "key 无效（{1}）",
  "All keys are cooling down or used up for today; the decision API is not used this time":
    "所有 key 均在冷却中或今日已用完，已回退",
  "The conversation is longer than the context window of the model. Open a new window or a new session and try again. The provider said: {}":
    "对话内容超出了模型的上下文窗口。请换到新的上下文窗口或新建会话后再试。上游返回：{1}",
  "The provider refused the output limit of the request (max_tokens too large, HTTP {}). Set a smaller output limit for this model under Settings > Available models, or lower the general one. The provider said: {}":
    "上游拒绝了请求的输出上限（max_tokens 过大，HTTP {1}）。请在 设置 > 可用模型 中为该模型单独设置较小的“输出上限”，或调低全局默认输出上限。上游返回：{2}",
  "The local gateway is busy": "本地网关繁忙",
  "Rate limited (429)": "触发限流 (429)",
  "The provider sent an unexpected answer": "上游返回异常",
  "The provider failed for a moment": "上游暂时失败",
  "The provider did not answer in time": "上游响应超时",
  "The provider is overloaded (529)": "上游过载 (529)",
  "The gateway of the provider failed (502)": "上游网关 502",
  "The provider is not available now (503)": "上游暂不可用 (503)",
  "The gateway of the provider timed out (504)": "上游网关超时 (504)",
  "The provider has an internal error (500)": "上游内部错误 (500)",
  "The provider has an error ({})": "上游错误 ({1})",
  "The provider is overloaded": "上游过载",
  "The provider is not available now": "上游暂不可用",
  "The gateway of the provider timed out": "上游网关超时",
  "The provider has an internal error": "上游内部错误",
  "The connection to the provider was cut": "上游连接中断",
  "failed: {}": "failed: {1}",
  "; tools had already run in this turn (last: {}), so the task is not sent again by itself and the next turn goes on after the interruption":
    "；本回合已执行工具步骤（最后活跃工具 {1}），未自动重放原任务，下一回合将按「上一回合被中断」续接",
  // crates/runtime
  "Several tools failed in a row: a subagent keeps its model, so a diagnosis by another subagent was suggested":
    "连续工具失败：当前处于子代理防滑坡模式，已触发排查升级建议",
  "Several tools failed in a row: the next full turn uses med, this turn keeps its model":
    "连续工具失败：已安排下一完整回合使用 med，本回合保持原模型",
  "The automatic squash was skipped: {}": "自动挤压未执行：{1}",
  "The previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.":
    "上一次请求被提供方安全策略拦截，已切换到新窗口，请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。",
  "The previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.":
    "上一次请求被提供方安全策略拦截，被拦的那一步已丢弃。请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。",
  "safety_block: the reply was blocked": "safety_block: 回复被拦截",
  "The subagent only wrote notes twice in a row; its task is not finished and goes back to the main agent":
    "子代理连续两次只记录笔记，任务未完成，已交回主代理",
  "No automatic step down while the anti-slump protection lasts": "防滑坡保护期，禁止自动下降",
  "Not sure enough: the tier stays": "置信度不足，保持当前",
  "(The last turn failed and is not finished.)": "（上一回合失败，未完成。）",
  "(The last turn was cancelled and is not finished.)": "（上一回合已被取消，未完成。）",
  "The lower capability of {}/{} could not be saved ({}); it still applies while this process runs":
    "持久化 {1}/{2} 能力降级记录失败（{3}），当前进程内降级仍生效",
  "After a change of the thinking level with the same model on {}/{}, cache_read fell from {} to {} (by {}% > {}%); lossless_thinking_switch is now false for it":
    "检测到 {1}/{2} 同模型切换思考后 cache_read 由 {3} 跌至 {4}（下跌 {5}% > {6}%），已将 lossless_thinking_switch 动态降级为 false",
  "The limit of keep-alives (max_idle_keepalives) must be between 0 and 10000":
    "保活次数上限（max_idle_keepalives）必须在 0~10000 之间",
  "The limit of failures in a row (max_consecutive_failures) must be between 1 and 100":
    "连续失败上限（max_consecutive_failures）必须在 1~100 之间",
  "The quota at which keep-alives stop (max_rate_limit_percent) must be between 0 and 100":
    "额度停止阈值（max_rate_limit_percent）必须在 0~100 之间",
  "The cache TTL must be 0, or between 31 and 604800 seconds": "缓存 TTL 必须为 0 或 31~604800 秒",
  "The keep-alive interval of a provider must be shorter than its cache TTL": "供应商保活间隔必须小于对应缓存 TTL",
  "The keep-alive interval of a model must be shorter than its cache TTL": "模型保活间隔必须小于对应缓存 TTL",
  "The keep-alive interval must be at least 30 seconds": "保活间隔下限为 30 秒",
  "The keep-alive interval must be shorter than the longest TTL (604800 s)": "保活间隔必须小于最大 TTL (604800s)",
  "A turn that only read has written no file and did not ask for squash_transaction: the warm cache is kept and nothing is folded":
    "只读探查回合无 applied 文件写入且未显式声明 squash_transaction，保持热缓存不触发自动折叠",
  "The quiet check of the batch failed: the written files and the warm cache are kept and nothing is folded":
    "批次静默预检未通过：保留文件写入与热缓存，禁止触发 Rewind-Squash",
  "An earlier revert was interrupted. These files could not be restored and stay as they are: {}":
    "上次回退中途被打断，以下文件未能恢复，保持现状：{1}",
  "NOTHING_TO_REVERT: there is nothing to revert": "NOTHING_TO_REVERT: 没有可回退的内容",
  "Reverted to seq #{} ({} later messages were cut off and folded)": "已回退至 seq #{1}（截断并折叠 {2} 条后续消息）",
  "Stopped by the program, not finished": "被程序中断，不是做完了",
  "{}: the subagent asked for a new window and ended its turn, but the window did not come ({}). Resume it to go on":
    "{1}：子代理要求换新窗口后结束了这一轮，但窗口没有换成（{2}）；任务未完成，续派它即可接着做",
  "{}: the subagent has used up its windows ({}). The main agent decides whether to allow more, to change the approach or to stop":
    "{1}：子代理换窗预算已用尽（{2} 次）；任务未完成，由主代理决定追加、换法或停止",
  "{}: the subagent recorded no progress in {} windows in a row ({} window changes so far). The main agent decides whether to change the approach, to allow more or to stop":
    "{1}：子代理连续 {2} 个窗口没有记录到进展（已换窗 {3} 次）；任务未完成，由主代理决定换法、追加或停止",
  "The requested model '{}' is not among the enabled and authenticated models":
    "请求的模型 '{1}' 不在已启用/已认证的模型池中",
  "The tier {} has no available model": "档位 {1} 未配置可用模型绑定",
  " (category: {})": "（分类：{1}）",
  "Still blocked in the new window{}; stopped. Check the task or start a new session":
    "新窗口仍被拦截{1}，已停止；建议检查任务内容或开新会话",
  "The reply was blocked{}; it is not tried again": "回复被拦截{1}，未自动重试",
  "Blocked {} times in a row{}; it is not tried again by itself": "连续被拦截 {1} 次{2}，已停止自动重试",
  "The reply was blocked by the safety classifier{}; that step was dropped and is tried again (attempt {})":
    "回复被安全分类器拦截{1}，已丢弃被拦步骤并重试（第 {2} 次）",
  "The reply was blocked by the safety classifier{}; it is tried again in a new window (attempt {})":
    "回复被安全分类器拦截{1}，已切换新窗口后重试（第 {2} 次）",
  "The reply was blocked by the safety classifier{}, and no new window can be opened; it is not tried again":
    "回复被安全分类器拦截{1}，且当前无法切换新窗口，已停止自动重试",
  "The borrowed middle tier failed; the request goes on with the tier from before. Reason: {}":
    "借用的中档模型失败，已回到原档并继续本次请求。原因：{1}",
  "The borrowed middle tier failed; back on the tier from before. Tools have run, so nothing is repeated by itself: go on with the conversation. Reason: {}":
    "借用的中档模型失败，已回到原档；已有工具执行，不自动重放，请继续对话。原因：{1}",
  // crates/server-core
  "The main model is not dearer than the subagent, so a prefetch saves nothing": "主模型不比子代理贵，预取不省钱",
  "No saving expected": "预计省不下钱",
  "A saving is expected": "预计能省钱",
  "The price is not known": "缺少价格数据",
  "Locating in the local files": "正在本地定位",
  "Investigating (read only)": "正在只读调查",
  "Located in the local files": "本地精确定位完成",
  "Investigation finished (read only)": "只读调查完成",
  "Located by rank": "排名定位完成",
  "The prefetch subagent is off": "未启用预取子代理",
  "No prefetch evidence was added": "未注入预取证据",
  "The prefetch timed out; the main conversation goes on": "预取超时，继续主对话",
  "Back to the main conversation": "已回退到主对话",
  "It cost more than it saved, so the decision API was switched off": "净收益为负，已自动关闭决策 API",
  "No prefetch in this turn": "本回合已跳过预取",
  "The prefetch is off": "预取未启用",
  "There are no source files to look at": "没有可定位的源码文件",
  "The prefetch decision is not available": "预取判断不可用",
  "The locations could not be generated": "定位生成失败",
  "The source files could not be read": "源码读取失败",
  "The locations did not pass the check": "定位结果校验未通过",
  "No prefetch needed": "不需要预取",
  "The prefetch evidence is ready": "预取证据已就绪",
  "The image could not be read": "图片信息提取失败",
  "The prefetch model does not take images": "当前预取模型不支持图片",
  Skipped: "已跳过",
  // crates/server
  "The command line of Claude takes no images; use the SDK channel (CHANNEL_VISION_UNSUPPORTED)":
    "Claude 命令行通道不支持图片，请改用 SDK 通道",
  "The model takes no images; choose another one (MODEL_VISION_UNSUPPORTED)": "当前模型不支持看图，请更换模型",
  "New window: read the ledger and do the next step": "自动换窗：读账本，继续下一步",
  "A new window starts. A message within 5 seconds stops it.": "将自动换窗；5 秒内发送消息可取消。",
  "Not continued automatically: the reply ends by waiting for you": "没有自动继续：这条回答的结尾在等你答复",
  'Not continued automatically: a fresh window could not be opened; say "continue" to go on':
    "没有自动继续：还不满足换新窗口的条件，发“继续”可以接着做",
  "The provider '{}' cannot run a child now; choose another tier or model":
    "供应商“{1}”现在不能运行子代理，请换一个档位或模型",
  "The Claude CLI cannot open a new window inside this turn.": "Claude CLI 降级：本回合未启用回合内换窗。",
  "the request was not answered": "请求没有得到答复",
  "cache_read can only be checked if the provider returns cached_tokens; without them a hit cannot be confirmed. cache_write is not reported, so its cost is not known":
    "cache_read 仅在上游返回 cached_tokens 时可验证，未返回则无法验证命中；cache_write 未提供，费用未知",
  "AGY has no proven way to keep the cache warm without adding to the conversation, so keep-alive is off; no questions are added to the session":
    "AGY 不支持已验证的无历史续期，已停用保活；禁止向原会话追加保活问答",
  "The Claude SDK only takes a TTL of 5m or 1h": "Claude SDK 仅支持 5m/1h 请求 TTL",
  "The interactive Claude CLI has no proven keep-alive on a fork, so it is off":
    "交互式 Claude CLI 无可验证的分叉保活，已停用",
  "Anthropic cache_control only takes a TTL of 5m or 1h": "Anthropic cache_control 仅支持 5m/1h TTL",
  "The ChatGPT model catalogue cannot be read now; what was last confirmed for this account is used":
    "ChatGPT 模型目录暂时无法刷新，沿用当前账号上次确认的能力",
  "Signed in to ChatGPT; the models come from the subscription": "ChatGPT 已登录，模型已从订阅端点获取",
  "This key comes from an environment variable that was set when Harness started. Remove it there and start Harness again":
    "此密钥来自启动 Harness 时的环境变量，请在设置它的地方删除，再重新启动 Harness",
  "The keys cannot be stored encrypted here; refer to an environment variable instead":
    "密钥加密存储不可用，请使用环境变量引用",
  "The prefetch of the last {} turns cost more than it saved (covered {}, repeated {}, missed {}, net {}); the decision API was switched off":
    "近 {1} 轮预取净收益为负（覆盖 {2} / 重复 {3} / 未命中 {4}，净收益 {5}），已自动关闭决策 API 分流",
  "The phone must be in the same trusted LAN or VPN": "手机需在同一可信 LAN 或 VPN",
  "The LAN entry cannot be opened and is tried again. This computer still works. {}":
    "局域网入口打不开，会自动重试。电脑可继续使用。{1}",
  "The LAN entry is off, or its network interface is not ready. This computer still works. Start with --lan, or with --lan-address <private IP> --save-lan; an interface that comes later is tried again by itself. Never open a public port.":
    "未开启局域网监听或配置的网卡尚未就绪。电脑可继续使用。下次启动加 --lan 或 --lan-address <本机私网IP> --save-lan；网卡晚到会自动重试。勿开放公网端口。",
  "This computer cannot read or store the key; the log of the server says why. An environment variable works too":
    "本机无法读取或保存密钥，原因见服务端日志；也可以改用环境变量",
  Checking: "检测中",
  "Not confirmed yet": "尚未确认",
  "Models are not listed automatically. Add at least one model ID by hand, otherwise this provider has no model":
    "已关闭自动获取模型列表，请至少手动添加一个模型 ID，否则该渠道没有可用模型",
  "The ID of a custom model or its request parameters are not valid: the parameters must be a JSON object without protected keys such as model/messages/input/tools/stream/stream_options/tool_choice":
    "自定义模型 ID 或请求参数无效：参数必须是 JSON 对象，且不能含 model/messages/input/tools/stream/stream_options/tool_choice 等受保护键",
  "Enter a key or the name of an environment variable": "请填写密钥或环境变量名",
  "Enter the key again when the host or the port of a provider changes": "更换供应商主机或端口时请重新填写密钥",
  "The ChatGPT account of this request must log in again; see the list of accounts. The request was not repeated with another account.":
    "本次请求使用的 ChatGPT 账号需要重新登录，请在账号列表中检查。未切换账号重试。",
  "The login of {} has expired; log in again and retry: {}": "{1} 登录已失效，请重新登录后再试：{2}",
  "Not available: the key of {} is not valid or has expired; edit the provider, replace the key and check again":
    "不可用：{1} 密钥无效或过期，请编辑供应商并替换密钥后重新检测",
  "Not available: the key of {} is not valid or has expired; create a new one at the provider, update the user environment variable and check again":
    "不可用：{1} 密钥无效或过期，请到供应商控制台重新生成密钥，更新用户级环境变量后点重新检测",
  "Reachable; a real conversation has worked": "可连通，真实对话已验证",
  "Interrupted by a restart of the server; it can be tried again": "宿主重启中断，可重试",
  "Scheduled task": "定时自动任务",
  "The default tier of new sessions is not set up": "新会话默认档位未配置",
  "Main session: {}": "主会话：{1}",
  "Subagent: {}": "子代理：{1}",
  "BACKEND_CONTEXT_RESET: the native session {} was expected, but the backend uses {}; it cannot see the earlier conversation (this was not taken for a new session).":
    "BACKEND_CONTEXT_RESET: 期望续接的原生会话为 {1}，后端实际使用 {2}；此前对话历史对该后端不可见（未静默当作新会话）。",
  "This turn could not be taken over after the hot switch; it can be tried again: {}":
    "热切换后没能接上这个回合，可重试：{1}",
  "The turn could not be taken over after the hot switch; it can be tried again": "热切换后无法接管，可重试",
  "Background job {} ended, status: {}.": "后台作业 {1} 已结束，状态：{2}。",
  "{}\n…(Preview cut short: {} characters, only the first {} are shown)":
    "{1}\n…（预览已截断：共 {2} 字，只显示前 {3} 字）",
  "{}; trying again ({} of {})": "{1}，正在重试（第 {2}/{3} 次）",
  "Switched from the AGY CLI to the AGY gateway: earlier tools and thinking are now plain text":
    "AGY 路由切换（原生→网关）：切换前的工具与思考历史已转为普通文本上下文",
  "The images were not sent: AGY skipped them because of the size limit of its local session":
    "图片未送达：AGY 已跳过图片以保护本地会话上限",
  "The turn was handed to AGY; if it does not start or answer in time it fails and can be tried again":
    "AGY 回合已提交；启动或输出超时将失败，可重试",
  "Switched from the AGY gateway to the AGY CLI: a new conversation starts with the earlier turns as text":
    "AGY 路由切换（网关→原生）：已新建 CLI 会话，并以文本附上此前的对话",
  "AGY cannot rewind: a new conversation starts with the context so far":
    "AGY 不支持闪回：新建 conversation 并带上下文前缀",
  "AGY_RESUME_IGNORED: another AGY conversation is in memory; this turn uses it, not the stored one {}":
    "AGY_RESUME_IGNORED: 内存中已有另一个 AGY conversation，本回合沿用内存值而非持久化值 {1}",
  "A new Claude session starts with the context so far (no rewind possible, or a new window)":
    "闪回不可用或抽骨换窗：新建 Claude 会话并带上下文前缀",
  "A new Claude session starts with the folded context: {}": "已用折叠后的上下文新开 Claude 会话：{1}",
  "The images were not sent: the command line of Claude takes none": "图片未送达：Claude 命令行通道不支持图片",
  "No new window can be opened after the safety block; it is not tried again": "安全拦截后无法切换新窗口，已停止重试",
  "Model changed: the session now has the turns that other models answered":
    "切换模型：已把其他模型回答的内容补给原来的会话",
  "Model changed: a separate native session was built from the public text; the thinking of the earlier model is not passed on":
    "切换模型：已使用公开正文重建独立原生会话，不转交前一模型的 thinking",
  "The provider was deleted; choose another one (PROVIDER_DELETED_RESELECT)": "供应商已删除，请重新选择",
  "The quota notice was not delivered: the subscription account or the route of the session has changed":
    "未投递额度通知：订阅账号或会话路由已变化",
  "The chosen model {}/{} is not available; check the provider or choose another model":
    "显式指定的模型 {1}/{2} 不可用，请检查供应商状态或重新选择模型",
  "The main provider {} is not available; {} answers this turn with {}":
    "主供应商 {1} 检测不可用，本回合由备用 {2} / {3} 回答",
  "it is in a long step; the notice follows after that step": "它还在执行一个较长的步骤，通知会在这一步之后送达",
  "Subagent {} got the quota notice; it saves or notes down its open work and then ends.":
    "子代理「{1}」已收到额度收尾通知，会提交或记下未完成的工作后结束。",
  "Subagent {} is still running {} minutes after the quota notice. It was not stopped by force; you can stop it.":
    "子代理「{1}」收到额度收尾通知 {2} 分钟后仍在运行。它没有被强制停止，需要时可以手动停止。",
  "Subagent {} has not got the quota notice yet: {}. It is tried again by itself.":
    "子代理「{1}」还没有收到额度收尾通知：{2}。会自动重试。",
  "reason unknown": "原因未知",
  "Subscription: {}.": "订阅额度提醒：{1}。",
  "{}; another account is ready, the work goes on": "{1}，有备用账号，任务不暂停",
  "the current step is finished, then the work goes on with another account": "已安排收尾当前一步后切换账号并继续",
  "the work wraps up now and wakes by itself after the reset": "已安排收尾，重置后将自动唤醒",
  "a handoff document is written": "已安排写交接文档",
  "The session was interrupted unexpectedly; it can be tried again": "会话意外中断，可重试",
  "The model is not available; choose another one": "指定模型不可用，请重新选择模型",
  Subagent: "子代理",
  "The subagent was stopped or the server was restarted; no end was recorded": "子代理已停止或宿主已重启，未记录终态",
  "No error was recorded": "未记录具体错误",
  "The subagent timed out before it finished": "未完成：子代理超时",
  "The subagent failed; the main session goes on with its model. Reason: {}":
    "子代理失败，主会话保持原模型继续；原因：{1}",
  Automation: "自动化",
  "The model must be written as provider/model: {}": "模型格式应为 provider/model：{1}",
  "The provider {} is not set up or not available": "供应商 {1} 未配置或不可用",
  "The model is not known: {}": "未找到模型能力：{1}",
  "The model is not enabled or not available: {}": "模型未启用或不可用：{1}",
  "{} has no thinking level that fits here": "{1} 没有可用的普通档位",
  "{} cannot use the thinking level {} here": "{1} 不支持普通模式档位 {2}",
  "makefun_deliver {}: the check of the session records failed; the log says why: {}":
    "makefun_deliver {1}: 会话记录检查未通过，详见日志 {2}",
  "A background subagent can only be started from a running turn": "后台子代理只能从活跃回合派发",
  "The start of the background subagent was interrupted": "后台子代理派发中断",
  "Subagent {} reports (it goes on working): {}": "子代理 {1} 上报（它在继续工作）：{2}",
  "it ended first": "它先结束了",
  "Subagent {} did not get your message: {}. The text is in the result; send it again if it is still needed.":
    "子代理 {1} 没有收到你的插话：{2}。原文见 result，需要时用 send 重发。",
  "the Claude bridge is not available": "Claude 桥接不可用",
  "it has no turn that takes a message now": "它当前没有可以插话的回合",
  "the request with this message was not confirmed": "带着这条消息的请求没有得到确认",
  "Several tools failed in a row: a read-only diagnosis was started": "连续工具失败自动触发只读诊断",
  "{} tools failed in a row: {}": "连续 {1} 次工具失败：{2}",
  "The decision API asked for a prefetch": "决策 API 判定需要预取",
  "No backend is set up for subagents": "子代理后端未配置",
  "Paused for the quota: the open work is kept, its owner goes on after the reset.":
    "额度暂停：已保留未完成事项，重置后由负责人续做。",
  "The subagent did not finish": "子代理未完成",
  "The subagent was cancelled": "子代理已取消",
  "The turn of the subagent did not finish": "子代理回合未完成",
  "Not finished: the subagent reached its time limit": "未完成：子代理达到时间上限",
  "A restart of the server interrupted the background subagent; resume it by its name or ID.":
    "宿主重启中断了后台子代理；可用名称或 ID 续接。",
  "\n…(output cut short)": "\n…（输出已截断）",
  "lines {n}–{n}": "第 {1}–{2} 行",
  "from line {n}": "第 {1}–? 行",
  "lines 1–{n}": "第 1–{1} 行",
  "timed out": "执行超时",
  cancelled: "已取消",
  "exit code {n}": "退出码 {1}",
  "output of the command": "命令输出",
  "(no output)": "(无输出)",
  "none found": "未命中",
  "{n} found (list cut short)": "命中 {1} 处（已截断）",
  "{n} found": "命中 {1} 处",
  ", skipped files: {n}": "（跳过 {1} 个文件）",
  "skipped {}: {}": "跳过 {1}：{2}",
  "(nothing found)": "(无匹配结果)",
  done: "完成",
  failed: "执行失败",
  "Stopped by the user": "用户停止",
  "The long task needs deeper thinking": "持续任务需要更深入推理",
  "The hard part is done and the rest is simpler": "难任务已结束且后续更简单",
  "Stays as it is, so that a short follow-up does not lower it": "保持当前，避免短跟进误降",
  "GPT subscription": "GPT 订阅",
  "No data yet": "暂无数据",
  "The quota of the subscription is not known yet; it is read after a Claude turn":
    "尚未取得订阅额度，请在 Claude 会话后刷新",
  "The quota query timed out": "额度查询超时",
  "AGY is not signed in": "AGY 未登录",
  "The login for the quota query failed": "额度查询登录失败",
  "The quota query failed": "额度查询失败",
  "The quota is not known yet": "尚未取得额度数据",
  "a direct branch: {}": "一个直属分支：{1}",
  "weekly quota {}% used": "周额度已用 {1}%",
  "5-hour quota {}% used": "5 小时额度已用 {1}%",
  "Subagent {} ({}) {}: {}": "子代理 {1}（{2}）{3}：{4}",
  succeeded: "已成功",
  "is waiting for your answer": "在等你的回复",
  "was interrupted": "已中断",
  "was stopped before it finished": "被中断（未完成）",
  "the limit of windows was reached": "换窗上限中断",
  "no summary of the task": "未记录任务摘要",
  "Interrupted: no reason was recorded": "被中断：未记录具体原因",
  "Model error: no reason was recorded": "模型报错：未记录具体原因",
  "Interrupted: {}": "被中断：{1}",
  "Timed out: {}": "超时：{1}",
  "Connection failed: {}": "传输错误：{1}",
  "Refused: {}": "被拒：{1}",
  "Model error: {}": "模型报错：{1}",
  "no more details": "无更多错误详情",
  "False alarm of the safety filter at the provider (model {}, label {}; not necessarily about the task): {}":
    "上游安全过滤误报（模型 {1} 拦截，细节标签 {2}，与任务内容不一定相关）：{3}",
  // crates/store
  "The evidence is missing: the stored output is not there, was removed or failed its check, and cannot be restored":
    "证据缺失：原始输出 Blob 不存在、已被清理或校验失败，无法从证据存储恢复",
  "The run of card {} has ended, but nothing shows yet that {} passed. Check it before you mark it as passed; otherwise leave it open.":
    "卡 {1} 的运行已结束，但还没有 {2} 通过的证据。请验收后再标已通过；没过就留待验收。",
  "Card {} is waiting for your {}. Add the interface or the test evidence; if it is not ready, say clearly that it is blocked.":
    "卡 {1} 正等你的 {2}。请贴接口或测试证据；没准备好就明确说阻塞。",
  "The run of card {} has ended, but there is no strict pytest receipt for the current version; check it again with the frozen test options.":
    "卡 {1} 的运行已结束，但没有当前版本的严格 pytest 回执；须用冻结的测试选项重新验证。",
  // crates/tools
  "Background process {} ended, status: {}{}.": "后台守护命令 {1} 已结束，状态：{2}{3}。",
  ", exit code {n}": "，退出码 {1}",
  "Background job {} ({}) ended, status: {}{}.": "后台作业 {1} ({2}) 已结束，状态：{3}{4}。",
  ", exit code {}": "，退出码 {1}",
  "The file operation was not finished: the local storage failed for a moment. Keep the session and try again; if it still fails, look at the diagnostics of the server":
    "文件操作未完成：本地存储暂时出错，请保留会话并重试；仍失败时查看服务诊断",
  "The file operation was not finished: the data drive is low on space ({} MB free, {} KB to write, {} MB reserve). Trying again does not help until there is space":
    "文件操作未完成：数据盘空间不足（剩余 {1} MB，本次需写入 {2} KB，且须保留 {3} MB）。重试无效，请先清理磁盘",
};
