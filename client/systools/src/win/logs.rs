//! Windows Event Log (System, Application, Security) through the wevtapi
//! functions: EvtQuery with an XPath on level and time, newest first.

use crate::Error;
use crate::common::{self, Query};
use nuvira_proto::v1::{LogEntries, LogEntry, LogQuery};
use std::collections::HashMap;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS};
use windows::Win32::System::EventLog::*;
use windows::core::{HSTRING, PCWSTR};

const SOURCES: [&str; 3] = ["System", "Application", "Security"];

/// The most events read for a text search (each one is formatted to be matched).
const MAX_SCANNED: usize = 20_000;

/// ERROR_EVT_UNRESOLVED_VALUE_INSERT and _PARAMETER_INSERT: the message is
/// still there, with a placeholder left in it.
const PARTIAL: [u32; 2] = [15029, 15030];

struct Evt(EVT_HANDLE);

impl Drop for Evt {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = EvtClose(self.0);
            }
        }
    }
}

/// The XPath query of the level and the start.
fn xpath(q: &Query) -> String {
    let level = match q.level {
        1 => "(Level=1 or Level=2) and ",
        2 => "(Level=1 or Level=2 or Level=3) and ",
        _ => "",
    };
    format!("*[System[{level}TimeCreated[@SystemTime>='{}.000Z']]]", common::iso_utc(q.since))
}

/// Event Log levels (1 critical, 2 error, 3 warning, 4 information, 0 "log
/// always", 5 verbose) as the proto's.
fn level(l: u8) -> u32 {
    match l {
        1 | 2 => 1,
        3 => 2,
        5.. => 4,
        _ => 3,
    }
}

pub fn query(query: &LogQuery) -> Result<LogEntries, Error> {
    let q = Query::new(query, common::now());
    let channel = match query.source.as_str() {
        "" => "System",
        s => SOURCES.iter().find(|c| c.eq_ignore_ascii_case(s)).ok_or_else(common::not_found)?,
    };
    let results = unsafe {
        EvtQuery(
            None,
            &HSTRING::from(channel),
            &HSTRING::from(xpath(&q)),
            EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
        )
    }
    .map(Evt)
    .map_err(|e| super::error(&e))?;
    let context = unsafe { EvtCreateRenderContext(None, EvtRenderContextSystem.0) }
        .map(Evt)
        .map_err(|e| super::error(&e))?;
    let mut publishers: HashMap<String, Option<Evt>> = HashMap::new();
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut scanned = 0;
    'read: loop {
        let mut handles = [0isize; 64];
        let mut got = 0u32;
        match unsafe { EvtNext(results.0, &mut handles, u32::MAX, 0, &mut got) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() => break,
            Err(e) => return Err(super::error(&e)),
        }
        // Owned at once, so that every handle is closed however the loop ends.
        let events: Vec<Evt> = handles[..got as usize].iter().map(|h| Evt(EVT_HANDLE(*h))).collect();
        for event in &events {
            scanned += 1;
            let Some(entry) = entry(&context, event, &mut publishers) else { continue };
            if !q.wants_text(&entry) {
                if scanned >= MAX_SCANNED {
                    truncated = true;
                    break 'read;
                }
                continue;
            }
            if entries.len() == q.limit {
                truncated = true;
                break 'read;
            }
            entries.push(entry);
        }
    }
    tracing::debug!(count = entries.len(), scanned, "system tools: event log read");
    Ok(LogEntries { entries, sources: SOURCES.iter().map(|s| s.to_string()).collect(), truncated })
}

/// One event: its system values and its message.
fn entry(context: &Evt, event: &Evt, publishers: &mut HashMap<String, Option<Evt>>) -> Option<LogEntry> {
    let mut buf: Vec<u64> = vec![0; 256];
    let (mut used, mut count) = (0u32, 0u32);
    let render = |buf: &mut Vec<u64>, used: &mut u32, count: &mut u32| unsafe {
        EvtRender(
            Some(context.0),
            event.0,
            EvtRenderEventValues.0,
            (buf.len() * 8) as u32,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            used,
            count,
        )
    };
    if let Err(e) = render(&mut buf, &mut used, &mut count) {
        if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            return None;
        }
        buf = vec![0; (used as usize).div_ceil(8)];
        render(&mut buf, &mut used, &mut count).ok()?;
    }
    let values = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const EVT_VARIANT, count as usize) };
    let get =
        |id: EVT_SYSTEM_PROPERTY_ID| values.get(id.0 as usize).filter(|v| v.Type != EvtVarTypeNull.0 as u32);
    let provider = get(EvtSystemProviderName)
        .filter(|v| v.Type == EvtVarTypeString.0 as u32)
        .map(|v| unsafe { super::wide(v.Anonymous.StringVal.0) })
        .unwrap_or_default();
    let event_id = get(EvtSystemEventID).map_or(0, |v| unsafe { v.Anonymous.UInt16Val } as u32);
    let lvl = get(EvtSystemLevel).map_or(4, |v| unsafe { v.Anonymous.ByteVal });
    let time = get(EvtSystemTimeCreated)
        .filter(|v| v.Type == EvtVarTypeFileTime.0 as u32)
        .map_or(0, |v| unsafe { v.Anonymous.FileTimeVal });
    let time_ms = (time / 10_000) as i64 - 11_644_473_600_000;
    let publisher = publishers.entry(provider.clone()).or_insert_with(|| {
        unsafe { EvtOpenPublisherMetadata(None, &HSTRING::from(provider.as_str()), PCWSTR::null(), 0, 0) }
            .ok()
            .map(Evt)
    });
    let message = publisher
        .as_ref()
        .and_then(|p| message(p, event))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| event_data(event));
    Some(LogEntry { time_ms, level: level(lvl), source: provider, event_id, message })
}

