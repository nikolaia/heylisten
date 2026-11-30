//! Teams mode: detect an in-call Teams process, watch its local log for mute state, and
//! (when trusted) silence the mic while muted. See `docs/adr/0006-teams-mode.md`.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::audio;
use crate::recorder;

/// Teams 2.x process that owns call audio (mic + speaker) during a meeting.
pub const MODULEHOST_BUNDLE: &str = "com.microsoft.teams2.modulehost";

/// Bundle IDs tapped for Teams-only system audio. Modulehost carries call audio; include the
/// parent app so helpers that share the prefix are covered when Core Audio lists them.
pub const TEAMS_TAP_BUNDLES: &[&str] = &[MODULEHOST_BUNDLE, "com.microsoft.teams2"];

/// Until a solo "Meet now" (join unmuted → mute → unmute → leave) confirms that an unmuted
/// join does **not** emit `SetMuteState`, odd/even toggle parity cannot tell mute direction.
/// Prefer keeping mic audio over wrongly silencing speech: the gate never zeros samples while
/// this is false; stretches after a toggle are logged as `unconfirmed` instead.
pub const TRUST_MUTE_PARITY: bool = false;

/// How long the mic gate may hold audio waiting for the Teams log watermark (≈4 MB at 16 kHz).
pub const HOLD_CAP_SAMPLES: usize = audio::SAMPLE_RATE as usize * 60;

/// On stop, wait at most this long for the log watermark to pass the stop time.
pub const STOP_WAIT: Duration = Duration::from_secs(30);

/// A closed interval in meeting-relative milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interval {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl Interval {
    pub fn format_clock(&self) -> String {
        format!("{}–{}", clock(self.start_ms), clock(self.end_ms))
    }

    pub fn overlaps(&self, start_ms: u64, end_ms: u64) -> bool {
        start_ms < self.end_ms && end_ms > self.start_ms
    }
}

