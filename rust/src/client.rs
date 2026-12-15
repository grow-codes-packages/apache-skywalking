// Service code (Apache SkyWalking): `SkyWalkingClient`, entry point of the SDK (SPEC §2.4).
//! `SkyWalkingClient`: health/ping/version, the GraphQL query API, the trace and log query
//! clients, the native log client and tracing setup for Apache SkyWalking OAP.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use opentelemetry::propagation::TextMapCompositePropagator;
use serde_json::Value;

use crate::api::{Api, GraphQLResponse};
use crate::config::SkyWalkingConfig;
use crate::core::lifecycle::CloseGroup;
use crate::core::{Error, HealthStatus, HttpTransport, Result};
use crate::logging::{AttrValue, Attributes, BatchOptions, BatchingLogClient, LogClient};
use crate::logs::{SkyWalkingLogExporter, SkyWalkingLogQueryClient};
use crate::query::SkyWalkingQueryClient;
use crate::setup::init_tracing_with_config;
use crate::traces::SkyWalkingTraceQueryClient;
use crate::tracing::{TracingConfig, TracingHandle};

/// Options of [`SkyWalkingClient::log_client`] / [`create_log_client`].
#[derive(Clone, Default)]
pub struct SkyWalkingLogClientOptions {
    /// `service.name` of the records (resource). Default `unknown_service`.
    pub service_name: Option<String>,
    /// `service.instance.id` of the records (resource).
    pub service_instance: Option<String>,
    /// Batch settings.
    pub batch: BatchOptions,
    /// Extra resource attributes.
    pub resource: Attributes,
}

impl std::fmt::Debug for SkyWalkingLogClientOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkyWalkingLogClientOptions")
            .field("service_name", &self.service_name)
            .field("service_instance", &self.service_instance)
            .field("batch", &self.batch)
            .field("resource", &self.resource)
            .finish()
    }
}

impl SkyWalkingLogClientOptions {
    /// Options for a service name.
    pub fn service(name: impl Into<String>) -> Self {
        SkyWalkingLogClientOptions {
            service_name: Some(name.into()),
            ..Default::default()
        }
    }
    /// Sets the instance name.
    pub fn instance(mut self, instance: impl Into<String>) -> Self {
        self.service_instance = Some(instance.into());
        self
    }
    /// Sets the batch options.
    pub fn batch(mut self, batch: BatchOptions) -> Self {
        self.batch = batch;
        self
    }
    /// Adds a resource attribute.
    pub fn resource_attribute(
        mut self,
        key: impl Into<String>,
        value: impl Into<AttrValue>,
    ) -> Self {
        self.resource.insert(key.into(), value.into());
        self
    }

    fn build(self, exporter: SkyWalkingLogExporter) -> Result<BatchingLogClient> {
        let mut resource = self.resource;
        if let Some(name) = &self.service_name {
            resource.insert("service.name".into(), name.clone().into());
        }
        if let Some(instance) = self.service_instance {
            resource.insert("service.instance.id".into(), instance.into());
        }
        BatchingLogClient::builder(Arc::new(exporter))
            .batch_options(self.batch)
            .resource(resource)
            .build()
    }
}

/// Standalone [`BatchingLogClient`] that sends native logs to `POST /v3/logs` (owns its
/// connections; `close()` flushes and releases them). Must be called inside a tokio runtime.
pub fn create_log_client(
    config: SkyWalkingConfig,
    options: SkyWalkingLogClientOptions,
) -> Result<BatchingLogClient> {
    let api = Arc::new(Api::new(config)?);
    let exporter = SkyWalkingLogExporter::new(api, options.service_name.clone(), true);
    options.build(exporter)
}

/// Async client for Apache SkyWalking OAP. Cheap to clone (clones share one connection pool).
#[derive(Debug, Clone)]
pub struct SkyWalkingClient {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    api: Arc<Api>,
    query: SkyWalkingQueryClient,
    traces: SkyWalkingTraceQueryClient,
    logs: SkyWalkingLogQueryClient,
    on_close: CloseGroup,
    closing: Mutex<bool>,
}

