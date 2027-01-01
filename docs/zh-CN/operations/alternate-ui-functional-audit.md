<!-- source: docs/operations/alternate-ui-functional-audit.md 63a3e07f3644 -->

[English](../../operations/alternate-ui-functional-audit.md)

# 备用 WebUI 功能审计

> 这是首次导入时的历史记录，不代表当前备用 UI。后续集成已在备用界面内恢复共享原版设置、原生模型与账号控件、账本分组和聊天偏好，见[当前集成说明](../../../web-alt/INTEGRATION.md)。

## 范围与决定

比较了 `web/src` 的原版 SolidJS 前端与 `web-alt/src` 的导入版 Minar UI v1.0.2 源码（包括初步集成修复）。导入版是独立的控制器和视图实现，并不是原前端的皮肤。两套源码完整扫描出的 62 个不同的字面 RPC `call` / `mutate` 方法相同。这不代表功能对等：一些共享协议方法及控制器功能没有对应的界面控件，另一些控件改变了语义。

可直接计数的是高级功能开关：原版 `FEATURE_FLAGS_META` 有 30 个不同的键，备用版 `FEATURE_TOGGLES` 暴露 7 个。该类别有 **23 / 30（76.7%）缺失**。这个比例不是整个产品功能的缺失率。模型、供应商和历史记录的不足独立于这 23 个开关。

生产环境建议使用原版前端与可选 Claude/ChatGPT 皮肤（`Appearance and general → Interface style`）。皮肤保留原版组件、控制器、RPC 路径、存储、草稿、账本分组和控件。原外观仍可选且为默认。独立的 `web-alt/` 前端属于实验版本，不保证功能对等。

## 功能退步与部分实现

| 领域 | 原版行为 | 导入版行为 | 影响 / 原版皮肤 |
| --- | --- | --- | --- |
| 可用模型 | 支持供应商分组展开、搜索、批量启停、选中档位保护、图像徽标、单模型上下文和输出限制及供应商限制。`ModelPool.tsx`、`ModelPoolGroup.tsx` | `BasicSections.tsx` 是平铺的模型切换列表，没有供应商折叠、批量操作或限制编辑。 | 高：原版模型池行为全部保留。 |
| 模型档位 | 主模型及备用模型、机器或项目范围、默认思考档、Ultra 角色设置、选择和验证；切换部分时保留草稿。`ModelsSection.tsx` | 仅有主模型、思考强度与 Ultra 默认值，没有备用模型或项目范围。 | 高：保留原版档位编辑器。 |
| 自定义模型及供应商编辑 | 编辑已有供应商、仅写入的直接密钥或环境密钥、模型发现开关、手填模型 ID、共享及单模型 JSON 请求参数、验证。`ProviderList`、`ProviderForm`、`providerDraft` | 新增 ID、地址、直接密钥和协议，重新检查、删除；新增时提交空自定义模型列表，缺少完整的既有供应商编辑器。 | 高：保留原版供应商表单。 |
| 删除供应商 | 使用中的引用及明确二次确认；忙时拒绝；不会自动回退。`ProviderDeletion.tsx` | 直接以 force=false 调用删除，无等效的二次确认流程。 | 高：保留原版保护。 |
| 多订阅账号 | ChatGPT 和 AGY 登录面板、账号列表及当前账号、重新登录、导入、切换、删除、冷却和自动轮换。`ChatGptLogin.tsx`、`AgyLogin.tsx`、`AccountPool.tsx` | 尽管控制器有通用方法，没有呈现账号池管理面板；Claude 通道选择器本身不提供这些选项。 | 高：保留原版账号面板与轮换。 |
| 高级功能开关 | 分组展示 30 个独立开关。`featureMeta.ts` | 暴露 7 个，剩余 23 个缺失（见下）。 | 高：保留全部原版开关。 |
| 上下文控件 | 全局窗口和输出、手动与自动交接比例、图片 TTL、按模型选择绘制样式、工具界面、抗退化模式、会话级子代理覆盖。`FeaturesSection.tsx` | 全局窗口、输出和基本默认图片样式，没有完整阈值、TTL、模型定向、工具界面及覆盖设置。 | 高：保留原版设置。 |
| 缓存保活 | 全局设置（间隔、请求限额、前缀下限、失败及额度条件）及供应商/模型专属寿命、间隔与次数。`CacheKeepaliveCard`、`ModelPoolGroup` | 只有基本开关。 | 高：保留全部原版设置。 |
| 额度自动化 | 启用、已用额度阈值、点数回退。`QuotaAutomationCard` | 启用及点数回退，省略阈值编辑器。 | 中：保留原版阈值。 |
| 决策自动化 | 模式、谨慎程度、影子模式、停止后继续的置信度与超时、预取后端/状态/阈值、第二阶段、成本检查、文件限制、子代理超时和计价、密钥。`DecisionCard`、`DecisionAdvanced`、`DecisionKeys` | 基本自动档位、模式、预取、提前停止开关；大量决策配置缺失。 | 高：保留原版决策设置。 |
| 定时自动化 | 自动化设置中的完整 `AutomationsCard`，包含工作区及模型路由。 | 有独立自动化页签，但设置页的完整工作流入口缺失。 | 部分：保留原版部分。 |
| MCP 服务器设置 | 服务器环境、允许/禁止工具、超时、启停、编辑、删除、重连及运行时目录。`McpCard`、`McpServerForm`、`McpServerCard` | 基本新增名称、命令、参数与重连；集成添加了完整加载开关，没有完整编辑表单或工具及环境控件。 | 高：保留原版 MCP 设置。 |
| 全局设置状态 | 跨部分持久化本地草稿；统一保存/放弃并显示部分失败结果；未保存时提示。`Settings.tsx` | 单独保存路径、简单立即生效的开关；不等同于跨部分事务模型。 | 高：保留原版保存栏及草稿。 |
| 账本（用户反馈） | 按任务 ID 分组，将已完成任务合为一个折叠组，每个任务历史可折叠，散记独立，固定及证据记录。`LedgerTasks.tsx`、`LedgerTaskCard.tsx`、`ledgerView.ts` | 单一 `For` 遍历原始 `ledgerNotes()`，归档标签只是元数据和状态逻辑，不是原版分组与折叠历史。 | 高：原版账本和分组不变。 |
| 运行及用量详情 | 原版回执与诊断组件、单次响应成本及轮次详情，原版新增累计用量。 | 有备用回执弹窗和会话累计用量卡，但不具备原版所有诊断视图语义及控件。 | 部分：原版组件不变。 |
| 子代理 | 原生子会话投影、团队卡、按档位和保活分组的团队用量、轮次及生命周期视图。`TeamCards.tsx`、`SubagentList.tsx` | 基本子代理详情、团队卡、思考档标签；不呈现原版 `TeamUsage` 的档位/保活回执细分。 | 部分：原版子代理组件保留。 |
| 会话、时间线、权限、差异 | 原版会话、历史、回退、附件、审批、检查器、工具及轮次组件和测试。 | 基本流程通过此前模拟端到端 E2E 测试（认证、发送、流式、停止、审批、差异、壁纸、数学），但不能证明所有路径的控件覆盖及行为相同。 | 部分，未穷尽审计：保留原版实现而不重建。 |

