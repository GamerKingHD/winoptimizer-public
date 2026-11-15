//! Read-only Windows event log access (wevtapi) and a minimal render-XML parser.

use std::time::Instant;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_EVT_CHANNEL_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
    ERROR_NO_MORE_ITEMS, ERROR_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::System::EventLog::{
    EvtClose, EvtCreateBookmark, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryForwardDirection,
    EvtRender, EvtRenderBookmark, EvtRenderEventXml, EvtSeek, EvtSeekRelativeToBookmark,
    EvtSeekStrict, EvtUpdateBookmark, EVT_HANDLE, EVT_RENDER_FLAGS,
};

use super::{ProbeContext, ProbeError};
use crate::core::bounded_process::RunControl;

const BOOKMARK_INVALID: &str = "bookmark invalid, using lookback";
const CHANNEL_NOT_FOUND: &str = "channel not found";
const DEADLINE_PARTIAL: &str = "deadline reached, partial read";
const RECORD_LIMIT: &str = "record limit reached";
const EVT_NEXT_BATCH: usize = 64;

#[derive(Debug, Default)]
pub struct EventBatchResult {
    pub events: Vec<RawEvent>,
    pub bookmark: Option<String>,
    pub warnings: Vec<String>,
    /// The caller's bookmark could not be used and the read fell back to lookback.
    pub bookmark_invalid: bool,
}

/// The single RAII guard for every wevtapi handle (query, bookmark, event).
struct EvtGuard(EVT_HANDLE);

impl Drop for EvtGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: the guard exclusively owns this handle, which came from a
            // successful wevtapi call, and it is closed exactly once here.
            let _ = unsafe { EvtClose(self.0) };
        }
    }
}

/// An open forward-direction query result set over one channel.
pub struct EventQuery {
    handle: EvtGuard,
}

impl EventQuery {
    fn open(channel: &str, xpath: &str) -> windows::core::Result<Self> {
        let path = HSTRING::from(channel);
        let text = HSTRING::from(xpath);
        // SAFETY: both HSTRINGs are NUL-terminated and outlive the call; a
        // None session means the local computer.
        let handle = unsafe {
            EvtQuery(
                None,
                &path,
                &text,
                EvtQueryChannelPath.0 | EvtQueryForwardDirection.0,
            )
        }?;
        Ok(Self {
            handle: EvtGuard(handle),
        })
    }
}

fn is_win32(err: &windows::core::Error, code: WIN32_ERROR) -> bool {
    err.code() == code.to_hresult()
}

fn check_cancelled(control: &RunControl) -> std::result::Result<(), ProbeError> {
    if control.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    Ok(())
}

fn iso_utc_seconds(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
        .format("%Y-%m-%dT%H:%M:%S.000Z")
        .to_string()
}

/// Combines the probe XPath with the lookback filter.
///
/// Query-form choice: wevtapi accepts a top-level `and` of two path
/// expressions, so `(<xpath>) and *[System[TimeCreated[...]]]` is passed as a
/// plain channel query (verified by `combined_probe_xpath_is_accepted` and
/// `lookback_filter_applies_to_wildcard` against the live System channel).
/// No structured `<QueryList>` with `<Suppress>` is needed.
fn time_filtered_xpath(xpath: &str, lookback_from_ms: i64) -> String {
    let filter = format!(
        "*[System[TimeCreated[@SystemTime>='{}']]]",
        iso_utc_seconds(lookback_from_ms)
    );
    let xpath = xpath.trim();
    if xpath.is_empty() || xpath == "*" {
        filter
    } else {
        format!("({xpath}) and {filter}")
    }
}

fn open_failure(
    channel: &str,
    err: windows::core::Error,
    warnings: Vec<String>,
) -> std::result::Result<EventBatchResult, ProbeError> {
    if is_win32(&err, ERROR_EVT_CHANNEL_NOT_FOUND) {
        let mut warnings = warnings;
        warnings.push(CHANNEL_NOT_FOUND.to_string());
        return Ok(EventBatchResult {
            events: Vec::new(),
            bookmark: None,
            warnings,
            bookmark_invalid: false,
        });
    }
    if is_win32(&err, ERROR_ACCESS_DENIED) {
        return Err(ProbeError::Denied(format!("access denied: {channel}")));
    }
    Err(ProbeError::Failed(format!(
        "EvtQuery failed for {channel}: 0x{:08X}",
        err.code().0
    )))
}