impl SkyWalkingClient {
    /// Creates a client from a configuration.
    pub fn new(config: SkyWalkingConfig) -> Result<Self> {
        config.validate()?;
        let backend = config.trace_backend();
        let api = Arc::new(Api::new(config)?);
        let query = SkyWalkingQueryClient::new(Arc::clone(&api));
        Ok(SkyWalkingClient {
            inner: Arc::new(Inner {
                traces: SkyWalkingTraceQueryClient::new(Arc::clone(&api), backend),
                logs: SkyWalkingLogQueryClient::new(query.clone()),
                query,
                api,
                on_close: CloseGroup::new(),
                closing: Mutex::new(false),
            }),
        })
    }

    /// Creates a client from `GROW_APACHE_SKYWALKING_*` (and vendor) environment variables.
    pub fn from_env() -> Result<Self> {
        Self::new(SkyWalkingConfig::from_env()?)
    }

    /// The configuration in use.
    pub fn config(&self) -> &SkyWalkingConfig {
        &self.inner.api.config
    }

    /// The HTTP transport (for service modules).
    pub fn transport(&self) -> &HttpTransport {
        &self.inner.api.transport
    }

    /// Registers work that [`SkyWalkingClient::close`] runs (flush, stop watchers, …).
    pub fn on_close<F>(&self, f: F)
    where
        F: FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    {
        let closing = self.inner.closing.lock().unwrap_or_else(|e| e.into_inner());
        if *closing || self.inner.on_close.is_closed() || self.inner.api.transport.is_closed() {
            drop(closing);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(f());
            }
            return;
        }
        self.inner.on_close.register(f);
    }

    fn ensure_open(&self, operation: &str) -> Result<()> {
        if self.is_closed() {
            return Err(Error::cancelled(format!("{operation}: client is closed")));
        }
        Ok(())
    }

    fn register_close<T, F>(&self, operation: &str, resource: T, shutdown: F) -> Result<T>
    where
        F: FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    {
        self.register_close_with(operation, resource, |_| {}, shutdown)
    }

    fn register_close_with<T, O, F>(
        &self,
        operation: &str,
        resource: T,
        on_open: O,
        shutdown: F,
    ) -> Result<T>
    where
        O: FnOnce(&T),
        F: FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    {
        let closing = self.inner.closing.lock().unwrap_or_else(|e| e.into_inner());
        if *closing || self.inner.on_close.is_closed() || self.inner.api.transport.is_closed() {
            drop(closing);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(shutdown());
            }
            return Err(Error::cancelled(format!("{operation}: client is closed")));
        }
        self.inner.on_close.register(shutdown);
        on_open(&resource);
        Ok(resource)
    }

    /// The GraphQL query API: services, endpoints, instances, native traces, logs, topology.
    pub fn query(&self) -> &SkyWalkingQueryClient {
        &self.inner.query
    }

    /// SPEC `TraceQueryClient` (Zipkin store for OTLP spans, native store for agents).
    pub fn traces(&self) -> &SkyWalkingTraceQueryClient {
        &self.inner.traces
    }

    /// SPEC `LogQueryClient`.
    pub fn logs(&self) -> &SkyWalkingLogQueryClient {
        &self.inner.logs
    }

    /// Liveness: `GET /healthcheck` (OAP health checker, `SW_HEALTH_CHECKER=default`): 200 →
    /// ok, 503 → unhealthy. Without the health checker (404) falls back to GraphQL
    /// `checkHealth` (score 0 = ok). Never fails for an unhealthy or unreachable service (only
    /// `CANCELLED` and `CONFIG`).
    pub async fn health(&self) -> Result<HealthStatus> {
        let resp = self
            .transport()
            .get("/healthcheck")
            .operation("health")
            .ok_status(404)
            .ok_status(503)
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => return HealthStatus::from_error(e),
        };
        match resp.status() {
            503 => Ok(HealthStatus::unhealthy("unhealthy").with_detail("httpStatus", "503")),
            404 => {
                let check = match self
                    .inner
                    .api
                    .field(
                        "{checkHealth{score details}}",
                        Value::Null,
                        "checkHealth",
                        "health",
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(e) => return HealthStatus::from_error(e),
                };
                let score = check.get("score").and_then(Value::as_i64).unwrap_or(-1);
                let details = check
                    .get("details")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if score == 0 {
                    return Ok(HealthStatus::healthy("ok"));
                }
                let status =
                    HealthStatus::unhealthy("unhealthy").with_detail("score", score.to_string());
                Ok(if details.is_empty() {
                    status
                } else {
                    status.with_detail("details", details)
                })
            }
            _ => Ok(HealthStatus::healthy("ok")),
        }
    }

    /// Timed GraphQL round trip (`getTimeInfo`; also caches the OAP timezone). OAP has no
    /// query authentication: `AUTHENTICATION` only comes from a gateway in front of it.
    pub async fn ping(&self) -> Result<Duration> {
        let started = Instant::now();
        self.inner.api.time_info("ping").await?;
        Ok(started.elapsed())
    }

    /// OAP version from GraphQL `{version}` (e.g. `10.4.0-b272da3`); `UNSUPPORTED` when the
    /// service reports none.
    pub async fn server_version(&self) -> Result<String> {
        let v = self
            .inner
            .api
            .field("{version}", Value::Null, "version", "serverVersion")
            .await?;
        v.as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::unsupported("serverVersion: the service does not report a version")
            })
    }

    /// Raw GraphQL (same as `client.query().graphql`).
    pub async fn graphql(&self, query: &str, variables: Value) -> Result<GraphQLResponse> {
        self.inner.query.graphql(query, variables).await
    }

    /// A [`BatchingLogClient`] that sends native logs (`POST /v3/logs`) over this client's
    /// connections; [`close`](Self::close) flushes and closes it. Must be called inside a tokio
    /// runtime.
    pub fn log_client(&self, options: SkyWalkingLogClientOptions) -> Result<BatchingLogClient> {
        self.ensure_open("logClient")?;
        let exporter = SkyWalkingLogExporter::new(
            Arc::clone(&self.inner.api),
            options.service_name.clone(),
            false,
        );
        let client = options.build(exporter)?;
        let owned = client.clone();
        self.register_close("logClient", client, move || {
            Box::pin(async move {
                let _ = owned.close().await;
            })
        })
    }

    /// [`init_tracing_with_config`] with this client's config (OTLP endpoint, protocol, token);
    /// [`close`](Self::close) shuts the handle down. Must be called inside a tokio runtime.
    pub fn init_tracing(&self, mut config: TracingConfig) -> Result<TracingHandle> {
        self.ensure_open("initTracing")?;
        let set_global = config.set_global;
        config.set_global = false;
        let handle = init_tracing_with_config(config, self.config())?;
        let owned = handle.clone();
        self.register_close_with(
            "initTracing",
            handle,
            |h| {
                if set_global {
                    opentelemetry::global::set_tracer_provider(h.tracer_provider());
                    opentelemetry::global::set_text_map_propagator(SharedPropagator(
                        h.propagator(),
                    ));
                }
            },
            move || {
                Box::pin(async move {
                    let _ = owned.shutdown().await;
                })
            },
        )
    }

    /// Flushes and closes log clients and tracing handles created here, then releases the
    /// connections. Idempotent.
    pub async fn close(&self) {
        {
            let mut closing = self.inner.closing.lock().unwrap_or_else(|e| e.into_inner());
            *closing = true;
        }
        self.inner.on_close.close().await;
        self.inner.api.transport.close();
    }

    /// Whether [`SkyWalkingClient::close`] was called.
    pub fn is_closed(&self) -> bool {
        *self.inner.closing.lock().unwrap_or_else(|e| e.into_inner())
            || self.inner.on_close.is_closed()
            || self.inner.api.transport.is_closed()
    }
}

