[简体中文](../zh-CN/operations/offline-tokenizers.md)

# Offline text tokenizers

Minar uses provider-reported usage whenever it is available. Local token counts are estimates for context presentation, not measured provider input, quota deductions, or currency costs. A correctly mapped tokenizer can count a **plain text string**; serialized tool calls, message wrappers, images, hidden thinking, and service-added tokens may still differ. Generic estimates and existing compression/rollover gates are unchanged.

| Family | Local text tokenizer | Provenance |
| --- | --- | --- |
| OpenAI GPT-4/4o/4.1/5 and mapped reasoning families | Bundled public cl100k/o200k/harmony encodings via tiktoken-rs | `open_ai_mapped`, as published in [OpenAI's tiktoken mapping](https://github.com/openai/tiktoken/blob/main/tiktoken/model.py). |
| GPT-6.2 Astra/Sol, GPT-6.3 Astra, unlisted GPT/Codex | o200k proxy | `open_ai_proxy`; no exact published mapping verified. |
| Gemini 2.0/2.5, listed Gemini 3 preview models | Google Gemma 3 SentencePiece public model; OS-independent Rust processor | `gemma3_mapped`, matching the [official Google GenAI SDK mapping](https://github.com/googleapis/python-genai/blob/main/google/genai/_local_tokenizer_loader.py). Closely related but unlisted Gemini 2.0/2.5 aliases use `gemma3_proxy`. |
| Gemini 3.1/3.5 and Gemini 4 Hydrogen/Carbon/Neon etc. | Character estimate | `heuristic`; published Gemini 3.1/3.5 mapping uses a separate [Gemma 4 tokenizer](https://huggingface.co/google/gemma-4-E4B-it/tree/main) (32.2 MB JSON, not bundled); no public mapping confirmed for current Gemini 4 variants. |
| Known Claude registry models, including Opus/Sonnet 5.6 | Bundled unofficial [ctok-rs 0.1.3](https://github.com/StevenTran0410/ctok-rs) port of [ctok 1.4.0](https://github.com/sanderland/ctok), with explicit reconstruction family selection | `claude_reconstructed`; not Anthropic's tokenizer, not an official API count. Claimed model mapping is not extended to unknown future variants. |
| Other Claude model IDs | Character estimate | `heuristic`. The [legacy official Anthropic tokenizer](https://github.com/anthropics/anthropic-tokenizer-typescript) warns it is inaccurate from Claude 3 onward. [Provider count tokens](https://platform.claude.com/docs/en/build-with-claude/token-counting) and actual usage remain authoritative. |
| Other model IDs | Character estimate | `heuristic`. |

The system does not request any API credentials or download tokenizer data at runtime. The Google Gemma 3 model is bundled at the official SHA-256 `1299c11d7cf632ef3b4e11937501358ada021bbdf7c47638d13c0ee982f2e79c` and licensed under Apache-2.0. The OpenAI encoding data is included in the pinned [tiktoken-rs](https://github.com/zurawiki/tiktoken-rs) MIT dependency, derived from MIT-licensed [OpenAI tiktoken](https://github.com/openai/tiktoken). [sentencepiece-rs](https://github.com/Rayato159/sentencepiece-rs) is Apache-2.0. The ctok Rust port and its upstream vocabulary/reconstruction are MIT-licensed; both license texts are included. At runtime it uses embedded resources and checks vocabulary SHA-256 pins; no Python dependency or network calls are needed. Attribution and license files are under `crates/context/assets/tokenizers/`.

The local session context estimate applies model-aware text counting to both its calibrated baseline and current visible message blocks. The API exposes `text_tokenizer_source` only when `source` is `local_estimated`; a provider canonical report remains unchanged and takes precedence. Tests: `cargo test -p harness-context tokenizer::tests --lib --locked`.


## Claude offline accuracy check

The ctok reconstruction counts an input as one user message, including an empty-message framing cost. Minar subtracts that cost from each raw content count and applies the reconstructed frame once per estimated message. Tool-schema and reasoning serialization, system injection, images and provider-added tokens remain estimates. Current Claude models lack an authoritative published offline vocabulary.

On a local audit of actual logged text-only responses with explicit completion, the expanded sample contained 100 Opus 5.6 and 19 Sonnet 5.6 responses. Mean absolute percentage error against provider-reported output was 0.41% and 0.46%, respectively, vs. 24.65% and 27.26% for the old character heuristic. On a smaller independent subset, the Rust port reproduced upstream Python counts for all 27 Opus and 4 Sonnet samples and all 36 public Unicode test cases. Output agreement does not establish exact input counts: mixed text/tool-only input deltas in the expanded sample (21 Opus, 5 Sonnet), using an approximate four-token frame per message, still had 8.16% and 18.18% error. No private sample text is included in this repository.

For a local diagnostic without any model calls, build/run `cargo run -p harness-context --example tokenizer_count --locked` with a JSON array of `[model, text]` pairs on stdin. It emits only counts and source labels; for example `[["claude-opus-5-6","hello, world"]]`. It does not compute a provider prompt or bill.