fn clock(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Capture / mute metadata stored on the meeting and written into note frontmatter.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CaptureInfo {
    /// `app` while Teams-only system audio was used; otherwise `system`.
    pub scope: CaptureScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub muted: Vec<Interval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconfirmed: Vec<Interval>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptureScope {
    App,
    #[default]
    System,
}

/// One JSON line in `teams.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TeamsEvent {
    Join { at_ms: u64, window: String },
    Leave { at_ms: u64, window: String },
    MuteToggle { at_ms: u64 },
    Unrecognized { reason: String },
    Mode { teams: bool, scope: CaptureScope },
}

/// Mute timeline derived from the Teams log. Shared with the mic gate.
#[derive(Debug)]
pub struct MuteTimeline {
    /// When true, join/toggle parity drives silence and status mute; when false, fail open.
    pub trust_mute_parity: bool,
    /// Meeting-relative transitions: (ms, muted).
    pub transitions: Vec<(u64, bool)>,
    /// Newest log timestamp converted to meeting ms: the timeline is complete up to here.
    pub watermark_ms: u64,
    pub unrecognized: bool,
    /// True while a non-CallMonitor meeting window is open.
    pub in_meeting: bool,
    /// Best-effort mute for status; `None` when direction is unknown / untrusted.
    pub muted: Option<bool>,
    toggle_count: u32,
    current_window: Option<String>,
    /// When direction isn't trusted, open unconfirmed stretch after the first toggle.
    unconfirmed_open: Option<u64>,
    pub closed_muted: Vec<Interval>,
    pub closed_unconfirmed: Vec<Interval>,
}

impl Default for MuteTimeline {
    fn default() -> MuteTimeline {
        MuteTimeline::new(TRUST_MUTE_PARITY)
    }
}

impl MuteTimeline {
    pub fn new(trust_mute_parity: bool) -> MuteTimeline {
        MuteTimeline {
            trust_mute_parity,
            transitions: Vec::new(),
            watermark_ms: 0,
            unrecognized: false,
            in_meeting: false,
            muted: None,
            toggle_count: 0,
            current_window: None,
            unconfirmed_open: None,
            closed_muted: Vec::new(),
            closed_unconfirmed: Vec::new(),
        }
    }

    /// Whether the mic gate should replace audio at `ms` with silence.
    pub fn silence_at(&self, ms: u64) -> bool {
        if self.unrecognized || !self.trust_mute_parity {
            return false;
        }
        let mut muted = false;
        for &(at, state) in &self.transitions {
            if at > ms {
                break;
            }
            muted = state;
        }
        muted
    }

    pub fn apply_join(&mut self, at_ms: u64, window: &str) {
        self.close_open(at_ms);
        self.in_meeting = true;
        self.current_window = Some(window.to_string());
        self.toggle_count = 0;
        self.unconfirmed_open = None;
        if self.trust_mute_parity {
            self.muted = Some(false);
            self.transitions.push((at_ms, false));
        } else {
            // Direction untrusted: do not claim unmuted for status/tray.
            self.muted = None;
        }
    }

    pub fn apply_leave(&mut self, at_ms: u64, window: &str) {
        if self.current_window.as_deref() != Some(window) {
            return;
        }
        self.close_open(at_ms);
        self.in_meeting = false;
        self.current_window = None;
        self.muted = None;
        self.toggle_count = 0;
    }

    pub fn apply_toggle(&mut self, at_ms: u64) {
        if !self.in_meeting {
            return;
        }
        self.toggle_count = self.toggle_count.saturating_add(1);
        if self.trust_mute_parity {
            let muted = self.toggle_count % 2 == 1;
            // Close any open muted stretch before recording the unmute transition.
            if !muted {
                if let Some(start) = self.open_muted_start() {
                    self.closed_muted.push(Interval { start_ms: start, end_ms: at_ms });
                }
            }
            self.muted = Some(muted);
            self.transitions.push((at_ms, muted));
        } else {
            // Direction unknown: never silence; mark from first toggle as unconfirmed.
            self.muted = None;
            if self.unconfirmed_open.is_none() {
                self.unconfirmed_open = Some(at_ms);
            }
        }
    }

    fn open_muted_start(&self) -> Option<u64> {
        if !self.trust_mute_parity {
            return None;
        }
        let mut start = None;
        let mut muted = false;
        for &(at, state) in &self.transitions {
            if state && !muted {
                start = Some(at);
            } else if !state && muted {
                start = None;
            }
            muted = state;
        }
        if muted { start } else { None }
    }

    fn close_open(&mut self, at_ms: u64) {
        if let Some(start) = self.unconfirmed_open.take() {
            if at_ms > start {
                self.closed_unconfirmed.push(Interval { start_ms: start, end_ms: at_ms });
            }
        }
        if let Some(start) = self.open_muted_start() {
            if at_ms > start {
                self.closed_muted.push(Interval { start_ms: start, end_ms: at_ms });
            }
            // Leave ends the muted stretch; keep last transition as unmuted for cleanliness.
            if self.trust_mute_parity {
                self.transitions.push((at_ms, false));
            }
        }
    }

    pub fn mark_unrecognized(&mut self, _reason: &str) {
        self.unrecognized = true;
        self.muted = None;
    }

    /// Intervals for export, including any still-open stretch closed at `end_ms`.
    pub fn export(&self, end_ms: u64) -> (Vec<Interval>, Vec<Interval>) {
        let mut muted = self.closed_muted.clone();
        let mut unconfirmed = self.closed_unconfirmed.clone();
        if let Some(start) = self.unconfirmed_open {
            if end_ms > start {
                unconfirmed.push(Interval { start_ms: start, end_ms });
            }
        }
        if let Some(start) = self.open_muted_start() {
            if end_ms > start {
                muted.push(Interval { start_ms: start, end_ms });
            }
        }
        (muted, unconfirmed)
    }
}

/// Holds mic samples until the Teams log watermark passes, then releases them (silenced where muted).
pub struct MicGate {
    timeline: Arc<Mutex<MuteTimeline>>,
    active: bool,
    /// Absolute 16 kHz sample index of the next sample to accept.
    next: u64,
    held: VecDeque<f32>,
    held_start: u64,
    /// Unconfirmed stretches created when the hold cap forces a release.
    pub forced_unconfirmed: Vec<Interval>,
}

impl MicGate {
    pub fn new(timeline: Arc<Mutex<MuteTimeline>>) -> MicGate {
        MicGate {
            timeline,
            active: false,
            next: 0,
            held: VecDeque::new(),
            held_start: 0,
            forced_unconfirmed: Vec::new(),
        }
    }

    pub fn set_active(&mut self, active: bool) {
        self.active = active;
        if !active {
            // Outside Teams calls the gate must not delay.
            self.held.clear();
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Feeds 16 kHz samples starting at absolute index `start`. Returns samples ready to write
    /// (same total count over the meeting as was fed, possibly delayed).
    pub fn push(&mut self, start: u64, samples: &[f32]) -> Vec<f32> {
        debug_assert_eq!(start, self.next, "mic gate samples must be contiguous");
        self.next = start + samples.len() as u64;
        let trust = self.timeline.lock().unwrap().trust_mute_parity;
        // Hold only when silencing is trusted: otherwise live Me audio must not wait on the log.
        if !self.active || !trust {
            return samples.to_vec();
        }
        if self.held.is_empty() {
            self.held_start = start;
        }
        self.held.extend(samples.iter().copied());
        self.release()
    }

    /// Flushes everything still held (used on stop after waiting for the watermark).
    pub fn flush(&mut self) -> Vec<f32> {
        if self.held.is_empty() {
            return Vec::new();
        }
        // Force-release remaining audio as recorded.
        self.force_oldest(self.held.len())
    }

    fn release(&mut self) -> Vec<f32> {
        let (watermark_ms, unrecognized) = {
            let t = self.timeline.lock().unwrap();
            (t.watermark_ms, t.unrecognized)
        };
        if unrecognized {
            return self.force_oldest(self.held.len());
        }
        let mut out = Vec::new();
        while !self.held.is_empty() {
            let idx = self.held_start;
            let ms = idx * 1000 / audio::SAMPLE_RATE as u64;
            if ms >= watermark_ms {
                break;
            }
            let mut sample = self.held.pop_front().unwrap();
            self.held_start += 1;
            if self.timeline.lock().unwrap().silence_at(ms) {
                sample = 0.0;
            }
            out.push(sample);
        }
        // Cap: release oldest as recorded and mark unconfirmed.
        let over = self.held.len().saturating_sub(HOLD_CAP_SAMPLES);
        if over > 0 {
            out.extend(self.force_oldest(over));
        }
        out
    }

    fn force_oldest(&mut self, n: usize) -> Vec<f32> {
        let n = n.min(self.held.len());
        if n == 0 {
            return Vec::new();
        }
        let start_ms = self.held_start * 1000 / audio::SAMPLE_RATE as u64;
        let end_ms = (self.held_start + n as u64) * 1000 / audio::SAMPLE_RATE as u64;
        self.forced_unconfirmed.push(Interval { start_ms, end_ms });
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.held.pop_front().unwrap_or(0.0));
            self.held_start += 1;
        }
        out
    }
}

/// Parsed Teams log line kinds used by the watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogLine {
    Join { window: String },
    Leave { window: String },
    MuteToggle,
    Ignored,
}

