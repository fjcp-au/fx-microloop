//! The core's one output: core-protocol lines on stdout. UI events go out
//! wrapped (`{"type": "ui", "event": ...}`) for microharness to forward to the
//! front end as they are.

use std::io::Write;
use std::sync::Mutex;

use microprotocol_util::pyfmt::dumps;
use microprotocol::ui_events::Event;
use serde_json::{json, Value};

static STDOUT: Mutex<()> = Mutex::new(());

/// one core-protocol line
pub fn send(message: Value) {
    #[cfg(test)]
    if capture(&message) {
        return;
    }
    let _guard = STDOUT.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", dumps(&message));
    let _ = out.flush();
}

/// one UI event, for the front end
pub fn emit(event: Event) {
    send(json!({"type": "ui", "event": event}));
}

// --- the tests' capture ---------------------------------------------------------------

#[cfg(test)]
static CAPTURED: Mutex<Option<Vec<Value>>> = Mutex::new(None);

#[cfg(test)]
fn capture(message: &Value) -> bool {
    match CAPTURED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        Some(lines) => {
            lines.push(message.clone());
            true
        }
        None => false,
    }
}

/// run `f` with output captured instead of sent: (its value, every line)
#[cfg(test)]
pub fn captured<T>(f: impl FnOnce() -> T) -> (T, Vec<Value>) {
    *CAPTURED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    let value = f();
    let lines = CAPTURED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    (value, lines)
}

/// run `f` with output captured: (its value, the UI events' plain text, as a
/// terminal would have shown it --- the closing answer, not the deltas it
/// replaces)
#[cfg(test)]
pub fn intercept<T>(f: impl FnOnce() -> T) -> (T, String) {
    let (value, lines) = captured(f);
    let text: Vec<String> = lines.iter()
        .filter(|l| l["type"] == "ui" && l["event"]["type"] != "answer-delta")
        .map(|l| rendered(&l["event"]))
        .collect();
    (value, text.join("\n"))
}

#[cfg(test)]
fn rendered(event: &Value) -> String {
    let text = event["text"].as_str().unwrap_or("");
    match event["type"].as_str().unwrap_or("") {
        "answer" | "notice" | "activity-event" | "progress" | "progress-done" => format!("{text}\n"),
        "blank-line" => "\n".into(),
        "thinking-dot" => ".".into(),
        _ => String::new(),
    }
}
