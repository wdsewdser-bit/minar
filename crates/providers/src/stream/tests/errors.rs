use super::*;

#[test]
fn a_full_context_is_not_blamed_on_the_output_cap() {
    for upstream in [
            "input length and `max_tokens` exceed context limit: 188240 + 21333 > 200000, decrease input length or `max_tokens` and try again",
            "prompt is too long: 208310 tokens > 200000 maximum",
            "This model's maximum context length is 128000 tokens. However, you requested 140000 tokens (120000 in the messages, 20000 in the completion).",
            "Your input exceeds the context window of this model. Please adjust your input and try again.",
            "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
        ] {
            let body = serde_json::json!({"error": {"message": upstream}}).to_string();
            let (rejected, retryable, _) =
                classify_http_failure(HttpStatusFailure { status: 400, retry_after_ms: None, body });
            assert!(!retryable);
            for error in [rejected, classify_inband_error(&Value::Null, upstream.into())] {
                let ProviderError::Protocol { message } = error else { panic!("{error:?}") };
                assert!(message.contains("context window") && !message.contains("output limit"), "{message}");
                assert!(message.contains(&upstream[..40]), "{message}");
            }
        }
}

#[test]
fn a_too_large_output_cap_names_the_setting_to_change() {
    let (error, retryable, _) = classify_http_failure(HttpStatusFailure {
        status: 400,
        retry_after_ms: None,
        body: r#"{"error":{"message":"max_tokens: 131072 > 65536, which is the maximum allowed"}}"#.into(),
    });
    assert!(!retryable);
    assert!(
        matches!(error, ProviderError::Protocol { message } if message.contains("output limit") && message.contains("131072"))
    );
    let (plain, _, _) =
        classify_http_failure(HttpStatusFailure { status: 400, retry_after_ms: None, body: "bad tools".into() });
    assert!(matches!(plain, ProviderError::Protocol { message } if message.contains("client error")));
}

#[test]
fn a_rate_limit_keeps_the_text_and_the_wait_of_the_upstream() {
    let detail = "Quota exceeded; resets at 16:30 UTC";
    let (error, retryable, delay) =
        classify_http_failure(HttpStatusFailure { status: 429, retry_after_ms: Some(1000), body: detail.into() });
    assert!(retryable);
    assert_eq!(delay, Some(1000));
    assert!(matches!(error, ProviderError::RateLimited { message, .. } if message.contains(detail)));
}

#[test]
fn an_empty_balance_is_not_a_credential_error() {
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 403,
        retry_after_ms: Some(1200),
        body: r#"{"error":{"code":"insufficient_user_quota","message":"account balance insufficient"}}"#.into(),
    });
    assert!(!retryable);
    assert_eq!(delay, None);
    assert!(
        matches!(error, ProviderError::RateLimited { message, retry_after_ms: None } if message.contains("account balance exhausted"))
    );
    let (error, _, _) = classify_http_failure(HttpStatusFailure {
        status: 401,
        retry_after_ms: None,
        body: r#"{"error":{"code":"invalid_api_key"}}"#.into(),
    });
    assert!(matches!(error, ProviderError::AuthRequired { .. }));
}

#[test]
fn an_overload_is_tried_again_and_a_used_up_quota_is_not() {
    for status in [429, 503, 529] {
        let body = format!(r#"{{"error":{{"message":"{}","type":"overloaded_error"}}}}"#, "x".repeat(450));
        let (error, retryable, delay) =
            classify_http_failure(HttpStatusFailure { status, retry_after_ms: Some(1200), body });
        assert!(retryable);
        assert_eq!(delay, Some(1200));
        assert!(
            matches!(error, ProviderError::Transport { message, retryable: true } if message.contains("overloaded_error"))
        );
    }
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 429,
        retry_after_ms: Some(1200),
        body: r#"{"error":{"code":"insufficient_quota"}}"#.into(),
    });
    assert!(!retryable);
    assert_eq!(delay, None);
    assert!(
        matches!(error, ProviderError::RateLimited { message, retry_after_ms: None } if message.contains("insufficient_quota"))
    );
}

#[test]
fn a_client_error_that_quotes_an_overload_stays_a_client_error() {
    let (err, retryable, _) = classify_http_failure(HttpStatusFailure {
        status: 400,
        retry_after_ms: Some(1000),
        body: r#"{"error":{"message":"echoed overloaded_error in prompt"}}"#.into(),
    });
    assert!(!retryable);
    assert!(matches!(err, ProviderError::Protocol { .. }));
}

#[test]
fn errors_inside_a_stream_are_classified_like_status_codes() {
    let class = |error: Value| classify_inband_error(&error, "text".into());
    for error in [
        json!({"type": "overloaded_error"}),
        json!({"type": "api_error"}),
        json!({"code": "server_error"}),
        json!({"code": "server_is_overloaded"}),
        json!({"code": 502}),
        json!({"type": "error", "code": "503"}),
    ] {
        assert_eq!(class(error), ProviderError::Transport { message: "text".into(), retryable: true });
    }
    for error in [json!({"type": "rate_limit_error"}), json!({"code": "rate_limit_exceeded"}), json!({"code": 429})] {
        assert_eq!(class(error), ProviderError::RateLimited { message: "text".into(), retry_after_ms: None });
    }
    assert!(matches!(class(json!({"type": "authentication_error"})), ProviderError::AuthRequired { .. }));
    assert!(matches!(class(json!({"code": "invalid_prompt"})), ProviderError::Protocol { .. }));
    assert!(matches!(class(json!("bare text")), ProviderError::Protocol { .. }));

    let quota = classify_inband_error(
        &json!({"code": "insufficient_quota"}),
        labelled_error_message("You have no credit left", Some("insufficient_quota")),
    );
    assert!(matches!(quota, ProviderError::RateLimited { .. }));
    assert!(!is_retryable(&quota), "no backoff outlasts an exhausted quota");
}
