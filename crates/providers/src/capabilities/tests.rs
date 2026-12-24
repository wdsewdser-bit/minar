use super::builtin::{default_entry_for_kind, openai_entries};
use super::claude_models::ClaudeModel;
use super::*;

#[test]
fn configured_claude_alias_requires_no_code_change() {
    let rows: Vec<ClaudeModel> = serde_json::from_str(
        r#"[{"id":"claude-new","aliases":["new"],"context":65536,"output":4096,"thinking":{"kind":"none"}}]"#,
    )
    .unwrap();
    let table = CapabilityTable::with_claude_models(&rows);
    assert_eq!(table.normalize_claude_model("new"), "claude-new");
}

#[test]
fn deepseek_models_keep_vision_on_every_kind() {
    for kind in ["anthropic", "responses", "chatgpt", "chat_completions", "deepseek"] {
        let e = default_entry_for_kind("p", kind, "deepseek-v4", None, DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS);
        assert!(e.supports_vision(), "{kind}");
    }
}

#[test]
fn the_closest_level_is_a_lower_one_before_a_higher_one_and_off_comes_last() {
    use ThinkingLevel::{High, Low, Max, Medium, Off, XHigh};
    for (levels, requested, expected) in [
        (&[Off, Low, High][..], Medium, Some(Low)),
        (&[Medium, High], Low, Some(Medium)),
        (&[Off, High], Low, Some(High)),
        (&[Low, Max], XHigh, Some(Max)),
        (&[Low, XHigh], Max, Some(XHigh)),
        (&[Low, High], Off, Some(Low)),
        (&[Off], Max, Some(Off)),
        (&[], High, None),
    ] {
        assert_eq!(closest_level(levels, requested), expected, "{requested:?} out of {levels:?}");
    }
    assert_eq!(advertised_upper_effort(&[Off, Low], Medium), None, "only the two highest levels are mapped here");
}

#[test]
fn effort_variant_folding_and_expansion_roundtrip() {
    let mut table = CapabilityTable::default();
    table.register_or_fold_provider_models(
        "custom",
        "responses",
        &["gemini-4-argon-low".into(), "gemini-4-argon-medium".into(), "gemini-4-argon-high".into()],
        &BTreeMap::new(),
        None,
    );
    let entry = table.get("custom", "gemini-4-argon").unwrap();
    assert_eq!(entry.model_id, "gemini-4-argon");
    assert_eq!(entry.supported_thinking_levels, vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High]);
    assert_eq!(table.expand_model("custom", "responses", "gemini-4-argon", ThinkingLevel::Low), "gemini-4-argon-low");
    assert_eq!(table.expand_model("custom", "responses", "gemini-4-argon", ThinkingLevel::High), "gemini-4-argon-high");
    assert!(table.get("agy", "gemini-4-argon").is_none());
    assert_eq!(
        table.expand_model("agy", "agy", "gemini-4-hydrogen", ThinkingLevel::Medium),
        "gemini-4-hydrogen-medium"
    );
}

#[test]
fn expansion_never_synthesizes_an_unadvertised_variant() {
    use ThinkingLevel::*;
    let mut table = CapabilityTable::default();
    table.register_or_fold_provider_models(
        "other",
        "responses",
        &["demo-low".into(), "demo-high".into(), "standalone-high".into()],
        &BTreeMap::new(),
        None,
    );
    assert_eq!(table.expand_model("other", "responses", "demo", High), "demo-high");
    assert_eq!(table.expand_model("other", "responses", "demo", Off), "demo-low");
    assert_eq!(table.expand_model("other", "responses", "demo-high", Low), "demo-high");
    assert_eq!(table.expand_model("other", "responses", "standalone-high", Low), "standalone-high");
    assert!(table.get("other", "demo-medium").is_none());
    assert_eq!(table.expand_model("agy", "agy", "gemini-4-hydrogen", XHigh), "gemini-4-hydrogen-high");
    assert_eq!(table.expand_model("agy", "agy", "gemini-4-hydrogen", Max), "gemini-4-hydrogen-high");
    table.register_or_fold_provider_models(
        "agy",
        "agy",
        &["gemini-demo-high".into(), "gemini-demo-xhigh".into()],
        &BTreeMap::new(),
        None,
    );
    assert_eq!(table.expand_model("agy", "agy", "gemini-demo", Max), "gemini-demo-xhigh");
    assert_eq!(table.expand_model("agy", "agy", "unlisted", High), "unlisted");
    table.apply_wire_context_window("agy", "gemini-4-hydrogen-high", 400_000);
    assert_eq!(table.context_window_for("agy", "agy", "gemini-4-hydrogen-high"), Some(400_000));
    assert_eq!(table.context_window_for("agy", "agy", "gemini-4-hydrogen-medium"), Some(256_000));
    table.apply_override(
        "agy",
        "agy",
        "gemini-4-hydrogen",
        &ModelCapabilityOverride {
            supported_thinking_levels: Some(vec![Low, XHigh]),
            default_thinking: Some(XHigh),
            ..Default::default()
        },
    );
    let row = table.get("agy", "gemini-4-hydrogen").unwrap();
    assert_eq!(row.supported_thinking_levels, vec![Low]);
    assert_eq!(row.default_thinking, Low);
}

