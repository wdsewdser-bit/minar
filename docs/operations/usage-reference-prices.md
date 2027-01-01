[简体中文](../zh-CN/operations/usage-reference-prices.md)

# Usage reference prices

Catalog snapshot: 2027-01-01. These estimates measure equivalent token usage,
not actual dollars debited, remaining subscription allowance, or an invoice.
The same token count can have different prices on subscriptions, API keys,
compatible gateways, different service tiers, and negotiated contracts.

Source links (USD per million tokens, text model rates):

- [OpenAI API](https://developers.openai.com/api/docs/pricing)
- [ChatGPT/Codex credit rate card](https://help.openai.com/en/articles/12642688-chatgpt-rate-card-for-plus-pro-and-business)
- [Codex plan/speed details](https://learn.chatgpt.com/docs/pricing)
- [Anthropic prompt cache rates](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
- [Gemini API](https://aistudio.google.com/docs/pricing)
- [DeepSeek API](https://api-docs.deepseek.com/quick_start/pricing/)
- [Z.AI](https://docs.z.ai/guides/overview/pricing)
- [Kimi](https://platform.kimi.ai/docs/pricing/chat), [cache rates](https://platform.kimi.ai/docs/guide/context-caching)
- [MiniMax](https://platform.minimax.io/docs/pricing/overview)

The usage estimate uses separately reported disjoint uncached input, cache reads,
cache writes, and output. Thinking is part of reported output, not an extra charge.
An unknown model, unknown required breakdown, or unsupported service tier produces
no cost estimate, rather than zero.

- ChatGPT/Codex Standard: use short-context normalized USD reference prices.
  Cache writes, if reported separately, cost ordinary input: no cache-write or
  long-context premium. If writes were not reported by the Responses decoder,
  the uncached input already includes them. The catalog's official credit rates
  are a separate unit, not a conversion to actual money or subscription usage.
- OpenAI API Standard: when explicitly identified, use 30m/12h cache-write
  rates and the applicable long-context rate (>272,000 input tokens) for the
  specific request. Unknown non-standard tiers are not repriced.
- Claude subscription: locally normalized 5m and 1h cache writes at the same 5m
  reference price, as a usage-equivalent estimate only. Native Anthropic API
  distinguishes 5m and 1h prices. Haiku 5.5 pricing changes above 100,000 input
  tokens; request-level evidence is needed to apply that tier accurately.
- Exact known GPT/Claude model IDs on a gateway with an unknown billing profile
  still use an official model base-rate reference. GPT uses Standard short
  rates without cache-write or long-context premiums (separately reported
  writes count once at the ordinary input rate). Claude uses its known cache
  write TTLs, or the short-write reference when the TTL is absent. This is a
  comparison, not an inferred gateway tariff or subscription charge. Historical
  records with exact GPT/Claude model IDs can use the same reference.
- Exact observed Gemini, DeepSeek, Z.AI, Kimi, MiniMax model IDs may use
  the documented public model reference even through a custom gateway, rather
  than claim its tariff. Legacy records without an observed effective route
  require a known built-in provider family.
  DeepSeek uses peak reference prices, not a calendar-dependent invoice.
  Gemini rates reflect the January 1 snapshot before the January 12 cache-write
  change. MiniMax M3 reference prices are limited to <=512k input. Kimi K3.1 Pro
  can price verified 5m/1h splits; other Kimi 1h rates require further evidence.
  Tool fees, storage, regional surcharges and negotiated discounts are excluded.
- Fast/Ultrafast: the official Codex rate card distinguishes included usage
  from purchased credits/PAYG. For example Fast Astra 6.3 is 2x for both; Fast
  Terra 6.1 is 2.5x included and 2x credits; Business had a time-limited standard
  price through December 31. Ultrafast models can also have promotions.
  Historical receipts do not identify the plan, overage use, or applicable
  promotion. Non-standard tiers therefore remain unknown rather than assuming
  the API multiplier applies to a subscription.

Current reference price estimates are not historical invoice reconstruction.
Provider/model names alone do not establish who handled a request or who charged
for it. Custom compatible gateway billing is never inferred from those strings.
