//! What travels between the server and the keeper, and the traits both sides speak.

use std::path::PathBuf;
use std::time::Duration;

use harness_types::{ProviderError, QuotaBucketId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::is_loopback_url;
use crate::anthropic::AnthropicStreamDecoder;
use crate::chat_completions::ChatCompletionsStreamDecoder;
use crate::gemini_native::GeminiNativeStreamDecoder;
use crate::native::NativeRequest;
use crate::responses::ResponsesStreamDecoder;
use crate::stream::{
    classify_http_failure, ClientOptions, HttpRequestSpec, HttpStatusFailure, HttpTimeoutConfig, HttpTransportError,
    SseEventDecoder, DEFAULT_RESPONSE_HEADER_TIMEOUT,
};
use crate::{BoxFuture, RequestBody};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeeperHttpOpen {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: RequestBody,
    pub connect_timeout_ms: u64,
    pub header_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_gen_id: Option<String>,
    /// A redirect is an error: the request must not reach another host. A keeper of an older build ignores this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_redirects: bool,
}

impl KeeperHttpOpen {
    pub(super) fn new(request: &NativeRequest, agy_gen_id: Option<String>) -> Self {
        let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let idle_timeout = request.timeouts.stream_idle_timeout;
        // The AGY gateway on this machine gives up by itself (Go 300 s < Node 315 s < Rust 330 s), so a gateway that
        // stays silent for longer hangs.
        let local_gateway = request.decoder.is_gemini() && is_loopback_url(&request.spec.url);
        let header_timeout = if local_gateway { idle_timeout } else { DEFAULT_RESPONSE_HEADER_TIMEOUT };
        Self {
            url: request.spec.url.clone(),
            headers: request.spec.headers.clone(),
            body: request.spec.body.clone(),
            connect_timeout_ms: millis(request.timeouts.connect_timeout),
            header_timeout_ms: millis(header_timeout),
            idle_timeout_ms: millis(idle_timeout),
            agy_gen_id,
            no_redirects: !request.follow_redirects,
        }
    }

    pub fn to_spec(&self) -> HttpRequestSpec {
        HttpRequestSpec { url: self.url.clone(), headers: self.headers.clone(), body: self.body.clone() }
    }

    pub fn timeouts(&self) -> HttpTimeoutConfig {
        HttpTimeoutConfig {
            connect_timeout: Duration::from_millis(self.connect_timeout_ms.max(1_000)),
            stream_idle_timeout: Duration::from_millis(self.idle_timeout_ms.max(1_000)),
        }
    }

    pub fn header_timeout(&self) -> Duration {
        Duration::from_millis(self.header_timeout_ms.max(1_000))
    }

    pub(super) fn client_options(&self) -> ClientOptions {
        ClientOptions {
            connect_timeout: self.timeouts().connect_timeout,
            loopback: is_loopback_url(&self.url),
            follow_redirects: !self.no_redirects,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KeeperHttpFrame {
    Head {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Chunk {
        offset: u64,
        data_b64: String,
    },
    Eof {
        total_bytes: u64,
    },
    Error {
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        message: String,
        retryable: bool,
    },
    Fence {
        deploy_id: u64,
        offset: u64,
        head_received: bool,
    },
}

impl KeeperHttpFrame {
    pub(super) fn from_transport_err(phase: &str, err: HttpTransportError) -> Self {
        match err {
            HttpTransportError::Status(s) => Self::Error {
                phase: phase.to_owned(),
                status: Some(s.status),
                retry_after_ms: s.retry_after_ms,
                body: Some(s.body),
                message: format!("HTTP {}", s.status),
                retryable: false,
            },
            HttpTransportError::Transport { message, retryable } => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message,
                retryable,
            },
            HttpTransportError::Cancelled => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message: "cancelled".to_owned(),
                retryable: false,
            },
        }
    }

    pub(super) fn from_provider_err(phase: &str, err: ProviderError) -> Self {
        match err {
            ProviderError::Cancelled => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message: "cancelled".to_owned(),
                retryable: false,
            },
            ProviderError::Transport { message, retryable } => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message,
                retryable,
            },
            other => Self::Error {
                phase: phase.to_owned(),
                status: None,
                retry_after_ms: None,
                body: None,
                message: other.to_string(),
                retryable: false,
            },
        }
    }

    pub(super) fn into_retry_parts(self, is_gemini: bool) -> (ProviderError, bool, Option<u64>) {
        match self {
            Self::Error { status: Some(status), retry_after_ms, body, .. } => {
                let failure = HttpStatusFailure { status, body: body.unwrap_or_default(), retry_after_ms };
                if is_gemini {
                    crate::gemini_native::classify_gemini_http_failure(failure)
                } else {
                    classify_http_failure(failure)
                }
            }
            Self::Error { message, retryable, .. } => {
                if message == "cancelled" {
                    return (ProviderError::Cancelled, false, None);
                }
                if message == "Upstream echoed a credential; response suppressed" {
                    return (ProviderError::Protocol { message }, false, None);
                }
                (ProviderError::Transport { message, retryable }, retryable, None)
            }
            _ => (ProviderError::Protocol { message: "unexpected keeper http frame".to_owned() }, false, None),
        }
    }
}

pub trait KeeperHttpClient: Send + Sync {
    fn open(&self, req: KeeperHttpOpen) -> BoxFuture<Result<String, ProviderError>>;
    fn reopen(&self, prev_stream_id: String) -> BoxFuture<Result<String, ProviderError>>;
    fn attach(
        &self,
        stream_id: String,
        from_offset: u64,
    ) -> BoxFuture<Result<mpsc::Receiver<KeeperHttpFrame>, ProviderError>>;
    fn fence(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<bool, ProviderError>>;
    fn resume(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<(), ProviderError>>;
    fn cancel(&self, stream_id: String) -> BoxFuture<Result<(), ProviderError>>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeeperAgyGatewayInfo {
    pub url: String,
    pub port: u16,
    pub gen_id: String,
}

pub trait KeeperAgyGatewayClient: Send + Sync {
    fn ensure_gateway(
        &self,
        gateway_dir: PathBuf,
        preferred_port: Option<u16>,
    ) -> BoxFuture<Result<KeeperAgyGatewayInfo, ProviderError>>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeDecoderSpec {
    GeminiNative {
        quota_bucket_id: String,
    },
    Anthropic {
        quota_bucket_id: String,
    },
    Responses {
        quota_bucket_id: String,
        #[serde(default)]
        read_openai_cache_writes: bool,
    },
    ChatCompletions {
        quota_bucket_id: String,
    },
}

impl NativeDecoderSpec {
    pub(crate) fn build(&self) -> Box<dyn SseEventDecoder> {
        match self {
            Self::GeminiNative { quota_bucket_id } => {
                Box::new(GeminiNativeStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())))
            }
            Self::Anthropic { quota_bucket_id } => {
                Box::new(AnthropicStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())))
            }
            Self::Responses { quota_bucket_id, read_openai_cache_writes } => {
                let mut d = ResponsesStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone()));
                d.read_openai_cache_writes = *read_openai_cache_writes;
                Box::new(d)
            }
            Self::ChatCompletions { quota_bucket_id } => {
                Box::new(ChatCompletionsStreamDecoder::new(QuotaBucketId::new(quota_bucket_id.clone())))
            }
        }
    }

    pub fn is_gemini(&self) -> bool {
        matches!(self, Self::GeminiNative { .. })
    }
}