/// Recreates `bookmark_xml` and positions `query` just after it. Any failure
/// (malformed XML, bookmarked record no longer in the log) returns None.
fn seek_after_bookmark(query: &EventQuery, bookmark_xml: &str) -> Option<EvtGuard> {
    let xml = HSTRING::from(bookmark_xml);
    // SAFETY: `xml` is NUL-terminated and outlives the call.
    let handle = unsafe { EvtCreateBookmark(&xml) }.ok()?;
    let bookmark = EvtGuard(handle);
    // A strict seek fails when the bookmarked record is no longer in the
    // result set (log cleared or wrapped), but it also fails for offset 1 when
    // the bookmark is the newest matching record. So validate strictly at
    // offset 0, then step past the bookmark without the strict flag.
    for (offset, flags) in [
        (0, EvtSeekRelativeToBookmark.0 | EvtSeekStrict.0),
        (1, EvtSeekRelativeToBookmark.0),
    ] {
        // SAFETY: both handles are open and owned by guards that outlive the
        // call; the timeout argument is reserved and must be zero (None).
        unsafe { EvtSeek(query.handle.0, offset, Some(bookmark.0), None, flags) }.ok()?;
    }
    Some(bookmark)
}

fn new_bookmark() -> std::result::Result<EvtGuard, ProbeError> {
    // SAFETY: a null bookmark XML asks wevtapi for a new empty bookmark.
    let handle = unsafe { EvtCreateBookmark(PCWSTR::null()) }.map_err(|e| {
        ProbeError::Failed(format!("EvtCreateBookmark failed: 0x{:08X}", e.code().0))
    })?;
    Ok(EvtGuard(handle))
}