## 23 个缺失功能开关

对比原版 `FEATURE_FLAGS_META` 和备用版 `FEATURE_TOGGLES` 的精确键名（当前导入集成版，而非原始压缩包）：

```
enable_in_turn_handoff
enable_rewind_squash
enable_rationale
enable_thinking_tail_strip
enable_inline_notes
enable_silent_preflight
enable_tier2_preflight
enable_browser
enable_web_search
enable_chat_image_preview
enable_anti_slump
soft_gate
enable_prefetch
agy_resident
agy_gateway
enable_mistake_notes
targeted_verify
trace_bundling
proof_carrying_patch
receipt_facts
compact_edit_ack
object_object_hint
numbered_experience
```

备用版暴露的七项是骨架交接、Bash 输出压缩、文字图片、程序图片、交接图片、子代理及轮次额度。

## 验证范围

此方案增加一个可选外观偏好，而不是新的前端控制器。备用实现中的组件不会替换原版模型池、供应商、账号、账本、设置、会话或运行界面。回归测试使用模拟数据覆盖原版模型池、自定义供应商提交、两种账号轮换控件、外观预览/放弃/保存以及账本已完成任务折叠。配色、字体、圆角及面板间距改编自 MIT 授权的配色方案。本审计或皮肤测试不改变后端供应商/账号配置或真实用户会话内容。

## 备用版独有外观附加项

首版原版皮肤移植了配色、字体、圆角几何和间距；尚未移植备用版自定义颜色编辑器、任意主题 JSON 导入导出、IndexedDB 壁纸及模糊和焦点控件、可选衬线字体、KaTeX 渲染器或备用状态栏布局。这些属于备用实验的新增可选功能，并非原版皮肤移除的功能。应逐项独立集成到原版并测试，而不是替换原版组件。
