//! Reiki plugin that records the requests passing through the relay.
//!
//! Records are JSON lines written to a rotating file and/or streamed live over a
//! Unix socket. The hooks only copy a few small values onto a bounded queue; a
//! writer thread parses, masks and writes them, so logging never delays a request.

mod config;
mod export;
mod ocsf;
mod redact;
mod shape;
mod sink;
mod syslog;
mod timefmt;
mod writer;

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime};

pub(crate) fn system_now() -> SystemTime {
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
    }
    #[cfg(target_arch = "wasm32")]
    {
        SystemTime::UNIX_EPOCH
    }
}

pub(crate) fn process_id() -> u32 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::process::id()
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

use bytes::Bytes;
use reiki_plugin::{
    AdminCtx, AdminReply, AttemptCtx, ChunkCtx, Plugin, PluginError, RequestCtx, ResponseHeadCtx,
};

pub use config::{
    BodyMode, Config, DENIED_HEADERS, LogFormat, ResponseMode, SseMode, SyslogTarget,
};
/// Internal redaction and stream-shaping parsers exposed only to the cargo-fuzz targets when the
/// `fuzzing` feature is on.
#[cfg(feature = "fuzzing")]
pub mod fuzzing {
    pub use crate::redact::{form, header, json, path, secrets, secrets_cut, stream_deltas};
    pub use crate::shape::sse_events;
}
use export::{Export, Item, Summary, Usage};
use sink::FileSink;
#[cfg(unix)]
use sink::SocketHub;
use syslog::Syslog;
use writer::{AttemptEvent, Event, FindingEvent, RequestEvent, ResponseEvent, Sinks};

/// The `[plugins.requestlog]` table this plugin reads.
pub const NAME: &str = "requestlog";

/// Admin path serving the summary export's drop counter.
const EXPORT_METRICS_PATH: &str = "/requestlog/metrics";

/// Builds the plugin from its config table.
pub fn build(table: &toml::Table) -> Result<Box<dyn Plugin>, String> {
    let config = Config::parse(table).map_err(|e| format!("{NAME}: {e}"))?;
    Ok(Box::new(RequestLog::new(config)?))
}

pub struct RequestLog {
    config: Arc<Config>,
    tx: Option<SyncSender<Event>>,
    dropped: Arc<AtomicU64>,
    /// Bytes of queued events, bounded by `config.queue_max_bytes`.
    queued_bytes: Arc<AtomicU64>,
    /// Set once when the first record is dropped, so the warning is not repeated.
    warned: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
    /// Summary-only export, separate from the main request log queue.
    export: Option<Export>,
}

/// Per-request data. Dropping it is the one reliable end-of-response signal: with a
/// known content length the host never makes the final `is_last` call.
struct RequestState {
    id: String,
    started: Instant,
    status: Option<u16>,
    bytes: u64,
    requested: bool,
    response: ResponseMode,
    /// The most response body bytes kept, the same cap as the request body.
    max_body: usize,
    key: Option<String>,
    attempts: Vec<AttemptEvent>,
    body: Vec<u8>,
    body_truncated: bool,
    /// Main-log queue; absent when only the summary export is configured.
    tx: Option<SyncSender<Event>>,
    dropped: Arc<AtomicU64>,
    queued_bytes: Arc<AtomicU64>,
    queue_max_bytes: u64,
    warned: Arc<AtomicBool>,
    /// Export fields copied from the request before any body is read.
    method: String,
    route: String,
    request_upstream: String,
    head_at: Option<Instant>,
    usage: Usage,
    export: Option<SyncSender<Item>>,
    export_dropped: Option<Arc<AtomicU64>>,
    export_warned: Option<Arc<AtomicBool>>,
}

