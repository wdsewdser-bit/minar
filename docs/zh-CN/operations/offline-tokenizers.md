<!-- source: docs/operations/offline-tokenizers.md 67685aab6685 -->

[English](../../operations/offline-tokenizers.md)

# 离线文本分词器

Minar 优先使用供应商报告的实际用量。离线计数用于显示上下文估算，并不是供应商实测的输入、额度扣减或货币成本。正确映射的分词器可以精确计算<strong>纯文本字符串</strong>；序列化工具调用、消息封装、图片、隐藏思考及服务端追加的 token 仍可能不同。通用估算及现有压缩/换窗条件保持不变。

| 模型系列 | 本地文本分词器 | 来源 |
| --- | --- | --- |
| OpenAI GPT-4/4o/4.1/5 及已映射的推理系列 | 通过 tiktoken-rs 内置公开的 cl100k/o200k/harmony 编码 | `open_ai_mapped`，遵循 [OpenAI 的 tiktoken 映射](https://github.com/openai/tiktoken/blob/main/tiktoken/model.py)。 |
| GPT-6.2 Astra/Sol、GPT-6.3 Astra、未列出的 GPT/Codex | o200k 代理 | `open_ai_proxy`；未核实精确公开映射。 |
| Gemini 2.0/2.5、已列出的 Gemini 3 预览模型 | Google Gemma 3 公开 SentencePiece 模型；跨系统 Rust 处理器 | `gemma3_mapped`，匹配 [Google 官方 GenAI SDK 映射](https://github.com/googleapis/python-genai/blob/main/google/genai/_local_tokenizer_loader.py)。近似但未列出的 Gemini 2.0/2.5 别名用 `gemma3_proxy`。 |
| Gemini 3.1/3.5 及 Gemini 4 Hydrogen/Carbon/Neon 等 | 按字符估算 | `heuristic`；公开的 Gemini 3.1/3.5 映射使用独立的 [Gemma 4 分词器](https://huggingface.co/google/gemma-4-E4B-it/tree/main)（32.2 MB JSON，未内置）；未确认当前 Gemini 4 变体的公开映射。 |
| 已知 Claude 注册表模型，包括 Opus/Sonnet 5.6 | 内置非官方 [ctok-rs 0.1.3](https://github.com/StevenTran0410/ctok-rs)，它是 [ctok 1.4.0](https://github.com/sanderland/ctok) 的 Rust 移植，显式选择重建模型系列 | `claude_reconstructed`；并非 Anthropic 分词器或官方 API 计数。不将所宣称的映射扩展到未知未来模型。 |
| 其他 Claude 模型 ID | 按字符估算 | `heuristic`。[旧版官方 Anthropic 分词器](https://github.com/anthropics/anthropic-tokenizer-typescript) 提示它从 Claude 3 开始不准确。[供应商计数接口](https://platform.claude.com/docs/en/build-with-claude/token-counting) 及真实用量仍为权威依据。 |
| 其他模型 ID | 按字符估算 | `heuristic`。 |

系统在运行时不请求任何 API 凭证，也不下载分词器数据。内置 Google Gemma 3 模型的官方 SHA-256 是 `1299c11d7cf632ef3b4e11937501358ada021bbdf7c47638d13c0ee982f2e79c`，使用 Apache-2.0 许可证。OpenAI 编码数据由固定版本的 [tiktoken-rs](https://github.com/zurawiki/tiktoken-rs) MIT 依赖内置，源于 MIT 授权的 [OpenAI tiktoken](https://github.com/openai/tiktoken)。[sentencepiece-rs](https://github.com/Rayato159/sentencepiece-rs) 使用 Apache-2.0 许可证。ctok Rust 移植及上游词表/重建方式采用 MIT 许可证，已附两份许可证正文。运行时使用内置资源并检查词表 SHA-256 固定值，无需 Python 依赖或网络调用。归属及许可证文件位于 `crates/context/assets/tokenizers/`。

本地会话上下文估算对校准后的基线和当前可见消息块应用模型相关文本计数。API 仅在 `source` 为 `local_estimated` 时暴露 `text_tokenizer_source`，供应商权威报告保持不变并具有优先权。测试：`cargo test -p harness-context tokenizer::tests --lib --locked`。

## Claude 离线精度验证

ctok 重建算法将一个输入视为一条用户消息，含空消息封装成本。Minar 从每个原始内容计数扣除该成本，再为每条估算消息应用一次重建封装。工具定义、思考序列化、系统注入、图片及供应商追加 token 仍为估算。当前 Claude 模型没有权威公开的离线词表。

针对真实日志中明确完成的纯文本输出进行本地审计，扩大后的样本包括 100 条 Opus 5.6 和 19 条 Sonnet 5.6 响应。与供应商报告的输出对比，平均绝对百分比误差分别为 0.41% 和 0.46%，此前字符估算为 24.65% 和 27.26%。在较小的独立子集中，Rust 移植复现了上游 Python 在全部 27 个 Opus 和 4 个 Sonnet 样本及全部 36 个公开 Unicode 测试用例上的计数。输出一致并不证明输入计数精确：扩大后的样本中混合文本/纯工具输入增量（21 个 Opus，5 个 Sonnet）使用约每条消息四 token 封装，仍有 8.16% 和 18.18% 误差。本仓库不包含任何私有样本文本。

要进行无需调用模型的本地诊断，构建运行 `cargo run -p harness-context --example tokenizer_count --locked`，标准输入为 `[model, text]` 对组成的 JSON 数组。它仅输出计数与来源，例如 `[["claude-opus-5-6","hello, world"]]`，不计算供应商提示词或账单。
