use super::*;
use crate::stream::retry::{is_header_timeout, retry_reason};

#[test]
fn a_long_wait_is_cut_to_the_longest_backoff() {
    let policy = RetryPolicy { max_retries: 4, initial_backoff_ms: 500, max_backoff_ms: 30_000, multiplier: 2.0 };
    for _ in 0..32 {
        let clamped = policy.delay_for_attempt(0, Some(86_400_000));
        assert_eq!(clamped, Duration::from_millis(30_000));

        let huge = policy.delay_for_attempt(2, Some(u64::MAX));
        assert_eq!(huge, Duration::from_millis(30_000));

        let bounded = policy.delay_for_attempt(0, Some(4_000));
        assert!(bounded >= Duration::from_millis(4_000));
        assert!(bounded <= Duration::from_millis(5_000));
    }
}

#[tokio::test(start_paused = true)]
async fn all_waits_for_headers_share_one_limit() {
    struct HangingHeaderTransport(Arc<AtomicUsize>);
    impl HttpTransport for HangingHeaderTransport {
        fn post_sse(
            &self,
            _req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            let hits = Arc::clone(&self.0);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(600)).await;
                Err(HttpTransportError::Transport {
                    message: "no response headers after 600000ms".into(),
                    retryable: true,
                })
            })
        }
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let transport: Arc<dyn HttpTransport> = Arc::new(HangingHeaderTransport(Arc::clone(&hits)));
    let spec =
        HttpRequestSpec { url: "http://127.0.0.1/sse".into(), headers: vec![], body: RequestBody::new(&Value::Null) };
    let budget = Mutex::new(RetryBudget::new(RetryPolicy::default(), MAX_HEADER_TIMEOUT_RETRY_TOTAL));
    let classify = HttpTransportError::into_retry_parts;
    let res = post_within_budget(&transport, &spec, &budget, &CancellationToken::new(), classify).await;
    assert!(res.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1, "600s header timeout must not multiply by max_retries");
}

#[test]
fn a_retry_notice_names_the_status_and_not_digits_from_elsewhere() {
    for (message, reason) in [
        ("HTTP 529 overloaded_error: busy", "The provider is overloaded (529)"),
        ("HTTP 502 upstream error: bad gateway", "The gateway of the provider failed (502)"),
        ("HTTP 500 upstream error: request req_503502 failed", "The provider has an internal error (500)"),
        ("HTTP 520 upstream error: unknown", "The provider has an error (520)"),
        ("Gemini gateway HTTP 503 UNAVAILABLE: try later", "The provider is not available now (503)"),
        ("Gemini gateway HTTP 504 [AGY_TIMEOUT]: Timed out waiting for Gemini", "The provider did not answer in time"),
        ("Overloaded (overloaded_error)", "The provider is overloaded"),
        (
            "error sending request for url (http://127.0.0.1:50234/v1): connection reset",
            "The connection to the provider was cut",
        ),
    ] {
        assert_eq!(retry_reason(&transport_error(message)), reason, "{message}");
    }
}

#[test]
fn every_wording_of_a_header_timeout_is_known() {
    for message in [
        "no response headers after 600000ms",
        "Gemini gateway HTTP 502 [UPSTREAM_REJECTED]: net/http: timeout awaiting response headers",
        "Gemini gateway HTTP 504 [AGY_TIMEOUT]: Timed out waiting for Gemini",
    ] {
        assert!(is_header_timeout(&transport_error(message)), "{message}");
    }
    assert!(!is_header_timeout(&transport_error("SSE stream read idle timeout after 60000ms")));
    assert!(!is_header_timeout(&ProviderError::Protocol { message: "no response headers after 1ms".into() }));
}

/// The server before a hot deploy and the one after it can be different versions.
#[test]
fn a_handed_over_retry_budget_keeps_its_wire_format() {
    let sent = json!({
        "max_retries": 5, "initial_backoff_ms": 500, "max_backoff_ms": 30_000, "multiplier": 2.0,
        "attempt": 3, "header_timeout_elapsed_ms": 7, "max_header_timeout_retry_total_ms": 420_000,
    });
    let budget: RetryBudget = serde_json::from_value(sent.clone()).unwrap();
    assert_eq!(serde_json::to_value(&budget).unwrap(), sent);

    let mut without_multiplier = sent;
    without_multiplier.as_object_mut().unwrap().remove("multiplier");
    let budget: RetryBudget = serde_json::from_value(without_multiplier).unwrap();
    assert_eq!(serde_json::to_value(&budget).unwrap()["multiplier"], 2.0);
}