impl Drop for RequestState {
    fn drop(&mut self) {
        if !self.requested {
            return;
        }
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let (Some(tx), Some(dropped), Some(warned)) =
            (&self.export, &self.export_dropped, &self.export_warned)
        {
            let head_ms = self
                .head_at
                .map(|at| {
                    u64::try_from(at.duration_since(self.started).as_millis()).unwrap_or(u64::MAX)
                })
                .unwrap_or(0);
            let (input_tokens, output_tokens) = self.usage.finish();
            let attempts: Vec<Option<u16>> = self.attempts.iter().map(|a| a.status).collect();
            let status = self.status;
            let failure_class = export::failure_class(status, &attempts);
            export::send(
                tx,
                dropped,
                warned,
                Summary {
                    at: crate::system_now(),
                    id: self.id.clone(),
                    method: self.method.clone(),
                    route: self.route.clone(),
                    upstream: self.request_upstream.clone(),
                    status,
                    duration_ms,
                    head_ms,
                    input_tokens,
                    output_tokens,
                    key: self.key.clone(),
                    failure_class,
                },
            );
        }
        let Some(tx) = &self.tx else {
            return;
        };
        if self.response == ResponseMode::None {
            return;
        }
        let event = Event::Response(ResponseEvent {
            id: std::mem::take(&mut self.id),
            at: crate::system_now(),
            status: self.status,
            duration_ms,
            bytes: self.bytes,
            key: self.key.take(),
            attempts: std::mem::take(&mut self.attempts),
            body: (self.response == ResponseMode::Body).then(|| std::mem::take(&mut self.body)),
            body_truncated: self.body_truncated,
        });
        enqueue(
            tx,
            &self.queued_bytes,
            self.queue_max_bytes,
            &self.dropped,
            &self.warned,
            event,
        );
    }
}

/// Reserves `size` bytes of the queue budget; `false` when that would pass `max`.
fn reserve(queued: &AtomicU64, max: u64, size: u64) -> bool {
    let mut current = queued.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(size) else {
            return false;
        };
        if next > max {
            return false;
        }
        match queued.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Counts one dropped record and warns once, so a burst does not flood the log.
fn drop_record(dropped: &AtomicU64, warned: &AtomicBool) {
    dropped.fetch_add(1, Ordering::Relaxed);
    if !warned.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "requestlog: dropping records; the writer queue is full or over its byte limit"
        );
    }
}

/// Queues an event without blocking. It is dropped and counted when the queue is full or the
/// queued bytes would pass `queue_max_bytes`; a full queue releases the bytes it reserved.
fn enqueue(
    tx: &SyncSender<Event>,
    queued: &AtomicU64,
    max: u64,
    dropped: &AtomicU64,
    warned: &AtomicBool,
    event: Event,
) {
    let size = event.queued_bytes();
    if !reserve(queued, max, size) {
        drop_record(dropped, warned);
        return;
    }
    match tx.try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            queued.fetch_sub(size, Ordering::Relaxed);
            drop_record(dropped, warned);
        }
        Err(TrySendError::Disconnected(_)) => {
            queued.fetch_sub(size, Ordering::Relaxed);
        }
    }
}

impl RequestLog {
    pub fn new(config: Config) -> Result<Self, String> {
        if config.capture_bodies {
            tracing::warn!(
                "requestlog: capture_bodies = true; request and response bodies will be written to the log, masked and capped, so keep every sink private"
            );
        }
        if config.dry_run {
            return Ok(Self {
                config: Arc::new(config),
                tx: None,
                dropped: Arc::new(AtomicU64::new(0)),
                queued_bytes: Arc::new(AtomicU64::new(0)),
                warned: Arc::new(AtomicBool::new(false)),
                writer: None,
                export: None,
            });
        }
        let file = match &config.file {
            Some(path) => Some(
                FileSink::open(path, config.file_max_bytes, config.file_keep)
                    .map_err(|e| format!("{NAME}: cannot open {}: {e}", path.display()))?,
            ),
            None => None,
        };
        #[cfg(unix)]
        let socket = match &config.socket {
            Some(path) => Some(
                SocketHub::bind(path)
                    .map_err(|e| format!("{NAME}: cannot listen on {}: {e}", path.display()))?,
            ),
            None => None,
        };
        #[cfg(not(unix))]
        if config.socket.is_some() {
            return Err(format!("{NAME}: `socket` needs a Unix platform"));
        }
        #[cfg(not(unix))]
        if matches!(config.syslog, Some(SyslogTarget::Unix(_))) {
            return Err(format!(
                "{NAME}: a unix `syslog` target needs a Unix platform"
            ));
        }
        let syslog = config.syslog.clone().map(|target| {
            Syslog::new(
                target,
                config.syslog_facility,
                config.syslog_app_name.clone(),
            )
        });
        let export = config.export.as_ref().map(Export::new).transpose()?;

        let config = Arc::new(config);
        let (tx, rx) = sync_channel(config.queue);
        let dropped = Arc::new(AtomicU64::new(0));
        let queued_bytes = Arc::new(AtomicU64::new(0));
        let warned = Arc::new(AtomicBool::new(false));
        let sinks = Sinks {
            file,
            #[cfg(unix)]
            socket,
            syslog,
        };
        let writer = writer::spawn(
            Arc::clone(&config),
            sinks,
            rx,
            Arc::clone(&dropped),
            Arc::clone(&queued_bytes),
        )
        .map_err(|e| format!("{NAME}: cannot start the writer thread: {e}"))?;
        Ok(Self {
            config,
            tx: Some(tx),
            dropped,
            queued_bytes,
            warned,
            writer: Some(writer),
            export,
        })
    }