#[test]
fn override_precedence_beats_dynamic_which_beats_builtin() {
    let mut table = CapabilityTable::default();
    assert_eq!(table.get("openai", "gpt-6.1-sol").unwrap().source, ModelCapabilitySource::Builtin);
    assert_eq!(table.get("openai", "gpt-6.1-sol").unwrap().context_window, 256_000);

    let mut dyn_map = BTreeMap::new();
    dyn_map.insert(
        "gpt-6.1-sol".to_owned(),
        DynamicModelCapabilities {
            display_name: Some("GPT-6.1 Sol Live".into()),
            context_window: Some(400_000),
            supports_vision: Some(false),
            default_cache_ttl_secs: Some(600),
            ..Default::default()
        },
    );
    table.register_or_fold_provider_models("openai", "responses", &["gpt-6.1-sol".into()], &dyn_map, None);
    let after_dyn = table.get("openai", "gpt-6.1-sol").unwrap();
    assert_eq!(after_dyn.source, ModelCapabilitySource::Dynamic);
    assert_eq!(after_dyn.context_window, 400_000);
    assert_eq!(after_dyn.display_name, "GPT-6.1 Sol Live");
    assert!(!after_dyn.supports_vision());
    assert_eq!(after_dyn.default_cache_ttl_secs(), 600);

    table.apply_override(
        "openai",
        "responses",
        "gpt-6.1-sol",
        &ModelCapabilityOverride {
            context_window: Some(1_024_000),
            supports_vision: Some(true),
            default_cache_ttl_secs: Some(3600),
            prices: Some(TokenPrices::from_io(2.0, 8.0)),
            ..Default::default()
        },
    );
    let after_ovr = table.get("openai", "gpt-6.1-sol").unwrap();
    assert_eq!(after_ovr.source, ModelCapabilitySource::Override);
    assert_eq!(after_ovr.context_window, 1_024_000);
    assert_eq!(after_ovr.display_name, "GPT-6.1 Sol Live");
    assert!(after_ovr.supports_vision());
    assert_eq!(after_ovr.default_cache_ttl_secs(), 3600);
    assert_eq!(after_ovr.prices.as_ref().unwrap().input, 2.0);
}

#[test]
fn changing_one_builtin_id_updates_openai_moyuu_and_wire_lists() {
    let mut table = CapabilityTable {
        output_defaults: OutputDefaults::default(),
        entries: openai_entries((
            "gpt-6.2-sol",
            None,
            true,
            384_000,
            32_768,
            OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true },
        ))
        .collect(),
    };
    for provider in ["openai", "moyuu"] {
        assert_eq!(table.provider_wire_models(provider), ["gpt-6.2-sol"]);
        let id = table.provider_wire_models(provider).pop().unwrap();
        let cap = table.get(provider, &id).unwrap();
        assert_eq!(cap.alias, format!("{provider}/gpt-6.2-sol"));
        assert_eq!(cap.display_name, "GPT-6.2 Sol");
        assert_eq!(cap.context_window, 384_000);
        assert_eq!(cap.default_cache_ttl_secs(), DEFAULT_NATIVE_CACHE_TTL_SECS);
        assert!(cap.supported_thinking_levels.contains(&ThinkingLevel::XHigh));
        assert!(cap.supports_vision());
    }
    let ids = table.provider_wire_models("moyuu");
    table.register_or_fold_provider_models("moyuu", "responses", &ids, &BTreeMap::new(), None);
    assert_eq!(table.expand_model("moyuu", "responses", &ids[0], ThinkingLevel::High), ids[0]);
}