/// Renders an event or bookmark to XML with the two-call buffer pattern.
fn render(handle: &EvtGuard, flags: EVT_RENDER_FLAGS) -> windows::core::Result<String> {
    let mut used = 0u32;
    let mut count = 0u32;
    // SAFETY: size probe with a zero-length null buffer; `used` and `count`
    // are valid out pointers and the handle is open.
    let probe = unsafe { EvtRender(None, handle.0, flags.0, 0, None, &mut used, &mut count) };
    match probe {
        Ok(()) => return Ok(String::new()),
        Err(e) if is_win32(&e, ERROR_INSUFFICIENT_BUFFER) => {}
        Err(e) => return Err(e),
    }
    let mut buf: Vec<u16> = vec![0; (used as usize).div_ceil(2)];
    let size_bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` is writable for `size_bytes` bytes, at least the size
    // wevtapi just requested; out pointers are valid and the handle is open.
    unsafe {
        EvtRender(
            None,
            handle.0,
            flags.0,
            size_bytes,
            Some(buf.as_mut_ptr().cast()),
            &mut used,
            &mut count,
        )
    }?;
    let len = (used as usize / 2).min(buf.len());
    let text = &buf[..len];
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    Ok(String::from_utf16_lossy(&text[..end]))
}

/// Reads events from `channel` matching `xpath`, oldest first.
///
/// With a valid `bookmark`, reading resumes right after the bookmarked
/// record; otherwise (no bookmark, or any bookmark failure, which adds the
/// warning `bookmark invalid, using lookback`) only events created at or after
/// `lookback_from_ms` are returned. Stops at `ctx.max_records_per_channel`
/// (warning `record limit reached`) or at `ctx.deadline` (warning `deadline
/// reached, partial read`); both return the events read so far with the
/// bookmark of the last processed event. Only cancellation is an error.
/// The returned bookmark points at the last event read; when nothing new was
/// read it is the caller's (valid) bookmark unchanged, or None.
/// `bookmark_invalid` is set when a caller bookmark was given but unusable.
pub fn query(
    channel: &str,
    xpath: &str,
    bookmark: Option<&str>,
    lookback_from_ms: i64,
    ctx: &ProbeContext,
    control: &RunControl,
) -> std::result::Result<EventBatchResult, ProbeError> {
    check_cancelled(control)?;
    let mut warnings = Vec::new();

    let mut resumed: Option<(EventQuery, EvtGuard)> = None;
    if let Some(bookmark_xml) = bookmark {
        let q = match EventQuery::open(channel, xpath) {
            Ok(q) => q,
            Err(e) => return open_failure(channel, e, warnings),
        };
        match seek_after_bookmark(&q, bookmark_xml) {
            Some(bm) => resumed = Some((q, bm)),
            None => warnings.push(BOOKMARK_INVALID.to_string()),
        }
    }
    let resuming = resumed.is_some();
    let bookmark_invalid = bookmark.is_some() && !resuming;
    let (q, bm) = match resumed {
        Some(pair) => pair,
        None => {
            let text = time_filtered_xpath(xpath, lookback_from_ms);
            let q = match EventQuery::open(channel, &text) {
                Ok(q) => q,
                Err(e) => return open_failure(channel, e, warnings),
            };
            (q, new_bookmark()?)
        }
    };

    let max = ctx.max_records_per_channel as usize;
    let mut events = Vec::new();
    let mut fetched = 0usize;
    let mut skipped = 0usize;
    let mut deadline_hit = false;
    while fetched < max {
        check_cancelled(control)?;
        if Instant::now() >= ctx.deadline {
            deadline_hit = true;
            break;
        }
        let want = EVT_NEXT_BATCH.min(max - fetched);
        let timeout_ms = ctx
            .deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, u32::MAX as u128) as u32;
        let mut raw = [0isize; EVT_NEXT_BATCH];
        let mut returned = 0u32;
        // SAFETY: `raw[..want]` is a writable array of `want` handle slots,
        // `returned` is a valid out pointer and the query handle is open.
        let next = unsafe { EvtNext(q.handle.0, &mut raw[..want], timeout_ms, 0, &mut returned) };
        // Take ownership of every returned handle before inspecting errors.
        let batch: Vec<EvtGuard> = raw[..(returned as usize).min(want)]
            .iter()
            .map(|&h| EvtGuard(EVT_HANDLE(h)))
            .collect();
        if let Err(e) = next {
            if is_win32(&e, ERROR_NO_MORE_ITEMS) {
                break;
            }
            if is_win32(&e, ERROR_TIMEOUT) {
                deadline_hit = true;
                break;
            }
            return Err(ProbeError::Failed(format!(
                "EvtNext failed for {channel}: 0x{:08X}",
                e.code().0
            )));
        }
        let Some(last) = batch.last() else {
            break;
        };
        fetched += batch.len();
        for ev in &batch {
            let parsed = render(ev, EvtRenderEventXml)
                .ok()
                .and_then(|xml| parse_event_xml(&xml).ok());
            match parsed {
                Some(parsed) => events.push(parsed),
                None => skipped += 1,
            }
        }
        // SAFETY: both handles are open and owned by live guards.
        unsafe { EvtUpdateBookmark(bm.0, last.0) }.map_err(|e| {
            ProbeError::Failed(format!("EvtUpdateBookmark failed: 0x{:08X}", e.code().0))
        })?;
    }
    if skipped > 0 {
        warnings.push(format!("skipped {skipped} unparsable events"));
    }
    if deadline_hit {
        warnings.push(DEADLINE_PARTIAL.to_string());
    } else if fetched >= max {
        warnings.push(RECORD_LIMIT.to_string());
    }

    let bookmark_out = if fetched > 0 {
        let xml = render(&bm, EvtRenderBookmark).map_err(|e| {
            ProbeError::Failed(format!("EvtRenderBookmark failed: 0x{:08X}", e.code().0))
        })?;
        Some(xml)
    } else if resuming {
        bookmark.map(str::to_string)
    } else {
        None
    };
    Ok(EventBatchResult {
        events,
        bookmark: bookmark_out,
        warnings,
        bookmark_invalid,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEvent {
    pub provider: String,
    pub event_id: u32,
    pub record_id: u64,
    pub time_created_ms: i64,
    /// System/Level: 1 critical, 2 error, 3 warning, 4 information,
    /// 0 log-always, 5 verbose. `None` when the header has no Level.
    pub level: Option<u8>,
    pub data: Vec<(String, String)>,
}

impl RawEvent {
    pub fn data(&self, name: &str) -> Option<&str> {
        self.data
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

// ---------------------------------------------------------------------------
// Render-XML parser: a small tag scanner, enough for EvtRenderEventXml output.
// ---------------------------------------------------------------------------

enum Token<'a> {
    Start {
        name: &'a str,
        attrs: &'a str,
        empty: bool,
    },
    End(&'a str),
    Text(&'a str),
    CData(&'a str),
}

struct Scanner<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn skip_past(&mut self, marker: &str) -> std::result::Result<(), String> {
        match self.src[self.pos..].find(marker) {
            Some(i) => {
                self.pos += i + marker.len();
                Ok(())
            }
            None => Err(format!("unterminated markup, expected {marker}")),
        }
    }

    fn next_token(&mut self) -> std::result::Result<Option<Token<'a>>, String> {
        loop {
            let rest = &self.src[self.pos..];
            if rest.is_empty() {
                return Ok(None);
            }
            if !rest.starts_with('<') {
                let end = rest.find('<').unwrap_or(rest.len());
                self.pos += end;
                return Ok(Some(Token::Text(&rest[..end])));
            }
            if rest.starts_with("<?") {
                self.skip_past("?>")?;
                continue;
            }
            if rest.starts_with("<!--") {
                self.skip_past("-->")?;
                continue;
            }
            if let Some(body) = rest.strip_prefix("<![CDATA[") {
                let end = body.find("]]>").ok_or("unterminated CDATA")?;
                self.pos += "<![CDATA[".len() + end + "]]>".len();
                return Ok(Some(Token::CData(&body[..end])));
            }
            if rest.starts_with("<!") {
                self.skip_past(">")?;
                continue;
            }
            // Find the closing '>' outside quoted attribute values.
            let mut quote: Option<char> = None;
            let mut close = None;
            for (i, c) in rest.char_indices().skip(1) {
                match (quote, c) {
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), _) => {}
                    (None, '\'' | '"') => quote = Some(c),
                    (None, '>') => {
                        close = Some(i);
                        break;
                    }
                    (None, '<') => return Err("unexpected '<' inside tag".into()),
                    _ => {}
                }
            }
            let close = close.ok_or("unterminated tag")?;
            let inner = &rest[1..close];
            self.pos += close + 1;
            if let Some(name) = inner.strip_prefix('/') {
                return Ok(Some(Token::End(name.trim())));
            }
            let (inner, empty) = match inner.strip_suffix('/') {
                Some(s) => (s, true),
                None => (inner, false),
            };
            let name_end = inner
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(inner.len());
            let name = &inner[..name_end];
            if name.is_empty() {
                return Err("empty tag name".into());
            }
            return Ok(Some(Token::Start {
                name,
                attrs: &inner[name_end..],
                empty,
            }));
        }
    }
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// Returns the decoded value of attribute `wanted` (matched by local name).
fn attr(attrs: &str, wanted: &str) -> std::result::Result<Option<String>, String> {
    let mut rest = attrs;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(None);
        }
        let eq = rest.find('=').ok_or("attribute without value")?;
        let key = rest[..eq].trim();
        rest = rest[eq + 1..].trim_start();
        let quote = rest.chars().next().ok_or("attribute without value")?;
        if quote != '\'' && quote != '"' {
            return Err("unquoted attribute value".into());
        }
        let end = rest[1..]
            .find(quote)
            .ok_or("unterminated attribute value")?;
        let value = &rest[1..1 + end];
        rest = &rest[1 + end + 1..];
        if local_name(key) == wanted {
            return Ok(Some(decode_entities(value)));
        }
    }
}

/// Decodes the predefined XML entities and numeric character references.
/// Unknown or malformed references are kept verbatim.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').and_then(|semi| {
            let entity = &rest[1..semi];
            let ch = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let code = if let Some(hex) = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else if let Some(dec) = entity.strip_prefix('#') {
                        dec.parse::<u32>().ok()
                    } else {
                        None
                    };
                    code.and_then(char::from_u32)
                }
            };
            ch.map(|c| (c, semi))
        });
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