/// Installs the handle's composite propagator globally only after close registration succeeds.
#[derive(Debug)]
struct SharedPropagator(Arc<TextMapCompositePropagator>);

impl opentelemetry::propagation::TextMapPropagator for SharedPropagator {
    fn inject_context(
        &self,
        cx: &opentelemetry::Context,
        injector: &mut dyn opentelemetry::propagation::Injector,
    ) {
        self.0.inject_context(cx, injector)
    }

    fn extract_with_context(
        &self,
        cx: &opentelemetry::Context,
        extractor: &dyn opentelemetry::propagation::Extractor,
    ) -> opentelemetry::Context {
        self.0.extract_with_context(cx, extractor)
    }

    fn fields(&self) -> opentelemetry::propagation::text_map_propagator::FieldIter<'_> {
        self.0.fields()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use crate::config::SkyWalkingConfig;
    use crate::core::ErrorCode;
    use crate::setup::{init_tracing_with_config, tracing_config};
    use crate::SkyWalkingClient;

    #[tokio::test]
    async fn register_close_runs_cleanup_and_cancels_when_closed() {
        let client = SkyWalkingClient::new(SkyWalkingConfig::builder().build().unwrap()).unwrap();
        client.close().await;

        let cleaned = Arc::new(AtomicBool::new(false));
        let done = Arc::new(tokio::sync::Notify::new());
        let cleaned_cb = Arc::clone(&cleaned);
        let done_cb = Arc::clone(&done);
        let err = client
            .register_close("logClient", (), move || {
                Box::pin(async move {
                    cleaned_cb.store(true, Ordering::SeqCst);
                    done_cb.notify_one();
                })
            })
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Cancelled);
        assert!(!err.is_retryable());
        assert!(err.message().contains("logClient"), "{err}");
        assert!(err.message().contains("client is closed"), "{err}");
        done.notified().await;
        assert!(cleaned.load(Ordering::SeqCst));

