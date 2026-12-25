use crate::lang::hot::r#type::{HotResult, untype_recursive};
use crate::outbound::DestinationPolicy;
use crate::val::Val;
use crate::val::ValIndexMap;
use crate::{validate_args, validate_args_range};
use serde_json::Value as JsonValue;
use std::time::Duration;
use url::Url;

const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECTS: usize = 10;
/// How long a plain request may take, body included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a stream may go without a byte. A model can think this long before
/// it answers, and some providers hold their headers until then.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a request may go on.
#[derive(Clone, Copy)]
enum TimeLimit {
    /// The whole exchange, up to the body's last byte.
    Total(Duration),
    /// Each wait for data, the headers included. Data starts the wait over.
    Idle(Duration),
}

/// What bounds a streaming response, and whether its request may be redirected.
#[derive(Clone, Copy)]
struct StreamOptions {
    max_response_bytes: usize,
    idle_timeout: Duration,
    follow_redirects: bool,
}

fn err_val(msg: String) -> Val {
    Val::err(Val::from(msg))
}

/// A request's `follow-redirects`: redirects are followed unless it is false.
fn follow_redirects(request: &ValIndexMap, fn_name: &str) -> Result<bool, Val> {
    match request.get(&Val::from("follow-redirects")) {
        None | Some(Val::Null) => Ok(true),
        Some(Val::Bool(follow)) => Ok(*follow),
        Some(_) => Err(err_val(format!(
            "{fn_name}: follow-redirects must be true or false"
        ))),
    }
}

/// Make an HTTP request.
///
/// Accepts either:
/// - 1 arg: a Map/HttpRequest with `method`, `url`, and optionally `headers`,
///   `body`, `follow-redirects`
/// - 4 args: positional (method, url, headers, body)
pub fn request(args: &[Val]) -> HotResult<Val> {
    request_with_policy(
        args,
        DestinationPolicy::AllowPrivate,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
}

pub fn request_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    request_with_policy(
        args,
        DestinationPolicy::from_vm(vm),
        vm.get_conf()
            .get_int_or_default("http.max-response-bytes", DEFAULT_MAX_RESPONSE_BYTES as i64)
            .max(1) as usize,
    )
}

fn request_with_policy(
    args: &[Val],
    policy: DestinationPolicy,
    max_response_bytes: usize,
) -> HotResult<Val> {
    let (method, url, headers, body);
    let mut follow = true;

    if args.len() == 1 {
        // Single arg: expect a Map (possibly typed as HttpRequest).
        // Strip type wrapping so {$type, $val: {…}} or {$type, field…}
        // both resolve to a plain map with the domain fields.
        let untyped = match untype_recursive(&args[0]) {
            HotResult::Ok(v) => v,
            _ => args[0].clone(),
        };
        let map = match &untyped {
            Val::Map(m) => m,
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: expected an HttpRequest or Map".to_string(),
                ));
            }
        };

        method = match map.get(&Val::from("method")) {
            Some(Val::Str(s)) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: method is required and must be a string".to_string(),
                ));
            }
        };

        url = match map.get(&Val::from("url")) {
            Some(Val::Str(s)) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: url is required and must be a string".to_string(),
                ));
            }
        };

        headers = match map.get(&Val::from("headers")) {
            Some(Val::Map(m)) => m.clone(),
            Some(Val::Null) | None => std::sync::Arc::new(ValIndexMap::default().into()),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: headers must be a map".to_string(),
                ));
            }
        };

        body = match map.get(&Val::from("body")) {
            Some(val) if !matches!(val, Val::Null) => val.clone(),
            _ => Val::from(""),
        };

        follow = match follow_redirects(map, "::hot::http/request") {
            Ok(follow) => follow,
            Err(error) => return HotResult::Err(error),
        };
    } else if args.len() == 4 {
        // Positional: (method, url, headers, body)
        method = match &args[0] {
            Val::Str(s) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: method must be a string".to_string(),
                ));
            }
        };

        url = match &args[1] {
            Val::Str(s) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: url must be a string".to_string(),
                ));
            }
        };

        headers = match &args[2] {
            Val::Map(m) => m.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request: headers must be a map".to_string(),
                ));
            }
        };

        body = args[3].clone();
    } else {
        return HotResult::Err(err_val(
            "::hot::http/request: expected 1 arg (HttpRequest/Map) or 4 args (method, url, headers, body)".to_string(),
        ));
    }

    // Bridge sync→async. Since VM execution runs in spawn_blocking context,
    // we use Handle::block_on directly (block_in_place panics from spawn_blocking).
    super::native_io::block_on_hot("::hot::http/request", async {
        make_http_request(
            &method,
            &url,
            &headers,
            &body,
            policy,
            max_response_bytes,
            follow,
        )
        .await
    })
}

/// Build the User-Agent string, appending hot version to any user-provided value
fn build_user_agent(headers: &ValIndexMap) -> String {
    let hot_ua = format!("hot/{}", crate::build_info::VERSION);

    // Check if user provided a User-Agent header
    let user_ua = headers
        .iter()
        .find(|(k, _)| matches!(k, Val::Str(s) if s.eq_ignore_ascii_case("user-agent")))
        .and_then(|(_, v)| {
            if let Val::Str(s) = v {
                Some((**s).to_owned())
            } else {
                None
            }
        });

    match user_ua {
        Some(ua) => format!("{} {}", ua, hot_ua),
        None => hot_ua,
    }
}

fn normalized_content_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase()
}

fn is_textual_content_type(content_type: &str) -> bool {
    let normalized = normalized_content_type(content_type);
    normalized.starts_with("text/")
        || normalized == "application/json"
        || normalized == "application/ld+json"
        || normalized == "application/x-ndjson"
        || normalized == "application/xml"
        || normalized == "application/xhtml+xml"
        || normalized == "application/javascript"
        || normalized == "application/x-www-form-urlencoded"
        || normalized == "image/svg+xml"
        || normalized.ends_with("+json")
        || normalized.ends_with("+xml")
}

fn response_body_val(bytes: Vec<u8>, content_type: Option<&str>) -> Val {
    if content_type.is_some_and(|ct| !is_textual_content_type(ct)) {
        return Val::bytes(bytes);
    }

    match String::from_utf8(bytes) {
        Ok(text) => match serde_json::from_str::<JsonValue>(&text) {
            Ok(json) => serde_json::from_value(json).unwrap_or(Val::from(text)),
            Err(_) => Val::from(text),
        },
        Err(err) => Val::bytes(err.into_bytes()),
    }
}

async fn send_with_redirect_validation(
    method: &str,
    url: &str,
    headers: &ValIndexMap,
    body: &Val,
    policy: DestinationPolicy,
    time_limit: TimeLimit,
    follow_redirects: bool,
) -> Result<reqwest::Response, Val> {
    let mut method = reqwest::Method::from_bytes(method.to_uppercase().as_bytes())
        .map_err(|_| err_val(format!("::hot::http/request: unsupported method: {method}")))?;
    if !matches!(
        method,
        reqwest::Method::GET
            | reqwest::Method::POST
            | reqwest::Method::PUT
            | reqwest::Method::DELETE
            | reqwest::Method::PATCH
            | reqwest::Method::HEAD
            | reqwest::Method::OPTIONS
    ) {
        return Err(err_val(format!(
            "::hot::http/request: unsupported method: {method}"
        )));
    }
    let mut current_url =
        Url::parse(url).map_err(|e| err_val(format!("::hot::http/request: invalid URL: {e}")))?;
    if current_url.scheme() != "http" && current_url.scheme() != "https" {
        return Err(err_val(
            "::hot::http/request: URL scheme must be http or https".to_string(),
        ));
    }

    body.check_shape("::hot::http/request body")
        .map_err(Val::from)?;
    let (mut body_bytes, body_is_json) = match body {
        Val::Str(s) if !s.is_empty() => (Some(s.as_bytes().to_vec()), false),
        Val::Bytes(bytes) if !bytes.is_empty() => (Some(bytes.to_vec()), false),
        Val::Map(_) | Val::Vec(_) => {
            let json_value: JsonValue = body.into();
            (Some(json_value.to_string().into_bytes()), true)
        }
        _ => (None, false),
    };
    let original_origin = current_url.origin();

    let idle_read_timeout = match time_limit {
        TimeLimit::Total(_) => None,
        TimeLimit::Idle(limit) => Some(limit),
    };
    let client = policy
        .pooled_http_client(idle_read_timeout)
        .map_err(|e| err_val(format!("::hot::http/request: {e}")))?;
    let user_agent = build_user_agent(headers);

    for redirect_count in 0..=MAX_REDIRECTS {
        policy
            .check_url_literal(&current_url)
            .map_err(|e| err_val(format!("::hot::http/request: {e}")))?;
        let mut request = client
            .request(method.clone(), current_url.clone())
            .header(reqwest::header::USER_AGENT, &user_agent);
        if let TimeLimit::Total(limit) = time_limit {
            request = request.timeout(limit);
        }
        let same_origin = current_url.origin() == original_origin;
        for (key, value) in headers {
            if let (Val::Str(key), Val::Str(value)) = (key, value)
                && !key.eq_ignore_ascii_case("user-agent")
                && !key.eq_ignore_ascii_case("host")
                && (same_origin
                    || !matches!(
                        key.to_ascii_lowercase().as_str(),
                        "authorization" | "cookie" | "proxy-authorization"
                    ))
            {
                request = request.header(&**key, &**value);
            }
        }
        if body_is_json && body_bytes.is_some() {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
        }
        if let Some(bytes) = &body_bytes {
            request = request.body(bytes.clone());
        }

        let response = request
            .send()
            .await
            .map_err(|e| err_val(format!("::hot::http/request: request failed: {e}")))?;
        // A 3xx without a `Location` is a final response, not a redirect:
        // `304 Not Modified`, or `308 Resume Incomplete` from resumable
        // upload APIs (Google Drive), which carries `Range` instead.
        if !follow_redirects
            || !response.status().is_redirection()
            || !response.headers().contains_key(reqwest::header::LOCATION)
        {
            return Ok(response);
        }
        if redirect_count == MAX_REDIRECTS {
            return Err(err_val(format!(
                "::hot::http/request: exceeded {MAX_REDIRECTS} redirects"
            )));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                err_val("::hot::http/request: redirect missing valid Location".to_string())
            })?;
        current_url = current_url.join(location).map_err(|e| {
            err_val(format!(
                "::hot::http/request: invalid redirect Location: {e}"
            ))
        })?;
        match response.status() {
            reqwest::StatusCode::SEE_OTHER => {
                method = reqwest::Method::GET;
                body_bytes = None;
            }
            reqwest::StatusCode::MOVED_PERMANENTLY | reqwest::StatusCode::FOUND
                if method == reqwest::Method::POST =>
            {
                method = reqwest::Method::GET;
                body_bytes = None;
            }
            _ => {}
        }
    }
    unreachable!()
}