enum Capture {
    EventId,
    RecordId,
    Level,
    Data(String),
}

/// Parses one `EvtRenderEventXml` document. Reads only the System header
/// fields and `EventData/Data`; `UserData` and everything else is ignored.
pub fn parse_event_xml(xml: &str) -> std::result::Result<RawEvent, String> {
    let mut scanner = Scanner { src: xml, pos: 0 };
    let mut stack: Vec<&str> = Vec::new();
    let mut seen_root = false;
    let mut provider = None;
    let mut event_id = None;
    let mut record_id = None;
    let mut level = None;
    let mut time_created = None;
    let mut data = Vec::new();
    let mut data_index = 0usize;
    // Active text capture: (kind, depth of the capturing element, buffer).
    let mut capture: Option<(Capture, usize, String)> = None;

    fn finish(
        cap: (Capture, usize, String),
        event_id: &mut Option<u32>,
        record_id: &mut Option<u64>,
        level: &mut Option<u8>,
        data: &mut Vec<(String, String)>,
    ) -> std::result::Result<(), String> {
        let (kind, _, text) = cap;
        match kind {
            Capture::EventId => {
                *event_id = Some(text.trim().parse().map_err(|_| "invalid EventID")?)
            }
            Capture::RecordId => {
                *record_id = Some(text.trim().parse().map_err(|_| "invalid EventRecordID")?)
            }
            Capture::Level => *level = Some(text.trim().parse().map_err(|_| "invalid Level")?),
            Capture::Data(name) => data.push((name, text)),
        }
        Ok(())
    }

    while let Some(token) = scanner.next_token()? {
        match token {
            Token::Start { name, attrs, empty } => {
                let name = local_name(name);
                if stack.is_empty() {
                    if seen_root || name != "Event" {
                        return Err(format!("unexpected root element {name}"));
                    }
                    seen_root = true;
                }
                stack.push(name);
                let depth = stack.len();
                match stack.as_slice() {
                    ["Event", "System", "Provider"] => provider = attr(attrs, "Name")?,
                    ["Event", "System", "TimeCreated"] => time_created = attr(attrs, "SystemTime")?,
                    ["Event", "System", "EventID"] => {
                        capture = Some((Capture::EventId, depth, String::new()))
                    }
                    ["Event", "System", "EventRecordID"] => {
                        capture = Some((Capture::RecordId, depth, String::new()))
                    }
                    ["Event", "System", "Level"] => {
                        capture = Some((Capture::Level, depth, String::new()))
                    }
                    ["Event", "EventData", "Data"] => {
                        let key = attr(attrs, "Name")?.unwrap_or_else(|| format!("#{data_index}"));
                        data_index += 1;
                        capture = Some((Capture::Data(key), depth, String::new()));
                    }
                    _ => {}
                }
                if empty {
                    if capture.as_ref().is_some_and(|c| c.1 == depth) {
                        let cap = capture.take().expect("checked above");
                        finish(cap, &mut event_id, &mut record_id, &mut level, &mut data)?;
                    }
                    stack.pop();
                }
            }
            Token::End(name) => {
                let name = local_name(name);
                match stack.last() {
                    Some(top) if *top == name => {}
                    _ => return Err(format!("mismatched closing tag {name}")),
                }
                if capture.as_ref().is_some_and(|c| c.1 == stack.len()) {
                    let cap = capture.take().expect("checked above");
                    finish(cap, &mut event_id, &mut record_id, &mut level, &mut data)?;
                }
                stack.pop();
            }
            Token::Text(text) => {
                if let Some((_, depth, buf)) = capture.as_mut() {
                    if *depth == stack.len() {
                        buf.push_str(&decode_entities(text));
                    }
                } else if stack.is_empty() && !text.trim().is_empty() {
                    return Err("text outside the root element".into());
                }
            }
            Token::CData(text) => {
                if let Some((_, depth, buf)) = capture.as_mut() {
                    if *depth == stack.len() {
                        buf.push_str(text);
                    }
                }
            }
        }
    }
    if !seen_root {
        return Err("missing Event element".into());
    }
    if !stack.is_empty() {
        return Err("unclosed element".into());
    }
    let provider = provider.ok_or("missing System/Provider@Name")?;
    let event_id = event_id.ok_or("missing System/EventID")?;
    let record_id = record_id.ok_or("missing System/EventRecordID")?;
    let time = time_created.ok_or("missing System/TimeCreated@SystemTime")?;
    let time_created_ms = chrono::DateTime::parse_from_rfc3339(&time)
        .map_err(|e| format!("invalid TimeCreated: {e}"))?
        .timestamp_millis();
    Ok(RawEvent {
        provider,
        event_id,
        record_id,
        time_created_ms,
        level,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KERNEL_POWER_41: &str = include_str!("fixtures/kernel_power_41.xml");
    const SERVICE_7031: &str = include_str!("fixtures/service_7031.xml");
    const WU_20: &str = include_str!("fixtures/wu_20.xml");

    #[test]
    fn parses_kernel_power_41_fixture() {
        let ev = parse_event_xml(KERNEL_POWER_41).unwrap();
        assert_eq!(ev.provider, "Microsoft-Windows-Kernel-Power");
        assert_eq!(ev.event_id, 41);
        assert_eq!(ev.record_id, 123456);
        assert_eq!(ev.data("BugcheckCode"), Some("0"));
        assert_eq!(ev.data("LongPowerButtonPressDetected"), Some("false"));
        // 2026-10-01T08:15:30.1234567Z truncated to milliseconds.
        assert_eq!(ev.time_created_ms, 1_790_842_530_123);
    }

    #[test]
    fn parses_service_7031_fixture() {
        let ev = parse_event_xml(SERVICE_7031).unwrap();
        assert_eq!(ev.provider, "Service Control Manager");
        assert_eq!(ev.event_id, 7031);
        assert_eq!(ev.record_id, 130042);
        assert_eq!(ev.data("param1"), Some("Windows Search"));
        assert_eq!(ev.data("param6"), Some("WSearch"));
        assert!(ev.data.iter().all(|(k, _)| !k.starts_with('#')));
        assert_eq!(ev.time_created_ms, 1_791_056_527_456);
    }

    #[test]
    fn parses_wu_20_fixture() {
        let ev = parse_event_xml(WU_20).unwrap();
        assert_eq!(ev.provider, "Microsoft-Windows-WindowsUpdateClient");
        assert_eq!(ev.event_id, 20);
        assert_eq!(ev.data("errorCode"), Some("0x80070643"));
        assert_eq!(ev.data.len(), 5);
    }

    #[test]
    fn decodes_entities_and_rejects_garbage() {
        let xml = "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>\
            <System><Provider Name='A &amp; B'/><EventID>1</EventID>\
            <TimeCreated SystemTime='2026-10-01T00:00:00.0000000Z'/>\
            <EventRecordID>7</EventRecordID></System>\
            <EventData><Data Name='x'>a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos; &#65;&#x42;</Data></EventData></Event>";
        let ev = parse_event_xml(xml).unwrap();
        assert_eq!(ev.provider, "A & B");
        assert_eq!(ev.data("x"), Some("a & b <c> \"d\" 'e' AB"));

        assert!(parse_event_xml("<Event>").is_err());
        assert!(parse_event_xml("<Event></Event>").is_err());
        assert!(parse_event_xml("not xml at all").is_err());
        assert!(parse_event_xml("").is_err());
    }

    #[test]
    fn tolerates_double_quotes_attribute_order_and_unnamed_data() {
        let xml = "<?xml version=\"1.0\"?><Event xmlns=\"http://schemas.microsoft.com/win/2004/08/events/event\">\
            <System><Provider Guid=\"{0}\" Name=\"P\" /><EventID Qualifiers=\"16384\">7</EventID>\
            <TimeCreated SystemTime=\"2026-10-01T00:00:01.5000000Z\" />\
            <EventRecordID> 42 </EventRecordID></System>\
            <EventData><Data>first</Data><Data Name=\"n\">v</Data><Data/></EventData>\
            <UserData><Data Name=\"ignored\">x</Data></UserData></Event>";
        let ev = parse_event_xml(xml).unwrap();
        assert_eq!(ev.provider, "P");
        assert_eq!(ev.event_id, 7);
        assert_eq!(ev.record_id, 42);
        assert_eq!(ev.time_created_ms, 1_790_812_801_500);
        assert_eq!(
            ev.data,
            vec![
                ("#0".to_string(), "first".to_string()),
                ("n".to_string(), "v".to_string()),
                ("#2".to_string(), String::new()),
            ]
        );
        assert_eq!(ev.data("ignored"), None);
    }

    #[test]
    fn rejects_missing_required_fields() {
        let no_time = "<Event><System><Provider Name='P'/><EventID>1</EventID>\
            <EventRecordID>1</EventRecordID></System></Event>";
        assert!(parse_event_xml(no_time).is_err());
        let bad_id = "<Event><System><Provider Name='P'/><EventID>x</EventID>\
            <TimeCreated SystemTime='2026-10-01T00:00:00Z'/>\
            <EventRecordID>1</EventRecordID></System></Event>";
        assert!(parse_event_xml(bad_id).is_err());
        let unclosed = "<Event><System><Provider Name='P'/><EventID>1</EventID>\
            <TimeCreated SystemTime='2026-10-01T00:00:00Z'/>\
            <EventRecordID>1</EventRecordID></System>";
        assert!(parse_event_xml(unclosed).is_err());
    }

    #[cfg(windows)]
    mod live {
        use super::super::*;
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        const DAY_MS: i64 = 86_400_000;

        fn ctx(max: u32) -> ProbeContext {
            ProbeContext {
                now: chrono::Utc::now().timestamp_millis(),
                lookback_ms: DAY_MS,
                cursors: HashMap::new(),
                is_elevated: false,
                max_records_per_channel: max,
                deadline: Instant::now() + Duration::from_secs(15),
            }
        }

        fn since() -> i64 {
            chrono::Utc::now().timestamp_millis() - DAY_MS
        }

        fn unique_ids(events: &[RawEvent]) -> bool {
            let mut ids: Vec<u64> = events.iter().map(|e| e.record_id).collect();
            ids.sort_unstable();
            ids.windows(2).all(|w| w[0] != w[1])
        }

        #[test]
        fn live_system_channel_smoke() {
            let control = RunControl::unbounded_cancel();
            let first = query("System", "*", None, since(), &ctx(10), &control).unwrap();
            assert!(first.events.len() <= 10);
            assert!(unique_ids(&first.events));
            assert!(
                first.warnings.iter().all(|w| w == RECORD_LIMIT),
                "unexpected warnings: {:?}",
                first.warnings
            );
            let Some(bookmark) = first.bookmark else {
                // An empty System log in the last day yields no bookmark.
                assert!(first.events.is_empty());
                return;
            };
            let second =
                query("System", "*", Some(&bookmark), since(), &ctx(10), &control).unwrap();
            assert!(second.events.len() <= 10);
            assert!(!second.warnings.iter().any(|w| w == BOOKMARK_INVALID));
            let last_first = first.events.last().map(|e| e.record_id).unwrap_or(0);
            assert!(second.events.iter().all(|e| e.record_id > last_first));
            assert!(second.bookmark.is_some());
        }

        #[test]
        fn bookmark_at_end_of_results_is_not_invalid() {
            let control = RunControl::unbounded_cancel();
            let first = query("System", "*", None, since(), &ctx(1), &control).unwrap();
            let (Some(bookmark), Some(ev)) = (first.bookmark, first.events.first()) else {
                return;
            };
            // Result set whose last element is the bookmarked event.
            let xpath = format!("*[System[EventRecordID<={}]]", ev.record_id);
            let second = query(
                "System",
                &xpath,
                Some(&bookmark),
                since(),
                &ctx(10),
                &control,
            )
            .unwrap();
            assert!(second.warnings.is_empty(), "{:?}", second.warnings);
            assert!(second.events.is_empty());
            assert_eq!(second.bookmark.as_deref(), Some(bookmark.as_str()));
        }

        #[test]
        fn invalid_bookmark_falls_back() {
            let control = RunControl::unbounded_cancel();
            let res = query("System", "*", Some("not xml"), since(), &ctx(10), &control).unwrap();
            assert_eq!(res.warnings[0], BOOKMARK_INVALID);
            assert!(res.bookmark_invalid);
            assert!(res.warnings[1..].iter().all(|w| w == RECORD_LIMIT));
            assert!(res.events.len() <= 10);
            assert!(unique_ids(&res.events));
        }

        #[test]
        fn invalid_bookmark_with_no_events_returns_no_bookmark() {
            let control = RunControl::unbounded_cancel();
            let xpath = "*[System[EventRecordID=0]]";
            let res = query(
                "System",
                xpath,
                Some("not xml"),
                since(),
                &ctx(10),
                &control,
            )
            .unwrap();
            assert!(res.bookmark_invalid);
            assert!(res.events.is_empty());
            assert!(res.bookmark.is_none());
            let fresh = query("System", xpath, None, since(), &ctx(10), &control).unwrap();
            assert!(!fresh.bookmark_invalid);
            assert!(fresh.warnings.is_empty(), "{:?}", fresh.warnings);
        }

        #[test]
        fn combined_probe_xpath_is_accepted() {
            let control = RunControl::unbounded_cancel();
            let xpath = "*[System[(Provider[@Name='Microsoft-Windows-Kernel-Power'] and EventID=41) \
                or (Provider[@Name='Service Control Manager'] and (EventID=7031 or EventID=7034))]]";
            let res = query("System", xpath, None, since(), &ctx(10), &control).unwrap();
            assert!(res.warnings.is_empty(), "{:?}", res.warnings);
            let cutoff = since() - 1000;
            for ev in &res.events {
                assert!(ev.event_id == 41 || ev.event_id == 7031 || ev.event_id == 7034);
                assert!(ev.time_created_ms >= cutoff);
            }
        }

        #[test]
        fn combined_form_applies_both_filters() {
            let control = RunControl::unbounded_cancel();
            let first = query("System", "*", None, since(), &ctx(1), &control).unwrap();
            let Some(ev) = first.events.first() else {
                return;
            };
            let by_id = format!("*[System[EventID={}]]", ev.event_id);
            let res = query("System", &by_id, None, since(), &ctx(10), &control).unwrap();
            assert!(!res.events.is_empty());
            assert!(res.events.iter().all(|e| e.event_id == ev.event_id));

            let by_record = format!("*[System[EventRecordID={}]]", ev.record_id);
            let hit = query("System", &by_record, None, since(), &ctx(10), &control).unwrap();
            assert_eq!(hit.events.len(), 1);
            // Lookback starting after the event excludes it.
            let after = ev.time_created_ms + 2000;
            let miss = query("System", &by_record, None, after, &ctx(10), &control).unwrap();
            assert!(miss.events.is_empty());
        }

        #[test]
        fn lookback_filter_applies_to_wildcard() {
            let control = RunControl::unbounded_cancel();
            let res = query("System", "*", None, since(), &ctx(10), &control).unwrap();
            let cutoff = since() - 1000;
            assert!(res.events.iter().all(|e| e.time_created_ms >= cutoff));
        }

        #[test]
        fn record_cap_returns_partial_with_bookmark() {
            let control = RunControl::unbounded_cancel();
            let res = query("System", "*", None, since(), &ctx(2), &control).unwrap();
            if res.events.len() == 2 {
                assert!(res.bookmark.is_some());
                assert!(res.warnings.iter().any(|w| w == RECORD_LIMIT));
            }
        }

        #[test]
        fn missing_channel_is_ok_with_warning() {
            let control = RunControl::unbounded_cancel();
            let res = query(
                "WinOptimizer-Does-Not-Exist/Operational",
                "*",
                None,
                since(),
                &ctx(10),
                &control,
            )
            .unwrap();
            assert!(res.events.is_empty());
            assert_eq!(res.warnings, vec![CHANNEL_NOT_FOUND.to_string()]);
        }

        #[test]
        fn cancelled_and_expired_controls_stop() {
            let cancelled = RunControl::new(
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                Duration::from_secs(5),
            );
            let err = query("System", "*", None, since(), &ctx(10), &cancelled).unwrap_err();
            assert!(matches!(err, ProbeError::Cancelled));

            let mut expired = ctx(10);
            expired.deadline = Instant::now();
            let control = RunControl::unbounded_cancel();
            let res = query("System", "*", None, since(), &expired, &control).unwrap();
            assert!(res.events.is_empty());
            assert!(res.warnings.iter().any(|w| w == DEADLINE_PARTIAL));
        }
    }
}
