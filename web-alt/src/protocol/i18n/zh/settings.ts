export const settings = {
  "The models could not be read": "模型读取失败",
  "Reading the models…": "正在读取模型…",
  "{on} of {all} models are on": "已启用 {on} / {all} 个模型",
  "Available models": "可用模型",
  "A model that is off is hidden from the chat and from the second models of the tiers. The history is kept. The server stores this, for the command line and this page alike.":
    "关闭的模型会从聊天和档位的备选列表隐藏，不会删除历史记录。设置存在服务端，命令行与网页共用。",
  "Manage available models": "管理可用模型",
  "Search for a model or a provider": "搜索模型或供应商",
  "Models without a known output limit use the global default, {limit}. Change it in “Features and context”. What counts first: the setting of the model, then its known limit, then the global default.":
    "没有已知输出上限的模型使用全局默认 {limit}，在「功能与上下文」中修改。优先级：模型单独设置 > 已知能力 > 全局默认",
  "No models match": "没有匹配的模型",
  "A model that a tier uses cannot be switched off. Choose another model for the tier below first. Cache lifetime: 5m, 1h or seconds, 0 = off, empty = inherited. Keep-warm interval: at least 30 s and shorter than the cache lifetime. The Claude and Anthropic channels only know 5m (300 s) and 1h (3600 s): any other value stops keeping warm there, and requests use the standard lifetime. On the other channels it only sets the timing.":
    "被档位绑定的模型不能关闭，先在下方改绑定。缓存时间支持 5m / 1h / 秒数（0=关闭），留空=继承；保活间隔需 ≥30s 且小于缓存时间。注：Claude / Anthropic 通道 wire 上仅支持 5m（300s）和 1h（3600s），填其它值会阻止保活并回退默认请求 TTL；其它通道仅影响保活计时。",
  "All on": "全开",
  "All off": "全关",
  "used by a tier": "档位使用中",
  images: "图片",
  "output {limit} · {source}": "输出 {limit} · {source}",
  "Switch on {model}": "启用 {model}",
  "Cache lifetime": "缓存时间",
  "Cache lifetime of the provider: 5m, 1h or seconds, 0 = off, empty = the default":
    "供应商缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承默认）",
  "Cache lifetime of the model: 5m, 1h or seconds, 0 = off, empty = as the provider or the default":
    "模型缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承供应商/默认）",
  "Keep-warm interval": "保活间隔",
  "Keep-warm interval of the provider: at least 30 s and shorter than the cache lifetime, empty = the global one or automatic":
    "供应商保活间隔（≥30s 且小于缓存时间，留空继承全局/自动）",
  "Keep-warm interval of the model: at least 30 s and shorter than the cache lifetime, empty = as the provider, the global one or automatic":
    "模型保活间隔（≥30s 且小于缓存时间，留空继承供应商/全局/自动）",
  "Keep-warm requests": "保活次数",
  "Most keep-warm requests of the provider, 0 to 10000, empty = the global limit":
    "供应商保活次数上限（0~10000，留空继承全局）",
  "Most keep-warm requests of the model, 0 to 10000, empty = as the provider or the global limit":
    "模型保活次数上限（0~10000，留空继承供应商/全局）",
  "Saving: {names}": "正在保存：{names}",
  "{n} unsaved changes: {names}": "有 {n} 项未保存：{names}",
  "All results": "逐项结果",
  "{icon} {label}: {message}": "{icon} {label}：{message}",
  Discard: "放弃",
  "This form is saved on its own: use “Save and check” in the form": "这张表单要单独保存，请点表单里的“保存并检测”",
  "Global default of the context limit": "全局默认上下文上限",
  "Global default of the output limit": "全局默认最大输出上限",
  "Form of the provider": "供应商编辑表单",
  "Log out on this device": "注销",
  "Revoke the login of this device and disconnect it. To use it again, log in or pair it again.":
    "撤销这台设备的登录凭据并断开连接，再次使用需要重新登录或配对。",
  Advanced: "高级",
  "Filter the settings": "筛选设置项",
  "Search for a setting, a switch or a key name…": "快速搜索设置项、开关或键名…",
  "Clear the search": "清空搜索",
  "Found settings": "设置搜索结果",
  "No settings found for “{query}”.": "未找到与「{query}」相关的设置项。",
  "Parts of the settings": "设置分区",
  "A tier uses this model (as its main or second model). Choose another one there first, then switch it off":
    "这个模型被档位绑定（主模型或备选），请先在下方改绑定再关闭",
  "This device has no right to manage, so it cannot switch models on or off":
    "当前设备没有管理权限，不能修改模型启用状态",
  "Not changed: {error}": "修改失败：{error}",
  "{model} on or off": "{model} 启用状态",
  "{owner}: {error}": "{owner}：{error}",
  "Context limit for all": "通用上下文上限",
  "Context limit for all models of the provider (a k at the end is fine, empty = the global one)":
    "供应商通用上下文上限（支持 k 后缀，留空继承全局）",
  "default {value}": "继承 {value}",
  "Context limit": "上下文上限",
  "Context limit of this model alone (a k at the end is fine, empty = as the provider or the global one)":
    "模型单独上下文上限（支持 k 后缀，留空继承供应商/全局）",
  "the current source": "当前来源",
  "the known or global limit": "已知能力/全局默认",
  "Output limit": "输出上限",
  "Output limit of this model alone (a k at the end is fine, empty = {fallback}). Now {limit}, from: {source}":
    "模型单独输出上限（支持 k 后缀，留空使用{fallback}）。当前生效 {limit}，来源：{source}",
  "output {value}": "输出 {value}",
  "Appearance and notifications": "外观与通知",
  "This server has no settings for automatic decisions": "当前服务暂不支持智能选档决策设置",
  "The settings of the automatic decisions could not be read: {error}": "智能决策设置读取失败：{error}",
  "Keys of the decision API": "决策 API 密钥",
  "The settings of the automatic decisions have unsaved changes. Refreshing replaces them with the settings of the server.":
    "智能决策设置有未保存的改动，刷新会用服务端配置覆盖草稿。",
  "Discard and refresh": "放弃并刷新",
  "Not saved. Check the connection, or use the name of an environment variable instead":
    "保存失败，请检查连接或改用环境变量引用",
  "How the low tier gets help": "防滑坡接手方式",
  "Tool surface": "工具面模式",
  "Turns whose images are kept": "历史图片跨窗留存轮数",
  "Reminder before a new window": "换窗软提醒阈值",
  "Automatic new window": "自动换窗阈值",
  "Preset: {name}": "预设：{name}",
  "MCP servers": "MCP 服务器",
  "The draft of the MCP settings has changed. Save it to use it": "MCP 草稿已修改，保存后生效",
  "Reconnecting {server}": "已请求重连 {server}",
  "Reconnecting all MCP servers in use": "已请求重连全部已启用 MCP 服务器",
  "This connection cannot save MCP settings": "当前连接不能保存 MCP 配置",
  "Add the MCP server you are filling in first, or clear the form": "请先添加或清空正在填写的 MCP 服务器",
  "The MCP settings are saved and in use": "已保存并应用 MCP 配置",
  "Quota automation": "额度自动化",
  "Use the quota automation": "开启额度自动化",
  "Limit for the used quota (%)": "额度使用阈值（%）",
  "Use credits when the quota of the subscription is used up": "订阅额度用尽时使用积分",
  "Enter a whole percentage from 1 to 100.": "请输入 1–100 的整数百分比。",
  "The settings of this session cannot be saved": "当前会话无法保存设置",
  "Settings of this session": "当前会话覆盖",
  "main model": "主模型",
  "second model": "备选模型",
  "{tier} ({where}): {role}": "{tier}（{where}） {role}",
  "This connection cannot save: {name}": "当前连接无法保存{name}",
  "Default tier: {role}": "{role}默认档位",
  "auto {value}": "自动 {value}",
  "cache {value}": "缓存 {value}",
  "up to {value}": "次数 {value}",
  "The interval must be shorter than the cache lifetime ({ttl})": "保活间隔必须小于对应缓存时间（{ttl}）",
  "own setting": "单独设置",
  "known limit": "已知能力",
  "global default": "全局默认",
  "{n} settings saved": "已保存 {n} 项",
  "Not saved: {names}": "保存失败：{names}",
  "{saved} saved, {failed} not saved ({names})": "部分保存失败：{saved} 项成功，{failed} 项失败（{names}）",
  "Keep the prompt cache warm": "提示缓存保活",
  "Keep warm while idle": "开启空闲保活",
  "While a session is idle, tiny requests in time for the TTL keep the prompt cache alive. While a background job runs, the main session may send any number of them (0 still means off). After the job the count starts again.":
    "空闲时按 TTL 发极小请求续住提示缓存；后台任务运行时主会话次数不限（0 仍关闭），任务结束后重新计数。",
  "Limit for the main session": "主会话次数上限",
  "1 by default, 0 = off": "默认 1，0 = 关闭",
  "Limit for each subagent": "每个子代理次数上限",
  "1 by default": "默认 1",
  "Global keep-warm interval": "全局保活间隔",
  "Empty = worked out from the TTL. At least 30 seconds, as 5m, 1h or seconds. A value that is not shorter than the TTL counts as automatic.":
    "留空按 TTL 自动计算；下限 30 秒，支持 5m / 1h / 秒数（若 ≥ 对应 TTL 则回退自动）",
  "TTL, interval and count for single providers and models (JSON)": "供应商 / 模型 TTL、间隔与次数覆盖（JSON）",
  "TTL in seconds: 0 = off, 300 = 5 minutes, 3600 = 1 hour, or any other number. The value of a model counts before the one of its provider. Example: providers: {providers}, models: {models}. All fields: docs/context.md.":
    "TTL 秒数：0 = 关闭、300 = 5 分钟、3600 = 1 小时，也可填自定义秒数；模型覆盖优先于供应商。例：providers: {providers}；models: {models}。完整字段见 docs/zh-CN/context.md。",
  "TTL and count for single providers and models": "供应商/模型 TTL 和次数覆盖",
  "SDK (default)": "SDK（默认）",
  "The SDK channel as it was until now.": "保留目前的 SDK 通道和行为。",
  "SDK with its own name": "SDK + 自定义标识",
  "Still the SDK, but requests carry the name harness and do not pose as the official interactive CLI.":
    "仍使用 SDK，但以 harness 标识请求，不冒充官方交互式 CLI。",
  "Interactive CLI (experiment)": "交互式 CLI（实验）",
  "Windows, Python and the official Claude CLI. You log in and trust the working directory yourself, in a profile of its own. Tools go through Harness as on the SDK channel, and nothing falls back to the SDK.":
    "Windows、Python 和官方 Claude CLI；需在独立配置中登录并亲自信任工作目录。工具与 SDK 通道一样走 Harness，不回退 SDK。",
  "Claude channel": "Claude 通道",
  "Tests by others": "他人实测",
  " say that the 5-hour quota with its own name is close to that of the interactive CLI. This was not checked with this account. ":
    "称自定义标识的 5 小时额度接近交互式；本账号未验证。",
  "Anthropic has not commented": "官方未表态",
  ". There is a risk with the terms of service, and the quota can behave differently at any time. Counts from the next turn after saving.":
    "。有服务条款风险，额度行为随时可能变化。保存后，对下一回合生效。",
  "The interactive CLI offers only the tools of Harness, which still checks the rights. The tools of the CLI itself are off. You cannot send it pictures, and it has no messages into a running turn, no going back, no forks, no keeping warm and no cutting of the end. Text appears once the transcript is written, the quota comes from the status line, and the list of models is fixed. The CLI may wrap long input in pasted_content, and input that starts with / ! # or @ is refused. An old session cannot move into or out of the separate folder of this CLI. Automatic use may be limited by the terms of service, and nobody can promise that it saves quota or stays available.":
    "交互式 CLI 只开放 Harness 工具（权限仍由 Harness 校验），CLI 内置工具关闭。不能给它发图片，也不支持回合内追加、闪回、分叉、保活或尾部清理。只在转录写出后显示内容，额度取状态栏，模型列表为静态。 CLI 可能为长输入加 pasted_content 包装；以 / ! # @ 开头的输入会拒绝。切换到或离开独立 CLI 目录时，旧会话不能跨通道续接。自动化交互可能受服务条款限制，不能保证额度更省或持续可用。",
  "Advanced: technical values and switches for development": "高级：技术参数与开发开关",
  "Second stage of the cheap prefetch (development)": "省钱预取第二阶段（开发）",
  "Looks on this computer first, shows its progress and can be skipped. Off by default.":
    "本地优先、显示进度并可跳过；默认关闭",
  "Second stage of the cheap prefetch": "省钱预取第二阶段",
  "Check of the net cost (development)": "净成本门槛（开发）",
  "No search subagent starts when a price is unknown, when the main model costs no more, or when nothing would be saved.":
    "价格未知、主模型并不更贵或预计没有净收益时，不派调查子代理。",
  "Check of the net cost of a prefetch": "预取净成本门槛",
  "Confidence needed to go up": "升档置信门槛",
  "Confidence needed to go down": "降档置信门槛",
  "Protected turns after the low tier got stuck": "防滑坡保护轮数",
  "Turns counted for switching off by itself": "净收益自动关统计窗口",
  "Looks at the last N turns with prefetch.outcome. 0 = never switch off by itself, 50 by default.":
    "统计近 N 轮 prefetch.outcome（0 表示不自动关闭，默认 50）",
  "Limit for a prefetch": "预取阈值",
  "Limit for relevant files": "文件相关性阈值",
  "Time limit of the subagent": "子代理超时",
  Milliseconds: "毫秒",
  "Prices for estimating what is saved (USD per million tokens)": "净收益估算单价（USD / 百万 token）",
  "These are assumptions about costs that you can replace, not a bill. The key prefetch_prices takes the exact provider/model. Without a known price no subagent starts. Budget of a search: 6500 tokens written to the cache + 1000 output, minus 1000 tokens for adding the evidence. Replace the prices in config.json or with decision.set.":
    "这些是可覆盖的费用假设，不是账单。配置键 prefetch_prices 使用精确 provider/model；未知价格不派子代理。调查预算：6500 缓存写入 + 1000 输出；另扣 1000 token 注入费用。可在 config.json 或 decision.set 中覆盖单价。",
  "When Gemini makes the decisions, parts of the conversation, the ledger or the code may be sent with a request. Make sure that this data may go to Google before you switch it on.":
    "使用 Gemini 做决策时，可能按请求发送相关对话、账本或代码片段。开启前请确认允许将这些数据发给 Google。",
  Backend: "后端",
  "Backend for the prefetch decision": "预取分流后端",
  "Who decides before an answer whether a prefetch is needed": "回答前的预取分流由谁来判断",
  "Model of the low tier (default)": "low 档模型（默认）",
  "Gemini decision API": "Gemini 决策 API",
  "Refresh the state of the setup": "刷新配置状态",
  "Only reads the settings of the server, saves nothing": "只读取服务端当前配置，不保存",
  "{notice}. The automatic choice falls back to the saved tier, and prefetch to its normal rules. Sending works as usual.":
    "{notice}；自动选择回退到保存的基准值；预取按原规则回退，发送不受影响。",
  "Switch the decision API on again": "手动重新开启决策 API",
  "Only up, never down": "只升不降",
  "Down after {n} equal suggestions in a row": "连续 {n} 次相同建议才降档",
  "Automatic tier": "自动选档",
  "Automatic decisions": "自动决策",
  "Off by default. Counts only where a session is set to “Automatic”. After you switch it on and save, “Automatic” appears in the choice of the tier or of the effort of a session.":
    "默认关闭；仅在会话选择器设为“自动”时生效。开启并保存后，会话的档位或思考选择器里会出现“自动”项。",
  "Automatic mode": "自动模式",
  "Only the effort of the current model (default)": "仅调整当前模型思考强度（默认）",
  "Switch between the tiers low, med and high": "切换 low / med / high 档位",
  "Caution before going down": "降档保守策略",
  "With Claude and GPT subscriptions the effort of the same model can go up and down freely. Another model, or another effort on AGY and other providers, builds the cache again: there going down needs the same suggestion in two turns in a row by default. 0 means only up. Unknown models and channels without an effort of their own stay as they are. Changes happen only at the start of a turn.":
    "同一模型仅调思考时，Claude / GPT 订阅可自由升降；换模型、第三方或 AGY 改思考会重建缓存，默认连续两轮同一降档建议才采用。0 表示只升不降。未知模型或不支持独立 effort 的后端保留现状，仅在回合开始时调整。",
  "Shadow mode": "影子模式",
  "Only records the suggestions and does not change your choice. The question goes out before the same turn.":
    "只记录建议，不改变手选；在同一次回合前请求",
  "Going on by itself": "自动续跑",
  "Go on once after an early stop": "提前停止时自动续跑一次",
  "Only when the turn stopped too early and needs nothing from you.":
    "只在符合提前停止条件且不需要用户补充信息时续跑。",
  "Go on by itself after an early stop": "提前停止自动续跑",
  "Limit for going on": "续跑阈值",
  "At least 0.85": "至少 0.85",
  "Probability needed for going on": "自动续跑概率阈值",
  "Time limit for the decision at the end of a turn": "回合末决策超时",
  "Kind of prefetch": "预取方式",
  "First decides whether a prefetch is needed. If so, a cheap model searches, read only.":
    "先判断要不要预取，需要时由低价模型只读调查",
  "Without the decision API, prefetch goes another way that fits the settings and the task, or is left out.":
    "决策 API 不可用时，按当前配置和任务条件走其他预取路径，也可能跳过预取。",
  "Use the default": "恢复默认",
  "Delete {label}?": "删除 {label}？",
  "A saved key is removed from the encrypted storage of this computer. For an environment variable, the variable of the user is deleted if possible. The key stays valid at the provider.":
    "保存态密钥会从本机加密存储中移除，环境变量引用会尝试删除本机用户环境变量，不会撤销远端密钥。",
  "State of the keys": "密钥状态",
  "Keys are never shown": "不回显明文",
  "Set up": "已配置",
  "Name of the environment variable": "环境变量名",
  "Reads the Windows user variables GEMINI_API_KEY, GEMINI_API_KEY_2 and so on, and skips empty ones. The daily limits start again at midnight Pacific time.":
    "读取 Windows 用户环境变量 GEMINI_API_KEY、GEMINI_API_KEY_2 等，跳过空值。每日限额在太平洋时间零点恢复。",
  "Environment variable of the decision key": "决策密钥环境变量",
  "Or add several new keys": "或设置多个新 key",
  "One per line. They are saved encrypted and never shown again.": "每行一个，仅加密保存；保存后不回显",
  "New keys for the decision API": "决策 API 新密钥",
  "Saved keys": "已保存的密钥",
  "Key …{end}": "密钥 …{end}",
  "Delete the key …{end}": "删除密钥 …{end}",
  "Environment variables": "环境变量",
  "Environment variables as JSON (such as {example})": "环境变量 JSON（例如 {example}）",
  "Environment variable {name}": "环境变量 {name}",
  "Delete the use of the environment variable {name}": "删除环境变量引用 {name}",
  " · paused until {time}": " · 冷却至 {time}",
  "Reading the MCP settings…": "正在读取 MCP 配置…",
  "MCP cannot be managed over this connection": "当前连接不支持 MCP 管理",
  "The MCP settings could not be read: {error}": "MCP 配置读取失败：{error}",
  "The saved MCP settings cannot be read, so no MCP server was started ({reason}). When you save new ones, the old content is kept in the database.":
    "已保存的 MCP 配置读不出来，所以没有启动任何 MCP 服务器（{reason}）。保存新配置后，旧内容会另存在数据库里。",
  "Tool catalog": "工具目录",
  "Always include MCP tool definitions": "始终加载 MCP 工具定义",
  "By default MCP tools are discovered on demand. Turn this on for compatibility with eager tool loading.":
    "默认按需发现 MCP 工具。开启后恢复完整工具定义的兼容加载模式。",
  "Fingerprint of the tool catalog (checks that the cache stays valid)": "工具目录指纹（缓存稳定校验）",
  "{code} · MCP tools offered: {n}": "{code} · 已注入 {n} 个 MCP 工具",
  "Reconnect all": "全部重连",
  "Servers that are set up": "已配置服务器",
  "After changing a server, save the draft of the MCP settings with “Save” at the bottom.":
    "修改服务器参数后，用底部的「保存」提交 MCP 草稿。",
  "Add an MCP server (stdio)": "添加 stdio MCP 服务器",
  Reconnect: "重连",
  "Use the MCP server {name}": "启用 MCP 服务器 {name}",
  "Arguments, environment variables and tool filter ({n} tools loaded)": "参数、环境变量与工具过滤（{n} 个已加载工具）",
  "The program that starts the server.": "启动服务器时执行的程序。",
  Arguments: "参数",
  "One per line, or a JSON array.": "每行一个参数，或填写 JSON 数组。",
  "As a JSON object.": "以 JSON 对象填写。",
  "Allowed tools": "工具白名单",
  "Separated by commas. Empty = all tools are allowed.": "逗号分隔。留空不按白名单过滤。",
  "Blocked tools": "屏蔽工具",
  "Names of tools, separated by commas.": "用逗号分隔工具名。",
  "Time limit in seconds": "超时秒数",
  "At least 120 seconds is a good choice.": "建议至少 120 秒。",
  "Tools on offer:": "已暴露工具：",
  "Instructions of the server, in short:": "服务器 instructions 摘要：",
  "Remove the server": "移除服务器",
  "Name of the server": "服务器名",
  "Name of the server (such as mytools, without '__')": "服务器名（例如 mytools，不含 '__'）",
  "Path of the command": "命令路径",
  "Path of the command (such as node or npx)": "命令路径（例如 node 或 npx）",
  'Arguments (a JSON array such as ["server.mjs"], may be empty)': '参数（JSON 数组，例如 ["server.mjs"]，可留空）',
  "Allowed tools (optional, separated by commas, empty = all)": "可选白名单工具（逗号分隔，留空不按白名单过滤）",
  "Add to the draft": "添加到草稿",
  "Quota: wrap up and wake up": "额度收尾与自动唤醒",
  "At the limit of the 5-hour quota the work is wrapped up, at the limit of the weekly quota a handover is asked for. After wrapping up or a refusal, work goes on 90 seconds after the reset. After a failure of the provider nothing wakes up.":
    "5 小时额度达到阈值时安排收尾，周额度达到阈值时请求交接；收尾或额度被拒后，在重置 90 秒后恢复。供应商故障暂停时不唤醒。",
  "90% by default, for the 5-hour and the weekly quota alike.": "默认 90%，同时适用于 5 小时和周额度。",
  "When the quota of all accounts is used up, work goes on with an account that has credits, and uses them. Work does not pause at the limit above while the account in use has credits. Once there is quota again, it switches back. Off by default.":
    "所有账号订阅额度都用完时，改用有积分的账号继续（会消耗积分）。当前账号还有积分时，到了上面的阈值也不会暂停。订阅额度恢复后自动切回。默认关闭。",
  "No key is set up, or the decision API is not set up": "未配置 key / 决策 API 未配置",
  "The last {n} prefetches cost more than they saved (net {net}), so the decision API was switched off for prefetch":
    "近 {n} 轮预取净收益为负（净收益 {net}），已自动将决策 API 分流降级为关闭",
  "The server needs a name": "服务器名称不能为空",
  "The name of the server must not contain '__'": "服务器名称不能包含连续下划线 '__'",
  "The name of the server may only contain ASCII letters, digits, '_' and '-'":
    "服务器名称只允许 ASCII 字母、数字、'_' 或 '-'",
  "The JSON of the arguments must be an array of strings": "args JSON 必须是字符串数组",
  "env must be a JSON object": "env 必须是 JSON 对象",
  "The value of the environment variable {name} must be a string": "环境变量 {name} 的值必须是字符串",
  "There is already an MCP server '{name}'": "MCP 服务器 '{name}' 已存在",
  "The start command is missing": "启动命令不能为空",
  "The start command of the MCP server '{name}' is missing": "MCP 服务器 '{name}' 启动命令不能为空",
  "The arguments of {name} are not valid: {error}": "{name} 参数无效：{error}",
  "The environment variables of {name} are not valid: {error}": "{name} 环境变量无效：{error}",
  "Not in use": "未启用",
  "Connecting now…": "连接中…",
  "Connected · {n} tools{pid}": "已连接 · {n} 个工具{pid}",
  "Disconnected{error}": "已断开{error}",
  " ({error})": "（{error}）",
  "Connection failed{error}": "连接失败{error}",
  "Obsidian Dark": "曜石暗",
  "Ivory Light": "纸白亮",
  "Charcoal Dark": "暖炭暗",
  "Same as the system": "跟随系统",
  "Theme and color": "主题与色彩",
  "Changes show at once. “Save” at the bottom keeps them for this device.":
    "切换即可实时预览效果，点击底部“保存”后记住本设备偏好。",
  "Accent color": "强调色",
  "For main buttons, marks and the chosen entry.": "用于主按钮、高亮标签与当前选中项提示。",
  "Messages, drafts and notifications": "消息、草稿与桌面通知",
  "Kept only in this browser.": "仅保存在当前浏览器本机偏好中。",
  "Keep text drafts on this computer": "本机保存文字草稿",
  "Keeps the unsent text of the last 12 sessions in this browser for 7 days, without attachments. Switching this off or logging out deletes it.":
    "仅在此浏览器保存最近 12 个会话的输入草稿（7 天内可恢复，不存附件）；关闭或注销时自动清除。",
  "Show the time of messages": "显示消息时间",
  "Shows when each message was sent, in the time zone of this computer.": "在每条消息旁按本机时区显示发送时间。",
  "Time of messages": "消息时间",
  "Notify me when work in the background ends": "后台完成桌面通知",
  "While this tab is in the background, the browser tells you when a turn ends or fails, needs an approval, or when the quota is almost used up.":
    "标签页位于后台时，回合完成、失败、需要权限审批或订阅额度快用完时推送浏览器通知。",
  "The browser blocks notifications. Allow them in its settings for this site first.":
    "浏览器已拒绝通知权限，请在网站权限设置中允许后再开启。",
  "This browser cannot show notifications.": "当前浏览器环境不支持桌面通知。",
  "Notification at the end": "完成通知",
  "Automatic tier, going on by itself and prefetch": "智能选档、自动续跑与预取决策",
  "Changes the effort or the tier to fit each request, and goes on by itself after an early stop.":
    "按请求自动调整思考强度或模型档位，并在提前停止时按阈值自动续跑。",
  "This connection has no settings for automatic decisions.": "当前连接不提供智能决策设置。",
  "This device": "当前设备",
  "The login of this browser, its rights and the state of the connection.":
    "本浏览器的设备凭据、授权范围与实时连接状态。",
  "Device ID": "设备 ID",
  Rights: "授权范围",
  "This device has no right to manage (manage), so it cannot create pairing codes or revoke devices.":
    "当前设备没有管理（manage）权限，不能生成配对码或撤销设备。",
  experiment: "实验",
  "Works only when “Silent syntax check after writing” above is on.":
    "需先开启上方的「文件写入静默语法预检」才会生效。",
  "Counts where neither the provider nor the model has a limit of its own. A k at the end is fine, empty = 256k.":
    "未单独配置供应商或模型上限时的兜底值（支持 k 后缀，留空恢复 256k）。",
  "256k by default": "默认 256k",
  "Longest answer of a model that does not name its own limit. A k at the end is fine, empty = the standard of the system.":
    "模型未声明输出上限时的单次回复上限（支持 k 后缀，留空恢复系统默认）。",
  automatic: "自动默认",
  "Reminder before a new window (%)": "换窗软提醒阈值（%）",
  "When the context is this full, the assistant is told between two turns to get ready for a new window (10–95). Empty = the channel decides: 75% for Claude, 65% for the others.":
    "上下文用量达到该比例时在回合间隙提示准备换窗（10–95）。留空按通道自动：Claude 75%，其他通道 65%。",
  "Automatic new window (%)": "自动换窗阈值（%）",
  "When the context is this full, the ledger must be brought up to date and a new window starts (15–99, above the reminder). Empty = the channel decides: 90% for Claude, 75% for the others.":
    "上下文用量达到该比例时要求补账并触发换窗（15–99，须高于软提醒阈值）。留空按通道自动：Claude 90%，其他通道 75%。",
  "How many of the last turns keep their images in a new window or when the history is shortened, except pinned ones. 3 by default, 0 folds them all in a new window. The running window does not change, so the prompt cache stays valid.":
    "非钉住图片在换窗与历史压缩时最多保留的最近用户轮数（默认 3，0 表示换窗时全部折叠）；不会修改活跃窗口前缀以保护 KV-Cache。",
  "The small entry offers only run_code and the tool for the tier, which keeps the descriptions of the tools short. The classic set lists every tool for reading, writing and commands.":
    "精简入口只暴露 run_code 与调档工具以大幅减少工具描述开销；传统工具集逐个展开读写与命令工具。",
  "Small entry (run_code)": "精简工具入口 (run_code)",
  "Classic tools, one by one": "传统独立工具集",
  "When the low tier is stuck: a subagent of the med tier helps, or the next turn runs on the med tier.":
    "轻量档触发防滑坡保护后，选择派主力档子代理协助还是下一轮临时借用主力档。",
  "Kind of help": "防滑坡模式",
  "A subagent of the med tier helps": "派主力档子代理支援",
  "The next turn runs on the med tier": "下一轮临时借用主力档",
  "Only for this session": "当前会话单独覆盖",
  "Open a session to set here whether it may use subagents.":
    "打开或选中一个活跃会话后，可在此单独覆盖该会话的子代理开关。",
  "Subagents in this session": "当前会话允许子代理",
  "Only for this session, the global setting stays.": "只影响这个会话，不影响全局设置。",
  "Reading the settings of the session…": "正在读取会话设置…",
  "The settings of the session could not be read.": "未能读取会话设置。",
  "Show the internal feature flags (read only)": "查看内部特性标志（只读）",
  "This server cannot change the features (features.set is missing)":
    "当前服务不支持修改功能开关（features.set 不可用）",
  "No feature or setting matches “{query}”.": "未找到与「{query}」匹配的功能或选项。",
  "Seeing and changing the MCP settings needs the right to manage.": "查看和编辑 MCP 配置需要管理权限。",
  "Main model": "主模型",
  "Second model": "备选模型",
  "{icon} Add a second model": "{icon} 添加备选",
  "Remove the second model": "清除备选",
  "Shared model pool": "共享模型池",
  "Switch models on and off, and set the context window, the longest output and the cache TTL for a provider or a single model.":
    "启用或停用可用模型，并按供应商或单模型微调上下文窗口、最大输出与保活 TTL。",
  "Models of the four tiers": "四档位模型绑定",
  "Each tier has a main model and may have a second one, for this computer or only for the current project.":
    "每个档位绑定一个主模型与可选备选模型，可按本机全局或当前项目单独保存。",
  "Where it counts": "作用范围",
  "This computer (all projects)": "本机（所有项目）",
  "The current project": "当前项目",
  "Open a session of the project first": "请先打开一个项目会话",
  "This server cannot change the tiers (tier.set is missing)": "当前服务不支持修改档位（tier.set 不可用）",
  "Reading the tiers of the project…": "正在读取项目档位…",
  "The tiers of the project could not be read.": "无法读取项目档位。",
  "Default tiers of the Ultra roles": "Ultra 协作角色默认档位",
  "Saved on this computer. The models shown are those of the range chosen above. New Ultra sessions and new members use these tiers unless they name one.":
    "默认档位保存在本机，按上方选定范围预览生效模型。新建 Ultra 主会话或新成员未显式指定档位时使用此处配置。",
  "Ultra roles and their default tiers": "Ultra 角色默认档位",
  "{provider}/{model} · default effort: {effort}": "{provider}/{model} · 默认思考：{effort}",
  "No model is set for this tier": "该档位未绑定模型",
  "Ways of working": "工作模式预设",
  "Switches the tool surface and the handling of the context in one step. After saving it counts for new sessions, and for running ones that support a hot update.":
    "一键切换工具面形态与上下文优化策略；保存后对新会话及支持热更新的运行态生效。",
  "Custom mix": "自定义组合",
  "The preset “{name}” is chosen in the draft. “Save” at the bottom applies it.":
    "已在草稿中选中预设「{name}」，点击底部“保存”后生效。",
  "Do you want to set single switches, the limits for new windows, old images or keeping the cache warm?":
    "需要微调单项开关、换窗阈值、图片留存或缓存保活？",
  "Go to “Features and context”": "前往「功能与上下文」",
  "State of the server": "宿主运行状态",
  "Free disk space, the SQLite database and whether a hot update can start.":
    "实时磁盘空间、SQLite 存储与热更新就绪状态。",
  "Hot update is coming": "热切换排空中",
  "{size} free": "剩余 {size}",
  "{size} in all": "总容量 {size}",
  " · {percent}% used": " · 已用 {percent}%",
  "SQLite database": "SQLite 数据库",
  " · read pool {free}/{all}": " · 读池 {free}/{all}",
  "At work now": "活跃运行态",
  "Turns {turns} · subagents {n}": "{turns} 回合 · {n} 子代理",
  "Jobs {jobs} · services {services}": "作业 {jobs} · 守护 {services}",
  "Model providers and your own channels": "模型供应商与自定义渠道",
  "Check the connection, set environment variables or encrypted keys, and manage your own lists of models and request parameters.":
    "检测连通性、配置环境变量或加密凭据、管理手动模型列表与请求参数。",
  Presets: "预设",
  "Choose a preset for the way of working, and see the state of the disk, the database and hot updates.":
    "一键选择工作模式预设，并实时查看磁盘、数据库与热更新健康状态。",
  "Ways of working (save context / balanced / classic)": "工作模式预设（节省上下文 / 均衡 / 原生经典）",
  "preset ultra_saver balanced vanilla disk health": "preset ultra_saver balanced vanilla 预设 磁盘 健康",
  "Models and tiers": "模型与档位",
  "The shared model pool, the main and second models of the four tiers, and the default tiers of the Ultra roles.":
    "管理共享模型池、四档位主备模型绑定与 Ultra 协作角色默认档位。",
  "Shared model pool and the models of the four tiers (low / med / high / xhigh)":
    "共享模型池与四档位绑定（low / med / high / xhigh）",
  "model pool tier ultra output limit": "model pool tier ultra 模型 档位 输出上限",
  "Connect model providers, and manage logins and the credentials on this computer.":
    "连接模型供应商、管理订阅登录与本机凭据。",
  "Connections to providers, the ChatGPT login and the Claude channel": "供应商连接、ChatGPT 登录与 Claude 通道",
  "provider api key chatgpt claude account": "provider api key chatgpt claude 供应商 密钥 账户",
  "Devices and pairing": "设备与配对",
  "See the rights of this device, create pairing codes for phones and revoke paired devices.":
    "查看本设备授权状态、生成手机配对码或撤销已配对设备。",
  "QR code for pairing, rights and logging out": "设备配对二维码、授权范围与注销",
  "device pair qr logout phone": "device pair qr logout 设备 配对 注销",
  "Appearance and general": "外观与通用",
  "Try the three themes Obsidian Dark, Charcoal Dark and Ivory Light, the accent color and the settings for messages.":
    "实时预览曜石暗 / 暖炭暗 / 纸白亮三套主题、强调色与本机消息偏好。",
  "Three themes (Obsidian Dark / Charcoal Dark / Ivory Light), accent color and notifications":
    "三套主题（曜石暗 / 暖炭暗 / 纸白亮）、强调色与通知",
  "theme accent dark light charcoal color notify notification draft":
    "theme accent dark light charcoal notify draft 主题 外观 通知 草稿",
  "Features and context": "功能与上下文",
  "The context limit, limits for new windows, old images, checks, help for the low tier, subagents, keeping the cache warm and experiments.":
    "按类别微调上下文上限、换窗阈值、图片留存、安全预检、防滑坡、子代理、缓存保活与实验开关。",
  "Context limit, limits for new windows, old images and keeping the cache warm":
    "上下文上限、换窗阈值、图片留存与提示缓存保活",
  "context window handoff image_ttl_turns cache keepalive keep warm preflight check":
    "context window handoff image_ttl_turns cache keepalive 上下文 换窗 缓存 保活 预检",
  "Scheduled tasks, wrapping up and waking up with the quota, the automatic tier and going on after an early stop.":
    "统一管理定时自动化任务、订阅额度收尾唤醒、自动选档与提前停止续跑。",
  "Scheduled tasks, waking up with the quota and the automatic tier": "定时自动化任务、额度收尾唤醒与自动选档",
  "automation schedule cron interval quota decision continue tier":
    "automation schedule cron interval quota decision 定时 自动化 额度 续跑 选档",
  "Connect outside MCP servers and manage their tools.": "连接外部 MCP 服务器并管理可用工具集。",
  "Outside MCP servers and reconnecting": "外部 MCP 服务器与重连",
  "mcp server tools": "mcp server tools 服务器 工具",
  "context_window 256k context limit": "context_window 256k 上下文上限",
  "default_max_output_tokens max_output output limit": "default_max_output_tokens max_output 输出上限",
  "Limits for a new window": "换窗阈值",
  "reminder automatic handoff_soft_remind_percent handoff_force_percent":
    "软提醒 自动换窗 handoff_soft_remind_percent handoff_force_percent",
  "Turns that keep their images": "图片跨窗留存轮数",
  "image_ttl_turns images TTL": "image_ttl_turns 图片 TTL",
  "anti-slump anti_slump_mode subagent borrow": "防滑坡模式 anti_slump_mode subagent borrow",
  "cache keepalive TTL idle keep warm": "cache keepalive TTL 空闲保活",
  "Save context": "节省上下文",
  "Works with run_code as the only tool entry, sums up long conversations, folds logs and watches for loops.":
    "以 run_code 精简工具入口运行，自动压缩长对话、折叠日志并开启行为防循环保护。",
  "One tool entry": "精简工具入口",
  "Long conversations summed up": "长对话压缩",
  "Logs folded": "日志折叠",
  "Hint about loops": "防循环提醒",
  Balanced: "均衡模式",
  "Separate tools to read, write, edit and run commands. Long conversations are summed up, syntax is checked, and the low tier gets help.":
    "使用读、写、改、执行命令等独立工具，保留长对话压缩、语法预检与防滑坡保护。",
  "Separate tools": "独立工具集",
  "Syntax check": "语法预检",
  "Few interventions": "低干预",
  Classic: "原生经典模式",
  "Separate tools, no shortening of the history and no interventions. The browser, previews of screenshots and the record of the quota stay.":
    "使用独立工具并关闭各类历史压缩与行为干预，保留浏览器、截图预览与订阅额度记录。",
  "History unchanged": "原样保留历史",
  "No interventions": "零行为干预",
  "Context and new windows": "上下文与换窗",
  "Limit of the context, automatic new windows, old images and a shorter history.":
    "管理上下文窗口上限、自动换窗阈值、图片跨窗留存与历史压缩。",
  "Tools and checks": "工具面与安全预检",
  "How the tools are offered, checks of syntax and build after writing, shorter command output and the built-in browser.":
    "控制工具暴露形式、写后语法/编译预检、命令输出折叠与内置浏览器。",
  "Tiers and help": "路由与防滑坡",
  "Help when the low tier keeps failing or gets stuck, and a look at the code before the answer.":
    "在轻量档连续报错或停滞时提供自动支援与前置代码切片预取。",
  "Subagents and usage": "子代理与用量追踪",
  "Whether subagents may work, the quota of each turn, and the setting of the chosen session.":
    "控制子代理协作权限、回合额度采样，以及当前选中会话的单独覆盖。",
  Experiments: "实验功能",
  "Optional extras for certain channels or new ways of working.":
    "面向特定通道或实验性工作流的可选增强，默认保持精简稳定。",
  "New windows for long conversations": "长对话自动换窗与历史压缩",
  "When the context limit comes near, the early history is summed up into chapters and the ledger, and the work goes on in a new window.":
    "对话接近上下文上限时，自动将早期历史压缩为章节摘要与记忆账本，在全新上下文窗口中继续工作。",
  "New windows inside a turn": "回合内自动换窗",
  "A long task can get its new window between two tool calls and go on without a break. Needs the setting above.":
    "启用历史压缩后，长任务可在工具调用间隙完成换窗并无缝续跑。",
  "Fold the steps between checkpoints": "检查点回退与中间步骤折叠",
  "Where the channel supports it, the attempts between the checkpoints of finished tasks become a short summary. That saves context.":
    "在后端支持时，将已完成任务检查点之间的试错过程折叠为精简摘要，节省上下文空间。",
  "Drop old thinking after a turn": "回合结束后清掉旧的思考内容",
  "Where the channel supports it, the thinking of ended turns is not sent again. Reasons for tool calls stay optional.":
    "在后端支持时，不再把已结束的旧思考带入后续回合；工具调用理由始终选填。",
  "Drop the last thinking when idle": "空闲边界剥离尾部历史思考",
  "After a turn, old thinking at the end of the context is removed where the channel allows it, so later requests are smaller.":
    "在回合结束且通道允许时，清理上下文尾部的历史思考块以减少后续输入占用。",
  "Notes in answers go to the ledger": "正文要点自动记入账本",
  "Rules and results that an answer marks with <note> are added to the ledger, which every new window keeps. Text in code blocks is skipped.":
    "自动提取回复正文中用 <note> 标记的关键约束与结论并存入跨换窗账本，自动跳过代码块内文本。",
  "Silent syntax check after writing": "文件写入静默语法预检",
  "After changes to source files a light syntax check runs. It finds missing brackets and other syntax errors early.":
    "在批量修改源码文件后自动执行轻量语法检查，提前拦截括号不匹配或语法错误。",
  "Silent check of types and build": "二层编译与类型静默预检",
  "After the syntax check, an incremental check of types or of the build runs too (such as tsc or cargo check), so errors show up earlier.":
    "开启语法预检后，进一步在写批次后执行增量类型/编译检查（如 tsc / cargo check），更早暴露编译错误。",
  "Shorten long output of successful commands": "成功命令长输出自动折叠",
  "Long logs of commands that end with code 0 are shortened to save context. The assistant can still ask for the full output.":
    "对退出码为 0 的长命令日志进行精简折叠，减少上下文浪费；助手仍可在需要时请求完整输出。",
  "Built-in browser": "内置浏览器工具",
  "New sessions may browse and take screenshots with the built-in headless browser. The rights of existing sessions do not change.":
    "允许新建会话使用内置无头浏览器浏览与截图；不会改变已存在会话的权限。",
  "Web search": "网络搜索",
  "The assistant can search the internet and read public pages. This uses your ChatGPT account, whichever model you talk to.":
    "助手可以搜索互联网、读取公开网页。无论用哪个模型对话，都使用你的 ChatGPT 账号。",
  "Images and screenshots in the chat": "聊天内图片与截图预览",
  "Shows screenshots of the tools as small pictures in the timeline. Point at one for a preview, click to enlarge it.":
    "在对话时间线中展示工具截图缩略图，支持悬停预览与点击放大查看。",
  "Help when the low tier gets stuck": "轻量档防滑坡保护",
  "When the low tier keeps getting the same error or gets stuck, a subagent of the med tier helps, or the tier goes up for a while.":
    "当轻量档（low）连续遭遇同类报错或陷入停滞时，自动请主力档子代理支援或临时升档。",
  "Hint when there is no progress": "无进展循环软提醒",
  "When the assistant repeats similar actions without real progress, a gentle hint tells it to try something else.":
    "检测到助手反复执行相似操作却缺少实质进展时，注入温和提示引导其改变策略。",
  "Look up code before the answer": "回答前源码切片预取",
  "For questions where it helps, matching parts of the code are found first, so the main model searches less.":
    "在适合预取的问题上先自动检索相关代码片段，减少主模型反复查找文件的轮次。",
  "Allow subagents and teams": "允许派发子代理与团队协作",
  "The main session may start parallel subagents or an Ultra team. A single session can have its own setting below.":
    "允许主会话派发并行子代理或 Ultra 协作团队；也可针对单个会话在下方单独覆盖。",
  "Record the quota of each turn": "按回合记录订阅额度变化",
  "Reads the quota of the subscription before and after each turn, to follow what it costs. Use by other sessions of the same account can be included.":
    "在每次对话回合前后采样账号订阅额度，便于追踪消耗；同账号其他会话的用量也可能并入差值。",
  "Keep AGY running in the background": "AGY 后台常驻交互进程",
  "Native AGY sessions that can be reused share one interactive AGY process, so the first word comes sooner. After an error, single runs are used again.":
    "让可复用的原生 AGY 会话共用后台常驻 AGY 交互进程，缩短首字延迟，异常时自动回退单次运行。",
  "Local Gemini gateway for AGY": "AGY 本地 Gemini 原生网关",
  "AGY goes through the local gateway for native Gemini requests, which can send thinking signatures again. A failure of the gateway is shown as an error, the CLI does not take over.":
    "AGY 改走本地 Gemini 原生网关，支持重放思考签名；网关失败会直接报错，不自动回退到 CLI。",
  "Notes about mistakes": "自动记错笔记",
  "For all sessions and channels. When a tool failed and the assistant fixed and checked it, it writes a short note on how to avoid the mistake. New windows get these notes. Needs “New windows for long conversations”.":
    "全局生效（所有新旧会话、全通道通用）。助手在工具报错并自行验证修正后，自动记下简短避坑笔记，并在长对话换窗时带入新窗口；需开启「长对话自动换窗与历史压缩」。",
  "Tool for single tests after writing": "写后定向测试验证工具",
  "Gives the assistant a tool that runs chosen pytest cases after a change and compares them with the state before.":
    "向助手暴露定向 pytest 验证工具，便于在修改代码后精确验证指定用例并对比基线。",
  "Source lines with a failed command": "失败堆栈源码上下文抽取",
  "When the output of a failed command contains a stack trace that can be read, the lines around the error are added from the working directory.":
    "当命令失败输出可识别的错误堆栈时，自动附带出错行附近的工作区源码片段，减少重复读取。",
  "Tie test results to file versions": "补丁与验证证据版本绑定",
  "Checks whether a passed test still matches the files as they are now, so that an old result is not used after a change.":
    "校验定向测试通过的证据是否仍与当前文件哈希一致，防止修改文件后误用过期测试结果。",
  "Facts in command results": "工具执行事实摘要投影",
  "Adds to the results of supported commands which files changed and what was checked, and says what is unknown.":
    "在受支持的命令返回中附加客观变更文件与验证覆盖事实摘要，并显式标出未知项。",
  "Short receipts for written files": "精简文件写入回执",
  "The model gets a shorter confirmation after writing a file. The list of changes and going back stay the same.":
    "向模型返回更简短的文件写入确认信息，变更记录和回退不受影响。",
  "Hint about [object Object]": "脚本对象序列化提示",
  "When the output of run_code keeps showing [object Object], the assistant is told to use JSON.stringify.":
    "当 run_code 输出反复出现 [object Object] 时，自动提醒助手使用 JSON.stringify 输出结构化结果。",
  "Numbered notes of experience": "经验逐条编号保存",
  "What the assistant learned is kept note by note and word for word for the next window. It adds and removes notes instead of writing one paragraph again each time.":
    "换窗时的工作经验由程序逐条原样保存并编号，助手只增删，不再每次整段重写。",
  "Large texts as pictures": "大段文字画成图片",
  "The chosen models get large results and the overview of a new window as pictures, on every channel that takes images. A picture costs Claude less than half of the text, and GPT about two thirds. What is easy to misread goes along as text.":
    "所选模型在每个能收图的通道上，都以图片收到大段结果和新窗口的概要。Claude 看图的花费不到文字的一半，GPT 约为三分之二；容易看错的部分仍附文字。",
  "Models that get pictures": "使用图片的模型",
  "Compress context handoffs": "压缩上下文交接包",
  "Takes effect at the next window. Selected vision models get historical task details as pictures when cheaper. Current tasks, rules and exact file anchors stay text. Original records remain available; unsupported or uneconomical pictures fall back to text.":
    "在换窗时，选定的视觉模型可以更低成本的图片读取历史任务详情，当前任务、规则和精确文件锚点仍为文本。原始记录仍可读取，不支持或不省的图片会退回文本。",
  "Own programs as pictures": "写过的程序也画成图片",
  "With large texts as pictures, the long programs that the chosen models write are also drawn, above what they printed, before the next request reads them. On a Claude subscription this needs the context window to change within a turn.":
    "开启“大段文字画成图片”后，所选模型写的长程序也会在下一次请求读到它之前画成图片，放在运行输出的上方。Claude 订阅通道还需要开启轮内换窗。",
  "Opus 5.6 and Sonnet 5.6 read the pictures reliably, GPT-6.3 Astra a little less so. Others may mix up lines and digits, so choose them only to try it. Each model can have its own style. Roomy has more space between the lines, which GPT needs. Proportional gives each letter only the width it needs: it costs a little less, and Opus and Sonnet read it about as well as standard. Shared starts once is proportional too, and draws the start that lines in a row share only in the first of them: it saves the most in search results, and only Opus was tried with it. Condensed makes digits and marks narrow, too: it saves the most in code, and only Opus was tried with it. Compact costs as little as proportional, but Opus and GPT misread about twice as many lines. Automatic is roomy for GPT and standard for the others.":
    "Opus 5.6 和 Sonnet 5.6 读图可靠，GPT-6.3 Astra 稍差一些。其他模型可能看串行、认错数字，只建议试用时勾选。每个模型可以单独选画法：“宽松”行距更大，GPT 需要它；“比例字体”让每个字母只占自己需要的宽度，稍微便宜一点，Opus 和 Sonnet 看得和标准差不多准；“省略相同行首”在比例字体上，把连续几行相同的开头只画一次，搜索结果省得最多，目前只有 Opus 测过，建议只给 Opus 用；“窄字母”连数字和标点也画窄，代码省得最多，也只有 Opus 测过；“紧凑”价格和比例字体相近，但 Opus 和 GPT 看错的行约多一倍；“自动”是 GPT 用宽松，其他模型用标准。",
  "Style of the pictures": "图片的画法",
  "Style of the pictures for {model}": "{model} 的图片画法",
  Roomy: "宽松",
  "15% larger": "图大 15%",
  Standard: "标准",
  Proportional: "比例字体",
  "7% smaller": "图小 7%",
  "Shared starts once": "省略相同行首",
  "11% smaller": "图小 11%",
  Condensed: "窄字母",
  "24% smaller": "图小 24%",
  Compact: "紧凑",
  "8% smaller": "图小 8%",
  "text_picture_models text_picture_styles text_pictures style roomy standard proportional ditto condensed compact":
    "text_picture_models text_picture_styles text_pictures 图片 画法 宽松 标准 比例字体 省略相同行首 窄字母 紧凑",
  Lead: "组长",
  "Member for one task": "一次性成员",
  "Lasting member": "驻留成员",
  Reviewer: "审查",
};
