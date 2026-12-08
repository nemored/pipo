//! Opt-in, local, redacted message-hop trace.
//!
//! Set `PIPO_TRACE_FILE=/path/to/trace.jsonl` to record one JSON line per
//! hop a message takes through the bridge (ingress, bus send, per-transport
//! receive and outcome). Unset, every call here is a cheap no-op.
//!
//! * `PIPO_TRACE_MAX_BYTES` (default 5 MiB): when the file grows past this it
//!   is rotated to `<file>.1`, replacing any previous rotation, so disk use is
//!   bounded at roughly twice this value.
//! * Message text is never recorded; only its kind and length. `detail` is
//!   truncated and scrubbed of anything that looks like a Slack/Discord token.
//!
//! The file is meant to be read by a person or a diagnosing Claude session on
//! the host; see `anomalies` and `docs/tracing.md`.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use regex::Regex;
use serde::{Deserialize, Serialize};

const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024;
const MAX_DETAIL_CHARS: usize = 300;

/// Outcomes a hop can report. Anything in `PROBLEM_OUTCOMES` is an anomaly.
pub const OK: &str = "ok";
pub const RECEIVED: &str = "received";
pub const ERROR: &str = "error";
pub const DROPPED: &str = "dropped";
pub const LAGGED: &str = "lagged";
const PROBLEM_OUTCOMES: [&str; 3] = [ERROR, DROPPED, LAGGED];

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Event {
    pub ts: String,
    pub hop: String,
    pub transport: String,
    pub pipo_id: Option<i64>,
    pub outcome: String,
    pub detail: String,
}

struct Tracer {
    path: PathBuf,
    max_bytes: u64,
    file: File,
    written: u64,
}

static TRACER: OnceLock<Option<Mutex<Tracer>>> = OnceLock::new();

fn tracer() -> &'static Option<Mutex<Tracer>> {
    TRACER.get_or_init(|| {
        let path = PathBuf::from(std::env::var_os("PIPO_TRACE_FILE")?);
        let max_bytes = std::env::var("PIPO_TRACE_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MAX_BYTES);
        let file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => file,
            Err(e) => {
                eprintln!("trace: cannot open {}: {}", path.display(), e);
                return None;
            }
        };
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Some(Mutex::new(Tracer {
            path,
            max_bytes,
            file,
            written,
        }))
    })
}

/// Replace anything token-shaped and cap the length.
pub fn scrub(detail: &str) -> String {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let token = TOKEN.get_or_init(|| {
        Regex::new(
            r"(xox[a-z]-[A-Za-z0-9-]+|xapp-[A-Za-z0-9-]+|[A-Za-z0-9_-]{23,28}\.[A-Za-z0-9_-]{6,7}\.[A-Za-z0-9_-]{27,})",
        )
        .unwrap()
    });
    let scrubbed = token.replace_all(detail, "[redacted]");
    if scrubbed.chars().count() > MAX_DETAIL_CHARS {
        let mut cut: String = scrubbed.chars().take(MAX_DETAIL_CHARS).collect();
        cut.push('…');
        cut
    } else {
        scrubbed.into_owned()
    }
}

/// Record one hop. Never fails the caller: tracing problems go to stderr.
pub fn event(hop: &str, transport: &str, pipo_id: Option<i64>, outcome: &str, detail: &str) {
    let Some(tracer) = tracer() else { return };
    let event = Event {
        ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        hop: hop.to_string(),
        transport: transport.to_string(),
        pipo_id,
        outcome: outcome.to_string(),
        detail: scrub(detail),
    };
    let Ok(mut line) = serde_json::to_string(&event) else {
        return;
    };
    line.push('\n');
    let mut tracer = match tracer.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if tracer.written + line.len() as u64 > tracer.max_bytes {
        let rotated = PathBuf::from(format!("{}.1", tracer.path.display()));
        if fs::rename(&tracer.path, &rotated).is_ok() {
            if let Ok(file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&tracer.path)
            {
                tracer.file = file;
                tracer.written = 0;
            }
        }
    }
    match tracer.file.write_all(line.as_bytes()) {
        Ok(()) => tracer.written += line.len() as u64,
        Err(e) => eprintln!("trace: write failed: {}", e),
    }
}

/// Everything recorded for one message that went wrong.
#[derive(Debug, Serialize)]
pub struct Anomaly {
    pub pipo_id: Option<i64>,
    pub problems: Vec<Event>,
    /// Every event for the same `pipo_id`, in file order, for context.
    pub events: Vec<Event>,
}

/// Read a trace file (and its `.1` rotation, if present) and return the
/// messages with at least one error, drop or lag, oldest first.
///
/// Events without a `pipo_id` (e.g. a lagged receiver, which can't know which
/// messages it lost) are each reported on their own.
pub fn anomalies(path: &str) -> anyhow::Result<Vec<Anomaly>> {
    let mut events = Vec::new();
    for p in [format!("{path}.1"), path.to_string()] {
        let Ok(file) = File::open(&p) else { continue };
        for line in BufReader::new(file).lines() {
            if let Ok(event) = serde_json::from_str::<Event>(&line?) {
                events.push(event);
            }
        }
    }
    let mut by_id: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
    let mut anomalies = Vec::new();
    for event in &events {
        match event.pipo_id {
            Some(id) => by_id.entry(id).or_default().push(event.clone()),
            None if PROBLEM_OUTCOMES.contains(&event.outcome.as_str()) => anomalies.push(Anomaly {
                pipo_id: None,
                problems: vec![event.clone()],
                events: vec![event.clone()],
            }),
            None => {}
        }
    }
    for (id, events) in by_id {
        let problems: Vec<Event> = events
            .iter()
            .filter(|e| PROBLEM_OUTCOMES.contains(&e.outcome.as_str()))
            .cloned()
            .collect();
        if !problems.is_empty() {
            anomalies.push(Anomaly {
                pipo_id: Some(id),
                problems,
                events,
            });
        }
    }
    anomalies.sort_by(|a, b| {
        let ts = |x: &Anomaly| x.problems.first().map(|e| e.ts.clone()).unwrap_or_default();
        ts(a).cmp(&ts(b))
    });
    Ok(anomalies)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_redacts_tokens_and_truncates() {
        let s = scrub("auth failed for xoxb-123-abc-DEF and xapp-1-A0-xyz");
        assert!(!s.contains("xoxb-123"));
        assert!(!s.contains("xapp-1"));
        assert!(s.contains("[redacted]"));
        let long = "a".repeat(1000);
        assert_eq!(scrub(&long).chars().count(), MAX_DETAIL_CHARS + 1);
    }

    #[test]
    fn anomalies_groups_by_pipo_id_and_ignores_clean_messages() {
        let dir = std::env::temp_dir().join(format!("pipo-trace-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let line = |ts: &str, hop: &str, id: Option<i64>, outcome: &str| {
            serde_json::to_string(&Event {
                ts: ts.into(),
                hop: hop.into(),
                transport: "t".into(),
                pipo_id: id,
                outcome: outcome.into(),
                detail: String::new(),
            })
            .unwrap()
        };
        let body = [
            line("1", "bus_send", Some(1), OK),
            line("2", "recv", Some(1), RECEIVED),
            line("3", "bus_send", Some(2), OK),
            line("4", "outcome", Some(2), DROPPED),
            line("5", "recv", None, LAGGED),
        ]
        .join("\n");
        std::fs::write(&path, body).unwrap();
        let found = anomalies(path.to_str().unwrap()).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].pipo_id, Some(2));
        assert_eq!(found[0].events.len(), 2);
        assert_eq!(found[1].pipo_id, None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