async fn make_http_request(
    method: &str,
    url: &str,
    headers: &ValIndexMap,
    body: &Val,
    policy: DestinationPolicy,
    max_response_bytes: usize,
    follow_redirects: bool,
) -> HotResult<Val> {
    let time_limit = TimeLimit::Total(REQUEST_TIMEOUT);
    let response = match send_with_redirect_validation(
        method,
        url,
        headers,
        body,
        policy,
        time_limit,
        follow_redirects,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => return HotResult::Err(error),
    };

    // Build response object
    let status = response.status().as_u16() as i64;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());

    // Get headers
    let mut response_headers: ValIndexMap = ValIndexMap::default();
    for (key, value) in response.headers().iter() {
        if let Ok(v) = value.to_str() {
            response_headers.insert(Val::from(key.to_string()), Val::from(v.to_string()));
        }
    }

    if response
        .content_length()
        .is_some_and(|length| length > max_response_bytes as u64)
    {
        return HotResult::Err(err_val(format!(
            "::hot::http/request: response Content-Length exceeds {} bytes",
            max_response_bytes
        )));
    }
    let mut body_bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(e) => {
                return HotResult::Err(err_val(format!(
                    "::hot::http/request: failed to read body: {e}"
                )));
            }
        };
        let Some(new_len) = body_bytes.len().checked_add(chunk.len()) else {
            return HotResult::Err(err_val(
                "::hot::http/request: response body length overflow".to_string(),
            ));
        };
        if new_len > max_response_bytes {
            return HotResult::Err(err_val(format!(
                "::hot::http/request: response body exceeds {} bytes",
                max_response_bytes
            )));
        }
        body_bytes.extend_from_slice(&chunk);
    }

    let body_bytes_val = Val::bytes(body_bytes.clone());
    let body_val = response_body_val(body_bytes, content_type.as_deref());

    // Build response map
    let mut response_map: ValIndexMap = ValIndexMap::default();
    response_map.insert(Val::from("status"), Val::Int(status));
    response_map.insert(Val::from("headers"), Val::map(response_headers));
    response_map.insert(Val::from("body"), body_val);
    response_map.insert(Val::from("body-bytes"), body_bytes_val);

    HotResult::Ok(Val::constructed("::hot::http/HttpResponse", response_map))
}

/// Make an HTTP GET request
pub fn get(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::http/get", args, 1);

    let url = match &args[0] {
        Val::Str(s) => s.clone(),
        _ => return HotResult::Err(err_val("::hot::http/get: url must be a string".to_string())),
    };

    request(&[
        Val::from("GET"),
        Val::from(url),
        Val::map_empty(),
        Val::from(""),
    ])
}

fn request_method_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    fn_name: &str,
    method: &str,
    args: &[Val],
    body_optional: bool,
) -> HotResult<Val> {
    if (body_optional && !(1..=2).contains(&args.len())) || (!body_optional && args.len() != 1) {
        return HotResult::Err(err_val(format!("{fn_name}: invalid argument count")));
    }
    let url = match &args[0] {
        Val::Str(url) => url.clone(),
        _ => return HotResult::Err(err_val(format!("{fn_name}: url must be a string"))),
    };
    let body = args.get(1).cloned().unwrap_or_else(|| Val::from(""));
    request_with_policy(
        &[Val::from(method), Val::from(url), Val::map_empty(), body],
        DestinationPolicy::from_vm(vm),
        vm.get_conf()
            .get_int_or_default("http.max-response-bytes", DEFAULT_MAX_RESPONSE_BYTES as i64)
            .max(1) as usize,
    )
}

pub fn get_vm(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    request_method_vm(vm, "::hot::http/get", "GET", args, false)
}

/// Make an HTTP POST request
pub fn post(args: &[Val]) -> HotResult<Val> {
    validate_args_range!("::hot::http/post", args, 1, 2);

    let url = match &args[0] {
        Val::Str(s) => s.clone(),
        _ => {
            return HotResult::Err(err_val(
                "::hot::http/post: url must be a string".to_string(),
            ));
        }
    };

    let body = if args.len() > 1 {
        args[1].clone()
    } else {
        Val::from("")
    };

    request(&[Val::from("POST"), Val::from(url), Val::map_empty(), body])
}

pub fn post_vm(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    request_method_vm(vm, "::hot::http/post", "POST", args, true)
}

/// Make an HTTP PUT request
pub fn put(args: &[Val]) -> HotResult<Val> {
    validate_args_range!("::hot::http/put", args, 1, 2);

    let url = match &args[0] {
        Val::Str(s) => s.clone(),
        _ => return HotResult::Err(err_val("::hot::http/put: url must be a string".to_string())),
    };

    let body = if args.len() > 1 {
        args[1].clone()
    } else {
        Val::from("")
    };

    request(&[Val::from("PUT"), Val::from(url), Val::map_empty(), body])
}

pub fn put_vm(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    request_method_vm(vm, "::hot::http/put", "PUT", args, true)
}

/// Make an HTTP DELETE request
pub fn delete(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::http/delete", args, 1);

    let url = match &args[0] {
        Val::Str(s) => s.clone(),
        _ => {
            return HotResult::Err(err_val(
                "::hot::http/delete: url must be a string".to_string(),
            ));
        }
    };

    request(&[
        Val::from("DELETE"),
        Val::from(url),
        Val::map_empty(),
        Val::from(""),
    ])
}

pub fn delete_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    request_method_vm(vm, "::hot::http/delete", "DELETE", args, false)
}

// ============================================================================
// Streaming HTTP Support
// ============================================================================

use bytes::Bytes;
use futures::StreamExt;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

use crate::lang::hot::iter::{HotIterator, IteratorBox};

/// HTTP Stream Iterator - yields chunks from a streaming HTTP response
#[derive(Debug)]
pub struct HttpStreamIterator {
    /// Receiver for chunks from the background streaming task
    receiver: Arc<Mutex<mpsc::Receiver<Result<Bytes, String>>>>,
    /// Response status code
    pub status: i64,
    /// Response headers
    pub headers: ValIndexMap,
    /// Stream format hint (e.g., "sse", "ndjson", "raw")
    pub format: String,
    /// Bytes not yet decoded: a partial SSE event or NDJSON line, or the start
    /// of a raw chunk's split character. A chunk can end inside a character, so
    /// text decodes only once it's whole.
    sse_buffer: Vec<u8>,
    /// How far `sse_buffer` has been read without finding its first event's or
    /// line's end, so each chunk is read once however long that event is.
    scan: BufferScan,
    /// Complete SSE events parsed from the last chunk but not yet yielded
    pending_sse_events: VecDeque<Val>,
    /// Whether the stream is exhausted
    done: bool,
}

impl HotIterator for HttpStreamIterator {
    /// The next value, or the end. A chunk can hold no whole event or line,
    /// which is nothing to yield, so this reads on until there is something.
    fn next(&mut self) -> Result<(Val, bool), String> {
        loop {
            if let Some(event) = self.pending_sse_events.pop_front() {
                return Ok((event, false));
            }

            if self.done {
                return Ok((Val::Null, true));
            }

            // Block until the next chunk arrives, waking as soon as it does
            // and observing cancellation and the deadline meanwhile. Park
            // before taking the receiver lock: resuming can wait for a run
            // slot, which must not happen while holding the lock.
            let chunk: Result<Option<Bytes>, String> = {
                let _parked = super::native_io::park_current().map_err(|e| e.to_string())?;
                let mut guard = self
                    .receiver
                    .lock()
                    .map_err(|e: std::sync::PoisonError<_>| e.to_string())?;
                match super::native_io::recv_blocking(&mut guard, None)? {
                    super::native_io::Received::Item(value) => value.map(Some),
                    super::native_io::Received::Closed | super::native_io::Received::TimedOut => {
                        Ok(None)
                    }
                }
            };

            match chunk? {
                Some(bytes) => match self.format.as_str() {
                    "sse" => self.parse_sse_chunk(&bytes),
                    "ndjson" => self.parse_ndjson_chunk(&bytes),
                    _ => {
                        if let Some(value) = self.parse_raw_chunk(&bytes) {
                            return Ok((value, false));
                        }
                    }
                },
                None => {
                    self.done = true;
                    // Flush what's left: a last event with no blank line, a
                    // last NDJSON line with no newline, or the bytes of a
                    // character the stream cut off
                    let remaining = std::mem::take(&mut self.sse_buffer);
                    match self.format.as_str() {
                        "sse" => self
                            .pending_sse_events
                            .extend(Self::parse_sse_event(&String::from_utf8_lossy(&remaining))),
                        "ndjson" => self
                            .pending_sse_events
                            .extend(Self::parse_ndjson_line(&remaining)),
                        _ if remaining.is_empty() => {}
                        _ => self.pending_sse_events.push_back(Val::bytes(remaining)),
                    }
                }
            }
        }
    }

    fn stream_data_type(&self) -> Option<&str> {
        Some(match self.format.as_str() {
            "sse" => "http:sse:event",
            "ndjson" => "http:ndjson:line",
            _ => "http:chunk",
        })
    }

    fn should_emit_stream_data(&self) -> bool {
        true // Always emit stream:data for HTTP streams
    }
}

/// Where reading a buffer stopped: no event or line ends before `at`.
#[derive(Debug, Clone, Copy, Default)]
struct BufferScan {
    /// The next byte to look at.
    at: usize,
    /// Where the line holding `at` starts. Only SSE needs it.
    line_start: usize,
}

/// The first SSE event in `buffer`, as `(its length, where the next one
/// starts)`, once its blank line has arrived. A line ends in LF, CR or CRLF.
///
/// Reads on from `scan`, which goes back to the start for the next event once
/// this one ends.
///
/// A CR at the end of `buffer` may be half of a CRLF. Taking it as a whole line
/// ending is safe when it ends a blank line: the LF that follows reads as one
/// more blank line, an empty event. When it ends any other line, the event isn't
/// over, so the scan stops before it and waits for the LF.
fn find_sse_event(buffer: &[u8], scan: &mut BufferScan) -> Option<(usize, usize)> {
    while scan.at < buffer.len() {
        let line_ending = match buffer[scan.at] {
            b'\r' if buffer.get(scan.at + 1) == Some(&b'\n') => 2,
            b'\r' | b'\n' => 1,
            _ => {
                scan.at += 1;
                continue;
            }
        };
        if scan.at == scan.line_start {
            let event_len = scan.at;
            *scan = BufferScan::default();
            return Some((event_len, event_len + line_ending));
        }
        if buffer[scan.at] == b'\r' && scan.at + 1 == buffer.len() {
            break;
        }
        scan.at += line_ending;
        scan.line_start = scan.at;
    }
    None
}

