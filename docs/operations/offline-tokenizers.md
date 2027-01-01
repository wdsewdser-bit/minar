# Offline text tokenizers

Minar uses provider-reported usage whenever it is available. Local token counts are estimates for context presentation, not measured provider input, quota deductions, or currency costs. A correctly mapped tokenizer can count a **plain text string**; serialized tool calls, message wrappers, images, hidden thinking, and service-added tokens may still differ. Generic estimates and existing compression/rollover gates are unchanged.

| Family | Local text tokenizer | Provenance |
| --- | --- | --- |
| OpenAI GPT-4/4o/4.1/5 and mapped reasoning families | Bundled public cl100k/o200k/harmony encodings via tiktoken-rs | `open_ai_mapped`, as published in [OpenAI's tiktoken mapping](https://github.com/openai/tiktoken/blob/main/tiktoken/model.py). |
| GPT-6.2 Astra/Sol, GPT-6.3 Astra, unlisted GPT/Codex | o200k proxy | `open_ai_proxy`; no exact published mapping verified. |
| Gemini 2.0/2.5, listed Gemini 3 preview models | Google Gemma 3 SentencePiece public model; OS-independent Rust processor | `gemma3_mapped`, matching the [official Google GenAI SDK mapping](https://github.com/googleapis/python-genai/blob/main/google/genai/_local_tokenizer_loader.py). Closely related but unlisted Gemini 2.0/2.5 aliases use `gemma3_proxy`. |
| Gemini 3.1/3.5 and Gemini 4 Hydrogen/Carbon/Neon etc. | Character estimate | `heuristic`; published Gemini 3.1/3.5 mapping uses a separate [Gemma 4 tokenizer](https://huggingface.co/google/gemma-4-E4B-it/tree/main) (32.2 MB JSON, not bundled); no public mapping confirmed for current Gemini 4 variants. |
| Claude 5.6 and other Claude models | Character estimate | `heuristic`; the [legacy official Anthropic tokenizer](https://github.com/anthropics/anthropic-tokenizer-typescript) explicitly warns it is inaccurate from Claude 3 onward. [Provider count tokens](https://platform.claude.com/docs/en/build-with-claude/token-counting) and usage receipts are the authoritative current sources, not another vendor's tokenizer. |
| Other model IDs | Character estimate | `heuristic`. |

The system does not request any API credentials or download tokenizer data at runtime. The Google Gemma 3 model is bundled at the official SHA-256 `1299c11d7cf632ef3b4e11937501358ada021bbdf7c47638d13c0ee982f2e79c` and licensed under Apache-2.0. The OpenAI encoding data is included in the pinned [tiktoken-rs](https://github.com/zurawiki/tiktoken-rs) MIT dependency, derived from MIT-licensed [OpenAI tiktoken](https://github.com/openai/tiktoken). [sentencepiece-rs](https://github.com/Rayato159/sentencepiece-rs) is Apache-2.0. Attribution and license files are under `crates/context/assets/tokenizers/`.

The local session context estimate applies model-aware text counting to both its calibrated baseline and current visible message blocks. The API exposes `text_tokenizer_source` only when `source` is `local_estimated`; a provider canonical report remains unchanged and takes precedence. Tests: `cargo test -p harness-context tokenizer::tests --lib --locked`.