#[test]
fn builtin_table_is_single_source_for_wire_models_and_prices() {
    let table = CapabilityTable::default();
    let moyuu_models = table.provider_wire_models("moyuu");
    assert!(moyuu_models.contains(&"gpt-6.1-sol".to_owned()));
    assert_eq!(table.default_prices().get("claude-bridge/claude-haiku-5-5").unwrap().input, 1.0);
    assert_eq!(table.normalize_claude_model("haiku"), "claude-haiku-5-5");
}

#[test]
fn claude_physical_windows_and_output_limits_match_official_spec() {
    let table = CapabilityTable::default();
    for model in [
        "claude-fable-5-2",
        "claude-fable-5-1",
        "claude-fable-5",
        "claude-opus-5-6",
        "claude-opus-5-5",
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-opus-4-6",
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-sonnet-5",
        "claude-sonnet-4-6",
        "claude-haiku-5-5",
    ] {
        assert_eq!(
            table.context_window_for("claude-bridge", "claude-bridge", model),
            Some(1_000_000),
            "expected 1M context_window for {model}"
        );
        assert_eq!(
            table.context_window_for("anthropic", "anthropic", model),
            Some(1_000_000),
            "expected 1M context_window via anthropic for {model}"
        );
    }
    assert_eq!(table.context_window_for("claude-bridge", "claude-bridge", "claude-haiku-4-5"), Some(200_000));
    assert_eq!(table.context_window_for("anthropic", "anthropic", "claude-haiku-4-5"), Some(200_000));

    for model in [
        "claude-fable-5-2",
        "claude-fable-5-1",
        "claude-fable-5",
        "claude-opus-5-6",
        "claude-opus-5-5",
        "claude-opus-5",
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
    ] {
        let entry = table.resolve("claude-bridge", "claude-bridge", model).unwrap();
        assert_eq!(entry.max_output_tokens, 128_000, "expected 128K max_output_tokens for {model}");
    }

    for (alias, canonical) in [
        ("fable", "claude-fable-5-2"),
        ("opus", "claude-opus-5-6"),
        ("sonnet", "claude-sonnet-5-6"),
        ("haiku", "claude-haiku-5-5"),
    ] {
        assert_eq!(table.normalize_claude_model(alias), canonical);
        assert_eq!(table.context_window_for("claude-bridge", "claude-bridge", alias), Some(1_000_000));
        let entry = table.resolve("anthropic", "anthropic", alias).unwrap();
        assert_eq!(entry.model_id, canonical);
        assert_eq!(entry.context_window, 1_000_000);
        assert_eq!(entry.max_output_tokens, 128_000);
    }
}

/// What a provider reports, or the user sets, when only the window is known.
fn window(context_window: u64) -> ModelCapabilityPatch {
    ModelCapabilityPatch { context_window: Some(context_window), ..Default::default() }
}

#[test]
fn a_reported_window_holds_for_its_level_and_a_configured_one_for_all_levels() {
    let mut table = CapabilityTable::default();
    let reported = BTreeMap::from([("demo-high".to_owned(), window(1_000)), ("demo-low".to_owned(), window(500))]);
    table.register_or_fold_provider_models(
        "mine",
        "responses",
        &["demo-low".into(), "demo-high".into()],
        &reported,
        None,
    );
    let windows = |table: &CapabilityTable| {
        ["demo", "demo-low", "demo-high"].map(|name| table.context_window_for("mine", "responses", name).unwrap())
    };
    assert_eq!(windows(&table), [500, 500, 1_000]);
    table.apply_override("mine", "responses", "demo", &window(2_000));
    assert_eq!(windows(&table), [2_000; 3]);
}

