//! What the adapters for plain model APIs share: one provider that writes a request, sends it and reads the answer.
//!
//! An adapter only describes its protocol: how a request is written, where it goes and which decoder reads the answer.

use std::sync::Arc;
use std::time::Duration;

use harness_types::backend::StableDeveloperPrefix;
use harness_types::{PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities, WireRequest};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agy_accounts::AgyAccountSession;
use crate::gemini_native::open_gemini_stream;
use crate::keeper_http::{
    current_native_stream_context, open_keeper_model_stream, NativeDecoderSpec, NativeStreamContext,
};
use crate::optional_part::{Headers, WithoutPart};
use crate::stream::{
    current_retry_observer, open_model_stream, ClientOptions, HttpRequestSpec, HttpTimeoutConfig, HttpTransport,
    ReqwestTransport, RetryObserver, RetryPolicy, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
use crate::{
    build_request_key, compute_wire_hash, resolve_quota_bucket, BoxFuture, CapabilityTable, ImageResolver, ModelStream,
    PreparedBucketStore, RequestProvider,
};

/// One wire protocol, with the settings of the endpoint that speaks it.
pub trait NativeProtocol: Sized + Send + Sync + 'static {
    type Config;

    fn new(config: Self::Config) -> Self;

    fn config(&self) -> &Self::Config;

    /// How to connect, unless the caller brings a transport.
    fn client_options(config: &Self::Config) -> ClientOptions;

    fn capabilities(&self) -> RequestCapabilities;

    /// The quota for requests that do not name one.
    fn default_bucket(&self) -> &QuotaBucketId;

    /// The name the endpoint has for a model.
    fn wire_model(&self, model_id: &str) -> String {
        model_id.to_owned()
    }

    fn payload(&self, request: &PreparedRequest, context: PayloadContext<'_>) -> Result<Value, ProviderError>;

    /// The same request without the pictures of tool results, where an endpoint may refuse them.
    fn payload_without_pictures(
        &self,
        _request: &PreparedRequest,
        _context: PayloadContext<'_>,
        _payload: &Value,
    ) -> Result<Option<Value>, ProviderError> {
        Ok(None)
    }

    /// The HTTP request for a written payload. What has to run before it, like a gateway on this machine, starts here.
    fn request(
        &self,
        wire: WireRequest,
        bucket: QuotaBucketId,
        cancel: &CancellationToken,
    ) -> BoxFuture<Result<NativeRequest, ProviderError>>;
}

/// What a payload depends on besides the request.
#[derive(Clone, Copy)]
pub struct PayloadContext<'a> {
    pub table: &'a CapabilityTable,
    pub images: Option<&'a dyn ImageResolver>,
    /// The part of the system prompt that never changes, for endpoints that cache it as a message of its own.
    pub stable_prefix: Option<&'a StableDeveloperPrefix>,
}

/// Talks to a model API in one protocol.
pub struct NativeProvider<P> {
    pub(crate) protocol: P,
    transport: Arc<dyn HttpTransport>,
    images: Option<Arc<dyn ImageResolver>>,
    /// `None`: the table this program comes with.
    capability_table: Option<CapabilityTable>,
    buckets: PreparedBucketStore,
}

impl<P: NativeProtocol> NativeProvider<P> {
    pub fn new(config: P::Config) -> Self {
        let transport = ReqwestTransport::with_options(P::client_options(&config));
        Self::with_transport(config, Arc::new(transport))
    }

    pub fn with_transport(config: P::Config, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            protocol: P::new(config),
            transport,
            images: None,
            capability_table: None,
            buckets: PreparedBucketStore::default(),
        }
    }

    pub fn with_image_resolver(mut self, resolver: Arc<dyn ImageResolver>) -> Self {
        self.images = Some(resolver);
        self
    }

    pub fn with_capability_table(mut self, table: CapabilityTable) -> Self {
        self.capability_table = Some(table);
        self
    }

    pub fn config(&self) -> &P::Config {
        self.protocol.config()
    }

    pub fn build_payload(&self, request: &PreparedRequest) -> Result<Value, ProviderError> {
        self.payload_with(request, self.table())
    }

    pub(crate) fn payload_with(
        &self,
        request: &PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<Value, ProviderError> {
        self.protocol.payload(request, self.context(table, None))
    }

    fn table(&self) -> &CapabilityTable {
        self.capability_table.as_ref().unwrap_or_else(|| CapabilityTable::shared())
    }

    fn context<'a>(
        &'a self,
        table: &'a CapabilityTable,
        stable_prefix: Option<&'a StableDeveloperPrefix>,
    ) -> PayloadContext<'a> {
        PayloadContext { table, images: self.images.as_deref(), stable_prefix }
    }

    fn write(&self, request: PreparedRequest, context: PayloadContext<'_>) -> Result<WireRequest, ProviderError> {
        let payload = self.protocol.payload(&request, context)?;
        let without_pictures = self.protocol.payload_without_pictures(&request, context, &payload)?;
        let model_id = self.protocol.wire_model(&request.model_id);
        let request_key = build_request_key(&request);
        let wire_hash = compute_wire_hash(&payload)?;
        let named = Some(&request.quota_bucket_id);
        let bucket = resolve_quota_bucket(&request.provider_id, &model_id, named, Some(self.protocol.default_bucket()));
        self.buckets.insert(&request_key, &wire_hash, bucket);
        Ok(WireRequest {
            request_key,
            provider_id: request.provider_id,
            model_id,
            wire_hash,
            payload,
            without_pictures,
        })
    }
}