/// How many bytes at the end of `bytes` start a character that isn't whole yet.
/// None do unless all before them is text, so binary data passes through.
fn split_character_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => bytes.len() - error.valid_up_to(),
        _ => 0,
    }
}

impl HttpStreamIterator {
    /// Parse SSE (Server-Sent Events) chunk - buffers data and queues complete events
    ///
    /// HTTP chunks often coalesce several SSE frames, and Anthropic's first
    /// chunk does. `next` takes one event per call from this queue, so every
    /// event, the first included, reaches a consumer the same way.
    fn parse_sse_chunk(&mut self, bytes: &Bytes) {
        self.sse_buffer.extend_from_slice(bytes);

        let mut start = 0;
        while let Some((event_len, next)) =
            find_sse_event(&self.sse_buffer[start..], &mut self.scan)
        {
            let event = &self.sse_buffer[start..start + event_len];
            self.pending_sse_events
                .extend(Self::parse_sse_event(&String::from_utf8_lossy(event)));
            start += next;
        }
        self.drop_parsed(start);
    }

    /// Drop the first `len` bytes of the buffer, whose events are all queued.
    /// What stays moves to a buffer of its own size, so one large event's
    /// memory isn't held for the rest of the stream.
    fn drop_parsed(&mut self, len: usize) {
        if len > 0 {
            self.sse_buffer = self.sse_buffer.split_off(len);
        }
    }

    /// Parse a single SSE event string into a Val
    fn parse_sse_event(event_str: &str) -> Option<Val> {
        let mut event_type = String::new();
        let mut data_lines = Vec::new();
        let mut id = None;

        for line in event_str.split(['\r', '\n']) {
            if let Some(stripped) = line.strip_prefix("event:") {
                event_type = stripped.trim().to_string();
            } else if let Some(stripped) = line.strip_prefix("data:") {
                data_lines.push(stripped.trim().to_string());
            } else if let Some(stripped) = line.strip_prefix("id:") {
                id = Some(stripped.trim().to_string());
            }
        }

        if data_lines.is_empty() && event_type.is_empty() {
            return None;
        }

        let data_str = data_lines.join("\n");

        // Try to parse data as JSON
        let data_val: Val = match serde_json::from_str::<JsonValue>(&data_str) {
            Ok(json) => serde_json::from_value(json).unwrap_or(Val::from(data_str.clone())),
            Err(_) => Val::from(data_str),
        };

        let mut event_map: ValIndexMap = ValIndexMap::default();
        if !event_type.is_empty() {
            event_map.insert(Val::from("event"), Val::from(event_type));
        }
        event_map.insert(Val::from("data"), data_val);
        if let Some(id_str) = id {
            event_map.insert(Val::from("id"), Val::from(id_str));
        }

        Some(Val::map(event_map))
    }

    /// Parse NDJSON (newline-delimited JSON) chunk - buffers data and queues
    /// complete lines
    ///
    /// `next` takes one value per call from the queue, as it does for SSE, so
    /// a stream reads the same however the network split it.
    fn parse_ndjson_chunk(&mut self, bytes: &Bytes) {
        self.sse_buffer.extend_from_slice(bytes);

        let mut start = 0;
        while let Some(len) = self.sse_buffer[self.scan.at..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let end = self.scan.at + len + 1;
            self.pending_sse_events
                .extend(Self::parse_ndjson_line(&self.sse_buffer[start..end]));
            start = end;
            self.scan.at = end;
        }
        self.drop_parsed(start);
        self.scan.at = self.sse_buffer.len();
    }

    /// A line of NDJSON as its value, or as its text when it isn't JSON. None
    /// for a blank line.
    fn parse_ndjson_line(bytes: &[u8]) -> Option<Val> {
        let text = String::from_utf8_lossy(bytes);
        let line = text.trim();
        if line.is_empty() {
            return None;
        }
        Some(
            serde_json::from_str::<JsonValue>(line)
                .ok()
                .and_then(|json| serde_json::from_value(json).ok())
                .unwrap_or_else(|| Val::from(line)),
        )
    }

    /// A raw chunk as Str, or as Bytes when it isn't text. The start of a
    /// character split across chunks waits for the rest, or None if that's all
    /// there is. Every byte still arrives, and text stays Str.
    fn parse_raw_chunk(&mut self, bytes: &Bytes) -> Option<Val> {
        let mut chunk = std::mem::take(&mut self.sse_buffer);
        chunk.extend_from_slice(bytes);
        self.sse_buffer = chunk.split_off(chunk.len() - split_character_len(&chunk));

        if chunk.is_empty() {
            return None;
        }
        Some(match String::from_utf8(chunk) {
            Ok(text) => Val::from(text),
            Err(error) => Val::bytes(error.into_bytes()),
        })
    }
}

/// Make a streaming HTTP request that returns an iterator
///
/// # Arguments
/// * `method` - HTTP method (GET, POST, etc.)
/// * `url` - Request URL
/// * `headers` - Request headers
/// * `body` - Request body
/// * `format` - Stream format: "sse", "ndjson", or "raw" (optional, default "raw")
///
/// # Returns
/// * A map with `{status: Int, headers: Map, body: Iterator}`
///
/// Accepts either:
/// - 1 arg: a Map/HttpRequest (format defaults to "raw")
/// - 2 args: a Map/HttpRequest + format string
/// - 4 args: positional (method, url, headers, body) — format defaults to "raw"
/// - 5 args: positional (method, url, headers, body, format)
pub fn request_stream(args: &[Val]) -> HotResult<Val> {
    request_stream_with_policy(
        args,
        DestinationPolicy::AllowPrivate,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
}

pub fn request_stream_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    request_stream_with_policy(
        args,
        DestinationPolicy::from_vm(vm),
        vm.get_conf()
            .get_int_or_default(
                "http.max-stream-response-bytes",
                DEFAULT_MAX_RESPONSE_BYTES as i64,
            )
            .max(1) as usize,
    )
}

fn request_stream_with_policy(
    args: &[Val],
    policy: DestinationPolicy,
    max_response_bytes: usize,
) -> HotResult<Val> {
    let (method, url, headers, body, format);
    let mut follow = true;

    if args.len() <= 2 {
        // 1-2 args: Map/HttpRequest [, format]
        if args.is_empty() {
            return HotResult::Err(err_val(
                "::hot::http/request-stream: expected 1-2 args (HttpRequest/Map [, format]) or 4-5 args (method, url, headers, body [, format])".to_string(),
            ));
        }

        // Strip type wrapping (same as request)
        let untyped = match untype_recursive(&args[0]) {
            HotResult::Ok(v) => v,
            _ => args[0].clone(),
        };
        let map = match &untyped {
            Val::Map(m) => m,
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: expected an HttpRequest or Map".to_string(),
                ));
            }
        };

        method = match map.get(&Val::from("method")) {
            Some(Val::Str(s)) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: method is required and must be a string"
                        .to_string(),
                ));
            }
        };

        url = match map.get(&Val::from("url")) {
            Some(Val::Str(s)) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: url is required and must be a string".to_string(),
                ));
            }
        };

        headers = match map.get(&Val::from("headers")) {
            Some(Val::Map(m)) => m.clone(),
            Some(Val::Null) | None => std::sync::Arc::new(ValIndexMap::default().into()),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: headers must be a map".to_string(),
                ));
            }
        };

        body = match map.get(&Val::from("body")) {
            Some(val) if !matches!(val, Val::Null) => val.clone(),
            _ => Val::from(""),
        };

        follow = match follow_redirects(map, "::hot::http/request-stream") {
            Ok(follow) => follow,
            Err(error) => return HotResult::Err(error),
        };

        format = if args.len() > 1 {
            match &args[1] {
                Val::Str(s) => (**s).to_owned(),
                _ => "raw".to_string(),
            }
        } else {
            "raw".to_string()
        };
    } else if args.len() == 4 || args.len() == 5 {
        // 4-5 args: positional (method, url, headers, body [, format])
        method = match &args[0] {
            Val::Str(s) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: method must be a string".to_string(),
                ));
            }
        };

        url = match &args[1] {
            Val::Str(s) => s.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: url must be a string".to_string(),
                ));
            }
        };

        headers = match &args[2] {
            Val::Map(m) => m.clone(),
            _ => {
                return HotResult::Err(err_val(
                    "::hot::http/request-stream: headers must be a map".to_string(),
                ));
            }
        };

        body = args[3].clone();

        format = if args.len() > 4 {
            match &args[4] {
                Val::Str(s) => (**s).to_owned(),
                _ => "raw".to_string(),
            }
        } else {
            "raw".to_string()
        };
    } else {
        return HotResult::Err(err_val(
            "::hot::http/request-stream: expected 1-2 args (HttpRequest/Map [, format]) or 4-5 args (method, url, headers, body [, format])".to_string(),
        ));
    }

    // Bridge sync→async. Since VM execution runs in spawn_blocking context,
    // we use Handle::block_on directly (block_in_place panics from spawn_blocking).
    super::native_io::block_on_hot("::hot::http/request", async {
        make_streaming_request(
            &method,
            &url,
            &headers,
            &body,
            &format,
            policy,
            StreamOptions {
                max_response_bytes,
                idle_timeout: STREAM_IDLE_TIMEOUT,
                follow_redirects: follow,
            },
        )
        .await
    })
}