        // Direct transport close (without client.close) also triggers cleanup and CANCELLED.
        let client2 = SkyWalkingClient::new(SkyWalkingConfig::builder().build().unwrap()).unwrap();
        let handle = init_tracing_with_config(
            tracing_config("race-cleanup").with_set_global(false),
            client2.config(),
        )
        .unwrap();
        client2.transport().close();
        let done2 = Arc::new(tokio::sync::Notify::new());
        let done2_cb = Arc::clone(&done2);
        let on_open_called = Arc::new(AtomicBool::new(false));
        let on_open_flag = Arc::clone(&on_open_called);
        let owned = handle.clone();
        let err = client2
            .register_close_with(
                "initTracing",
                handle.clone(),
                move |_| {
                    on_open_flag.store(true, Ordering::SeqCst);
                },
                move || {
                    Box::pin(async move {
                        let _ = owned.shutdown().await;
                        done2_cb.notify_one();
                    })
                },
            )
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Cancelled);
        assert!(err.message().contains("initTracing"), "{err}");
        assert!(!on_open_called.load(Ordering::SeqCst));
        done2.notified().await;
        assert!(handle.is_shutdown());
    }

    #[tokio::test]
    async fn init_tracing_installs_globals_when_open() {
        let client = SkyWalkingClient::new(SkyWalkingConfig::builder().build().unwrap()).unwrap();
        let handle = client
            .init_tracing(tracing_config("unit-global").with_set_global(true))
            .unwrap();
        let mut carrier: HashMap<String, String> = HashMap::new();
        opentelemetry::global::get_text_map_propagator(|p| {
            let fields: Vec<_> = p.fields().collect();
            assert!(fields.contains(&"traceparent"));
            let cx = p.extract(&carrier);
            p.inject_context(&cx, &mut carrier);
        });
        client.close().await;
        assert!(handle.is_shutdown());
    }
}
