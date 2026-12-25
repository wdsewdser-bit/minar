export const composer = {
  Sending: "发送中",
  "Ask again about the last message": "重试确认上一条",
  Send: "发送",
  "Stop the turn": "停止当前回合",
  "Message box": "消息输入框",
  "Interrupt: stops the output now": "插话：打断当前输出立即送达",
  "A turn is running. Your message stops the output and is delivered at once":
    "回合运行中，发送的消息会打断当前输出并立即送达",
  "Queue: after the running tool": "排队：当前工具结束后送达",
  "A turn is running. Your message is delivered after the tool that runs now":
    "回合运行中，发送的消息会在当前工具结束后送达",
  "Write a message": "输入消息",
  "Write a message. Enter sends it, Shift+Enter starts a new line": "输入消息，Enter 发送，Shift+Enter 换行",
  "Polish at any cost: several subagents review until nothing is left to improve":
    "不计成本打磨：并发子代理审查，直到收敛",
  "This server cannot send": "当前服务不支持发送",
  "Checking the model": "正在检查当前模型",
  "Ask again": "重试确认",
  "How to send while a turn runs": "运行中发送方式",
  "Delivered after the tool that runs now": "等当前工具结束后送达",
  "Stops the output and is delivered at once, running tools go on in the background":
    "打断当前输出立即送达，运行中的工具转入后台",
  Queue: "排队",
  Interrupt: "插话",
  "The server gave no usable answer about the task rules.": "服务端未提供可用的任务约束信息。",
  "The channel is not known yet, so the rules cannot be set or replaced.": "当前通道尚未确认，暂不能启用或替换约束。",
  "The chosen channel takes no task rules. Saved rules can still be read or switched off. They apply again on a channel that takes them.":
    "当前所选通道不接收任务约束。已保存的约束仍可查看或停用，切到兼容通道后才会生效。",
  "Switched off.": "已停用",
  "Saved.": "已保存",
  "Only for a main model that is reached through its API": "仅对兼容的原生 API 主模型生效",
  "Task rules{state}": "任务约束{state}",
  " · not known yet": " · 待确认",
  " · do not apply": " · 不适用",
  "Task rules of the session": "会话任务约束",
  "Yes, switch off": "确认停用",
  "Switch off": "停用约束",
  Replace: "确认替换",
  "Switch on": "确认启用",
  "From the next request on, they go only to the main model of this session, and only when it is reached directly through its API (also with a ChatGPT account). They do not go to the Claude and AGY channels, to subagents or to the requests that keep the cache warm. They are not permissions for tools.":
    "从下一次请求起，只发给本会话直接走接口的主模型（包括 ChatGPT 账号），不发给 Claude、AGY 通道，也不发给子代理和后台保活。它不是工具权限设置。",
  "Reading the task rules…": "正在读取任务约束…",
  "No task rules yet.": "尚未启用任务约束。",
  "Set by {device} · revision {revision} · ": "来源：{device}确认 · 修订 {revision} · ",
  "a managing device": "管理设备",
  "This device can only read them. To set, replace or switch them off, it needs the rights to manage and to send.":
    "当前设备只能查看；启用、替换和停用需要管理和发送权限。",
  "They can be changed only while the session is connected, idle and not archived.":
    "仅可在会话空闲、未归档且已连接时修改。",
  "Text of the rules": "约束原文",
  "{bytes} / {limit} bytes": "{bytes} / {limit} 字节",
  "Switching off only stops sending them from now on. Nothing of the session is deleted.":
    "停用只停止今后附带这条约束，不删除已有会话记录。",
  "Read again (drops the draft)": "重新读取（放弃草稿）",
  Tier: "档位",
  "Tier for this session": "会话档位",
  "Automatic (base {tier})": "自动（基准 {tier}）",
  "Not set up": "未配置",
  "Model and effort": "模型与思考",
  "Base tier of Automatic": "自动回退基准",
  "Permission mode": "权限模式",
  "While a turn runs": "运行中发送",
  "Drafts cannot be saved on this device. Check the permissions and the free space of the browser.":
    "本机草稿存储不可用，请检查浏览器权限和空间。",
  "Drafts cannot be saved on this device.": "无法使用本机草稿存储。",
  "This message cannot be put back here. Go to its session and check the text and the attachments.":
    "当前无法恢复这条消息，请切回原会话并检查正文或附件。",
  "There is a draft or a message on its way, so nothing was replaced. You can copy the text.":
    "当前有草稿或发送操作，未覆盖。可以复制原文。",
  "Back in the draft, not sent": "已恢复到草稿，未发送",
  "“Continue” was not sent: {error}": "“继续”未发出：{error}",
  "Your draft is back. It was not sent.": "已恢复本机文字草稿，未发送。",
  "Checking whether the model is signed in. The draft stays": "正在检查当前模型的登录状态，草稿会保留",
  "The last message is still on its way. Send again when the server has confirmed it":
    "上一条消息仍在发送中，请等待服务端确认后再发",
  "Not sent: there is no connection yet. Try again when it is there": "正在连接服务，当前消息未发出，请连接恢复后重试",
  "Not sent: the connection is lost. Try again when it is back": "连接已断开，当前消息未发出，请等待重连后重试",
  "Not sent: this server cannot send messages": "当前服务不支持发送消息，未发出",
  "It is not known whether the message arrived. Ask again when the connection is back. The draft stays":
    "送达未确认；连接恢复后可重试确认上一条，当前草稿会保留",
  "Waiting for the server to confirm the message (longer while the history is loading). Do not send it twice…":
    "正在等待服务端确认发送（若正在同步历史会稍候），请勿重复提交…",
  "Write a message or add an attachment first": "请输入消息或添加附件后再发送",
  "Wait for the uploads, or try the failed ones again": "请等待上传完成，或重试失败的附件",
  "The sign-in has changed, so the message was not sent. Connect again.": "登录状态已变化，消息未发出。请重新连接。",
  "The session is being created. Send when it is there.": "正在创建会话，请等待完成后再发送。",
  "The signed-in device has changed, so nothing more was sent.": "登录设备已变化，未继续发送。",
  "“{title}” was created, but the message was not sent. Go to that session, check the draft and send it.":
    "已创建「{title}」，消息未发出，请回到该会话核对草稿后发送。",
  "“{title}” was created, but an attachment could not be uploaded, so the message was not sent. Press “Try again” at the attachment, then send.":
    "已创建「{title}」，但附件上传失败，消息未发出；在附件上点“重试”后再发送。",
  "A new version is starting. The message is sent afterwards": "部署切换中，稍后自动发送",
  "It is not known whether the last message arrived. See the error": "无法确认上一条消息，请查看错误提示",
  "Not sent. See the error and try again": "发送失败，请查看错误提示后重试",
  "It is not known whether the last session was created. Choose its working directory again, or open it from the list of sessions.":
    "上次新建结果未确认，请选回原工作目录，或从会话列表打开已建会话。",
  "The server gave no session ID": "未收到会话编号",
  "The draft is longer than 32,000 characters, so it is kept only on this page.":
    "草稿超过 32,000 个字符，仅保留在当前页面。",
};