/// Pure parse of one log line body (after the timestamp).
pub fn parse_line(line: &str) -> LogLine {
    if line.contains("CallMonitor") {
        return LogLine::Ignored;
    }
    if line.contains("AirPodsModule::SetMuteState") || line.contains("SetMuteState: OOP call") {
        return LogLine::MuteToggle;
    }
    if let Some(window) = window_id(line) {
        if line.contains("ClosePromptInfo{prompt=meeting") {
            return LogLine::Join { window };
        }
        if line.contains("Close prompt: std::nullopt") || line.contains("Close prompt:nullopt") {
            return LogLine::Leave { window };
        }
    }
    LogLine::Ignored
}

fn window_id(line: &str) -> Option<String> {
    // `Window: (… name=<id>; …)` — id is hex-ish without spaces.
    let key = "name=";
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    let end = rest.find(|c: char| c == ';' || c == ')' || c == ' ' || c == ',')?;
    let id = rest[..end].trim();
    if id.is_empty() { None } else { Some(id.to_string()) }
}

/// Teams log timestamps are labelled with a local offset but are actually UTC (measured).
pub fn parse_log_timestamp(line: &str) -> Option<DateTime<Utc>> {
    // Typical: `2026-10-02 06:45:48.123456+02:00 <rest>` — date and time are separate tokens.
    // Also accept a single `2026-10-02T06:45:48…` token.
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    let stamp = if first.contains('T') {
        first.to_string()
    } else {
        format!("{first} {}", parts.next()?)
    };
    // Drop the bogus offset; treat the clock as UTC.
    let core = stamp
        .find('+')
        .or_else(|| stamp.rfind('-').filter(|&i| i > 10))
        .map(|i| &stamp[..i])
        .unwrap_or(&stamp);
    let naive = NaiveDateTime::parse_from_str(core, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(core, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(core, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(core, "%Y-%m-%d %H:%M:%S"))
        .ok()?;
    Some(Utc.from_utc_datetime(&naive))
}

/// Directory holding `MSTeams_*.log` on macOS.
pub fn teams_log_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let dir = home
        .join("Library/Group Containers/UBF8T346G9.com.microsoft.teams")
        .join("Library/Application Support/Logs");
    dir.is_dir().then_some(dir)
}

fn newest_logs(dir: &Path) -> Vec<PathBuf> {
    let mut logs: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("MSTeams_") && n.ends_with(".log"))
        })
        .collect();
    logs.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
    logs
}