impl<P: NativeProtocol> RequestProvider for NativeProvider<P> {
    fn capabilities(&self) -> RequestCapabilities {
        self.protocol.capabilities()
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.write(request, self.context(self.table(), None))
    }

    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        self.write(request, self.context(table, None))
    }

    fn prepare_with_stable_developer_prefix(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
        prefix: &StableDeveloperPrefix,
    ) -> Result<WireRequest, ProviderError> {
        self.write(request, self.context(table, Some(prefix)))
    }

    fn start(&self, wire: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let bucket = self.buckets.lookup(&wire.request_key, &wire.wire_hash).unwrap_or_else(|| {
            resolve_quota_bucket(&wire.provider_id, &wire.model_id, None, Some(self.protocol.default_bucket()))
        });
        let request = self.protocol.request(wire, bucket, &cancel);
        let transport = Arc::clone(&self.transport);
        Box::pin(async move { request.await?.open(transport, cancel).await })
    }
}

/// One model request: what to send and how to read, wait for and retry the answer.
#[derive(Clone)]
pub struct NativeRequest {
    pub spec: HttpRequestSpec,
    pub decoder: NativeDecoderSpec,
    pub timeouts: HttpTimeoutConfig,
    pub retry_policy: RetryPolicy,
    /// The longest wait for response headers over all attempts.
    pub max_header_wait: Duration,
    /// Off: a redirect is an error, so that the request cannot reach another host.
    pub follow_redirects: bool,
    /// What to send when the endpoint refuses a part of the body.
    pub(crate) without_part: Option<WithoutPart>,
    /// Another AGY account takes over when this one is used up.
    pub agy_accounts: Option<Arc<AgyAccountSession>>,
    /// The gateway process the address belongs to. The keeper does not stop it while the answer comes in.
    pub(crate) agy_gen_id: Option<String>,
    pub retry_observer: Option<RetryObserver>,
}

impl NativeRequest {
    pub fn new(spec: HttpRequestSpec, decoder: NativeDecoderSpec) -> Self {
        Self {
            spec,
            decoder,
            timeouts: HttpTimeoutConfig::default(),
            retry_policy: RetryPolicy::default(),
            max_header_wait: MAX_HEADER_TIMEOUT_RETRY_TOTAL,
            follow_redirects: true,
            without_part: None,
            agy_accounts: None,
            agy_gen_id: None,
            retry_observer: None,
        }
    }

    /// Sends the request. Where there is a keeper, it holds the connection, so that the answer outlives this process.
    pub(crate) async fn open(
        mut self,
        transport: Arc<dyn HttpTransport>,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ProviderError> {
        let keeper = current_native_stream_context();
        self.retry_observer = current_retry_observer();
        let Some(without_part) = self.without_part.take() else {
            return self.send(keeper, transport, cancel).await;
        };
        let whole = self.spec.body.clone();
        let send = move |body, headers: Option<Headers>| -> BoxFuture<Result<ModelStream, ProviderError>> {
            let mut request = self.clone();
            request.spec.body = body;
            if let Some(headers) = headers {
                request.spec.headers = headers;
            }
            Box::pin(request.send(keeper.clone(), Arc::clone(&transport), cancel.clone()))
        };
        without_part.open_after(whole, send).await
    }

    async fn send(
        mut self,
        keeper: Option<NativeStreamContext>,
        transport: Arc<dyn HttpTransport>,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ProviderError> {
        if let Some(mut keeper) = keeper {
            keeper.agy_gen_id = self.agy_gen_id.take();
            return open_keeper_model_stream(keeper, self, cancel).await;
        }
        if self.decoder.is_gemini() {
            return open_gemini_stream(transport, self, cancel).await;
        }
        let decoder = self.decoder;
        let idle_timeout = self.timeouts.stream_idle_timeout;
        open_model_stream(transport, self.spec, self.retry_policy, cancel, idle_timeout, move || decoder.build()).await
    }
}

/// The configured key, or an error that names the channel without one.
pub(crate) fn required_key<'a>(key: &'a Option<String>, channel: &str) -> Result<&'a str, ProviderError> {
    key.as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| ProviderError::AuthRequired { message: format!("{channel} api_key is not configured") })
}

pub(crate) fn bearer_headers(key: &str) -> Vec<(String, String)> {
    vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("authorization".to_owned(), format!("Bearer {key}")),
    ]
}