async fn make_streaming_request(
    method: &str,
    url: &str,
    headers: &ValIndexMap,
    body: &Val,
    format: &str,
    policy: DestinationPolicy,
    options: StreamOptions,
) -> HotResult<Val> {
    let StreamOptions {
        max_response_bytes,
        idle_timeout,
        follow_redirects,
    } = options;
    // A stream gets no total: a model's reply can outrun any, with bytes still coming.
    let time_limit = TimeLimit::Idle(idle_timeout);
    let response = match send_with_redirect_validation(
        method,
        url,
        headers,
        body,
        policy,
        time_limit,
        follow_redirects,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => return HotResult::Err(error),
    };
    if response
        .content_length()
        .is_some_and(|length| length > max_response_bytes as u64)
    {
        return HotResult::Err(err_val(format!(
            "::hot::http/request-stream: response Content-Length exceeds {} bytes",
            max_response_bytes
        )));
    }

    let status = response.status().as_u16() as i64;
    // A refused call's body holds the reason, and it's no stream of this format.
    let format = if status >= 400 { "raw" } else { format };

    // Get headers
    let mut response_headers: ValIndexMap = ValIndexMap::default();
    for (key, value) in response.headers().iter() {
        if let Ok(v) = value.to_str() {
            response_headers.insert(Val::from(key.to_string()), Val::from(v.to_string()));
        }
    }

    // Create a channel to stream chunks
    let (tx, rx) = mpsc::channel::<Result<Bytes, String>>(32);

    // Spawn a task to stream the response body
    let mut byte_stream = response.bytes_stream();
    tokio::spawn(async move {
        let mut total_bytes = 0usize;
        while let Some(chunk_result) = byte_stream.next().await {
            let send_result: Result<(), mpsc::error::SendError<Result<Bytes, String>>> =
                match chunk_result {
                    Ok(bytes) => {
                        total_bytes = match total_bytes.checked_add(bytes.len()) {
                            Some(total) if total <= max_response_bytes => total,
                            _ => {
                                let _ = tx
                                    .send(Err(format!(
                                        "response body exceeds {} bytes",
                                        max_response_bytes
                                    )))
                                    .await;
                                break;
                            }
                        };
                        tx.send(Ok(bytes)).await
                    }
                    Err(e) => {
                        let message = if e.is_timeout() {
                            format!("no data for {idle_timeout:?}")
                        } else {
                            e.to_string()
                        };
                        let _ = tx.send(Err(message)).await;
                        break;
                    }
                };
            if send_result.is_err() {
                // Receiver dropped, stop streaming
                break;
            }
        }
        // Channel closes when tx is dropped
    });

    // Create the iterator
    let iterator = HttpStreamIterator {
        receiver: Arc::new(Mutex::new(rx)),
        status,
        headers: response_headers.clone(),
        format: format.to_string(),
        sse_buffer: Vec::new(),
        scan: BufferScan::default(),
        pending_sse_events: VecDeque::new(),
        done: false,
    };

    let iter_box = IteratorBox::new(Box::new(iterator));

    // Build response map with iterator as body
    let mut response_map: ValIndexMap = ValIndexMap::default();
    response_map.insert(Val::from("status"), Val::Int(status));
    response_map.insert(Val::from("headers"), Val::map(response_headers));
    response_map.insert(Val::from("body"), Val::Box(Box::new(iter_box)));

    HotResult::Ok(Val::constructed(
        "::hot::http/StreamingHttpResponse",
        response_map,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{StatusCode, header},
        response::{IntoResponse, Sse, sse::Event},
    };
    use futures::stream;
    use std::convert::Infallible;
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// Start a mock server and return its URL
    async fn start_mock_server(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // Give server time to start
        tokio::time::sleep(Duration::from_millis(10)).await;

        url
    }

    /// An iterator over these chunks, as one response delivers them.
    fn iterator_over(format: &str, chunks: &[&[u8]]) -> HttpStreamIterator {
        let (tx, rx) = mpsc::channel(chunks.len().max(1));
        for chunk in chunks {
            tx.blocking_send(Ok(Bytes::copy_from_slice(chunk))).unwrap();
        }
        drop(tx);
        HttpStreamIterator {
            receiver: Arc::new(Mutex::new(rx)),
            status: 200,
            headers: ValIndexMap::default(),
            format: format.to_string(),
            sse_buffer: Vec::new(),
            scan: BufferScan::default(),
            pending_sse_events: VecDeque::new(),
            done: false,
        }
    }

    /// All that the iterator yields, in order, up to its end.
    fn drain(mut iterator: impl HotIterator) -> Vec<Val> {
        let mut values = Vec::new();
        loop {
            let (value, done) = iterator.next().unwrap();
            if done {
                return values;
            }
            values.push(value);
        }
    }

    /// The `event` field of each SSE event, or an empty string where it has none.
    fn event_names(events: &[Val]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event.get("event") {
                Some(Val::Str(name)) => name.to_string(),
                _ => String::new(),
            })
            .collect()
    }

    /// The body of a streaming response, read in full on a blocking thread, as
    /// a run reads it. An iterator's error ends the list.
    async fn read_stream(response: HotResult<Val>) -> (Vec<Val>, Option<String>) {
        let response = unwrap_result(response);
        tokio::task::spawn_blocking(move || {
            let body = response.get("body").unwrap();
            let Val::Box(boxed) = body else {
                panic!("Expected body to be a Box (iterator)");
            };
            let iter_box = boxed.as_any().downcast_ref::<IteratorBox>().unwrap();
            let mut guard = iter_box.inner.lock().unwrap();
            let mut values = Vec::new();
            loop {
                match guard.next() {
                    Ok((_, true)) => return (values, None),
                    Ok((value, false)) => values.push(value),
                    Err(error) => return (values, Some(error)),
                }
            }
        })
        .await
        .unwrap()
    }

    async fn stream_from(url: String, format: &str, idle_timeout: Duration) -> HotResult<Val> {
        make_streaming_request(
            "GET",
            &url,
            &ValIndexMap::default(),
            &Val::from(""),
            format,
            DestinationPolicy::AllowPrivate,
            StreamOptions {
                max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
                idle_timeout,
                follow_redirects: true,
            },
        )
        .await
    }

    /// Helper to unwrap HotResult, down to a response's fields
    fn unwrap_result(result: HotResult<Val>) -> Val {
        match result {
            HotResult::Ok(v) => crate::val::as_fields(&v).clone(),
            HotResult::Err(e) => panic!("Expected Ok, got Err: {:?}", e),
        }
    }

    /// `::hot::http` doesn't decompress, so a gzip body has to reach the caller
    /// whole, even under a text content type, for `::hot::gzip/decode` to read.
    #[test]
    fn a_gzip_body_stays_bytes_under_a_text_content_type() {
        let gz = match crate::lang::hot::gzip::encode(&[Val::from("<a/>")]) {
            HotResult::Ok(Val::Bytes(bytes)) => bytes.to_vec(),
            other => panic!("encode failed: {other:?}"),
        };
        for content_type in ["text/xml", "application/json"] {
            let body = response_body_val(gz.clone(), Some(content_type));
            assert_eq!(body, Val::bytes(gz.clone()), "{content_type}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_get_json() {
        // Create a simple JSON endpoint
        let app = Router::new().route(
            "/json",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "message": "hello",
                    "count": 42
                }))
            }),
        );

        let base_url = start_mock_server(app).await;
        let url = format!("{}/json", base_url);

        // Make the request in spawn_blocking to match production context
        // (HTTP functions use Handle::block_on which requires non-async context)
        let response = tokio::task::spawn_blocking(move || {
            let result = super::get(&[Val::from(url)]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            // Check status
            let status = map.get(&Val::from("status")).unwrap();
            assert_eq!(status, &Val::Int(200));

            // Check body
            let body = map.get(&Val::from("body")).unwrap();
            if let Val::Map(body_map) = body {
                let message = body_map.get(&Val::from("message")).unwrap();
                assert_eq!(message, &Val::from("hello"));

                let count = body_map.get(&Val::from("count")).unwrap();
                assert_eq!(count, &Val::Int(42));
            } else {
                panic!("Expected body to be a map");
            }

            let body_bytes = map.get(&Val::from("body-bytes")).unwrap();
            assert!(matches!(body_bytes, Val::Bytes(bytes) if !bytes.is_empty()));
        } else {
            panic!("Expected response to be a map");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_get_binary_body() {
        let app = Router::new().route(
            "/video.webm",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "video/webm")],
                    vec![0x1a, 0x45, 0xdf, 0xa3, 0x81, 0x42],
                )
            }),
        );

        let base_url = start_mock_server(app).await;
        let url = format!("{}/video.webm", base_url);

        let response = tokio::task::spawn_blocking(move || {
            let result = super::get(&[Val::from(url)]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let body = map.get(&Val::from("body")).unwrap();
            assert_eq!(body, &Val::bytes(vec![0x1a, 0x45, 0xdf, 0xa3, 0x81, 0x42]));
            let body_bytes = map.get(&Val::from("body-bytes")).unwrap();
            assert_eq!(
                body_bytes,
                &Val::bytes(vec![0x1a, 0x45, 0xdf, 0xa3, 0x81, 0x42])
            );
        } else {
            panic!("Expected response to be a map");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn regular_response_rejects_oversized_content_length() {
        let app = Router::new().route(
            "/large",
            axum::routing::get(|| async { "response larger than cap" }),
        );
        let url = format!("{}/large", start_mock_server(app).await);
        let result = make_http_request(
            "GET",
            &url,
            &ValIndexMap::default(),
            &Val::Null,
            DestinationPolicy::AllowPrivate,
            4,
            true,
        )
        .await;
        assert!(matches!(result, HotResult::Err(_)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn redirect_status_without_location_is_returned_as_response() {
        // Google Drive resumable uploads answer `308 Resume Incomplete`
        // with a `Range` header and no `Location`.
        let app = Router::new().route(
            "/upload",
            axum::routing::put(|| async {
                (
                    StatusCode::PERMANENT_REDIRECT,
                    [(header::RANGE, "bytes=0-524287")],
                    "partial",
                )
            }),
        );
        let url = format!("{}/upload", start_mock_server(app).await);
        let response = unwrap_result(
            make_http_request(
                "PUT",
                &url,
                &ValIndexMap::default(),
                &Val::from("chunk"),
                DestinationPolicy::AllowPrivate,
                DEFAULT_MAX_RESPONSE_BYTES,
                true,
            )
            .await,
        );
        assert_eq!(response.get("status"), Some(Val::Int(308)));
        let headers = response.get("headers").unwrap();
        assert_eq!(headers.get("range"), Some(Val::from("bytes=0-524287")));
        assert_eq!(response.get("body"), Some(Val::from("partial")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn redirect_with_location_is_followed() {
        let app = Router::new()
            .route(
                "/old",
                axum::routing::get(|| async {
                    (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, "/new")])
                }),
            )
            .route("/new", axum::routing::get(|| async { "moved here" }));
        let url = format!("{}/old", start_mock_server(app).await);
        let response = unwrap_result(
            make_http_request(
                "GET",
                &url,
                &ValIndexMap::default(),
                &Val::Null,
                DestinationPolicy::AllowPrivate,
                DEFAULT_MAX_RESPONSE_BYTES,
                true,
            )
            .await,
        );
        assert_eq!(response.get("status"), Some(Val::Int(200)));
        assert_eq!(response.get("body"), Some(Val::from("moved here")));
    }

    /// A request map for `url`, whose server redirects it with its body.
    fn redirected_request(url: &str, follow: Option<Val>) -> Val {
        let mut request = ValIndexMap::default();
        request.insert(Val::from("method"), Val::from("POST"));
        request.insert(Val::from("url"), Val::from(url));
        request.insert(Val::from("body"), Val::from("secret"));
        if let Some(follow) = follow {
            request.insert(Val::from("follow-redirects"), follow);
        }
        Val::map(request)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_can_refuse_redirects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let received = Arc::new(AtomicUsize::new(0));
        let counter = received.clone();
        let elsewhere = start_mock_server(Router::new().route(
            "/",
            axum::routing::post(move |body: String| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move { body }
            }),
        ))
        .await;
        let location = format!("{elsewhere}/");
        let target = location.clone();
        let url = start_mock_server(Router::new().route(
            "/",
            axum::routing::post(move || async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, target)],
                    "moved",
                )
            }),
        ))
        .await;

        tokio::task::spawn_blocking(move || {
            let refuse = || redirected_request(&url, Some(Val::Bool(false)));
            for response in [
                unwrap_result(request(&[refuse()])),
                unwrap_result(request_stream(&[refuse()])),
            ] {
                assert_eq!(response.get("status"), Some(Val::Int(307)));
                let headers = response.get("headers").unwrap();
                assert_eq!(headers.get("location"), Some(Val::from(location.as_str())));
            }
            assert_eq!(
                received.load(Ordering::SeqCst),
                0,
                "the body went nowhere else"
            );

            for follow in [None, Some(Val::Null), Some(Val::Bool(true))] {
                let response = unwrap_result(request(&[redirected_request(&url, follow)]));
                assert_eq!(response.get("body"), Some(Val::from("secret")));
            }
            assert_eq!(received.load(Ordering::SeqCst), 3);

            // A typo must not send the body on.
            for result in [
                request(&[redirected_request(&url, Some(Val::from("false")))]),
                request_stream(&[redirected_request(&url, Some(Val::from("false")))]),
            ] {
                let HotResult::Err(error) = result else {
                    panic!("follow-redirects must be a Bool: {result:?}");
                };
                assert!(error.to_string().contains("follow-redirects"), "{error}");
            }
            assert_eq!(received.load(Ordering::SeqCst), 3);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn options_request_is_sent_and_follows_validated_redirects() {
        // Box's upload preflight and events long-poll use OPTIONS. A 308
        // keeps the method, so the redirected hop is OPTIONS too.
        let app = Router::new()
            .route(
                "/files/content",
                axum::routing::options(|| async {
                    (
                        StatusCode::PERMANENT_REDIRECT,
                        [(header::LOCATION, "/preflight")],
                    )
                }),
            )
            .route(
                "/preflight",
                axum::routing::options(|| async { ([(header::ALLOW, "OPTIONS, POST")], "ok") }),
            );
        let url = format!("{}/files/content", start_mock_server(app).await);
        let response = unwrap_result(
            make_http_request(
                "options",
                &url,
                &ValIndexMap::default(),
                &Val::Null,
                DestinationPolicy::AllowPrivate,
                DEFAULT_MAX_RESPONSE_BYTES,
                true,
            )
            .await,
        );
        assert_eq!(response.get("status"), Some(Val::Int(200)));
        let headers = response.get("headers").unwrap();
        assert_eq!(headers.get("allow"), Some(Val::from("OPTIONS, POST")));
    }

    #[tokio::test]
    async fn public_only_policy_rejects_local_options_destination() {
        let app = Router::new().route("/", axum::routing::options(|| async { "nope" }));
        let url = start_mock_server(app).await;
        let result = make_http_request(
            "OPTIONS",
            &url,
            &ValIndexMap::default(),
            &Val::Null,
            DestinationPolicy::PublicOnly,
            DEFAULT_MAX_RESPONSE_BYTES,
            true,
        )
        .await;
        let HotResult::Err(error) = result else {
            panic!("a private OPTIONS destination must be refused: {result:?}");
        };
        assert!(!error.to_string().contains("unsupported method"), "{error}");
    }

    #[test]
    fn unsupported_method_is_still_refused() {
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(make_http_request(
                "TRACE",
                "http://127.0.0.1:1/",
                &ValIndexMap::default(),
                &Val::Null,
                DestinationPolicy::AllowPrivate,
                DEFAULT_MAX_RESPONSE_BYTES,
                true,
            ));
        let HotResult::Err(error) = result else {
            panic!("TRACE must be refused: {result:?}");
        };
        assert!(error.to_string().contains("unsupported method"), "{error}");
    }

    // A response carries its declared type, so a `HttpResponse -> T` arrow
    // applies to it (`T(response)`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_are_tagged_with_their_declared_type() {
        let app = Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let url = start_mock_server(app).await;
        let result = make_http_request(
            "GET",
            &url,
            &ValIndexMap::default(),
            &Val::Null,
            DestinationPolicy::AllowPrivate,
            DEFAULT_MAX_RESPONSE_BYTES,
            true,
        )
        .await;
        let HotResult::Ok(Val::Map(response)) = result else {
            panic!("expected a response: {result:?}");
        };
        assert_eq!(
            crate::val::tagged_type_name(&response),
            Some("::hot::http/HttpResponse")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_responses_are_tagged_with_their_declared_type() {
        let app = Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let url = start_mock_server(app).await;
        let response = tokio::task::spawn_blocking(move || {
            request_stream(&[
                Val::from("GET"),
                Val::from(url),
                Val::map_empty(),
                Val::from(""),
                Val::from("raw"),
            ])
        })
        .await
        .unwrap();
        let HotResult::Ok(response) = response else {
            panic!("expected a response: {response:?}");
        };
        assert!(response.is_type("::hot::http/StreamingHttpResponse"));
        assert!(matches!(
            crate::val::as_fields(&response).get("status"),
            Some(Val::Int(200))
        ));
    }

    #[tokio::test]
    async fn egress_proxy_carries_requests_it_resolves_itself() {
        // A stand-in proxy: it answers with the absolute URI it was asked for.
        let proxy = Router::new().fallback(|uri: axum::http::Uri| async move { uri.to_string() });
        let proxy = start_mock_server(proxy).await;
        let rules = crate::outbound::OutboundRules::from_conf(
            &crate::val!({"network": {"egress-proxy": format!("{proxy}/")}}),
        )
        .unwrap()
        .unwrap();
        let policy = DestinationPolicy::Restricted(std::sync::Arc::new(rules));
        // The name cannot resolve locally; only the proxy sees it.
        let result = make_http_request(
            "GET",
            "http://hot-egress-test.invalid/path",
            &ValIndexMap::default(),
            &Val::Null,
            policy.clone(),
            DEFAULT_MAX_RESPONSE_BYTES,
            true,
        )
        .await;
        let HotResult::Ok(response) = result else {
            panic!("request through the proxy failed: {result:?}");
        };
        assert!(
            format!("{response:?}").contains("http://hot-egress-test.invalid/path"),
            "{response:?}"
        );
        // Addresses written in the URL are still checked locally.
        let result = make_http_request(
            "GET",
            "http://169.254.169.254/latest/meta-data/",
            &ValIndexMap::default(),
            &Val::Null,
            policy,
            DEFAULT_MAX_RESPONSE_BYTES,
            true,
        )
        .await;
        assert!(matches!(result, HotResult::Err(_)));
    }

    #[tokio::test]
    async fn public_only_policy_rejects_local_http_destination() {
        let app = Router::new().route("/", axum::routing::get(|| async { "nope" }));
        let url = start_mock_server(app).await;
        let result = make_http_request(
            "GET",
            &url,
            &ValIndexMap::default(),
            &Val::Null,
            DestinationPolicy::PublicOnly,
            DEFAULT_MAX_RESPONSE_BYTES,
            true,
        )
        .await;
        assert!(matches!(result, HotResult::Err(_)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_stream_sse() {
        // Create an SSE endpoint that emits 3 events
        async fn sse_handler() -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
            let stream = stream::iter(vec![
                Ok(Event::default()
                    .event("message")
                    .data(r#"{"text":"hello"}"#)),
                Ok(Event::default()
                    .event("message")
                    .data(r#"{"text":"world"}"#)),
                Ok(Event::default().event("done").data(r#"{"text":"!"}"#)),
            ]);
            Sse::new(stream)
        }

        let app = Router::new().route("/sse", axum::routing::get(sse_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/sse", base_url);

        // Run entire test in spawn_blocking to match production context
        // (HTTP functions use Handle::block_on and blocking_recv which require non-async context)
        let events = tokio::task::spawn_blocking(move || {
            // Make streaming request
            let result = request_stream(&[
                Val::from("GET"),
                Val::from(url),
                Val::map_empty(),
                Val::from(""),
                Val::from("sse"),
            ]);

            let response = unwrap_result(result);

            if let Val::Map(map) = response {
                // Check status
                let status = map.get(&Val::from("status")).unwrap();
                assert_eq!(status, &Val::Int(200));

                // Get the iterator
                let body = map.get(&Val::from("body")).unwrap();
                if let Val::Box(boxed) = body {
                    let iter_box = boxed.as_any().downcast_ref::<IteratorBox>().unwrap();

                    // Collect events
                    let mut events = Vec::new();
                    loop {
                        let mut guard = iter_box.inner.lock().unwrap();
                        let (value, done) = guard.next().unwrap();
                        if done {
                            break;
                        }
                        events.push(value);
                    }
                    events
                } else {
                    panic!("Expected body to be a Box (iterator)");
                }
            } else {
                panic!("Expected response to be a map");
            }
        })
        .await
        .unwrap();

        // We should have received 3 events
        assert_eq!(events.len(), 3, "Expected 3 SSE events, got {:?}", events);

        // Check first event
        if let Val::Map(event) = &events[0] {
            let event_type = event.get(&Val::from("event"));
            assert_eq!(event_type, Some(&Val::from("message")));

            let data = event.get(&Val::from("data")).unwrap();
            if let Val::Map(data_map) = data {
                let text = data_map.get(&Val::from("text")).unwrap();
                assert_eq!(text, &Val::from("hello"));
            }
        }
    }

    #[test]
    fn test_http_stream_sse_coalesced_events_yield_individually() {
        let (tx, rx) = mpsc::channel(1);
        tx.blocking_send(Ok(Bytes::from_static(
            b"event: message\ndata: {\"text\":\"hello\"}\n\nevent: message\ndata: {\"text\":\"world\"}\n\n",
        )))
        .unwrap();
        drop(tx);

        let mut iterator = HttpStreamIterator {
            receiver: Arc::new(Mutex::new(rx)),
            status: 200,
            headers: ValIndexMap::default(),
            format: "sse".to_string(),
            sse_buffer: Vec::new(),
            scan: BufferScan::default(),
            pending_sse_events: VecDeque::new(),
            done: false,
        };

        let (first, first_done) = iterator.next().unwrap();
        let (second, second_done) = iterator.next().unwrap();
        let (_, final_done) = iterator.next().unwrap();

        assert!(!first_done);
        assert!(!second_done);
        assert!(final_done);

        if let Val::Map(event) = first {
            assert_eq!(event.get(&Val::from("event")), Some(&Val::from("message")));
            let data = event.get(&Val::from("data")).unwrap();
            if let Val::Map(data_map) = data {
                assert_eq!(data_map.get(&Val::from("text")), Some(&Val::from("hello")));
            } else {
                panic!("Expected first event data to be a map");
            }
        } else {
            panic!("Expected first SSE item to be a map");
        }

        if let Val::Map(event) = second {
            let data = event.get(&Val::from("data")).unwrap();
            if let Val::Map(data_map) = data {
                assert_eq!(data_map.get(&Val::from("text")), Some(&Val::from("world")));
            } else {
                panic!("Expected second event data to be a map");
            }
        } else {
            panic!("Expected second SSE item to be a map");
        }
    }

    /// The frames that open an Anthropic stream. They often share one HTTP
    /// chunk, and only the first says how many input tokens the call used.
    const OPENING_FRAMES: [&str; 4] = [
        "message_start",
        "content_block_start",
        "ping",
        "content_block_delta",
    ];

    fn opening_stream(eol: &str) -> String {
        OPENING_FRAMES
            .iter()
            .enumerate()
            .map(|(index, name)| format!("event: {name}{eol}data: {{\"index\":{index}}}{eol}{eol}"))
            .collect()
    }

    fn assert_opening_frames(events: &[Val], label: &str) {
        assert_eq!(event_names(events), OPENING_FRAMES, "{label}");
        for (index, event) in events.iter().enumerate() {
            assert_eq!(
                event.get("data").and_then(|data| data.get("index")),
                Some(Val::Int(index as i64)),
                "{label}"
            );
        }
    }

    /// #17: frames that share a chunk come out one by one, the first included.
    #[test]
    fn frames_that_share_a_chunk_all_arrive_in_order() {
        for (label, eol) in [("LF", "\n"), ("CRLF", "\r\n"), ("CR", "\r")] {
            let stream = opening_stream(eol);
            assert_opening_frames(&drain(iterator_over("sse", &[stream.as_bytes()])), label);
        }
    }

    /// The same, wherever the stream's chunks happen to break: a chunk can end
    /// inside the first frame, between frames, or inside a line ending.
    #[test]
    fn frames_survive_any_split_into_chunks() {
        for (label, eol) in [("LF", "\n"), ("CRLF", "\r\n"), ("CR", "\r")] {
            let stream = opening_stream(eol);
            let bytes = stream.as_bytes();
            for at in 1..bytes.len() {
                let (head, tail) = bytes.split_at(at);
                assert_opening_frames(
                    &drain(iterator_over("sse", &[head, tail])),
                    &format!("{label}, split at {at}"),
                );
            }
        }
    }

    #[test]
    fn frames_survive_arriving_a_byte_at_a_time() {
        let stream = opening_stream("\r\n");
        let chunks: Vec<&[u8]> = stream.as_bytes().chunks(1).collect();
        assert_opening_frames(&drain(iterator_over("sse", &chunks)), "CRLF");
    }

    /// The SSE spec ends a line with LF, CR or CRLF, and a blank line ends an
    /// event, so these all end one.
    #[test]
    fn every_blank_line_the_spec_allows_ends_an_event() {
        for blank in [
            "\n\n", "\r\r", "\r\n\r\n", "\n\r\n", "\r\n\n", "\n\r", "\r\r\n", "\r\n\r",
        ] {
            let stream = format!("event: one{blank}event: two{blank}");
            let events = drain(iterator_over("sse", &[stream.as_bytes()]));
            assert_eq!(event_names(&events), ["one", "two"], "{blank:?}");
        }
    }

    /// As Gemini sends them: no `event:` field, and each frame ends in CRLF.
    #[test]
    fn crlf_frames_arrive_as_separate_events() {
        let events = drain(iterator_over(
            "sse",
            &[b"data: {\"n\":1}\r\n\r\ndata: {\"n\":2}\r\n\r\n"],
        ));
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(
            events[0].get("data").and_then(|data| data.get("n")),
            Some(Val::Int(1))
        );
        assert_eq!(
            events[1].get("data").and_then(|data| data.get("n")),
            Some(Val::Int(2))
        );
    }

    #[test]
    fn data_lines_in_one_event_join_whatever_ends_them() {
        for eol in ["\n", "\r\n", "\r"] {
            let stream = format!("data: one{eol}data: two{eol}{eol}");
            let events = drain(iterator_over("sse", &[stream.as_bytes()]));
            assert_eq!(events.len(), 1, "{eol:?}");
            assert_eq!(
                events[0].get("data"),
                Some(Val::from("one\ntwo")),
                "{eol:?}"
            );
        }
    }

    #[test]
    fn a_last_event_with_no_blank_line_still_arrives() {
        for eol in ["\n", "\r\n", "\r"] {
            let stream = format!("event: first{eol}{eol}event: last{eol}");
            let events = drain(iterator_over("sse", &[stream.as_bytes()]));
            assert_eq!(event_names(&events), ["first", "last"], "{eol:?}");
        }
    }

    /// A chunk that holds no whole event is not a value: `next` reads on.
    #[test]
    fn next_reads_past_a_chunk_with_no_whole_event() {
        let mut iterator = iterator_over(
            "sse",
            &[
                b"event: mess",
                b"age\ndata: {\"text\":",
                b"\"hello\"}\n",
                b"\n",
            ],
        );
        let (event, done) = iterator.next().unwrap();
        assert!(!done);
        assert_eq!(event.get("event"), Some(Val::from("message")));
        assert_eq!(
            event.get("data").and_then(|data| data.get("text")),
            Some(Val::from("hello"))
        );
        assert!(iterator.next().unwrap().1);
    }

    /// A keep-alive comment ends a frame but holds no event.
    #[test]
    fn next_reads_past_a_comment() {
        let events = drain(iterator_over(
            "sse",
            &[
                b": keep-alive\n\n",
                b": keep-alive\n\n",
                b"event: message\ndata: 1\n\n",
            ],
        ));
        assert_eq!(event_names(&events), ["message"]);
    }

    #[test]
    fn a_stream_of_comments_ends_with_nothing() {
        let mut iterator = iterator_over("sse", &[b": keep-alive\n\n"]);
        assert_eq!(iterator.next().unwrap(), (Val::Null, true));
    }

    #[test]
    fn next_reads_past_part_of_an_ndjson_line() {
        let values = drain(iterator_over("ndjson", &[b"{\"id\"", b":1}", b"\n"]));
        assert_eq!(values.len(), 1, "{values:?}");
        assert_eq!(values[0].get("id"), Some(Val::Int(1)));
    }

    /// A `null` line is the stream's own value, not an empty read.
    #[test]
    fn an_ndjson_null_line_is_a_value() {
        assert_eq!(drain(iterator_over("ndjson", &[b"null\n"])), [Val::Null]);
        assert_eq!(
            drain(iterator_over("ndjson", &[b"null\n1\n"])),
            [Val::Null, Val::Int(1)]
        );
    }

    /// Each line is its own value, however the network split the stream.
    #[test]
    fn an_ndjson_stream_reads_the_same_however_it_was_chunked() {
        let together = drain(iterator_over("ndjson", &[b"{\"id\":1}\n{\"id\":2}\n"]));
        let apart = drain(iterator_over("ndjson", &[b"{\"id\":1}\n", b"{\"id\":2}\n"]));
        let split = drain(iterator_over("ndjson", &[b"{\"id\":1}\n{\"i", b"d\":2}\n"]));

        assert_eq!(together.len(), 2, "{together:?}");
        assert_eq!(together[1].get("id"), Some(Val::Int(2)));
        assert_eq!(together, apart);
        assert_eq!(together, split);
    }

    /// Two lines and one line holding an array are different streams.
    #[test]
    fn an_ndjson_array_line_is_not_two_lines() {
        assert_eq!(
            drain(iterator_over("ndjson", &[b"1\n2\n"])),
            [Val::Int(1), Val::Int(2)]
        );
        assert_eq!(
            drain(iterator_over("ndjson", &[b"[1,2]\n"])),
            [Val::vec(vec![Val::Int(1), Val::Int(2)])]
        );
    }

    /// A stream needn't end its last line with a newline.
    #[test]
    fn an_ndjson_last_line_needs_no_newline() {
        let values = drain(iterator_over("ndjson", &[b"{\"id\":1}\n{\"id\":2}"]));
        assert_eq!(values.len(), 2, "{values:?}");
        assert_eq!(values[1].get("id"), Some(Val::Int(2)));

        assert_eq!(
            drain(iterator_over("ndjson", &[b"1\n", b"2"])),
            [Val::Int(1), Val::Int(2)]
        );
    }

    /// Blank lines are no values, at the end of a stream too, and any line
    /// ending will do.
    #[test]
    fn an_ndjson_blank_line_is_no_value() {
        assert_eq!(
            drain(iterator_over("ndjson", &[b"1\n\n\r\n2\r\n  "])),
            [Val::Int(1), Val::Int(2)]
        );
    }

    /// A line that isn't JSON comes as its text, and doesn't end the stream.
    #[test]
    fn an_ndjson_line_that_is_not_json_is_text() {
        assert_eq!(
            drain(iterator_over("ndjson", &[b"oops\n1\nlast"])),
            [Val::from("oops"), Val::Int(1), Val::from("last")]
        );
    }

    /// How chunks were read before the buffer remembered its place: from the
    /// start each time. Slow on a long event, and the measure of what a stream
    /// reads as.
    struct Rescan {
        sse: bool,
        buffer: Vec<u8>,
        queued: VecDeque<Val>,
    }

    impl Rescan {
        fn push(&mut self, chunk: &[u8]) {
            self.buffer.extend_from_slice(chunk);
            while let Some((len, next)) = self.first_end() {
                let whole: Vec<u8> = self.buffer.drain(..next).collect();
                self.queued.extend(if self.sse {
                    HttpStreamIterator::parse_sse_event(&String::from_utf8_lossy(&whole[..len]))
                } else {
                    HttpStreamIterator::parse_ndjson_line(&whole)
                });
            }
        }

        /// Where the first event or line ends, and where the next one starts.
        fn first_end(&self) -> Option<(usize, usize)> {
            let buffer = &self.buffer;
            if !self.sse {
                let len = buffer.iter().position(|byte| *byte == b'\n')?;
                return Some((len, len + 1));
            }
            let mut line_start = 0;
            let mut at = 0;
            while at < buffer.len() {
                let line_ending = match buffer[at] {
                    b'\r' if buffer.get(at + 1) == Some(&b'\n') => 2,
                    b'\r' | b'\n' => 1,
                    _ => {
                        at += 1;
                        continue;
                    }
                };
                if at == line_start {
                    return Some((at, at + line_ending));
                }
                at += line_ending;
                line_start = at;
            }
            None
        }
    }

    /// Each chunk queues the same values, and leaves the same bytes waiting, as
    /// reading the whole buffer again does. No byte that can't end anything is
    /// read twice, so a long event costs its length and not its square.
    fn assert_reads_like_a_rescan(format: &str, chunks: &[&[u8]]) {
        let mut stream = iterator_over(format, &[]);
        let mut rescan = Rescan {
            sse: format == "sse",
            buffer: Vec::new(),
            queued: VecDeque::new(),
        };
        for chunk in chunks {
            rescan.push(chunk);
            let bytes = Bytes::copy_from_slice(chunk);
            match format {
                "sse" => stream.parse_sse_chunk(&bytes),
                _ => stream.parse_ndjson_chunk(&bytes),
            }
            assert_eq!(
                stream.pending_sse_events, rescan.queued,
                "{format}: {chunks:?}"
            );
            assert_eq!(stream.sse_buffer, rescan.buffer, "{format}: {chunks:?}");
            let unread = &stream.sse_buffer[stream.scan.at..];
            assert!(
                unread.is_empty() || (format == "sse" && unread == b"\r"),
                "{format}: {unread:?} left to read again in {chunks:?}"
            );
        }
    }

    /// Every order of line endings and text, however the chunks fall.
    #[test]
    fn line_endings_read_the_same_however_they_were_chunked() {
        const PARTS: [&[u8]; 3] = [b"data:1", b"\r", b"\n"];
        for count in 1..=6u32 {
            for order in 0..3usize.pow(count) {
                let parts: Vec<&[u8]> = (0..count)
                    .map(|i| PARTS[order / 3usize.pow(i) % 3])
                    .collect();
                for cuts in 0..1u32 << (count - 1) {
                    let mut chunks: Vec<Vec<u8>> = vec![Vec::new()];
                    for (i, part) in parts.iter().enumerate() {
                        chunks.last_mut().unwrap().extend_from_slice(part);
                        if cuts >> i & 1 == 1 {
                            chunks.push(Vec::new());
                        }
                    }
                    let chunks: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
                    assert_reads_like_a_rescan("sse", &chunks);
                    assert_reads_like_a_rescan("ndjson", &chunks);
                }
            }
        }
    }

    #[test]
    fn any_stream_reads_the_same_however_it_was_chunked() {
        const PARTS: [&[u8]; 24] = [
            b"\n",
            b"\n",
            b"\r\n",
            b"\r",
            b"\n\n",
            b"\r\n\r\n",
            b"\r\r",
            b"data:",
            b"data: ",
            b"data: {\"n\":1}",
            b"data: [DONE]",
            b"event: delta",
            b"event:",
            b"id: 7",
            b": keep-alive",
            b"retry: 10",
            b"{\"text\":\"a\\nb\"}",
            b"null",
            b" ",
            "\u{feff}".as_bytes(),
            "caf\u{e9} \u{20ac} \u{1f600}".as_bytes(),
            b"\xff",
            b"\xf0\x9f",
            b"\0",
        ];
        // xorshift64: the same streams on every run.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut below = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit as u64) as usize
        };
        for _ in 0..20_000 {
            let mut stream = Vec::new();
            for _ in 0..below(24) {
                stream.extend_from_slice(PARTS[below(PARTS.len())]);
            }
            // Zero-length chunks come up too.
            let longest = 1 + below(12);
            let mut chunks = Vec::new();
            let mut rest = stream.as_slice();
            while !rest.is_empty() {
                let (chunk, after) = rest.split_at(below(longest + 1).min(rest.len()));
                chunks.push(chunk);
                rest = after;
            }
            assert_reads_like_a_rescan("sse", &chunks);
            assert_reads_like_a_rescan("ndjson", &chunks);
        }
    }

    /// The end of a stream flushes what waits, though the scan is past it.
    #[test]
    fn a_long_event_in_small_chunks_arrives_whole() {
        let text = "0123456789abcdef".repeat(4096);
        for (format, head, tail) in [
            ("sse", "data: ", "\r\n\r\n"),
            ("sse", "data: ", ""),
            ("ndjson", "", "\n"),
            ("ndjson", "", ""),
        ] {
            let stream = format!("{head}\"{text}\"{tail}");
            let chunks: Vec<&[u8]> = stream.as_bytes().chunks(100).collect();
            let values = drain(iterator_over(format, &chunks));
            assert_eq!(values.len(), 1, "{format}");
            let value = match format {
                "sse" => values[0].get("data").unwrap(),
                _ => values[0].clone(),
            };
            assert_eq!(value, Val::from(text.as_str()), "{format}");
        }
    }

    /// Characters of two, three and four bytes.
    const WIDE_TEXT: &str = "café € 😀";

    /// A chunk can end inside a character. The text decodes once it's whole.
    #[test]
    fn an_sse_event_survives_a_split_inside_a_character() {
        let stream = format!("data: {{\"text\":\"{WIDE_TEXT}\"}}\n\n");
        let bytes = stream.as_bytes();
        for at in 1..bytes.len() {
            let (head, tail) = bytes.split_at(at);
            let events = drain(iterator_over("sse", &[head, tail]));
            assert_eq!(events.len(), 1, "split at {at}");
            assert_eq!(
                events[0].get("data").and_then(|data| data.get("text")),
                Some(Val::from(WIDE_TEXT)),
                "split at {at}"
            );
        }
    }

    #[test]
    fn an_ndjson_line_survives_a_split_inside_a_character() {
        let stream = format!("{{\"text\":\"{WIDE_TEXT}\"}}\n");
        let bytes = stream.as_bytes();
        for at in 1..bytes.len() {
            let (head, tail) = bytes.split_at(at);
            let values = drain(iterator_over("ndjson", &[head, tail]));
            assert_eq!(values.len(), 1, "split at {at}");
            assert_eq!(
                values[0].get("text"),
                Some(Val::from(WIDE_TEXT)),
                "split at {at}"
            );
        }
    }

    /// A reader that turns raw chunks into text has to get whole characters,
    /// and text stays Str, wherever the chunks break.
    #[test]
    fn raw_text_arrives_in_whole_characters() {
        let bytes = WIDE_TEXT.as_bytes();
        for at in 1..bytes.len() {
            let (head, tail) = bytes.split_at(at);
            let chunks = drain(iterator_over("raw", &[head, tail]));
            let text: String = chunks
                .iter()
                .map(|chunk| match chunk {
                    Val::Str(text) => text.to_string(),
                    other => panic!("split at {at}: expected Str, got {other:?}"),
                })
                .collect();
            assert_eq!(text, WIDE_TEXT, "split at {at}");
        }
    }

    #[test]
    fn raw_text_survives_arriving_a_byte_at_a_time() {
        let chunks: Vec<&[u8]> = WIDE_TEXT.as_bytes().chunks(1).collect();
        assert_eq!(
            raw_bytes(&drain(iterator_over("raw", &chunks))),
            WIDE_TEXT.as_bytes()
        );
    }

    fn raw_bytes(chunks: &[Val]) -> Vec<u8> {
        chunks
            .iter()
            .flat_map(|chunk| match chunk {
                Val::Str(text) => text.as_bytes().to_vec(),
                Val::Bytes(bytes) => bytes.to_vec(),
                other => panic!("Expected a raw chunk, got {other:?}"),
            })
            .collect()
    }

    /// Audio and the like: every byte arrives, in order, wherever chunks break.
    #[test]
    fn a_binary_stream_keeps_every_byte() {
        let bytes: Vec<u8> = (0..=255).chain((0..=255).rev()).collect();
        for at in 1..bytes.len() {
            let (head, tail) = bytes.split_at(at);
            let chunks = drain(iterator_over("raw", &[head, tail]));
            assert_eq!(raw_bytes(&chunks), bytes, "split at {at}");
        }
    }

    /// A stream cut off inside a character still gives up its last bytes.
    #[test]
    fn a_raw_stream_that_ends_inside_a_character_keeps_those_bytes() {
        assert_eq!(
            drain(iterator_over("raw", &[b"caf\xC3"])),
            [Val::from("caf"), Val::bytes(vec![0xC3])]
        );
    }

    /// A chunk every `gap`, closing after `count` of them.
    fn paced_chunks(count: usize, gap: Duration) -> axum::body::Body {
        axum::body::Body::from_stream(stream::unfold(0, move |sent| async move {
            if sent == count {
                return None;
            }
            tokio::time::sleep(gap).await;
            Some((
                Ok::<_, Infallible>(Bytes::from(format!("data: {sent}\n\n"))),
                sent + 1,
            ))
        }))
    }

    /// A stream that keeps moving can outlast the limit many times over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_moving_stream_outlasts_its_idle_limit() {
        let app = Router::new().route(
            "/slow",
            axum::routing::get(|| async { paced_chunks(8, Duration::from_millis(200)) }),
        );
        let url = format!("{}/slow", start_mock_server(app).await);

        let response = stream_from(url, "sse", Duration::from_secs(1)).await;
        let (events, error) = read_stream(response).await;

        assert_eq!(error, None);
        assert_eq!(events.len(), 8, "{events:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_stream_ends_at_its_idle_limit() {
        let app = Router::new().route(
            "/stalls",
            axum::routing::get(|| async {
                let first = stream::once(async {
                    Ok::<_, Infallible>(Bytes::from_static(b"data: first\n\n"))
                });
                axum::body::Body::from_stream(first.chain(stream::pending()))
            }),
        );
        let url = format!("{}/stalls", start_mock_server(app).await);

        let response = stream_from(url, "sse", Duration::from_millis(300)).await;
        let (events, error) = read_stream(response).await;

        assert_eq!(events.len(), 1, "{events:?}");
        let error = error.expect("a stalled stream ends in an error");
        assert!(error.contains("no data for"), "{error}");
    }

    /// The wait for the headers is a wait for data too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silence_before_the_headers_ends_at_the_idle_limit() {
        let app = Router::new().route(
            "/silent",
            axum::routing::get(|| async {
                futures::future::pending::<()>().await;
                ""
            }),
        );
        let url = format!("{}/silent", start_mock_server(app).await);

        let response = stream_from(url, "sse", Duration::from_millis(300)).await;

        assert!(matches!(response, HotResult::Err(_)));
    }

    /// A refused call's body is no event stream. It has to reach the caller,
    /// since that's where the reason is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_stream_keeps_its_body() {
        const REASON: &str = r#"{"type":"error","error":{"message":"balance too low"}}"#;
        let app = Router::new().route(
            "/refused",
            axum::routing::get(|| async { (StatusCode::BAD_REQUEST, REASON) }),
        );
        let url = format!("{}/refused", start_mock_server(app).await);

        let response = stream_from(url, "sse", Duration::from_secs(5)).await;
        let (chunks, error) = read_stream(response).await;

        assert_eq!(error, None);
        assert_eq!(chunks, [Val::from(REASON)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_stream_ndjson() {
        // Create an NDJSON endpoint
        async fn ndjson_handler() -> impl IntoResponse {
            let body = r#"{"id":1,"name":"first"}
{"id":2,"name":"second"}
{"id":3,"name":"third"}
"#;
            (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
                body,
            )
        }

        let app = Router::new().route("/ndjson", axum::routing::get(ndjson_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/ndjson", base_url);

        // Run entire test in spawn_blocking to match production context
        let objects = tokio::task::spawn_blocking(move || {
            // Make streaming request
            let result = request_stream(&[
                Val::from("GET"),
                Val::from(url),
                Val::map_empty(),
                Val::from(""),
                Val::from("ndjson"),
            ]);

            let response = unwrap_result(result);

            if let Val::Map(map) = response {
                let body = map.get(&Val::from("body")).unwrap();
                if let Val::Box(boxed) = body {
                    let iter_box = boxed.as_any().downcast_ref::<IteratorBox>().unwrap();

                    // Collect all JSON objects
                    let mut objects = Vec::new();
                    loop {
                        let mut guard = iter_box.inner.lock().unwrap();
                        let (value, done) = guard.next().unwrap();
                        if done {
                            break;
                        }
                        objects.push(value);
                    }
                    objects
                } else {
                    panic!("Expected body to be a Box (iterator)");
                }
            } else {
                panic!("Expected response to be a map");
            }
        })
        .await
        .unwrap();

        // We should have 3 JSON objects
        assert_eq!(
            objects.len(),
            3,
            "Expected 3 NDJSON objects, got {:?}",
            objects
        );

        // Check first object
        if let Val::Map(obj) = &objects[0] {
            let id = obj.get(&Val::from("id")).unwrap();
            assert_eq!(id, &Val::Int(1));
            let name = obj.get(&Val::from("name")).unwrap();
            assert_eq!(name, &Val::from("first"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_put_with_bytes_body() {
        async fn echo_handler(body: Bytes) -> impl IntoResponse {
            ([(header::CONTENT_TYPE, "application/octet-stream")], body)
        }

        let app = Router::new().route("/echo-bytes", axum::routing::put(echo_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/echo-bytes", base_url);

        let payload = vec![0x1a, 0x45, 0xdf, 0xa3, 0x00, 0xff];
        let expected = payload.clone();
        let response = tokio::task::spawn_blocking(move || {
            let result = request(&[
                Val::from("PUT"),
                Val::from(url),
                Val::map_empty(),
                Val::bytes(payload),
            ]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let body = map.get(&Val::from("body")).unwrap();
            assert_eq!(body, &Val::bytes(expected));
        } else {
            panic!("Expected response to be a map");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_post_with_json_body() {
        use axum::extract::Json;

        // Echo endpoint that returns the posted body
        async fn echo_handler(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
            axum::Json(body)
        }

        let app = Router::new().route("/echo", axum::routing::post(echo_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/echo", base_url);

        // Create request body
        let mut body_map: ValIndexMap = ValIndexMap::default();
        body_map.insert(Val::from("name"), Val::from("test"));
        body_map.insert(Val::from("value"), Val::Int(123));

        // Make POST request in spawn_blocking to match production context
        let response = tokio::task::spawn_blocking(move || {
            let result = request(&[
                Val::from("POST"),
                Val::from(url),
                Val::map_empty(),
                Val::map(body_map),
            ]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let status = map.get(&Val::from("status")).unwrap();
            assert_eq!(status, &Val::Int(200));

            let body = map.get(&Val::from("body")).unwrap();
            if let Val::Map(response_body) = body {
                let name = response_body.get(&Val::from("name")).unwrap();
                assert_eq!(name, &Val::from("test"));
                let value = response_body.get(&Val::from("value")).unwrap();
                assert_eq!(value, &Val::Int(123));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_request_with_map_arg() {
        use axum::extract::Json;

        // Echo endpoint that returns the posted body
        async fn echo_handler(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
            axum::Json(body)
        }

        let app = Router::new().route("/echo", axum::routing::post(echo_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/echo", base_url);

        // Build an HttpRequest-like map (with $type) as a single arg
        let mut req_map: ValIndexMap = ValIndexMap::default();
        req_map.insert(Val::from("$type"), Val::from("HttpRequest"));
        req_map.insert(Val::from("method"), Val::from("POST"));
        req_map.insert(Val::from("url"), Val::from(url));

        let mut body_map: ValIndexMap = ValIndexMap::default();
        body_map.insert(Val::from("greeting"), Val::from("hello"));
        req_map.insert(Val::from("body"), Val::map(body_map));
        // headers omitted — should default to empty

        let response = tokio::task::spawn_blocking(move || {
            let result = request(&[Val::map(req_map)]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let status = map.get(&Val::from("status")).unwrap();
            assert_eq!(status, &Val::Int(200));

            let body = map.get(&Val::from("body")).unwrap();
            if let Val::Map(response_body) = body {
                let greeting = response_body.get(&Val::from("greeting")).unwrap();
                assert_eq!(greeting, &Val::from("hello"));
            } else {
                panic!("Expected body to be a map");
            }
        } else {
            panic!("Expected response to be a map");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_request_with_plain_map() {
        use axum::extract::Json;

        // Echo endpoint
        async fn echo_handler(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
            axum::Json(body)
        }

        let app = Router::new().route("/echo", axum::routing::post(echo_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/echo", base_url);

        // Build a plain map (no $type) as a single arg — structural match
        let mut req_map: ValIndexMap = ValIndexMap::default();
        req_map.insert(Val::from("method"), Val::from("POST"));
        req_map.insert(Val::from("url"), Val::from(url));

        let mut headers_map: ValIndexMap = ValIndexMap::default();
        headers_map.insert(Val::from("x-custom-header"), Val::from("test-value"));
        req_map.insert(Val::from("headers"), Val::map(headers_map));

        let mut body_map: ValIndexMap = ValIndexMap::default();
        body_map.insert(Val::from("data"), Val::from("test"));
        req_map.insert(Val::from("body"), Val::map(body_map));

        let response = tokio::task::spawn_blocking(move || {
            let result = request(&[Val::map(req_map)]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let status = map.get(&Val::from("status")).unwrap();
            assert_eq!(status, &Val::Int(200));

            let body = map.get(&Val::from("body")).unwrap();
            if let Val::Map(response_body) = body {
                let data = response_body.get(&Val::from("data")).unwrap();
                assert_eq!(data, &Val::from("test"));
            } else {
                panic!("Expected body to be a map");
            }
        } else {
            panic!("Expected response to be a map");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_request_with_typed_val_wrapping() {
        use axum::extract::Json;

        // Echo endpoint
        async fn echo_handler(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
            axum::Json(body)
        }

        let app = Router::new().route("/echo", axum::routing::post(echo_handler));
        let base_url = start_mock_server(app).await;
        let url = format!("{}/echo", base_url);

        // Build an HttpRequest with $val wrapping — this is how typed struct values
        // actually arrive from the VM: {$type: "...", $val: {method: ..., url: ...}}
        let mut inner_map: ValIndexMap = ValIndexMap::default();
        inner_map.insert(Val::from("method"), Val::from("POST"));
        inner_map.insert(Val::from("url"), Val::from(url));

        let mut body_map: ValIndexMap = ValIndexMap::default();
        body_map.insert(Val::from("msg"), Val::from("wrapped"));
        inner_map.insert(Val::from("body"), Val::map(body_map));

        let mut req_map: ValIndexMap = ValIndexMap::default();
        req_map.insert(Val::from("$type"), Val::from("::hot::http/HttpRequest"));
        req_map.insert(Val::from("$val"), Val::map(inner_map));

        let response = tokio::task::spawn_blocking(move || {
            let result = request(&[Val::map(req_map)]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let status = map.get(&Val::from("status")).unwrap();
            assert_eq!(status, &Val::Int(200));

            let body = map.get(&Val::from("body")).unwrap();
            if let Val::Map(response_body) = body {
                let msg = response_body.get(&Val::from("msg")).unwrap();
                assert_eq!(msg, &Val::from("wrapped"));
            } else {
                panic!("Expected body to be a map");
            }
        } else {
            panic!("Expected response to be a map");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_request_bad_arg_count() {
        // 2 args should fail
        let result = request(&[Val::from("GET"), Val::from("http://example.com")]);
        match result {
            HotResult::Err(_) => {} // expected
            HotResult::Ok(_) => panic!("Expected error for 2 args"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_http_404_error() {
        let app = Router::new();
        let base_url = start_mock_server(app).await;
        let url = format!("{}/nonexistent", base_url);

        // Make request in spawn_blocking to match production context
        let response = tokio::task::spawn_blocking(move || {
            let result = super::get(&[Val::from(url)]);
            unwrap_result(result)
        })
        .await
        .unwrap();

        if let Val::Map(map) = response {
            let status = map.get(&Val::from("status")).unwrap();
            assert_eq!(status, &Val::Int(404));
        }
    }
}