/// Background tail of Teams logs into a shared [`MuteTimeline`].
pub struct LogWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LogWatcher {
    pub fn start(meeting_start: DateTime<Local>, timeline: Arc<Mutex<MuteTimeline>>, events_path: PathBuf) -> LogWatcher {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = thread::spawn(move || {
            watch_loop(meeting_start, timeline, events_path, stop_flag);
        });
        LogWatcher { stop, handle: Some(handle) }
    }
}

impl Drop for LogWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn watch_loop(meeting_start: DateTime<Local>, timeline: Arc<Mutex<MuteTimeline>>, events_path: PathBuf, stop: Arc<AtomicBool>) {
    let Some(dir) = teams_log_dir() else {
        recorder::log("teams: no Teams log directory; mute timeline unavailable");
        timeline.lock().unwrap().mark_unrecognized("no log directory");
        append_event(&events_path, &TeamsEvent::Unrecognized { reason: "no log directory".into() });
        return;
    };

    // Seed from the newest log (and previous if needed) back to the latest open join.
    let logs = newest_logs(&dir);
    if logs.is_empty() {
        recorder::log("teams: no MSTeams_*.log files");
        return;
    }
    let seed = read_seed_lossy(&logs);
    apply_lines(&seed, meeting_start, &timeline, &events_path, true);

    // Tail the newest file; follow rotation. Keep a byte buffer for a partial trailing line.
    let mut current = logs[0].clone();
    let mut offset = fs::metadata(&current).map(|m| m.len()).unwrap_or(0);
    let mut pending = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(250));
        let logs = newest_logs(&dir);
        if logs.is_empty() {
            continue;
        }
        if logs[0] != current {
            // Finish the old file, then follow the new one from the start.
            if let Ok(mut f) = File::open(&current) {
                let _ = f.seek(SeekFrom::Start(offset));
                let chunk = read_lossy_bytes(&mut f);
                let lines = take_lines(&mut pending, &chunk, true);
                apply_lines(&lines, meeting_start, &timeline, &events_path, false);
            }
            pending.clear();
            current = logs[0].clone();
            offset = 0;
        }
        let Ok(mut f) = File::open(&current) else { continue };
        let Ok(len) = f.seek(SeekFrom::End(0)) else { continue };
        if len < offset {
            offset = 0; // truncated
            pending.clear();
        }
        if len == offset {
            continue;
        }
        let _ = f.seek(SeekFrom::Start(offset));
        let chunk = read_lossy_bytes(&mut f);
        offset = len;
        let lines = take_lines(&mut pending, &chunk, false);
        apply_lines(&lines, meeting_start, &timeline, &events_path, false);
    }
}

/// Reads remaining file bytes and decodes lossily (Teams logs may contain invalid UTF-8).
fn read_lossy_bytes(f: &mut File) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    buf
}