/// The event's message in the publisher's words.
fn message(publisher: &Evt, event: &Evt) -> Option<String> {
    let mut used = 0u32;
    let format = |buf: Option<&mut [u16]>, used: &mut u32| unsafe {
        EvtFormatMessage(Some(publisher.0), Some(event.0), 0, None, EvtFormatMessageEvent.0, buf, used)
    };
    match format(None, &mut used) {
        Ok(()) => return Some(String::new()),
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(_) => return None,
    }
    let mut buf = vec![0u16; used as usize];
    if let Err(e) = format(Some(&mut buf), &mut used)
        && !PARTIAL.iter().any(|c| e.code() == windows::core::HRESULT::from_win32(*c))
    {
        return None;
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]).trim_end().to_string())
}

/// Without a publisher (an uninstalled program): the values of its event data.
fn event_data(event: &Evt) -> String {
    let (mut used, mut count) = (0u32, 0u32);
    let _ = unsafe { EvtRender(None, event.0, EvtRenderEventXml.0, 0, None, &mut used, &mut count) };
    if used == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (used as usize).div_ceil(2)];
    if unsafe {
        EvtRender(
            None,
            event.0,
            EvtRenderEventXml.0,
            (buf.len() * 2) as u32,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            &mut used,
            &mut count,
        )
    }
    .is_err()
    {
        return String::new();
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    data_values(&String::from_utf16_lossy(&buf[..end]))
}

/// The texts of the <Data> elements of an event's XML, joined by "; ".
fn data_values(xml: &str) -> String {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<Data") {
        rest = &rest[i + 5..];
        let Some(close) = rest.find('>') else { break };
        if rest[..close].ends_with('/') {
            rest = &rest[close + 1..];
            continue;
        }
        rest = &rest[close + 1..];
        let Some(end) = rest.find("</Data>") else { break };
        let v = rest[..end].trim();
        if !v.is_empty() {
            out.push(unescape(v));
        }
        rest = &rest[end..];
    }
    out.join("; ")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries() {
        let q = Query::new(&LogQuery { level: 1, since: 1_796_072_194, ..Default::default() }, 1_796_080_000);
        assert_eq!(
            xpath(&q),
            "*[System[(Level=1 or Level=2) and TimeCreated[@SystemTime>='2026-11-30T20:56:34.000Z']]]"
        );
        assert_eq!([level(0), level(1), level(2), level(3), level(4), level(5)], [3, 1, 1, 2, 3, 4]);
    }

    #[test]
    fn event_data_values() {
        let xml = "<Event><EventData><Data Name='a'>one &amp; two</Data><Data Name='b'/><Data>x</Data>\
                   </EventData></Event>";
        assert_eq!(data_values(xml), "one & two; x");
    }

    /// Reads only: the last day of the System log, newest first.
    #[test]
    fn reads_the_system_log() {
        let now = common::now();
        let r = query(&LogQuery {
            source: "System".into(),
            since: now - 7 * 86400,
            limit: 50,
            ..Default::default()
        })
        .unwrap();
        assert!(!r.entries.is_empty() && r.entries.len() <= 50);
        assert_eq!(r.sources, SOURCES);
        assert!(r.entries.windows(2).all(|w| w[0].time_ms >= w[1].time_ms), "newest first");
        assert!(
            r.entries.iter().all(|e| e.time_ms >= (now - 7 * 86400) * 1000 && e.time_ms <= (now + 60) * 1000)
        );
        assert!(r.entries.iter().any(|e| !e.message.is_empty() && !e.source.is_empty()));
        let errors =
            query(&LogQuery { level: 1, since: now - 30 * 86400, limit: 20, ..Default::default() }).unwrap();
        assert!(errors.entries.iter().all(|e| e.level == 1));
        let word = r.entries.iter().find(|e| !e.source.is_empty()).unwrap().source.to_uppercase();
        let found =
            query(&LogQuery { text: word.clone(), since: now - 7 * 86400, limit: 5, ..Default::default() })
                .unwrap();
        assert!(!found.entries.is_empty(), "{word}");
        assert_eq!(
            query(&LogQuery { source: "Nope".into(), ..Default::default() }),
            Err(common::not_found())
        );
    }
}
