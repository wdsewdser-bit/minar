//! Official reference rates, USD / million tokens, checked 2027-01-01.
//! Reference prices are not evidence of charges on a gateway or subscription.
use crate::prefetch_cost::TokenPrices;

pub const DATE: &str = "2027-01-01";
pub const OPENAI_SOURCE: &str = "https://developers.openai.com/api/docs/pricing";
pub const CODEX_SOURCE: &str =
    "https://help.openai.com/en/articles/12642688-chatgpt-rate-card-for-plus-pro-and-business";
pub const CLAUDE_SOURCE: &str = "https://platform.claude.com/docs/en/build-with-claude/prompt-caching";
pub const GEMINI_SOURCE: &str = "https://aistudio.google.com/docs/pricing";
pub const DEEPSEEK_SOURCE: &str = "https://api-docs.deepseek.com/quick_start/pricing/";
pub const GLM_SOURCE: &str = "https://docs.z.ai/guides/overview/pricing";
pub const KIMI_SOURCE: &str = "https://platform.kimi.ai/docs/pricing/chat";
pub const MINIMAX_SOURCE: &str = "https://platform.minimax.io/docs/pricing/overview";

fn rates(input: f64, read: f64, output: f64, short: f64, long: f64) -> TokenPrices {
    TokenPrices { input, output, cache_read: read, cache_write_5m: short, cache_write_1h: long }
}

/// OpenAI 30m/12h writes occupy the short/long fields here, not Anthropic TTLs.
pub fn openai(model: &str, input_tokens: u64) -> Option<TokenPrices> {
    let (input, read, output) = match model {
        "gpt-6.3-astra" | "gpt-6.2-astra" => (8., 0.4, 40.),
        "gpt-6.2-sol" | "gpt-6.1-sol" => (2., 0.1, 10.),
        "gpt-6.1-terra" => (1., 0.05, 5.),
        "gpt-6-luna" => (0.1, 0.01, 0.5),
        "gpt-6-astra" => (10., 1., 50.),
        "gpt-6-sol" => (2., 0.2, 10.),
        "gpt-5.6-sol" => (5., 0.5, 30.),
        _ => return None,
    };
    let (i, o) = if input_tokens > 272_000 { (2., 1.5) } else { (1., 1.) };
    Some(rates(input * i, read * i, output * o, input * i * 1.25, input * i * 2.5))
}

/// Rate-card credits, not USD; no write surcharge or context tier.
pub fn codex_credits(model: &str) -> Option<[f64; 3]> {
    Some(match model {
        "gpt-6.3-astra" | "gpt-6.2-astra" => [200., 10., 1000.],
        "gpt-6.2-sol" | "gpt-6.1-sol" => [50., 2.5, 250.],
        "gpt-6.1-terra" => [25., 1.25, 125.],
        "gpt-6-astra" => [250., 25., 1250.],
        "gpt-6-sol" => [50., 5., 250.],
        "gpt-6-luna" => [2.5, 0.25, 12.5],
        "gpt-5.6-sol" => [125., 12.5, 750.],
        "gpt-5.6-terra" => [50., 5., 300.],
        "gpt-5.6-luna" => [5., 0.5, 30.],
        "gpt-5.3-codex" | "gpt-5.2" => [43.75, 4.375, 350.],
        _ => return None,
    })
}

pub fn claude(model: &str, input_tokens: u64) -> Option<TokenPrices> {
    let (i, r, o) = match model {
        "claude-opus-5-6" | "claude-opus-5-5" => (4., 0.2, 20.),
        "claude-sonnet-5-6" | "claude-sonnet-5-5" => (2., 0.1, 10.),
        "claude-fable-5-2" => (8., 0.2, 40.),
        "claude-fable-5-1" => (10., 0.25, 50.),
        "claude-fable-5" => (10., 1., 50.),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" => (5., 0.5, 25.),
        "claude-sonnet-5" => (2., 0.2, 10.),
        "claude-sonnet-4-6" => (3., 0.3, 15.),
        "claude-haiku-5-5" if input_tokens > 100_000 => (0.5, 0.05, 2.5),
        "claude-haiku-5-5" => (0.1, 0.01, 0.5),
        "claude-haiku-4-5" => (1., 0.1, 5.),
        _ => return None,
    };
    Some(rates(i, r, o, i * 1.25, i * 2.))
}

/// Public text input, cache-hit, output reference prices (not any proxy's tariff).
/// DeepSeek uses peak reference rates; MiniMax M3 uses short <=512k prices.
/// Gemini 4 writes are not premium until Jan 12, 2027. Kimi TTL writes and
/// explicit cache storage/tool charges are excluded from this reference table.
pub fn other_reference(model: &str) -> Option<([f64; 3], &'static str)> {
    Some(match model {
        "gemini-4-carbon" => ([4., 0.2, 20.], GEMINI_SOURCE),
        "gemini-4-neon" => ([3., 0.15, 15.], GEMINI_SOURCE),
        "gemini-4-hydrogen" | "gemini-helium" => ([1.5, 0.075, 7.5], GEMINI_SOURCE),
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4.1-flash" => ([0.3, 0.006, 1.2], DEEPSEEK_SOURCE),
        "deepseek-v4-pro" => ([1.32, 0.044, 3.96], DEEPSEEK_SOURCE),
        "glm-5.4" | "glm-5.3" | "glm-5.2" | "glm-5.1" => ([1.4, 0.26, 4.4], GLM_SOURCE),
        "glm-5.3-flash" => ([0.15, 0.03, 0.5], GLM_SOURCE),
        "glm-5.3-flashx" => ([0.37, 0.075, 1.25], GLM_SOURCE),
        "glm-5" => ([1., 0.2, 3.2], GLM_SOURCE),
        "kimi-k3.2-flash" => ([0.3, 0.006, 1.2], KIMI_SOURCE),
        "kimi-k3.1-pro" => ([2., 0.2, 10.], KIMI_SOURCE),
        "kimi-k3.1-pro-highspeed" => ([4., 0.2, 20.], KIMI_SOURCE),
        "kimi-k3" => ([3., 0.3, 15.], KIMI_SOURCE),
        "MiniMax-M4" => ([0.8, 0.05, 3.1], MINIMAX_SOURCE),
        "MiniMax-M4-Highspeed" => ([1.6, 0.1, 6.2], MINIMAX_SOURCE),
        "MiniMax-M3.1-Flash" => ([0.15, 0.015, 0.6], MINIMAX_SOURCE),
        "MiniMax-M3" => ([0.3, 0.06, 1.2], MINIMAX_SOURCE),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reference_rates_and_unknowns() {
        assert_eq!(openai("gpt-6.3-astra", 272001).unwrap().output, 60.);
        assert_eq!(openai("gpt-6.3-astra", 272000).unwrap().cache_write_1h, 20.);
        assert_eq!(codex_credits("gpt-6.3-astra").unwrap(), [200., 10., 1000.]);
        assert_eq!(claude("claude-fable-5-2", 1).unwrap().cache_read, 0.2);
        assert_eq!(claude("claude-haiku-5-5", 100001).unwrap().input, 0.5);
        assert_eq!(other_reference("MiniMax-M4").unwrap().0, [0.8, 0.05, 3.1]);
        assert!(other_reference("glm-unknown").is_none());
        assert!(openai("gpt-unknown", 1).is_none());
    }
}