fn read_seed_lossy(logs: &[PathBuf]) -> Vec<String> {
    let mut parts = Vec::new();
    for path in logs.iter().take(2).rev() {
        if let Ok(bytes) = fs::read(path) {
            parts.push(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    parts.join("\n").lines().map(|l| l.to_string()).collect()
}

/// Appends `chunk` to `pending` and returns complete lines. When `flush` is true, also emits a
/// trailing partial line (end of file / rotation).
fn take_lines(pending: &mut Vec<u8>, chunk: &[u8], flush: bool) -> Vec<String> {
    pending.extend_from_slice(chunk);
    let mut lines = Vec::new();
    while let Some(i) = pending.iter().position(|&b| b == b'\n') {
        let mut line = pending.drain(..=i).collect::<Vec<u8>>();
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        lines.push(String::from_utf8_lossy(&line).into_owned());
    }
    if flush && !pending.is_empty() {
        lines.push(String::from_utf8_lossy(pending).into_owned());
        pending.clear();
    }
    lines
}

fn apply_lines(
    lines: &[String],
    meeting_start: DateTime<Local>,
    timeline: &Arc<Mutex<MuteTimeline>>,
    events_path: &Path,
    seed: bool,
) {
    // When seeding, only keep events from the latest join without a matching leave.
    let filtered: Vec<&str> = if seed {
        let mut last_join = 0;
        let mut open = false;
        for (i, line) in lines.iter().enumerate() {
            match parse_line(line) {
                LogLine::Join { .. } => {
                    last_join = i;
                    open = true;
                }
                LogLine::Leave { window } => {
                    if let LogLine::Join { window: j } = parse_line(&lines[last_join])
                        && j == window
                    {
                        open = false;
                    }
                }
                _ => {}
            }
        }
        if open {
            lines[last_join..].iter().map(|s| s.as_str()).collect()
        } else {
            Vec::new()
        }
    } else {
        lines.iter().map(|s| s.as_str()).collect()
    };

    // Plan: newest line must be within minutes of now. Older join lines in a long call are fine.
    let newest = filtered.iter().filter_map(|line| parse_log_timestamp(line)).max();
    if let Some(ts) = newest
        && !timestamp_plausible(ts, Utc::now())
    {
        let reason = format!("newest log timestamp {ts} too far from wall clock");
        timeline.lock().unwrap().mark_unrecognized(&reason);
        append_event(events_path, &TeamsEvent::Unrecognized { reason: reason.clone() });
        recorder::log(&format!("teams: {reason}"));
        return;
    }

    for line in filtered {
        let Some(ts) = parse_log_timestamp(line) else { continue };
        let at_ms = meeting_ms(meeting_start, ts);
        {
            let mut t = timeline.lock().unwrap();
            if at_ms > t.watermark_ms {
                t.watermark_ms = at_ms;
            }
        }
        match parse_line(line) {
            LogLine::Join { window } => {
                timeline.lock().unwrap().apply_join(at_ms, &window);
                append_event(events_path, &TeamsEvent::Join { at_ms, window });
                recorder::log(&format!("teams: join at {} ms", at_ms));
            }
            LogLine::Leave { window } => {
                timeline.lock().unwrap().apply_leave(at_ms, &window);
                append_event(events_path, &TeamsEvent::Leave { at_ms, window });
                recorder::log(&format!("teams: leave at {} ms", at_ms));
            }
            LogLine::MuteToggle => {
                let trust = timeline.lock().unwrap().trust_mute_parity;
                timeline.lock().unwrap().apply_toggle(at_ms);
                append_event(events_path, &TeamsEvent::MuteToggle { at_ms });
                if trust {
                    let muted = timeline.lock().unwrap().muted;
                    recorder::log(&format!("teams: mute toggle at {} ms → {:?}", at_ms, muted));
                } else {
                    recorder::log(&format!(
                        "teams: mute toggle at {} ms (direction untrusted; mic kept, marked unconfirmed)",
                        at_ms
                    ));
                }
            }
            LogLine::Ignored => {}
        }
    }
}

fn meeting_ms(meeting_start: DateTime<Local>, ts: DateTime<Utc>) -> u64 {
    let local = ts.with_timezone(&Local);
    (local - meeting_start).num_milliseconds().max(0) as u64
}

/// When the newest absolute log time is more than this far from wall clock, the format is wrong.
const TIMESTAMP_SLACK: chrono::Duration = chrono::Duration::minutes(15);

/// Absolute sanity check used by tests and by apply when an absolute stamp is known.
pub fn timestamp_plausible(log_utc: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let delta = (now - log_utc).num_milliseconds().abs();
    delta <= TIMESTAMP_SLACK.num_milliseconds()
}

pub fn append_event(path: &Path, event: &TeamsEvent) {
    let Ok(line) = serde_json::to_string(event) else { return };
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Loads mute/unconfirmed intervals from `teams.jsonl` after recording.
pub fn load_capture_from_events(path: &Path, end_ms: u64) -> Option<(Vec<Interval>, Vec<Interval>)> {
    let text = fs::read_to_string(path).ok()?;
    let mut timeline = MuteTimeline::default();
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<TeamsEvent>(line) else { continue };
        match event {
            TeamsEvent::Join { at_ms, window } => timeline.apply_join(at_ms, &window),
            TeamsEvent::Leave { at_ms, window } => timeline.apply_leave(at_ms, &window),
            TeamsEvent::MuteToggle { at_ms } => timeline.apply_toggle(at_ms),
            TeamsEvent::Unrecognized { reason } => timeline.mark_unrecognized(&reason),
            TeamsEvent::Mode { .. } => {}
        }
    }
    Some(timeline.export(end_ms))
}

/// Whether Teams modulehost is currently in a call (input and output running).
#[cfg(target_os = "macos")]
pub fn in_call() -> bool {
    crate::capture::system_macos::process_io_running(MODULEHOST_BUNDLE).unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
pub fn in_call() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const JOIN: &str = "2026-10-02 06:07:50.123456+02:00 Window: (foo name=37b73e7bdeadbeef; bar) Close prompt: ClosePromptInfo{prompt=meeting; source=Web}";
    const LEAVE: &str = "2026-10-02 07:05:39.000000+02:00 Window: (foo name=37b73e7bdeadbeef; bar) Close prompt: std::nullopt";
    const MUTE: &str = "2026-10-02 06:45:48.111111+02:00 AirPodsModuleProxy: AirPodsModule::SetMuteState: OOP call";
    const MONITOR: &str = "2026-10-02 06:10:00.000000+02:00 Window: (foo name=abc; CallMonitor) Close prompt: ClosePromptInfo{prompt=meeting; source=Web}";

    #[test]
    fn parses_join_leave_mute_and_ignores_call_monitor() {
        assert_eq!(parse_line(JOIN), LogLine::Join { window: "37b73e7bdeadbeef".into() });
        assert_eq!(parse_line(LEAVE), LogLine::Leave { window: "37b73e7bdeadbeef".into() });
        assert_eq!(parse_line(MUTE), LogLine::MuteToggle);
        assert_eq!(parse_line(MONITOR), LogLine::Ignored);
    }

    #[test]
    fn timestamps_are_read_as_utc_despite_offset_label() {
        let ts = parse_log_timestamp(MUTE).unwrap();
        // MUTE stamp is `…06:45:48.111111+02:00`; offset is ignored, fractional seconds kept as UTC.
        let expected = Utc.with_ymd_and_hms(2026, 10, 2, 6, 45, 48).unwrap()
            + chrono::Duration::microseconds(111_111);
        assert_eq!(ts, expected);
        assert!(timestamp_plausible(ts, Utc.with_ymd_and_hms(2026, 10, 2, 6, 50, 0).unwrap()));
        assert!(!timestamp_plausible(ts, Utc.with_ymd_and_hms(2026, 10, 2, 12, 0, 0).unwrap()));
    }

    #[test]
    fn default_trust_matches_const() {
        assert!(!TRUST_MUTE_PARITY, "default must stay fail-open until unmuted-join is verified");
        assert!(!MuteTimeline::default().trust_mute_parity);
    }

    #[test]
    fn untrusted_parity_never_silences_but_marks_unconfirmed() {
        let mut t = MuteTimeline::new(false);
        t.apply_join(0, "w1");
        assert_eq!(t.muted, None, "join must not claim unmuted while direction is untrusted");
        assert!(!t.silence_at(1_000));
        t.apply_toggle(5_000);
        assert_eq!(t.muted, None);
        assert!(!t.silence_at(6_000));
        t.apply_toggle(10_000);
        let (muted, unconfirmed) = t.export(12_000);
        assert!(muted.is_empty());
        assert_eq!(unconfirmed, vec![Interval { start_ms: 5_000, end_ms: 12_000 }]);
    }

    #[test]
    fn trusted_parity_silences_odd_toggles() {
        let mut t = MuteTimeline::new(true);
        t.apply_join(0, "w1");
        assert_eq!(t.muted, Some(false));
        assert!(!t.silence_at(1_000));
        t.apply_toggle(5_000);
        assert_eq!(t.muted, Some(true));
        assert!(t.silence_at(6_000));
        t.apply_toggle(10_000);
        assert_eq!(t.muted, Some(false));
        assert!(!t.silence_at(11_000));
        let (muted, unconfirmed) = t.export(12_000);
        assert_eq!(muted, vec![Interval { start_ms: 5_000, end_ms: 10_000 }]);
        assert!(unconfirmed.is_empty());
    }

    #[test]
    fn gate_passthrough_when_inactive_or_parity_untrusted() {
        let timeline = Arc::new(Mutex::new({
            let mut t = MuteTimeline::new(false);
            t.watermark_ms = 0;
            t
        }));
        let mut gate = MicGate::new(timeline);
        let out = gate.push(0, &[0.5, 0.5]);
        assert_eq!(out, vec![0.5, 0.5]);

        gate.set_active(true);
        let chunk = vec![0.25f32; 100];
        let out = gate.push(2, &chunk);
        assert_eq!(out, chunk, "must not delay Me audio while mute parity is untrusted");
    }

    #[test]
    fn gate_holds_for_watermark_when_trusted() {
        let timeline = Arc::new(Mutex::new({
            let mut t = MuteTimeline::new(true);
            t.watermark_ms = 2_000;
            t
        }));
        let mut gate = MicGate::new(timeline.clone());
        gate.set_active(true);
        let chunk = vec![0.25f32; 100];
        let out = gate.push(0, &chunk);
        assert_eq!(out.len(), 100);
        assert!(out.iter().all(|&s| s == 0.25));

        timeline.lock().unwrap().watermark_ms = 0;
        let start = gate.next;
        let late = vec![0.1f32; 50];
        let out = gate.push(start, &late);
        assert!(out.is_empty(), "held until watermark advances");
        timeline.lock().unwrap().watermark_ms = 60_000;
        let flushed = gate.flush();
        assert_eq!(flushed.len(), 50);
    }

    #[test]
    fn gate_cap_releases_as_recorded_and_marks_unconfirmed_when_trusted() {
        let timeline = Arc::new(Mutex::new({
            let mut t = MuteTimeline::new(true);
            t.watermark_ms = 0;
            t
        }));
        let mut gate = MicGate::new(timeline);
        gate.set_active(true);
        let big = vec![0.3f32; HOLD_CAP_SAMPLES + 10];
        let out = gate.push(0, &big);
        assert_eq!(out.len(), 10);
        assert!(out.iter().all(|&s| s == 0.3));
        assert!(!gate.forced_unconfirmed.is_empty());
    }

    #[test]
    fn take_lines_buffers_partial_trailing_bytes() {
        let mut pending = Vec::new();
        let first = take_lines(&mut pending, b"hello\nwor", false);
        assert_eq!(first, vec!["hello"]);
        assert_eq!(pending, b"wor");
        let second = take_lines(&mut pending, b"ld\n", false);
        assert_eq!(second, vec!["world"]);
        assert!(pending.is_empty());
        let third = take_lines(&mut pending, b"partial", true);
        assert_eq!(third, vec!["partial"]);
        assert!(pending.is_empty());
    }

    #[test]
    fn leave_only_matches_same_window() {
        let mut t = MuteTimeline::new(false);
        t.apply_join(0, "aaa");
        t.apply_leave(100, "bbb");
        assert!(t.in_meeting);
        t.apply_leave(200, "aaa");
        assert!(!t.in_meeting);
    }

    #[test]
    fn load_capture_missing_jsonl_is_none() {
        // Toggle off: no watcher → no teams.jsonl → stop path must stay a no-op.
        assert!(load_capture_from_events(Path::new("/no/such/heylisten-teams.jsonl"), 1_000).is_none());
    }
}