    fn send(&self, event: Event) {
        let Some(tx) = &self.tx else {
            return;
        };
        enqueue(
            tx,
            &self.queued_bytes,
            self.config.queue_max_bytes,
            &self.dropped,
            &self.warned,
            event,
        );
    }
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        let tx = self.tx.take();
        let export = self.export.take();
        if let Some(handle) = self.writer.take() {
            if let Some(tx) = tx {
                let _ = tx.send(Event::Shutdown);
            }
            let _ = handle.join();
        }
        drop(export);
    }
}

impl Plugin for RequestLog {
    fn name(&self) -> &str {
        NAME
    }

    fn live_reload(&self) -> bool {
        false
    }

    fn admin_paths(&self) -> Vec<&'static str> {
        vec![EXPORT_METRICS_PATH]
    }

    fn on_admin(&self, ctx: &AdminCtx<'_>) -> Option<AdminReply> {
        if ctx.path != EXPORT_METRICS_PATH {
            return None;
        }
        let metrics = self
            .export
            .as_ref()
            .map_or_else(export::empty_metrics, Export::metrics);
        Some(AdminReply {
            content_type: "text/plain; version=0.0.4; charset=utf-8",
            body: metrics,
        })
    }

    fn status_fragment(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "requestlog": {
                "export_dropped_total": self.export.as_ref().map_or(0, Export::dropped)
            }
        }))
    }

    fn health_gauge(&self) -> Option<(&'static str, u64)> {
        self.export.as_ref().map(|_| {
            (
                "requestlog_export_dropped_total",
                self.export.as_ref().map_or(0, Export::dropped),
            )
        })
    }

    /// Asks the writer to write out what is queued and waits for it, for a few seconds at most.
    /// The process exits without dropping the plugin, so this is the only chance to flush.
    fn on_shutdown(&self) {
        if let Some(export) = &self.export {
            export.flush();
        }
        let (Some(tx), Some(writer)) = (self.tx.as_ref(), self.writer.as_ref()) else {
            return;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut event = Some(Event::Shutdown);
        while let Some(pending) = event.take() {
            match tx.try_send(pending) {
                Ok(()) => break,
                Err(TrySendError::Full(back)) if std::time::Instant::now() < deadline => {
                    event = Some(back);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
        while !writer.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn on_event(&self, event: &reiki_plugin::Event<'_>) {
        if let reiki_plugin::Event::Finding {
            id,
            stream,
            plugin,
            kind,
            detail,
            count,
            blocked,
        } = *event
        {
            self.send(Event::Finding(FindingEvent {
                id: id.to_owned(),
                at: crate::system_now(),
                stream: stream.to_owned(),
                plugin: plugin.to_owned(),
                kind: kind.to_owned(),
                detail: detail.map(str::to_owned),
                count,
                blocked,
            }));
        }
    }

    fn new_state(&self) -> Box<dyn Any + Send> {
        let export = self.export.as_ref().map(|export| {
            (
                Some(export.tx.clone()),
                Some(Arc::clone(&export.dropped)),
                Some(Arc::clone(&export.warned)),
            )
        });
        let tx = self.tx.clone();
        if tx.is_none() && export.is_none() {
            return Box::new(());
        }
        let (export, export_dropped, export_warned) =
            export.unwrap_or((None::<SyncSender<Item>>, None, None));
        Box::new(RequestState {
            id: reiki_plugin::new_request_id(),
            started: Instant::now(),
            status: None,
            bytes: 0,
            requested: false,
            response: self.config.response,
            max_body: self
                .config
                .max_body_bytes
                .min(self.config.max_capture_bytes),
            key: None,
            attempts: Vec::new(),
            body: Vec::new(),
            body_truncated: false,
            tx,
            dropped: Arc::clone(&self.dropped),
            queued_bytes: Arc::clone(&self.queued_bytes),
            queue_max_bytes: self.config.queue_max_bytes,
            warned: Arc::clone(&self.warned),
            method: String::new(),
            route: String::new(),
            request_upstream: String::new(),
            head_at: None,
            usage: Usage::new(),
            export,
            export_dropped,
            export_warned,
        })
    }

    fn on_request(&self, ctx: &mut RequestCtx<'_>) -> Result<(), PluginError> {
        let Some(state) = ctx.state.downcast_mut::<RequestState>() else {
            return Ok(());
        };
        state.requested = true;
        if !ctx.id.is_empty() {
            state.id = ctx.id.to_owned();
        }
        if state.export.is_some() {
            state.method = ctx.method.as_str().to_owned();
            state.route = export::route(ctx.path);
            state.request_upstream = ctx.upstream.to_owned();
        }
        let id = state.id.clone();
        let headers = self
            .config
            .headers
            .iter()
            .filter_map(|name| {
                let value = ctx.headers.get(name.as_str())?;
                Some((
                    name.clone(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                ))
            })
            .collect();
        // A summary needs the bytes to count messages and tools, but they never reach the record as
        // text. Full bodies are copied only after the explicit opt-in.
        let body = if self.config.body == BodyMode::None
            || (self.config.body == BodyMode::Full && !self.config.capture_bodies)
        {
            None
        } else {
            Some(if ctx.body.len() > self.config.max_capture_bytes {
                Bytes::copy_from_slice(&ctx.body[..self.config.max_capture_bytes])
            } else {
                ctx.body.clone()
            })
        };
        self.send(Event::Request(RequestEvent {
            id,
            at: crate::system_now(),
            stream: ctx.stream.to_owned(),
            upstream: ctx.upstream.to_owned(),
            method: ctx.method.as_str().to_owned(),
            path: ctx.path.to_owned(),
            headers,
            body_bytes: ctx.body.len(),
            body,
        }));
        Ok(())
    }

    fn on_attempt(&self, ctx: &mut AttemptCtx<'_>) {
        if let Some(state) = ctx.state.downcast_mut::<RequestState>() {
            let body = (self.config.capture_bodies
                && state.response == ResponseMode::Body
                && !ctx.body.is_empty())
            .then(|| ctx.body[..ctx.body.len().min(state.max_body)].to_vec());
            state.attempts.push(AttemptEvent {
                key: ctx.key.to_owned(),
                status: ctx.status,
                body,
                body_cut: ctx.body.len() > state.max_body,
            });
        }
    }

    fn on_response_head(&self, ctx: &mut ResponseHeadCtx<'_>) {
        if let Some(state) = ctx.state.downcast_mut::<RequestState>() {
            state.status = Some(ctx.status.as_u16());
            state.key = Some(ctx.key.to_owned());
            state.head_at = Some(Instant::now());
            if !ctx.upstream.is_empty() {
                state.request_upstream = ctx.upstream.to_owned();
            }
            if state.export.is_some() {
                state.usage.set_sse(export::is_event_stream(ctx.headers));
            }
        }
    }

    fn on_response_chunk(&self, ctx: &mut ChunkCtx<'_>) {
        if let Some(state) = ctx.state.downcast_mut::<RequestState>() {
            state.bytes += ctx.chunk.len() as u64;
            if state.export.is_some() {
                state.usage.feed(ctx.chunk.as_ref());
            }
            if self.config.capture_bodies && state.response == ResponseMode::Body {
                let room = state.max_body.saturating_sub(state.body.len());
                let take = ctx.chunk.len().min(room);
                state.body.extend_from_slice(&ctx.chunk[..take]);
                if take < ctx.chunk.len() {
                    state.body_truncated = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{HeaderMap, HeaderValue, Method, StatusCode};
    use serde_json::Value;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("reiki-requestlog-lib-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plugin(extra: &str, file: &std::path::Path) -> Box<dyn Plugin> {
        let text = format!("file = \"{}\"\n{extra}", file.display());
        build(&text.parse().unwrap()).unwrap()
    }

    /// Drives one request through the three hooks the way the relay does.
    fn drive(plugin: &dyn Plugin, headers: &[(&str, &str)], body: &str, status: u16) {
        let mut state = plugin.new_state();
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(
                http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        let mut payload = Bytes::from(body.to_owned());
        plugin
            .on_request(&mut RequestCtx::new(
                "zen",
                "zen",
                &Method::POST,
                "/zen/chat/completions",
                &mut map,
                &mut payload,
                state.as_mut(),
            ))
            .unwrap();
        plugin.on_attempt(&mut AttemptCtx::new(
            "zen-primary",
            Some(status),
            &[],
            state.as_mut(),
        ));
        let mut code = StatusCode::from_u16(status).unwrap();
        plugin.on_response_head(&mut ResponseHeadCtx::new(
            "zen-primary",
            &mut code,
            &mut HeaderMap::new(),
            state.as_mut(),
        ));
        for (chunk, is_last) in [("hel", false), ("lo", false), ("", true)] {
            let mut bytes = Bytes::from(chunk);
            plugin.on_response_chunk(&mut ChunkCtx::new(&mut bytes, is_last, state.as_mut()));
        }
    }

    fn lines(path: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_request_and_its_response_are_logged_and_correlated() {
        let dir = dir("pair");
        let path = dir.join("req.jsonl");
        let plugin = plugin(
            "capture_bodies = true\nbody = \"full\"\nheaders = [\"user-agent\"]",
            &path,
        );
        drive(
            plugin.as_ref(),
            &[
                ("user-agent", "client/1.0"),
                ("authorization", "Bearer client-secret-token"),
            ],
            r#"{"model":"m","messages":[{"content":"hi"}]}"#,
            200,
        );
        drop(plugin);

        let records = lines(&path);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["event"], "request");
        assert_eq!(records[1]["event"], "response");
        assert_eq!(records[0]["id"], records[1]["id"]);
        assert_eq!(records[0]["stream"], "zen");
        assert_eq!(records[0]["body"]["messages"][0]["content"], "hi");
        assert_eq!(records[1]["status"], 200);
        assert_eq!(records[1]["bytes"], 5);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("client-secret-token"),
            "credential leaked into the log"
        );
        assert!(
            !text.to_lowercase().contains("authorization"),
            "the credential header must not be logged"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_config_records_a_summary_and_no_body() {
        let dir = dir("default-body");
        let path = dir.join("req.jsonl");
        let plugin = plugin("", &path);
        let secret = ["sk-", "0123456789abcdef0123456789"].concat();
        let body = format!(
            r#"{{"model":"m","messages":[{{"content":"{secret}"}}],"tools":[{{"name":"bash","arguments":{{"command":"private"}}}}]}}"#
        );
        drive(plugin.as_ref(), &[], &body, 200);
        drop(plugin);

        let records = lines(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["body_bytes"], body.len());
        assert_eq!(records[0]["body_summary"]["messages"], 1);
        assert_eq!(records[0]["body_summary"]["tools"], 1);
        assert!(
            records[0].get("body").is_none(),
            "the request record must omit the body"
        );
        assert!(
            records[1].get("body").is_none(),
            "the response record must omit the body"
        );
        assert!(!text.contains(&secret), "the secret leaked into the log");
        assert!(
            !text.contains("private"),
            "the tool arguments leaked into the log"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_opt_in_records_a_scrubbed_size_capped_body() {
        let dir = dir("opt-in-body");
        let path = dir.join("req.jsonl");
        let plugin = plugin(
            "capture_bodies = true\nbody = \"full\"\nresponse = \"body\"\nmax_body_bytes = 64",
            &path,
        );
        let secret = ["sk-", "0123456789abcdef0123456789"].concat();
        let body = format!(r#"{{"content":"{secret}","pad":"{}"}}"#, "y".repeat(400));
        drive(plugin.as_ref(), &[], &body, 200);
        drop(plugin);

        let records = lines(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert!(
            records[0].get("body").is_some(),
            "the opt-in body must be recorded"
        );
        assert!(
            !text.contains(&secret),
            "the opt-in body leaked into the log"
        );
        assert!(
            text.contains("[REDACTED]"),
            "the opt-in body must be redacted"
        );
        let logged = records[0]["body"].as_str().unwrap();
        assert!(
            logged.len() <= 64,
            "the logged body must stay within the cap"
        );
        assert_eq!(records[0]["body_truncated"], true);
        assert_eq!(records[0]["body_bytes"], body.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opting_in_warns_at_startup() {
        use std::io::Write;
        use std::sync::Mutex;
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);

        impl<'a> MakeWriter<'a> for Buffer {
            type Writer = BufferWriter;

            fn make_writer(&'a self) -> Self::Writer {
                BufferWriter(Arc::clone(&self.0))
            }
        }

        struct BufferWriter(Arc<Mutex<Vec<u8>>>);

        impl Write for BufferWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let dir = dir("warn");
            let plugin = plugin("capture_bodies = true", &dir.join("req.jsonl"));
            drop(plugin);
            let _ = std::fs::remove_dir_all(&dir);
        });
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("capture_bodies"), "{text}");
        assert!(text.contains("WARN"), "{text}");
    }

    #[test]
    fn response_logging_can_be_turned_off() {
        let dir = dir("noresp");
        let path = dir.join("req.jsonl");
        let plugin = plugin("response = \"none\"", &path);
        drive(plugin.as_ref(), &[], "{}", 200);
        drop(plugin);
        let records = lines(&path);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["event"], "request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requests_get_distinct_ids() {
        let dir = dir("ids");
        let path = dir.join("req.jsonl");
        let plugin = plugin("response = \"none\"", &path);
        for _ in 0..50 {
            drive(plugin.as_ref(), &[], "{}", 200);
        }
        drop(plugin);
        let ids: std::collections::HashSet<String> = lines(&path)
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids.len(), 50);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dry_run_validates_without_touching_the_filesystem() {
        let dir = dir("dry");
        let path = dir.join("req.jsonl");
        let sock = dir.join("req.sock");
        let text = format!(
            "file = \"{}\"\nsocket = \"{}\"\ndry_run = true",
            path.display(),
            sock.display()
        );
        let plugin = build(&text.parse().unwrap()).unwrap();
        drive(plugin.as_ref(), &[], "{}", 200);
        drop(plugin);
        assert!(
            !path.exists() && !sock.exists(),
            "a dry run must not create anything"
        );
        assert!(
            build(
                &"dry_run = true\nbody = \"all\"\nfile = \"/x\""
                    .parse()
                    .unwrap()
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_config_or_unwritable_path_fails_the_build() {
        assert!(build(&"body = \"none\"".parse().unwrap()).is_err());
        let err = build(
            &"file = \"/nonexistent-dir-for-test/req.jsonl\""
                .parse()
                .unwrap(),
        )
        .err()
        .unwrap();
        assert!(err.starts_with("requestlog: cannot open"), "{err}");
    }

    #[test]
    fn a_full_queue_drops_records_instead_of_blocking() {
        let config = Config::parse(&"file = \"/unused\"\nqueue = 16".parse().unwrap()).unwrap();
        let (tx, _rx) = sync_channel::<Event>(config.queue);
        let log = RequestLog {
            config: Arc::new(config),
            tx: Some(tx),
            dropped: Arc::new(AtomicU64::new(0)),
            queued_bytes: Arc::new(AtomicU64::new(0)),
            warned: Arc::new(AtomicBool::new(false)),
            writer: None,
            export: None,
        };
        let started = Instant::now();
        for _ in 0..200 {
            drive(&log, &[], "{}", 200);
        }
        assert!(started.elapsed().as_secs() < 2, "hooks blocked");
        assert!(log.dropped.load(Ordering::Relaxed) > 0);
    }

    fn finding(id: &str) -> Event {
        Event::Finding(FindingEvent {
            id: id.to_owned(),
            at: SystemTime::now(),
            stream: String::new(),
            plugin: String::new(),
            kind: String::new(),
            detail: None,
            count: 1,
            blocked: false,
        })
    }

    #[test]
    fn the_queue_byte_budget_is_reserved_and_refused_at_the_cap() {
        let queued = AtomicU64::new(0);
        assert!(reserve(&queued, 10, 6));
        assert_eq!(queued.load(Ordering::Relaxed), 6);
        assert!(reserve(&queued, 10, 4));
        assert_eq!(queued.load(Ordering::Relaxed), 10);
        // A reservation that would pass the cap is refused and changes nothing.
        assert!(!reserve(&queued, 10, 1));
        assert_eq!(queued.load(Ordering::Relaxed), 10);
        // Released bytes can be reserved again.
        queued.fetch_sub(6, Ordering::Relaxed);
        assert!(reserve(&queued, 10, 6));
        assert_eq!(queued.load(Ordering::Relaxed), 10);
    }

    #[test]
    fn an_event_over_the_byte_cap_is_dropped_and_its_bytes_are_not_kept() {
        let (tx, _rx) = sync_channel::<Event>(16);
        let queued = AtomicU64::new(0);
        let dropped = AtomicU64::new(0);
        let warned = AtomicBool::new(false);
        // A finding's queued size is the sum of its strings: 50 bytes here.
        enqueue(
            &tx,
            &queued,
            50,
            &dropped,
            &warned,
            finding(&"i".repeat(50)),
        );
        assert_eq!(queued.load(Ordering::Relaxed), 50);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        enqueue(
            &tx,
            &queued,
            50,
            &dropped,
            &warned,
            finding(&"i".repeat(50)),
        );
        assert_eq!(
            queued.load(Ordering::Relaxed),
            50,
            "a dropped event must not keep its bytes"
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(warned.load(Ordering::Relaxed), "a drop warns once");
    }

    #[test]
    fn a_full_queue_releases_the_bytes_of_the_event_it_refuses() {
        let (tx, _rx) = sync_channel::<Event>(1);
        let queued = AtomicU64::new(0);
        let dropped = AtomicU64::new(0);
        let warned = AtomicBool::new(false);
        enqueue(&tx, &queued, 1000, &dropped, &warned, finding("a"));
        assert_eq!(queued.load(Ordering::Relaxed), 1);
        // The channel holds one event, so the second send fails: its bytes are released.
        enqueue(&tx, &queued, 1000, &dropped, &warned, finding("b"));
        assert_eq!(queued.load(Ordering::Relaxed), 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_writer_releases_queued_bytes_as_it_takes_an_event() {
        let dir = dir("release");
        let path = dir.join("req.jsonl");
        let config = Arc::new(
            Config::parse(&format!("file = \"{}\"", path.display()).parse().unwrap()).unwrap(),
        );
        let sinks = Sinks {
            file: Some(FileSink::open(&path, 0, 0).unwrap()),
            #[cfg(unix)]
            socket: None,
            syslog: None,
        };
        let (tx, rx) = sync_channel::<Event>(16);
        let queued = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let warned = Arc::new(AtomicBool::new(false));
        // Queue the event before the writer starts, so the reservation is observable.
        enqueue(
            &tx,
            &queued,
            config.queue_max_bytes,
            &dropped,
            &warned,
            finding("queued"),
        );
        assert!(queued.load(Ordering::Relaxed) > 0);
        let handle = writer::spawn(
            Arc::clone(&config),
            sinks,
            rx,
            Arc::clone(&dropped),
            Arc::clone(&queued),
        )
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::read_to_string(&path).map_or(true, |text| text.is_empty()) {
            assert!(
                Instant::now() < deadline,
                "the writer did not take the event"
            );
            std::thread::yield_now();
        }
        assert_eq!(queued.load(Ordering::Relaxed), 0);
        tx.send(Event::Shutdown).unwrap();
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_byte_cap_drops_records_instead_of_blocking_and_releases_them() {
        let config = Config::parse(
            &"file = \"/unused\"\nqueue_max_bytes = 1048576"
                .parse()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = sync_channel::<Event>(config.queue);
        let queued = Arc::new(AtomicU64::new(0));
        let log = RequestLog {
            config: Arc::new(config),
            tx: Some(tx),
            dropped: Arc::new(AtomicU64::new(0)),
            queued_bytes: Arc::clone(&queued),
            warned: Arc::new(AtomicBool::new(false)),
            writer: None,
            export: None,
        };
        let body = format!(r#"{{"content":"{}"}}"#, "y".repeat(300_000));
        let started = Instant::now();
        for _ in 0..40 {
            drive(&log, &[], &body, 200);
        }
        assert!(started.elapsed().as_secs() < 2, "hooks blocked");
        assert!(log.dropped.load(Ordering::Relaxed) > 0, "no drop counted");
        assert!(
            queued.load(Ordering::Relaxed) <= 1_048_576,
            "the queued bytes passed the cap: {}",
            queued.load(Ordering::Relaxed)
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_stream_carries_the_same_records_and_no_body_by_default() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let dir = dir("stream");
        let sock = dir.join("req.sock");
        let text = format!("socket = \"{}\"\nresponse = \"none\"", sock.display());
        let plugin = build(&text.parse().unwrap()).unwrap();

        let client = UnixStream::connect(&sock).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        drive(plugin.as_ref(), &[], r#"{"model":"streamed"}"#, 200);

        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(record["body_summary"]["model"], "streamed");
        assert!(
            record.get("body").is_none(),
            "the live stream record must omit the body"
        );
        drop(plugin);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_stream_honours_the_same_body_opt_in() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let dir = dir("stream-opt-in");
        let sock = dir.join("req.sock");
        let text = format!(
            "socket = \"{}\"\nresponse = \"none\"\ncapture_bodies = true\nbody = \"full\"\nmax_body_bytes = 64",
            sock.display()
        );
        let plugin = build(&text.parse().unwrap()).unwrap();

        let client = UnixStream::connect(&sock).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let secret = ["sk-", "0123456789abcdef0123456789"].concat();
        let body = format!(r#"{{"content":"{secret}","pad":"{}"}}"#, "z".repeat(400));
        drive(plugin.as_ref(), &[], &body, 200);

        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        let record: Value = serde_json::from_str(&line).unwrap();
        assert!(
            !line.contains(&secret),
            "the opt-in body leaked into the stream"
        );
        let logged = record["body"].as_str().unwrap_or_default();
        assert!(
            logged.contains("[REDACTED]"),
            "the opt-in body must be redacted"
        );
        assert!(
            logged.len() <= 64,
            "the logged body must stay within the cap"
        );
        assert_eq!(record["body_truncated"], true);
        drop(plugin);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every datagram the collector receives until the socket goes quiet.
    fn datagrams(peer: &std::net::UdpSocket) -> Vec<String> {
        peer.set_read_timeout(Some(std::time::Duration::from_millis(300)))
            .unwrap();
        let mut buf = [0u8; 65_536];
        let mut out = Vec::new();
        while let Ok((n, _)) = peer.recv_from(&mut buf) {
            out.push(String::from_utf8_lossy(&buf[..n]).into_owned());
        }
        out
    }

    #[test]
    fn syslog_carries_each_record_with_its_priority_beside_the_file() {
        let dir = dir("syslog-udp");
        let path = dir.join("req.jsonl");
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let text = format!(
            "file = \"{}\"\nsyslog = \"udp://{}\"\nsyslog_facility = \"local3\"\nsyslog_app_name = \"gateway\"",
            path.display(),
            peer.local_addr().unwrap()
        );
        let plugin = build(&text.parse().unwrap()).unwrap();
        drive(plugin.as_ref(), &[], r#"{"model":"m"}"#, 200);
        drive(plugin.as_ref(), &[], r#"{"model":"m"}"#, 503);
        plugin.on_event(&reiki_plugin::Event::Finding {
            id: "finding-id",
            stream: "zen",
            plugin: "phi",
            kind: "ssn",
            detail: None,
            count: 1,
            blocked: false,
        });
        drop(plugin);

        // local3 is facility 19: info is 152 + 6 = 158 and warning is 152 + 4 = 156.
        let messages = datagrams(&peer);
        let fields: Vec<&str> = messages
            .iter()
            .map(|m| m.split(' ').next().unwrap())
            .collect();
        assert_eq!(fields, ["<158>1", "<158>1", "<158>1", "<156>1", "<156>1"]);
        let msgids: Vec<&str> = messages
            .iter()
            .map(|m| m.split(' ').nth(5).unwrap())
            .collect();
        assert_eq!(
            msgids,
            ["request", "response", "request", "response", "finding"]
        );
        assert!(messages.iter().all(|m| m.contains(" gateway ")));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_down_collector_never_blocks_requests_and_the_file_keeps_every_record() {
        let dir = dir("syslog-down");
        let path = dir.join("req.jsonl");
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let text = format!("file = \"{}\"\nsyslog = \"tcp://{closed}\"", path.display());
        let plugin = build(&text.parse().unwrap()).unwrap();
        let started = Instant::now();
        for _ in 0..300 {
            drive(plugin.as_ref(), &[], "{}", 200);
        }
        assert!(started.elapsed().as_secs() < 2, "hooks blocked");
        drop(plugin);

        let records = lines(&path);
        assert_eq!(records.len(), 600);
        assert!(
            records.iter().all(|r| r["event"] != "dropped"),
            "syslog losses leaked into the file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_bytes_captured_per_request_are_capped() {
        let dir = dir("capture");
        let path = dir.join("req.jsonl");
        let plugin = plugin(
            "capture_bodies = true\nbody = \"full\"\nmax_capture_bytes = 64",
            &path,
        );
        let body = format!(r#"{{"content":"{}"}}"#, "y".repeat(10_000));
        drive(plugin.as_ref(), &[], &body, 200);
        drop(plugin);
        let records = lines(&path);
        assert_eq!(records[0]["body_bytes"], body.len());
        assert_eq!(records[0]["body_truncated"], true);
        assert!(records[0]["body"].as_str().unwrap().len() <= 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_body_within_the_cap_is_logged_whole() {
        let dir = dir("capture-ok");
        let path = dir.join("req.jsonl");
        let plugin = plugin(
            "capture_bodies = true\nbody = \"full\"\nmax_capture_bytes = 64",
            &path,
        );
        drive(plugin.as_ref(), &[], r#"{"a":1}"#, 200);
        drop(plugin);
        let records = lines(&path);
        assert_eq!(records[0]["body"]["a"], 1);
        assert!(records[0].get("body_truncated").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
