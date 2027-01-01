<!-- source: docs/operations/usage-reference-prices.md 2ff3e9ecb001 -->

[English](../../operations/usage-reference-prices.md)

# 用量参考价格

目录快照日期：2027-01-01。这些估算衡量等价 token 用量，不是实际扣除美元、剩余订阅额度或账单。相同 token 数在订阅、API 密钥、兼容网关、不同服务档位和协商合同下可能有不同价格。

来源链接（文本模型费率，单位为每百万 token 的美元）：

- [OpenAI API](https://developers.openai.com/api/docs/pricing)
- [ChatGPT/Codex 点数费率卡](https://help.openai.com/en/articles/12642688-chatgpt-rate-card-for-plus-pro-and-business)
- [Codex 计划与速度说明](https://learn.chatgpt.com/docs/pricing)
- [Anthropic 提示缓存费率](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
- [Gemini API](https://aistudio.google.com/docs/pricing)
- [DeepSeek API](https://api-docs.deepseek.com/quick_start/pricing/)
- [Z.AI](https://docs.z.ai/guides/overview/pricing)
- [Kimi](https://platform.kimi.ai/docs/pricing/chat)，[缓存费率](https://platform.kimi.ai/docs/guide/context-caching)
- [MiniMax](https://platform.minimax.io/docs/pricing/overview)

用量估算采用分开报告且互不重叠的未缓存输入、缓存读取、缓存写入和输出。思考是报告输出的一部分，并非额外开销。未知模型、缺少必要用量细分或不支持的服务档位返回无费用估算，而不是零。

- ChatGPT/Codex 标准：使用短上下文的归一化美元参考价格。单独报告缓存写入时按普通输入计费，无缓存写入或长上下文加价。若 Responses 解码器未报告写入，未缓存输入已包含它。目录中的官方点数费率是独立单位，不转换为实际金额或订阅使用量。
- OpenAI API 标准：明确识别出该通道时，对特定请求使用 30m/12h 缓存写入费率及适用的长上下文费率（输入超过 272,000 token）。不重新计价未知非标准档位。
- Claude 订阅：仅为用量等价估算，5m 和 1h 缓存写入在本地统一使用 5m 参考价。原生 Anthropic API 区分 5m 和 1h 价格。Haiku 5.5 在输入超过 100,000 token 时费率变化；准确适用档位需要请求级证据。
- 未知计费类型的兼容网关，只要具有准确的 GPT/Claude 模型 ID，仍按官方基础参考价折算。GPT 使用标准短上下文费率，不假定缓存写入或长上下文加价，单独报告的写入按普通输入计一次。Claude 使用已知写入 TTL；缺失 TTL 时使用短写入参考价。这不是网关账单或订阅扣费。具有准确型号的历史记录也适用。
- 准确观测到的 Gemini、DeepSeek、Z.AI、Kimi、MiniMax 模型 ID，即便经过自定义网关，也可使用公开模型参考价，但不声称是网关费率。缺少真实生效路由的旧记录要求已知的内置供应商系列。DeepSeek 使用峰值参考价，而非随日历变化的实际账单。Gemini 费率反映 1 月 1 日快照，早于 1 月 12 日缓存写入变更。MiniMax M3 参考价仅适用于输入不超过 512k。Kimi K3.1 Pro 可对已核实的 5m/1h 用量细分计价，其他 Kimi 1h 费率需要更多证据。工具费用、存储、地区附加费及协商折扣不计入。
- Fast/Ultrafast：官方 Codex 费率卡区分套餐内用量与购入点数/按量付费。例如 Fast Astra 6.3 两者都是 2 倍；Fast Terra 6.1 套餐内 2.5 倍，点数 2 倍；Business 曾在 12 月 31 日前限时按标准价。Ultrafast 模型也可能有促销。历史回执不包含计划、超额使用或适用促销信息，因此非标准档位的费率保持未知，不假定 API 倍率适用于订阅。

当前参考价格估算不等于历史账单重建。仅凭供应商/模型名称不能确认处理请求或收取费用的实体，不据此推断自定义兼容网关的账单。
