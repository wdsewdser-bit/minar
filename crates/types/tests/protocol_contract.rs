//! W00 协议与核心类型契约测试（黄金夹具与不变量验证）。
//! W00 protocol and core type contract tests (golden fixtures & invariant checks).

use std::collections::HashSet;

use harness_types::backend::{
    BackendAck, BackendCommand, BackendEvent, ModelEvent, RequestCapabilities, SquashStrategy,
    ThinkingTextAvailability, TokenUsage,
};
use harness_types::errors::{RejectionCode, RejectionError, RpcErrorCode, RpcErrorPayload};
use harness_types::events::{
    BlobRef, Block, ContextActivationReason, EphemeralNotification, EventEnvelope, Message,
    NativeItem, NoteTag, PersistentEvent, PrefetchedSlice, Provenance, Role,
    PERSISTENT_EVENT_TYPES,
};
use harness_types::features::{
    tool_surface, ContextLimits, ContextThresholds, FeaturePreset, HarnessFeatures,
    HarnessFeaturesPatch, ToolSurfaceMode, HANDOFF_RESERVE_TOKENS,
};
use harness_types::ids::{
    CallId, CheckpointId, ClientInstanceId, CommandId, DeviceId, EpochId, EventId, MessageId,
    PolicyId, ProviderId, QuotaBucketId, RunId, ServerInstanceId, SessionId, StreamId,
    WorkspaceId,
};
use harness_types::rpc::{
    CommandMeta, DeviceHandshakeInfo, DeviceScope, InitializeParams, InitializeResult,
    MutationHeader, ProtocolVersion, ProtocolVersionRange, RpcMethod,
};
use harness_types::tiers::{
    ModelSelector, OverrideDuration, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const FIXTURE_RPC_ERRORS: &str = include_str!("fixtures/rpc_error_codes.json");
const FIXTURE_REJECTION_CODES: &str = include_str!("fixtures/rejection_codes.json");
const FIXTURE_FEATURES_PRESETS: &str = include_str!("fixtures/features_presets.json");
const FIXTURE_TOOL_SURFACE_COMPACT2: &str = include_str!("fixtures/tool_surface_compact_2.json");
const FIXTURE_TOOL_SURFACE_CLASSIC: &str = include_str!("fixtures/tool_surface_classic_tools.json");

fn roundtrip<T>(value: &T) -> T
where
    T: Serialize + for<'de> Deserialize<'de>,
{
    let json = serde_json::to_string(value).expect("serialize");
    serde_json::from_str(&json).expect("deserialize")
}

#[test]
fn blob_ref_blake3_hello_and_roundtrip() {
    let blob = BlobRef::from_bytes(b"hello", "text/plain");
    assert_eq!(
        blob.blake3,
        "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f"
    );
    assert_eq!(blob.blake3.len(), 64);
    assert_eq!(blob.rev_short, "ea8f163d");
    assert_eq!(blob.rev_short, &blob.blake3[0..8]);
    assert_eq!(blob.bytes, 5);
    assert_eq!(blob.media_type, "text/plain");

    let decoded = roundtrip(&blob);
    assert_eq!(decoded, blob);
}

#[test]
fn tier_thinking_duration_and_selector_roundtrip() {
    let tier_cases = [
        (Tier::Low, r#""low""#),
        (Tier::Med, r#""med""#),
        (Tier::High, r#""high""#),
        (Tier::XHigh, r#""xhigh""#),
    ];
    for (variant, expected_json) in tier_cases {
        let s = serde_json::to_string(&variant).unwrap();
        assert_eq!(s, expected_json);
        let parsed: Tier = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, variant);
    }

    let thinking_cases = [
        (ThinkingLevel::Off, r#""off""#),
        (ThinkingLevel::Low, r#""low""#),
        (ThinkingLevel::Medium, r#""medium""#),
        (ThinkingLevel::High, r#""high""#),
        (ThinkingLevel::XHigh, r#""xhigh""#),
        (ThinkingLevel::Max, r#""max""#),
    ];
    for (variant, expected_json) in thinking_cases {
        let s = serde_json::to_string(&variant).unwrap();
        assert_eq!(s, expected_json);
        let parsed: ThinkingLevel = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, variant);
    }

    let duration_cases = [
        (OverrideDuration::Once, r#""once""#),
        (OverrideDuration::Turn, r#""turn""#),
        (OverrideDuration::Pinned, r#""pinned""#),
    ];
    for (variant, expected_json) in duration_cases {
        let s = serde_json::to_string(&variant).unwrap();
        assert_eq!(s, expected_json);
        let parsed: OverrideDuration = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, variant);
    }

    let selector = ModelSelector {
        tier: Some(Tier::High),
        explicit_model: Some("claude/fable".into()),
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    assert_eq!(roundtrip(&selector), selector);

    let binding = TierBindingInfo {
        tier: Tier::Med,
        primary: TierBindingTarget {
            provider_id: ProviderId::new("agy"),
            model_id: "agy/4h".into(),
            default_thinking: ThinkingLevel::Medium,
        },
        fallback: Some(TierBindingTarget {
            provider_id: ProviderId::new("deepseek"),
            model_id: "deepseek/chat".into(),
            default_thinking: ThinkingLevel::Off,
        }),
    };
    assert_eq!(roundtrip(&binding), binding);
}

#[test]
fn features_presets_and_individual_toggles_roundtrip() {
    let presets_fixture: Value = serde_json::from_str(FIXTURE_FEATURES_PRESETS).unwrap();

    let ultra = HarnessFeatures::ultra_saver();
    let balanced = HarnessFeatures::balanced();
    let vanilla = HarnessFeatures::vanilla_classic();

    assert_ne!(ultra, balanced);
    assert_ne!(balanced, vanilla);
    assert_ne!(ultra, vanilla);

    assert_eq!(ultra.enable_thinking_tail_strip, ultra.enable_rewind_squash);
    assert_eq!(
        balanced.enable_thinking_tail_strip,
        balanced.enable_rewind_squash
    );
    assert_eq!(
        vanilla.enable_thinking_tail_strip,
        vanilla.enable_rewind_squash
    );

    assert_eq!(
        serde_json::to_value(&ultra).unwrap(),
        presets_fixture["ultra_saver"]
    );
    assert_eq!(
        serde_json::to_value(&balanced).unwrap(),
        presets_fixture["balanced"]
    );
    assert_eq!(
        serde_json::to_value(&vanilla).unwrap(),
        presets_fixture["vanilla_classic"]
    );
    let mut legacy_json = presets_fixture["balanced"].clone();
    legacy_json.as_object_mut().unwrap().remove("soft_gate");
    legacy_json.as_object_mut().unwrap().remove("enable_turn_quota");
    let omitted_soft_gate: HarnessFeatures = serde_json::from_value(legacy_json).unwrap();
    assert!(omitted_soft_gate.enable_turn_quota, "legacy settings enable turn quota by default");
    assert!(
        omitted_soft_gate.soft_gate,
        "missing soft_gate in JSON must deserialize to true"
    );

    assert_eq!(
        HarnessFeatures::from_preset(FeaturePreset::UltraSaver),
        ultra
    );
    assert_eq!(
        HarnessFeatures::from_preset(FeaturePreset::Balanced),
        balanced
    );
    assert_eq!(
        HarnessFeatures::from_preset(FeaturePreset::VanillaClassic),
        vanilla
    );
    assert_eq!(ultra.matching_preset(), Some(FeaturePreset::UltraSaver));
    assert_eq!(balanced.matching_preset(), Some(FeaturePreset::Balanced));
    assert_eq!(
        vanilla.matching_preset(),
        Some(FeaturePreset::VanillaClassic)
    );

    // 独立切换 10 个开关并校验往返与 preset 失配
    // Independently toggle all 10 feature switches and verify JSON roundtrip.
    let mut toggles: Vec<HarnessFeatures> = Vec::new();
    let mut f = ultra.clone();
    f.enable_prefetch = !f.enable_prefetch;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_rationale = !f.enable_rationale;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_rewind_squash = !f.enable_rewind_squash;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_thinking_tail_strip = !f.enable_thinking_tail_strip;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_silent_preflight = !f.enable_silent_preflight;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_skeletal_handoff = !f.enable_skeletal_handoff;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_inline_notes = !f.enable_inline_notes;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_anti_slump = !f.enable_anti_slump;
    toggles.push(f);

    let mut f = ultra.clone();
    f.enable_bash_compress = !f.enable_bash_compress;
    toggles.push(f);

    let mut f = ultra.clone();
    f.tool_surface_mode = ToolSurfaceMode::ClassicTools;
    toggles.push(f);

    let mut f = ultra.clone();
    f.agy_resident = false;
    toggles.push(f);

    let mut f = ultra.clone();
    f.agy_gateway = true;
    toggles.push(f);

    for variant in toggles {
        assert_eq!(variant.matching_preset(), None);
        assert_ne!(variant, ultra);
        let decoded = roundtrip(&variant);
        assert_eq!(decoded, variant);
    }

    assert_eq!(
        serde_json::to_string(&ToolSurfaceMode::Compact2).unwrap(),
        r#""compact_2""#
    );
    assert_eq!(
        serde_json::to_string(&ToolSurfaceMode::ClassicTools).unwrap(),
        r#""classic_tools""#
    );

    let mut patched = HarnessFeatures::vanilla_classic();
    patched.apply_patch(&HarnessFeaturesPatch {
        enable_rewind_squash: Some(true),
        enable_thinking_tail_strip: Some(true),
        tool_surface_mode: Some(ToolSurfaceMode::Compact2),
        ..Default::default()
    });
    assert!(patched.enable_rewind_squash);
    assert!(patched.enable_thinking_tail_strip);
    assert!(!patched.enable_prefetch);
    assert_eq!(patched.tool_surface_mode, ToolSurfaceMode::Compact2);
}

#[test]
fn context_limits_defaults_validation_and_effective_limit() {
    let limits = ContextLimits::default();
    assert_eq!(limits.limit_tokens, 256_000);
    assert_eq!(limits.thresholds.hint, 0.50);
    assert_eq!(limits.thresholds.urge, 0.75);
    assert_eq!(limits.thresholds.force, 0.90);
    assert_eq!(limits.cache_expiry_handoff_ratio, 0.25);
    assert_eq!(limits.agy_micro_window_ratio, None);
    assert_eq!(HANDOFF_RESERVE_TOKENS, 20_000);
    assert!(limits.validate().is_ok());
    assert_eq!(roundtrip(&limits), limits);

    // 显式开启 AGY 微窗口比例时应校验通过并可往返序列化
    let with_micro = ContextLimits {
        agy_micro_window_ratio: Some(0.10),
        ..Default::default()
    };
    assert!(with_micro.validate().is_ok());
    assert_eq!(roundtrip(&with_micro), with_micro);

    // 正常上限裁剪 / Capped by configured limit_tokens vs window headroom.
    assert_eq!(limits.effective_limit(1_000_000, 32_000), 256_000);
    assert_eq!(limits.effective_limit(200_000, 16_000), 164_000);

    // 饱和减法防止下溢 / Saturating subtraction when window < reserve + 20_000.
    assert_eq!(limits.effective_limit(10_000, 16_000), 0);
    assert_eq!(limits.effective_limit(25_000, 10_000), 0);

    // 非法阈值边界检验 / Validation rejects out-of-order or out-of-range ratios.
    let bad_cases = [
        ContextLimits {
            limit_tokens: 0,
            ..Default::default()
        },
        ContextLimits {
            thresholds: ContextThresholds {
                hint: 0.0,
                urge: 0.75,
                force: 0.90,
            },
            ..Default::default()
        },
        ContextLimits {
            thresholds: ContextThresholds {
                hint: 0.75,
                urge: 0.75,
                force: 0.90,
            },
            ..Default::default()
        },
        ContextLimits {
            thresholds: ContextThresholds {
                hint: 0.50,
                urge: 0.90,
                force: 0.90,
            },
            ..Default::default()
        },
        ContextLimits {
            thresholds: ContextThresholds {
                hint: 0.50,
                urge: 0.75,
                force: 1.0,
            },
            ..Default::default()
        },
        ContextLimits {
            thresholds: ContextThresholds {
                hint: f32::NAN,
                urge: 0.75,
                force: 0.90,
            },
            ..Default::default()
        },
        ContextLimits {
            cache_expiry_handoff_ratio: 0.0,
            ..Default::default()
        },
        ContextLimits {
            cache_expiry_handoff_ratio: 1.0,
            ..Default::default()
        },
        ContextLimits {
            agy_micro_window_ratio: Some(-0.1),
            ..Default::default()
        },
        ContextLimits {
            agy_micro_window_ratio: Some(0.0),
            ..Default::default()
        },
        ContextLimits {
            agy_micro_window_ratio: Some(1.0),
            ..Default::default()
        },
        ContextLimits {
            agy_micro_window_ratio: Some(1.2),
            ..Default::default()
        },
    ];
    for bad in bad_cases {
        assert!(bad.validate().is_err(), "expected invalid: {bad:?}");
    }
}

#[derive(Deserialize)]
struct RpcErrorFixtureRow {
    code: i32,
    name: String,
}

#[test]
fn rpc_error_codes_and_rejection_codes_unique_and_match_spec() {
    // 1.7 RPC 错误码校验
    let expected_rpc: Vec<RpcErrorFixtureRow> =
        serde_json::from_str(FIXTURE_RPC_ERRORS).expect("rpc_error_codes fixture");
    assert_eq!(RpcErrorCode::ALL.len(), 24);
    assert_eq!(RpcErrorCode::ALL.len(), expected_rpc.len());

    let mut seen_codes = HashSet::new();
    let mut seen_names = HashSet::new();
    for (variant, expected) in RpcErrorCode::ALL.iter().zip(expected_rpc.iter()) {
        assert_eq!(variant.code(), expected.code);
        assert_eq!(variant.name(), expected.name);
        assert_eq!(RpcErrorCode::from_code(expected.code), Some(*variant));
        assert!(seen_codes.insert(variant.code()), "duplicate code");
        assert!(seen_names.insert(variant.name()), "duplicate name");

        let serialized = serde_json::to_string(variant).unwrap();
        assert_eq!(serialized, format!("\"{}\"", expected.name));
        let deserialized: RpcErrorCode = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, *variant);
    }

    let rpc_err = RpcErrorPayload::new(RpcErrorCode::CommandConflict, "params mismatch");
    assert_eq!(rpc_err.code, -32009);
    assert_eq!(roundtrip(&rpc_err), rpc_err);

    // 1.8 反向拒绝码校验
    let expected_rej: Vec<String> =
        serde_json::from_str(FIXTURE_REJECTION_CODES).expect("rejection_codes fixture");
    assert_eq!(RejectionCode::ALL.len(), 11);
    assert_eq!(RejectionCode::ALL.len(), expected_rej.len());

    let mut seen_rej = HashSet::new();
    for (variant, expected) in RejectionCode::ALL.iter().zip(expected_rej.iter()) {
        assert_eq!(variant.code_name(), expected);
        assert!(seen_rej.insert(variant.code_name()), "duplicate rej name");

        let serialized = serde_json::to_string(variant).unwrap();
        assert_eq!(serialized, format!("\"{expected}\""));
        let deserialized: RejectionCode = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, *variant);
    }

    let rej_err = RejectionError::new(RejectionCode::StaleRevision, "expected ea8f163d")
        .with_detail(serde_json::json!({"current_rev_short": "1234abcd"}));
    assert_eq!(roundtrip(&rej_err), rej_err);
}

#[test]
fn tool_surface_schemas_match_golden_fixtures() {
    let expected_compact: Value = serde_json::from_str(
        &FIXTURE_TOOL_SURFACE_COMPACT2.replace("<<HOST_COMMANDS>>", harness_types::features::RUN_CODE_HOST_NOTE)
    ).unwrap();
    let expected_classic: Value = serde_json::from_str(FIXTURE_TOOL_SURFACE_CLASSIC).unwrap();

    let actual_compact = tool_surface(ToolSurfaceMode::Compact2);
    let actual_classic = tool_surface(ToolSurfaceMode::ClassicTools);

    assert_eq!(actual_compact, expected_compact);
    assert_eq!(actual_classic, expected_classic);

    let compact_names: Vec<&str> = actual_compact["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(compact_names, vec!["run_code", "effort", "subagent", "report_blocker", "report_safety_block"]);

    let classic_names: Vec<&str> = actual_classic["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        classic_names,
        vec![
            "read", "edit", "write", "grep", "bash", "subagent", "glob", "effort", "history", "report_blocker", "report_safety_block"
        ]
    );
}

#[test]
fn rpc_methods_handshake_events_message_and_backend_types() {
    // 1.3 方法清单唯一性
    let method_strs: HashSet<&str> = RpcMethod::ALL.iter().map(|m| m.as_str()).collect();
    assert_eq!(method_strs.len(), RpcMethod::ALL.len());
    assert_eq!(RpcMethod::ALL.len(), 87);
    for m in ["agy.status", "agy.add", "agy.import", "agy.submit_code", "agy.cancel_login", "agy.switch", "agy.delete", "agy.set_auto_rotate"] {
        assert!(method_strs.contains(m), "{m}");
    }
    assert!(method_strs.contains("ledger.evidence"));
    assert!(method_strs.contains("usage.receipt"));
    assert!(method_strs.contains("session.revert.preview"));
    assert!(method_strs.contains("permission.inbox"));
    assert!(method_strs.contains("session.subagents"));
    assert!(method_strs.contains("session.subagent_stop"));
    assert!(method_strs.contains("claude.channel.get"));
    assert!(method_strs.contains("claude.channel.set"));
    assert!(method_strs.contains("provider.set_context_window"));
    assert!(method_strs.contains("cache.keepalive.get"));
    assert!(method_strs.contains("cache.keepalive.set"));
    assert!(method_strs.contains("quota.automation.get"));
    assert!(method_strs.contains("quota.automation.set"));
    assert!(method_strs.contains("mcp.get"));
    assert!(method_strs.contains("mcp.set"));
    assert!(method_strs.contains("mcp.reconnect"));
    assert!(method_strs.contains("chatgpt.login"));
    for method in ["chatgpt.status","chatgpt.login","chatgpt.import","chatgpt.logout","chatgpt.add","chatgpt.switch","chatgpt.delete","chatgpt.set_auto_rotate","chatgpt.set_fast_mode"] { assert!(method_strs.contains(method)); }
    for method in ["model.set_enabled","provider.delete","decision.key.delete"] {assert!(method_strs.contains(method));}
    assert!(method_strs.contains("prefetch.skip"));
    assert!(method_strs.contains("decision.get"));
    assert!(method_strs.contains("decision.set"));
    assert!(method_strs.contains("decision.warm"));
    assert!(method_strs.contains("message.content"));
    assert!(method_strs.contains("tool.content"));

    // 1.2 握手与 MutationHeader 往返
    let init_req = InitializeParams {
        client: harness_types::rpc::ClientInfo {
            name: "web".into(),
            version: "0.2.4".into(),
        },
        protocol: ProtocolVersionRange {
            major: 1,
            min_minor: 0,
            max_minor: 0,
        },
        features: vec![
            "ephemeral_blocks_v1".into(),
            "skeletal_tower_v1".into(),
            "tier_matrix_v1".into(),
            "feature_flags_v1".into(),
        ],
        client_instance_id: ClientInstanceId::new("uuid-client"),
    };
    assert_eq!(roundtrip(&init_req), init_req);

    let init_res = InitializeResult {
        server_instance_id: ServerInstanceId::new("uuid-server"),
        protocol: ProtocolVersion { major: 1, minor: 0 },
        device: DeviceHandshakeInfo {
            id: DeviceId::new("dev-1"),
            scopes: vec![DeviceScope::Read, DeviceScope::Send, DeviceScope::Exec],
        },
        limits: serde_json::to_value(ContextLimits::default()).unwrap(),
        capabilities: serde_json::json!({"tool_surfaces": ["compact_2", "classic_tools"]}),
        log_epoch: "epoch-1".into(),
    };
    assert_eq!(roundtrip(&init_res), init_res);

    let hdr = MutationHeader {
        command: CommandMeta {
            id: CommandId::new("cmd-1"),
            created_at_ms: 1_794_614_400_000,
        },
        expected_seq: Some("42".into()),
    };
    assert_eq!(roundtrip(&hdr), hdr);

    // 3.1 Message & Block::PrefetchedContext
    let blob = BlobRef::from_bytes(b"hello", "application/json");
    let msg = Message {
        id: MessageId::new("msg-1"),
        seq: 7,
        role: Role::User,
        blocks: vec![
            Block::Text {
                text: "fix bug".into(),
            },
            Block::PrefetchedContext {
                slices: vec![PrefetchedSlice {
                    path: "crates/types/src/lib.rs".into(),
                    start_line: 1,
                    end_line: 10,
                    rev_short: blob.rev_short.clone(),
                    verbatim_lines: "1: // ok".into(),
                    reason: "entrypoint".into(),
                }],
            },
        ],
        extracted_notes: vec![NoteTag {
            kind: "decision".into(),
            task_key: Some("w00".into()),
            status: Some("done".into()),
            evidence_seq: Some(7),
            evidence_status: None,
            content: "freeze types".into(),
        }],
        skeletal_summary: "user asked to fix bug".into(),
        canonical_bytes_ref: Some(blob.clone()),
        source: Provenance::User {
            device_id: DeviceId::new("dev-1"),
        },
        is_pinned: false,
        complete: true,
        native_items: vec![NativeItem {
            backend: "claude-bridge".into(),
            kind: "uuid".into(),
            payload: serde_json::json!({"uuid": "abc"}),
        }],
    };
    assert_eq!(roundtrip(&msg), msg);

    // 1.4 持久事件信封与 37 种事件清单校验
    assert_eq!(PERSISTENT_EVENT_TYPES.len(), 37);
    let event_type_set: HashSet<&str> = PERSISTENT_EVENT_TYPES.iter().copied().collect();
    assert_eq!(event_type_set.len(), 37);

    let env = EventEnvelope {
        event_id: EventId::new("evt-1"),
        stream_id: StreamId::new("sess-1"),
        seq: "1".into(),
        gseq: "100".into(),
        event_version: 1,
        at_ms: 1_794_614_400_000,
        operation_id: None,
        run_id: Some(RunId::new("run-1")),
        event: PersistentEvent::ContextActivated {
            epoch_id: EpochId::new("ep-1"),
            reason: ContextActivationReason::Initial,
            context_spec_ref: blob,
            previous_epoch_id: None,
            tokens_freed: None,
            trigger: None,
        },
    };
    let env_val = serde_json::to_value(&env).unwrap();
    assert_eq!(env_val["type"], "context.activated");
    assert_eq!(env_val["data"]["reason"], "initial");
    assert!(env_val["data"].get("trigger").is_none(), "absent trigger must not serialize");
    assert_eq!(roundtrip(&env), env);
    let mut with_trigger = env.clone();
    if let PersistentEvent::ContextActivated { trigger, .. } = &mut with_trigger.event {
        *trigger = Some(harness_types::HandoffTrigger {
            handoff_reason: "force_threshold".into(),
            usage_tokens: Some(174_939),
            usage_source: Some("reported_canonical".into()),
            effective_limit: Some(256_000),
            idle_secs: Some(165),
        });
    }
    let trig_val = serde_json::to_value(&with_trigger).unwrap();
    assert_eq!(trig_val["data"]["trigger"]["handoff_reason"], "force_threshold");
    assert_eq!(trig_val["data"]["trigger"]["usage_tokens"], 174_939);
    assert_eq!(roundtrip(&with_trigger), with_trigger);

    let created_evt = PersistentEvent::SessionCreated {
        session_id: SessionId::new("sess-1"),
        workspace_id: WorkspaceId::new("ws-1"),
        title: "W00".into(),
        baseline_tier: Tier::Med,
        active_tier: Tier::Med,
        backend: "agy-bridge".into(),
        model: "agy/4h".into(),
        thinking: ThinkingLevel::Medium,
        features: HarnessFeatures::ultra_saver(),
        policy_id: PolicyId::new("default"),
    };
    assert_eq!(roundtrip(&created_evt), created_evt);

    let downgraded_evt = PersistentEvent::BackendCapabilityDowngraded {
        provider_id: ProviderId::new("claude"),
        model_id: "opus".into(),
        capability: "lossless_thinking_switch".into(),
        expected_cache_read: 10_000,
        actual_cache_read: 4_000,
        capability_table_version: "v1".into(),
    };
    let downgraded_val = serde_json::to_value(&downgraded_evt).unwrap();
    assert_eq!(downgraded_val["type"], "backend.capability_downgraded");
    assert_eq!(downgraded_val["data"]["provider_id"], "claude");
    assert_eq!(downgraded_val["data"]["model_id"], "opus");
    assert_eq!(downgraded_val["data"]["capability"], "lossless_thinking_switch");
    assert_eq!(downgraded_val["data"]["expected_cache_read"], 10_000);
    assert_eq!(downgraded_val["data"]["actual_cache_read"], 4_000);
    assert_eq!(downgraded_val["data"]["capability_table_version"], "v1");
    assert_eq!(roundtrip(&downgraded_evt), downgraded_evt);

    let eph = EphemeralNotification::StreamDelta {
        session_id: SessionId::new("sess-1"),
        run_id: RunId::new("run-1"),
        message_id: MessageId::new("msg-2"),
        rev: 1,
        channel: "text".into(),
        delta: "hi".into(),
    };
    assert_eq!(roundtrip(&eph), eph);

    // 3.2 backend 纯数据类型
    let caps = RequestCapabilities::default();
    assert!(!caps.lossless_thinking_switch);
    assert!(!caps.can_tail_strip_thinking);
    assert_eq!(caps.squash_strategy, SquashStrategy::NativeArrayRewind);
    assert_eq!(roundtrip(&caps), caps);

    let claude_caps = RequestCapabilities::claude_subscription();
    assert_eq!(claude_caps.cache_ttl_secs, 3600);
    assert!(!claude_caps.can_strip_thinking_in_window);
    assert!(claude_caps.can_tail_strip_thinking);
    assert!(claude_caps.rewind_available);
    assert!(!claude_caps.lossless_thinking_switch);
    assert!(claude_caps.thinking_counts_in_later_input);
    assert!(claude_caps.reports_cache_write);
    assert_eq!(claude_caps.thinking_text_available, ThinkingTextAvailability::Never);
    assert_eq!(claude_caps.squash_strategy, SquashStrategy::ResumeSessionAt);
    assert_eq!(roundtrip(&claude_caps), claude_caps);

    let agy_caps = RequestCapabilities::agy_cli();
    assert!(!agy_caps.can_strip_thinking_in_window);
    assert!(!agy_caps.can_tail_strip_thinking);
    assert!(!agy_caps.rewind_available);
    assert!(!agy_caps.reports_cache_write);
    assert!(agy_caps.thinking_counts_in_later_input);
    assert!(!agy_caps.lossless_thinking_switch);
    assert_eq!(agy_caps.cache_ttl_secs, 300);
    assert_eq!(agy_caps.min_cacheable_prefix_tokens, Some(1024));
    assert_eq!(agy_caps.thinking_text_available, ThinkingTextAvailability::BestEffort);
    assert_eq!(agy_caps.squash_strategy, SquashStrategy::MicroWindowRebuild);
    assert_eq!(roundtrip(&agy_caps), agy_caps);

    let native_caps = RequestCapabilities::native_api(300);
    assert!(native_caps.can_strip_thinking_in_window);
    assert!(!native_caps.can_tail_strip_thinking);
    assert!(native_caps.rewind_available);
    assert!(native_caps.reports_cache_write);
    assert!(!native_caps.thinking_counts_in_later_input);
    assert!(!native_caps.lossless_thinking_switch);
    assert_eq!(native_caps.cache_ttl_secs, 300);
    assert_eq!(native_caps.thinking_text_available, ThinkingTextAvailability::Always);
    assert_eq!(native_caps.squash_strategy, SquashStrategy::NativeArrayRewind);
    assert_eq!(roundtrip(&native_caps), native_caps);

    let cmd = BackendCommand::RewindTo {
        checkpoint_id: CheckpointId::new("ckpt-1"),
        backend_checkpoint_ref: Some("uuid-1".into()),
        system_squash: "summary".into(),
    };
    assert_eq!(roundtrip(&cmd), cmd);

    let ack = BackendAck {
        accepted: true,
        ack_ref: Some("ack-1".into()),
        detail: None,
    };
    assert_eq!(roundtrip(&ack), ack);

    let be = BackendEvent::Model(ModelEvent::Usage {
        usage: TokenUsage {
            input_tokens: 1000,
            output_tokens: 200,
            cache_read_tokens: 900,
            cache_write_tokens: 0,
            reasoning_tokens: Some(50),
            cache_write_known: true,
            cache_write_5m_tokens: Some(0),
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            quota_bucket_id: Some(QuotaBucketId::new("anthropic:api")),
        },
    });
    assert_eq!(roundtrip(&be), be);

    let bucket = QuotaBucketId::new("agy:gemini");
    assert_eq!(bucket.as_str(), "agy:gemini");

    let call = CallId::new("call-1");
    assert_eq!(call.to_string(), "call-1");
}