#[test]
fn a_model_known_at_another_provider_comes_without_the_names_used_there() {
    let mut table = CapabilityTable::default();
    let model = "gemini-4-hydrogen";
    table.register_or_fold_provider_models("mine", "responses", &[model.into()], &BTreeMap::new(), None);
    let [known, mine] = ["agy", "mine"].map(|provider| table.get(provider, model).unwrap());
    assert_eq!(mine.source, ModelCapabilitySource::Dynamic);
    assert_eq!(mine.context_window, known.context_window);
    assert_eq!(mine.supported_thinking_levels, known.supported_thinking_levels);
    assert_eq!(table.expand_model("mine", "responses", model, ThinkingLevel::High), model);
    assert!(mine.effort_variants.is_empty() && mine.variant_context_windows.is_empty());
}

#[test]
fn a_report_that_says_nothing_changes_nothing() {
    let mut table = CapabilityTable::default();
    let before = table.clone();
    let says_nothing = [
        ModelCapabilityPatch::default(),
        window(0),
        ModelCapabilityPatch { display_name: Some(" ".into()), ..Default::default() },
        ModelCapabilityPatch { max_output_tokens: Some(0), ..Default::default() },
        ModelCapabilityPatch { supported_thinking_levels: Some(vec![]), ..Default::default() },
        ModelCapabilityPatch { prices: Some(TokenPrices::from_io(-1.0, 1.0)), ..Default::default() },
    ];
    for patch in says_nothing {
        let reported = BTreeMap::from([("gpt-6.1-sol".to_owned(), patch)]);
        table.register_or_fold_provider_models("openai", "responses", &["gpt-6.1-sol".into()], &reported, None);
        assert!(table == before, "{reported:?}");
    }
}

fn unknown_table(default: Option<u64>) -> CapabilityTable {
    let mut table = CapabilityTable::default();
    if let Some(n) = default {
        table.set_default_max_output_tokens(n);
    }
    table.register_or_fold_provider_models(
        "custom",
        "chat_completions",
        &["@preset/dsk".into()],
        &BTreeMap::new(),
        None,
    );
    table
}

#[test]
fn unknown_model_gets_128k_output_default() {
    let table = unknown_table(None);
    let cap = table.get("custom", "@preset/dsk").unwrap();
    assert_eq!(cap.max_output_tokens, 131_072);
    assert!(table.max_output_is_default("custom", "@preset/dsk"));
}

#[test]
fn a_model_registered_again_keeps_the_general_output_limit_as_a_default() {
    let mut table = unknown_table(None);
    let again = BTreeMap::from([("@preset/dsk".to_owned(), window(64_000))]);
    table.register_or_fold_provider_models("custom", "chat_completions", &["@preset/dsk".into()], &again, None);
    assert!(table.max_output_is_default("custom", "@preset/dsk"));
}

#[test]
fn global_output_default_change_takes_effect() {
    let table = unknown_table(Some(65_536));
    assert_eq!(table.get("custom", "@preset/dsk").unwrap().max_output_tokens, 65_536);
    assert_eq!(table.default_max_output_tokens(), 65_536);
}

#[test]
fn per_model_override_beats_global_default() {
    let mut table = unknown_table(Some(65_536));
    table.apply_override(
        "custom",
        "chat_completions",
        "@preset/dsk",
        &ModelCapabilityOverride { max_output_tokens: Some(32_000), ..Default::default() },
    );
    assert_eq!(table.get("custom", "@preset/dsk").unwrap().max_output_tokens, 32_000);
    assert!(!table.max_output_is_default("custom", "@preset/dsk"));
}

#[test]
fn known_and_dynamic_models_ignore_global_default() {
    let mut table = CapabilityTable::default();
    table.set_default_max_output_tokens(999_999);
    let known = table.entries().iter().find(|e| e.provider_id.as_str() == "openai").cloned();
    let mut dynamic = BTreeMap::new();
    dynamic.insert(
        "dyn-model".to_owned(),
        DynamicModelCapabilities { max_output_tokens: Some(4_096), ..Default::default() },
    );
    table.register_or_fold_provider_models("custom", "chat_completions", &["dyn-model".into()], &dynamic, None);
    assert_eq!(table.get("custom", "dyn-model").unwrap().max_output_tokens, 4_096);
    assert!(!table.max_output_is_default("custom", "dyn-model"));
    if let Some(k) = known {
        let cap = table.get("openai", &k.model_id).unwrap();
        assert_eq!(cap.max_output_tokens, k.max_output_tokens);
        assert!(!table.max_output_is_default("openai", &k.model_id));
    }
}
