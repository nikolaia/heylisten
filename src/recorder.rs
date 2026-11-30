//! The Recorder: captures a meeting's tracks to disk. It runs as its own background process
//! (see docs/adr/0003); this module also starts, stops and finds that process.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::aec::{Aec, DELAY_MAX, DELAY_MIN, estimate_delay};
use crate::audio::{self, To16k, WavWriter};
use crate::capture::{self, Mic, Scope, System};
use crate::config::{Config, meetings_dir};
use crate::live::{self, Chunker};
use crate::meeting::{Meeting, Track};
use crate::teams::{self, CaptureInfo, CaptureScope, LogWatcher, MicGate, MuteTimeline, TeamsEvent, TEAMS_TAP_BUNDLES};

/// Captures both tracks of a meeting to WAV files while it's alive, and transcribes them live.
pub struct Recorder {
    mic: Option<Mic>,
    system: Option<System>,
    /// Kept so Teams mode can rebuild the system tap with a new scope.
    sys_tx: mpsc::Sender<Audio>,
    writers: Vec<JoinHandle<Result<()>>>,
    live: JoinHandle<Result<()>>,
    /// The audio waiting for the live transcriber.
    pub backlog: Arc<live::Backlog>,
    /// When the mic last delivered audio (`capture::now_ns`).
    mic_heard: Arc<AtomicU64>,
    /// When anyone last spoke, on either track (`capture::now_ns`): the voice detector found
    /// speech. A long quiet means the meeting is probably over.
    spoke: Arc<AtomicU64>,
    /// Set at stop: the writers finish once their audio stops coming, even if a source never
    /// closes (a mic that disappeared).
    stopping: Arc<AtomicBool>,
    timeline: Arc<Mutex<MuteTimeline>>,
    gate: Arc<Mutex<MicGate>>,
    /// Lives while recording; dropped on stop.
    _log_watcher: Option<LogWatcher>,
    teams_mode: bool,
    ever_teams: bool,
    meeting_dir: PathBuf,
    /// Target `on` for a Teams tap switch that already failed; skip retries until `on` changes.
    teams_tap_gave_up: Option<bool>,
}

impl Recorder {
    /// `debug` logs how much audio each track receives, every second.
    /// `teams_enabled` starts the Teams log watcher; call detection still runs only when the
    /// recorder loop opts in via `set_teams_mode`.
    pub fn start(meeting: &Meeting, whisper_model: &Path, debug: bool, teams_enabled: bool) -> Result<Recorder> {
        let (live_tx, live) = live::spawn(whisper_model.to_path_buf(), meeting.dir())?;
        let backlog = live_tx.backlog();
        // The system track is the echo reference for the mic.
        let loopback = Arc::new(Mutex::new(Loopback::default()));
        let echo = match Aec::new() {
            Ok(aec) => {
                log("echo cancellation: on (DTLN-aec)");
                // In debug mode the mic is also kept from before cancellation, to tune it offline.
                let raw = if debug { WavWriter::create(&meeting.dir().join("mic-raw.wav")).ok() } else { None };
                Echo::Cancel(Box::new(Canceller {
                    aec,
                    raw,
                    loopback: loopback.clone(),
                    pending: Vec::new(),
                    next: 0,
                    delay: 0,
                    history: VecDeque::new(),
                    since_estimate: 0,
                    levels: Levels::new(debug),
                    debug,
                }))
            }
            Err(e) => {
                log(&format!("echo cancellation: off ({e:#})"));
                Echo::Off
            }
        };
        let stopping = Arc::new(AtomicBool::new(false));
        let spoke = Arc::new(AtomicU64::new(capture::now_ns()));
        let timeline = Arc::new(Mutex::new(MuteTimeline::default()));
        let gate = Arc::new(Mutex::new(MicGate::new(timeline.clone())));
        let (mic_tx, mic_writer) =
            track_writer(meeting, Track::Mic, live_tx.clone(), echo, spoke.clone(), stopping.clone(), debug, Some(gate.clone()))?;
        let (sys_tx, sys_writer) =
            track_writer(meeting, Track::System, live_tx, Echo::Reference(loopback), spoke.clone(), stopping.clone(), debug, None)?;
        let mic_heard = Arc::new(AtomicU64::new(capture::now_ns()));
        let heard = mic_heard.clone();
        let mic = Mic::start(
            Box::new(move |s, rate, at| {
                heard.store(capture::now_ns(), Ordering::Relaxed);
                drop(mic_tx.send((s.to_vec(), rate, at)));
            }),
            debug,
        )?;
        let sys_tx_cap = sys_tx.clone();
        let system = System::start(
            Box::new(move |s, rate, at| drop(sys_tx_cap.send((s.to_vec(), rate, at)))),
            Scope::Everything,
        )?;
        // Always logged, so a bad recording can be traced to the device it came from.
        log(&format!("mic: {} ({} Hz, {} ch)", mic.device, mic.rate, mic.channels));
        log(&format!("system audio: tap of everything except heyListen, output device {}", system.device));
        if teams_enabled {
            log("teams mode: enabled (config or HEYLISTEN_TEAMS); will scope audio when Teams is in a call");
        }
        let log_watcher = if teams_enabled {
            let events_path = meeting.dir().join("teams.jsonl");
            Some(LogWatcher::start(meeting.start, timeline.clone(), events_path))
        } else {
            None
        };
        Ok(Recorder {
            mic: Some(mic),
            system: Some(system),
            sys_tx,
            writers: vec![mic_writer, sys_writer],
            live,
            backlog,
            mic_heard,
            spoke,
            stopping,
            timeline,
            gate,
            _log_watcher: log_watcher,
            teams_mode: false,
            ever_teams: false,
            meeting_dir: meeting.dir(),
            teams_tap_gave_up: None,
        })
    }

    /// Swaps the system tap and mic gate when entering or leaving a Teams call.
    pub fn set_teams_mode(&mut self, on: bool) {
        if on == self.teams_mode {
            self.teams_tap_gave_up = None;
            return;
        }
        if self.teams_tap_gave_up == Some(on) {
            // Already failed for this target; wait until call status (desired `on`) changes.
            return;
        }
        let scope = if on {
            Scope::Apps(TEAMS_TAP_BUNDLES.iter().map(|s| (*s).to_string()).collect())
        } else {
            Scope::Everything
        };
        // Drop the old tap before creating the new one so both never feed sys_tx (duplicate
        // into the system track and AEC). Gap filling covers the swap.
        let previous = self.system.take();
        let tx = self.sys_tx.clone();
        match System::start(Box::new(move |s, rate, at| drop(tx.send((s.to_vec(), rate, at)))), scope.clone()) {
            Ok(system) => {
                drop(previous);
                self.system = Some(system);
                self.teams_mode = on;
                self.ever_teams |= on;
                self.teams_tap_gave_up = None;
                // Hold/silence only once unmute-join parity is trusted; until then passthrough.
                self.gate.lock().unwrap().set_active(on && teams::TRUST_MUTE_PARITY);
                let capture_scope = if on { CaptureScope::App } else { CaptureScope::System };
                teams::append_event(
                    &self.meeting_dir.join("teams.jsonl"),
                    &TeamsEvent::Mode { teams: on, scope: capture_scope },
                );
                if on {
                    if teams::TRUST_MUTE_PARITY {
                        log("teams mode: system audio scoped to Teams; mic gate on");
                    } else {
                        log("teams mode: system audio scoped to Teams; mic gate off (mute parity untrusted)");
                    }
                } else {
                    log("teams mode: off; system audio is everything again");
                }
            }
            Err(e) => {
                // Fail open: restore the previous tap rather than sit with no system audio.
                self.system = previous;
                self.teams_tap_gave_up = Some(on);
                log(&format!(
                    "teams mode: couldn't switch system tap ({e:#}); keeping previous scope (won't retry until call status changes)"
                ));
            }
        }
    }

    pub fn teams_mode(&self) -> bool {
        self.teams_mode
    }

    pub fn muted(&self) -> Option<bool> {
        if !self.teams_mode {
            return None;
        }
        self.timeline.lock().unwrap().muted
    }

    /// Stops capture and waits until both files are complete and the live transcript has caught up.
    /// Returns whether the live transcript is complete, and whether Teams mode was used.
    pub fn stop(mut self) -> Result<(bool, bool)> {
        if self.teams_mode && teams::TRUST_MUTE_PARITY {
            // Wait until the log watermark passes "now", so muted stretches near the end aren't lost.
            // Skipped while mute parity is untrusted (mic was never held).
            log("Waiting for Teams' log…");
            let deadline = Instant::now() + teams::STOP_WAIT;
            while Instant::now() < deadline {
                let wm = self.timeline.lock().unwrap().watermark_ms;
                // Give the log a moment to flush its 4 KB block after the last mute change.
                thread::sleep(Duration::from_millis(500));
                let wm2 = self.timeline.lock().unwrap().watermark_ms;
                if wm2 == wm && wm > 0 {
                    break;
                }
            }
        }
        // Dropping the sources drops their senders, which ends the writer threads, which ends
        // the live transcriber once it has worked through its queue.
        self.stopping.store(true, Ordering::SeqCst);
        let ever_teams = self.ever_teams;
        // Stop the log watcher before writers finish so the timeline stops updating.
        drop(self._log_watcher.take());
        let mic = self.mic.take();
        // A mic that disappeared (AirPods put back in their case) went quiet without an error,
        // and closing it can block inside macOS. Leave it: it goes when the recorder exits.
        if capture::now_ns().saturating_sub(self.mic_heard.load(Ordering::Relaxed)) > MIC_QUIET_NS {
            log("mic: quiet, probably disconnected; not waiting to close it");
            std::mem::forget(mic);
        } else {
            drop(mic);
        }
        drop(self.system.take());
        for w in self.writers.drain(..) {
            w.join().expect("writer thread panicked")?;
        }
        let live_ok = match self.live.join().expect("live transcriber panicked") {
            Ok(()) => true,
            Err(e) => {
                log(&format!("live transcript incomplete: {e:#}"));
                false
            }
        };
        Ok((live_ok, ever_teams))
    }
}
/// Samples, their rate, and when the first was captured (`capture::now_ns` clock).
type Audio = (Vec<f32>, u32, u64);

/// A source that's this late is filled with silence up to its capture time. Small enough to
/// keep the tracks aligned to the millisecond; big enough to ignore buffer timing jitter.
const MAX_GAP_NS: u64 = 10_000_000;

/// The system track's recent 16 kHz audio, by absolute sample index: what the mic may hear
/// back from the speakers.
#[derive(Default)]
struct Loopback {
    start: u64,
    samples: VecDeque<f32>,
}

impl Loopback {
    /// How much of the reference to keep for a lagging mic.
    const KEEP: usize = audio::SAMPLE_RATE as usize * 30;

    fn push(&mut self, samples: &[f32]) {
        self.samples.extend(samples);
        let excess = self.samples.len().saturating_sub(Self::KEEP);
        self.samples.drain(..excess);
        self.start += excess as u64;
    }

    fn end(&self) -> u64 {
        self.start + self.samples.len() as u64
    }

    /// Samples `[from, from + n)`, with silence for anything not (or no longer) here.
    fn take(&self, from: u64, n: usize) -> Vec<f32> {
        (from..from + n as u64)
            .map(|i| if i >= self.start { self.samples.get((i - self.start) as usize).copied().unwrap_or(0.0) } else { 0.0 })
            .collect()
    }
}

/// What a track does with its finished audio besides writing it.
enum Echo {
    /// The system track: it's the reference the mic is cleaned against.
    Reference(Arc<Mutex<Loopback>>),
    /// The mic: cancel the reference out of it first.
    Cancel(Box<Canceller>),
    Off,
}

/// Cleans the mic against the reference. `pending` is mic audio from sample `next` on, waiting
/// for the reference to catch up; `delay` is how late the reference runs, measured from the
/// audio itself every couple of seconds.
struct Canceller {
    aec: Aec,
    /// Debug mode: the mic before cancellation, sample-aligned with system.wav.
    raw: Option<WavWriter>,
    loopback: Arc<Mutex<Loopback>>,
    pending: Vec<f32>,
    next: u64,
    delay: i64,
    /// The last few seconds of mic audio before cancellation, to measure `delay` on.
    history: VecDeque<f32>,
    since_estimate: usize,
    levels: Levels,
    debug: bool,
}

impl Canceller {
    const HISTORY: usize = audio::SAMPLE_RATE as usize * 5;
    const ESTIMATE_EVERY: usize = audio::SAMPLE_RATE as usize * 2;

    fn put(&mut self, samples: &[f32]) -> Result<Vec<f32>> {
        self.pending.extend_from_slice(samples);
        let start = self.reference_start();
        let (ready, reference) = {
            let loopback = self.loopback.lock().unwrap();
            let available = loopback.end().saturating_sub(start) as usize;
            // Wait for the reference, but never longer than ECHO_WAIT beyond its delay.
            let wait = ECHO_WAIT + self.delay.max(0) as usize;
            let ready = available.min(self.pending.len()).max(self.pending.len().saturating_sub(wait));
            (ready, loopback.take(start, ready))
        };
        let clean = self.process(ready, &reference)?;
        self.since_estimate += ready;
        if self.since_estimate >= Self::ESTIMATE_EVERY && self.history.len() == Self::HISTORY {
            self.since_estimate = 0;
            self.estimate_delay();
        }
        Ok(clean)
    }

    fn finish(&mut self) -> Result<Vec<f32>> {
        let reference = self.loopback.lock().unwrap().take(self.reference_start(), self.pending.len());
        let mut clean = self.process(self.pending.len(), &reference)?;
        self.aec.finish(&mut clean)?;
        if let Some(raw) = self.raw.take() {
            raw.finish()?;
        }
        Ok(clean)
    }

    fn reference_start(&self) -> u64 {
        (self.next as i64 + self.delay).max(0) as u64
    }

    fn process(&mut self, n: usize, reference: &[f32]) -> Result<Vec<f32>> {
        let mut clean = Vec::new();
        self.aec.process(&self.pending[..n], reference, &mut clean)?;
        self.levels.add(&self.pending[..n], reference, &clean);
        if let Some(raw) = &mut self.raw {
            raw.write(&self.pending[..n])?;
        }
        self.history.extend(&self.pending[..n]);
        let excess = self.history.len().saturating_sub(Self::HISTORY);
        self.history.drain(..excess);
        self.pending.drain(..n);
        self.next += n as u64;
        Ok(clean)
    }

    /// Measures how late the reference is, on the mic's [−5 s, −1 s) window (whose reference,
    /// even 800 ms late, is already in).
    fn estimate_delay(&mut self) {
        let window_len = Self::HISTORY - audio::SAMPLE_RATE as usize;
        let window: Vec<f32> = self.history.iter().take(window_len).copied().collect();
        let window_start = self.next - Self::HISTORY as u64;
        let reference = self.loopback.lock().unwrap().take(
            window_start.saturating_sub(DELAY_MIN as u64),
            window_len + DELAY_MIN + DELAY_MAX,
        );
        if window_start < DELAY_MIN as u64 {
            return;
        }
        // `found` is how late the reference runs, unshifted. DTLN-aec needs the reference to lead
        // its echo, as it does physically: aligned exactly, it cancels almost nothing (measured:
        // 8 dB, against 38 dB with a 15–45 ms lead).
        if let Some(found) = estimate_delay(&window, &reference) {
            let target = found + REFERENCE_LEAD;
            if (target - self.delay).abs() > REFERENCE_SLACK {
                if self.debug {
                    log(&format!(
                        "echo cancellation: speakers' audio {} ms late; reference shifted {} ms to lead the echo by {} ms",
                        found * 1000 / audio::SAMPLE_RATE as i64,
                        target * 1000 / audio::SAMPLE_RATE as i64,
                        REFERENCE_LEAD * 1000 / audio::SAMPLE_RATE as i64
                    ));
                }
                self.delay = target;
            }
        }
    }
}

/// How far the reference should run ahead of its echo in the mic, in samples (30 ms).
const REFERENCE_LEAD: i64 = audio::SAMPLE_RATE as i64 * 30 / 1000;
/// Leads between about 15 and 45 ms cancel equally well; only shift when further off.
const REFERENCE_SLACK: i64 = audio::SAMPLE_RATE as i64 * 15 / 1000;

/// In debug mode: the mic's level before and after echo cancellation, and the reference's,
/// logged every 5 s, to see what the cancellation removes.
struct Levels {
    on: bool,
    sums: [f64; 3],
    n: usize,
}

impl Levels {
    fn new(on: bool) -> Levels {
        Levels { on, sums: [0.0; 3], n: 0 }
    }

    fn add(&mut self, mic: &[f32], reference: &[f32], clean: &[f32]) {
        if !self.on {
            return;
        }
        for (sum, s) in self.sums.iter_mut().zip([mic, reference, clean]) {
            *sum += s.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
        }
        self.n += mic.len();
        if self.n >= audio::SAMPLE_RATE as usize * 5 {
            let db = |sum: f64| 10.0 * (sum / self.n as f64).max(1e-12).log10();
            log(&format!(
                "echo cancellation over 5 s (dBFS RMS): mic {:.0} → {:.0} after, speakers {:.0}",
                db(self.sums[0]),
                db(self.sums[2]),
                db(self.sums[1])
            ));
            self.sums = [0.0; 3];
            self.n = 0;
        }
    }
}

/// The mic waits at most this long for the reference, then goes on with silence as reference
/// (nothing played, or the system tap is late).
const ECHO_WAIT: usize = audio::SAMPLE_RATE as usize / 2;

/// Where a track's 16 kHz audio goes: echo handling, then the WAV file and the live transcript.
struct Output {
    wav: WavWriter,
    chunker: Chunker,
    live: live::Queue,
    echo: Echo,
    /// Set to now whenever this track has speech.
    spoke: Arc<AtomicU64>,
}

impl Output {
    fn put(&mut self, samples: &[f32]) -> Result<()> {
        let clean = match &mut self.echo {
            Echo::Reference(loopback) => {
                loopback.lock().unwrap().push(samples);
                return self.write(samples);
            }
            Echo::Off => return self.write(samples),
            Echo::Cancel(c) => c.put(samples)?,
        };
        self.write(&clean)
    }

    /// Flushes everything still held back, with silence as the reference beyond what there is.
    fn finish(mut self) -> Result<()> {
        if let Echo::Cancel(c) = &mut self.echo {
            let clean = c.finish()?;
            self.write(&clean)?;
        }
        let mut chunks = Vec::new();
        self.chunker.finish(&mut chunks);
        self.send(chunks);
        self.wav.finish()?;
        Ok(())
    }

    fn write(&mut self, samples: &[f32]) -> Result<()> {
        self.wav.write(samples)?;
        let mut chunks = Vec::new();
        self.chunker.push(samples, &mut chunks);
        self.send(chunks);
        Ok(())
    }

    /// Chunks are speech the voice detector found: someone spoke.
    fn send(&mut self, chunks: Vec<live::Chunk>) {
        if !chunks.is_empty() {
            self.spoke.store(capture::now_ns(), Ordering::Relaxed);
        }
        for chunk in chunks {
            self.live.send(chunk);
        }
    }
}

/// A thread that resamples one track to 16 kHz and streams it into its WAV file.
fn track_writer(
    meeting: &Meeting,
    track: Track,
    live: live::Queue,
    echo: Echo,
    spoke: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
    debug: bool,
    gate: Option<Arc<Mutex<MicGate>>>,
) -> Result<(mpsc::Sender<Audio>, JoinHandle<Result<()>>)> {
    let (tx, rx) = mpsc::channel::<Audio>();
    let mut output = Output { wav: WavWriter::create(&meeting.track_path(track))?, chunker: Chunker::new(track)?, live, echo, spoke };
    // The meeting's start on the capture clock.
    let since_start = (Local::now() - meeting.start).num_nanoseconds().unwrap_or(0).max(0) as u64;
    let start_ns = capture::now_ns().saturating_sub(since_start);
    let handle = thread::spawn(move || {
        let mut resampler: Option<(To16k, u32)> = None;
        let mut out = Vec::new();
        let mut last_flush = Instant::now();
        let t0 = Instant::now();
        let (mut got, mut last_log) = (0usize, Instant::now());
        // When the next sample is due, on the capture clock.
        let mut position_ns = start_ns;
        // Absolute 16 kHz sample index from the meeting start (mic gate / alignment).
        let mut sample_i = 0u64;
        let put = |output: &mut Output, gate: &Option<Arc<Mutex<MicGate>>>, sample_i: &mut u64, samples: &[f32]| -> Result<()> {
            let released = if let Some(gate) = gate {
                let mut g = gate.lock().unwrap();
                g.push(*sample_i, samples)
            } else {
                samples.to_vec()
            };
            *sample_i += samples.len() as u64;
            if !released.is_empty() {
                output.put(&released)?;
            }
            Ok(())
        };
        loop {
            // Normally the loop ends when the source closes. After stop, it also ends once audio
            // stops coming, so a source that never closes can't hold the stop up.
            let (samples, rate, captured) = match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(audio) => audio,
                Err(mpsc::RecvTimeoutError::Timeout) if stopping.load(Ordering::SeqCst) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            got += samples.len();
            if debug && last_log.elapsed() > Duration::from_secs(1) {
                log(&format!("{:?}: {:5.1}s in, received {:6.2}s of audio at {rate} Hz", track, t0.elapsed().as_secs_f32(), got as f32 / rate as f32));
                last_log = Instant::now();
            }
            // A device can change sample rate mid-meeting (Bluetooth headsets switching mode,
            // for example): finish the old resampler and start a new one at the new rate.
            if let Some((rs, old)) = &mut resampler
                && *old != rate
            {
                log(&format!("{:?}: sample rate changed from {old} Hz to {rate} Hz", track));
                out.clear();
                rs.finish(&mut out)?;
                put(&mut output, &gate, &mut sample_i, &out)?;
                resampler = Some((To16k::new(rate)?, rate));
            }
            let rs = match &mut resampler {
                Some((rs, _)) => rs,
                None => &mut resampler.insert((To16k::new(rate)?, rate)).0,
            };
            out.clear();

            // Place the audio by when it was captured, not when it arrived. A source can start
            // late, and macOS's system-audio tap delivers nothing while nothing plays: fill those
            // gaps with silence at the device's rate, so both tracks stay lined up to the
            // millisecond, which echo cancellation depends on.
            let gap_ns = captured.saturating_sub(position_ns);
            if gap_ns > MAX_GAP_NS {
                if debug && gap_ns > 300_000_000 {
                    log(&format!("{:?}: {:.1} s without audio, filled with silence", track, gap_ns as f64 / 1e9));
                }
                let silence = (gap_ns as u128 * rate as u128 / 1_000_000_000) as usize;
                rs.push(&vec![0.0; silence], &mut out)?;
                position_ns = captured;
            }
            rs.push(&samples, &mut out)?;
            position_ns += samples.len() as u64 * 1_000_000_000 / rate as u64;
            put(&mut output, &gate, &mut sample_i, &out)?;
            if last_flush.elapsed() > Duration::from_secs(1) {
                output.wav.flush()?;
                last_flush = Instant::now();
            }
        }
        if let Some((rs, _)) = &mut resampler {
            out.clear();
            rs.finish(&mut out)?;
            put(&mut output, &gate, &mut sample_i, &out)?;
        }
        if let Some(gate) = &gate {
            let flushed = gate.lock().unwrap().flush();
            if !flushed.is_empty() {
                output.put(&flushed)?;
            }
        }
        output.finish()
    });
    Ok((tx, handle))
}
/// One timestamped line in the meeting's recorder.log (the recorder's stderr).
pub fn log(line: &str) {
    eprintln!("[{}] {line}", Local::now().format("%H:%M:%S"));
}

// ---- The background process ----

#[derive(Serialize, Deserialize)]
struct State {
    pid: i32,
    meeting: String,
    /// Seconds of audio waiting for the live transcript: while recording, how far behind it is;
    /// after stop, what it still has to get through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backlog_s: Option<f32>,
    /// While recording: seconds since anyone spoke.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quiet_s: Option<f32>,
    /// Teams call detected: system audio scoped to Teams.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    teams_mode: bool,
    /// Best-effort mute from the Teams log; absent when unknown or not in Teams mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    muted: Option<bool>,
}

pub enum Status {
    Idle,
    /// `behind_s`: seconds of audio the live transcript hasn't got to yet. `quiet_s`: seconds
    /// since anyone spoke.
    Recording {
        meeting: Meeting,
        pid: i32,
        behind_s: f32,
        quiet_s: f32,
        teams_mode: bool,
        muted: Option<bool>,
    },
    /// The recorder process is gone without being stopped; its audio is still on disk.
    Died { meeting: Meeting },
}
fn state_path() -> PathBuf {
    meetings_dir().with_file_name("recorder.json")
}

/// The state file, if it's there and readable.
fn read_state() -> Option<State> {
    fs::read_to_string(state_path()).ok().and_then(|t| serde_json::from_str(&t).ok())
}

/// Writes the state file whole: it's rewritten while `status` and `stop` read it, which must
/// never see it half-written.
fn write_state(state: &State) -> Result<()> {
    let tmp = state_path().with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string(state)?)?;
    fs::rename(&tmp, state_path())?;
    Ok(())
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

pub fn status() -> Result<Status> {
    let Ok(text) = fs::read_to_string(state_path()) else { return Ok(Status::Idle) };
    let state: State = serde_json::from_str(&text)?;
    let meeting = Meeting::load(&state.meeting)?;
    Ok(if alive(state.pid) {
        Status::Recording {
            meeting,
            pid: state.pid,
            behind_s: state.backlog_s.unwrap_or(0.0),
            quiet_s: state.quiet_s.unwrap_or(0.0),
            teams_mode: state.teams_mode,
            muted: state.muted,
        }
    } else {
        Status::Died { meeting }
    })
}
/// Starts a recorder process (`exe __record <id>`) for a new meeting.
pub fn spawn(exe: &Path, title: String) -> Result<Meeting> {
    match status()? {
        Status::Recording { meeting, .. } => bail!("already recording '{}' ({}). Stop it first: heylisten stop", meeting.title, meeting.id),
        Status::Died { meeting } => bail!("the recorder for '{}' died. Finish that meeting first: heylisten stop", meeting.title),
        Status::Idle => {}
    }
    Meeting::prune_old_audio();
    let meeting = Meeting::create(title, Local::now())?;
    let log = meeting.dir().join("recorder.log");
    launch(exe, &meeting.id, &log)?;

    // The recorder writes the state file itself once it runs. Then give it a moment to fail
    // on permissions or devices, and surface why.
    let fail = |why: &str| -> Result<Meeting> {
        let log = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(state_path());
        let _ = fs::remove_dir_all(meeting.dir());
        bail!("recorder failed to start: {}", if log.trim().is_empty() { why } else { log.trim() })
    };
    let started = Instant::now();
    loop {
        match status() {
            Ok(Status::Recording { meeting: m, .. }) if m.id == meeting.id && started.elapsed() > Duration::from_millis(1500) => break,
            Ok(Status::Died { meeting: m }) if m.id == meeting.id => return fail("it exited"),
            _ if started.elapsed() > Duration::from_secs(10) => return fail("it didn't start within 10 s"),
            _ => thread::sleep(Duration::from_millis(100)),
        }
    }
    Ok(meeting)
}

/// macOS: through a tiny app bundle, so the microphone and system audio permissions belong to
/// heyListen itself rather than to whatever terminal or hotkey app ran `start`.
///
/// The bundle holds a launcher (a copy of this binary, run as `__launch`) that starts the real
/// binary as its child. macOS gives a child the permissions of the app that launched it, and the
/// launcher is only replaced when `LAUNCHER_VERSION` changes, so rebuilding heyListen doesn't
/// change the bundle's signature and the permissions stick.
#[cfg(target_os = "macos")]
fn launch(exe: &Path, meeting_id: &str, log: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    const LAUNCHER_VERSION: &str = "1";

    let app = meetings_dir().with_file_name("heyListen.app");
    let bin = app.join("Contents/MacOS/heylisten");
    let version = app.join("Contents/launcher-version");
    if fs::read_to_string(&version).ok().as_deref() != Some(LAUNCHER_VERSION) {
        fs::create_dir_all(bin.parent().unwrap())?;
        fs::write(app.join("Contents/Info.plist"), include_str!("Info.plist"))?;
        fs::copy(exe, &bin)?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
        // A copy of a downloaded heyListen inherits its quarantine flag, and Gatekeeper would then
        // block this launcher too. The user already approved heyListen itself.
        let _ = Command::new("xattr").args(["-dr", "com.apple.quarantine"]).arg(&app).status();
        let signed = Command::new("codesign").args(["--force", "--sign", "-"]).arg(&app).stderr(Stdio::null()).status()?;
        if !signed.success() {
            bail!("couldn't sign {}", app.display());
        }
        fs::write(&version, LAUNCHER_VERSION)?;
    }
    let mut open = Command::new("open");
    open.args(["-n", "-g", "-a"]).arg(&app);
    // `open` doesn't pass on the environment; the recorder needs to find the same config.
    for var in ["XDG_CONFIG_HOME", "HEYLISTEN_DEBUG", "HEYLISTEN_TEAMS"] {
        if let Some(value) = std::env::var_os(var) {
            open.arg("--env").arg(format!("{var}={}", value.to_string_lossy()));
        }
    }
    let opened = open
        .arg("--stderr")
        .arg(log)
        .args(["--args", "__launch"])
        .arg(exe)
        .args(["__record", meeting_id])
        .status()?;
    if !opened.success() {
        bail!("couldn't launch {}", app.display());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn launch(exe: &Path, meeting_id: &str, log: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    unsafe {
        Command::new(exe)
            .args(["__record", meeting_id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(log)?)
            // Its own session, so closing the terminal doesn't take it down.
            .pre_exec(|| {
                libc::setsid();
                Ok(())
            })
            .spawn()?;
    }
    Ok(())
}

/// Stops the recording and returns the meeting. The recorder first finishes the live
/// transcript, with no time limit; `on_progress` hears how many seconds of audio are left.
pub fn stop(mut on_progress: impl FnMut(f32)) -> Result<Meeting> {
    let meeting = match status()? {
        Status::Idle => bail!("not recording"),
        Status::Died { meeting } => meeting,
        Status::Recording { pid, .. } => {
            unsafe { libc::kill(pid, libc::SIGINT) };
            let mut reported = None;
            while alive(pid) {
                let left = read_state().and_then(|s| s.backlog_s);
                if let Some(left) = left
                    && reported != Some(left.round())
                {
                    on_progress(left);
                    reported = Some(left.round());
                }
                thread::sleep(Duration::from_millis(100));
            }
            // It may have finished between two looks: nothing is left now.
            if reported.is_some_and(|r| r != 0.0) {
                on_progress(0.0);
            }
            let text = fs::read_to_string(state_path())?;
            Meeting::load(&serde_json::from_str::<State>(&text)?.meeting)?
        }
    };
    fs::remove_file(state_path())?;
    Ok(meeting)
}

static STOP: AtomicBool = AtomicBool::new(false);
static RECORDING: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    // Still starting (e.g. blocked on a permission prompt): nothing to save, just exit.
    if !RECORDING.load(Ordering::SeqCst) {
        unsafe { libc::_exit(1) };
    }
    STOP.store(true, Ordering::SeqCst);
}

/// The body of the recorder process: record until SIGINT or SIGTERM.
pub fn run(config: &Config, meeting_id: &str) -> Result<()> {
    let mut meeting = Meeting::load(meeting_id)?;
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let _awake = crate::awake::Activity::begin("Recording a meeting");
    let mut state = State {
        pid: std::process::id() as i32,
        meeting: meeting.id.clone(),
        backlog_s: None,
        quiet_s: None,
        teams_mode: false,
        muted: None,
    };
    write_state(&state)?;
    let mut recorder =
        Recorder::start(&meeting, &config.whisper_model, config.debug, config.teams_mode).context("can't start recording")?;
    RECORDING.store(true, Ordering::SeqCst);
    let mut next_report = Instant::now() + BACKLOG_EVERY;
    let mut next_state = Instant::now();
    let mut next_teams = Instant::now();
    let mut mic_quiet = false;
    let mut stop_asked = false;
    while !STOP.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
        // A mic that stops delivering audio (a headset disconnected, or taken by another app).
        let quiet = capture::now_ns().saturating_sub(recorder.mic_heard.load(Ordering::Relaxed)) > MIC_QUIET_NS;
        if quiet != mic_quiet {
            log(if quiet { "mic: no audio for 5 s (disconnected, or taken by another app?)" } else { "mic: audio again" });
            mic_quiet = quiet;
        }
        // Opt-in Teams mode: check about once a second whether modulehost is in a call.
        if config.teams_mode && Instant::now() >= next_teams {
            recorder.set_teams_mode(teams::in_call());
            next_teams += Duration::from_secs(1);
        }
        // Whether this Mac keeps up: what's left at stop has to be transcribed before the note.
        // In the state file for the menu and `status`, and in the log for problem reports.
        let quiet_s = capture::now_ns().saturating_sub(recorder.spoke.load(Ordering::Relaxed)) as f32 / 1e9;
        if Instant::now() >= next_state {
            state.backlog_s = Some(recorder.backlog.seconds());
            state.quiet_s = Some(quiet_s);
            state.teams_mode = recorder.teams_mode();
            state.muted = recorder.muted();
            let _ = write_state(&state);
            next_state += Duration::from_secs(5);
        }
        // A forgotten recording: the menu bar app stops it at AUTO_STOP_AFTER_S. Without it
        // (only the CLI), the recorder asks for its own stop a minute later, as `heylisten stop`
        // would, so the note is made too.
        if quiet_s >= AUTO_STOP_AFTER_S + 60.0 && !stop_asked {
            log(&format!("no one has spoken for {:.0} min: stopping", quiet_s / 60.0));
            stop_asked = true;
            if let Ok(exe) = std::env::current_exe() {
                let _ = Command::new(exe).arg("stop").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            }
        }
        if Instant::now() >= next_report {
            log(&format!("live transcript: {:.0} s of audio waiting ({} chunks)", recorder.backlog.seconds(), recorder.backlog.chunks()));
            next_report += BACKLOG_EVERY;
        }
    }
    meeting.end = Local::now();
    recorder.backlog.hurry();
    // While the live transcript catches up, tell `stop` how much is left.
    let finished = Arc::new(AtomicBool::new(false));
    let reporter = {
        let (backlog, finished) = (recorder.backlog.clone(), finished.clone());
        thread::spawn(move || {
            while !finished.load(Ordering::SeqCst) {
                state.backlog_s = Some(backlog.seconds());
                let _ = write_state(&state);
                thread::sleep(Duration::from_millis(500));
            }
        })
    };
    let (live_ok, ever_teams) = recorder.stop()?;
    meeting.live_complete = live_ok;
    let end_ms = (meeting.end - meeting.start).num_milliseconds().max(0) as u64;
    let events = meeting.dir().join("teams.jsonl");
    let (muted, unconfirmed) = teams::load_capture_from_events(&events, end_ms).unwrap_or_default();
    // Cap-forced releases are only in the gate; they aren't re-read here. Frontmatter still
    // gets log-based unconfirmed stretches.
    if ever_teams {
        meeting.source_app = Some("teams".into());
        meeting.capture = Some(CaptureInfo {
            scope: CaptureScope::App,
            muted,
            unconfirmed,
        });
    }
    finished.store(true, Ordering::SeqCst);
    let _ = reporter.join();
    meeting.save()
}
/// How often the live transcript's backlog is logged while recording.
const BACKLOG_EVERY: Duration = Duration::from_secs(60);
/// A mic silent for this long is logged: it normally delivers audio every few milliseconds.
const MIC_QUIET_NS: u64 = 5_000_000_000;

/// Nobody has spoken for this long: the menu bar app reminds you that you're still recording.
pub const REMIND_AFTER_S: f32 = 120.0;
/// ...and stops the recording and makes the note after this long.
pub const AUTO_STOP_AFTER_S: f32 = 15.0 * 60.0;

/// Live transcription this far behind is worth a warning: stopping will take a while.
pub const BEHIND_WARNING_S: f32 = 60.0;

/// "about 42 s", "about 3 min".
pub fn describe_seconds(seconds: f32) -> String {
    match seconds.round() as u64 {
        s if s < 90 => format!("about {s} s"),
        s => format!("about {} min", (s + 30) / 60),
    }
}

/// "about 2 min of audio left", for showing stop's progress.
pub fn describe_left(seconds: f32) -> String {
    if seconds < 0.5 { "almost done".into() } else { format!("{} of audio left", describe_seconds(seconds)) }
}

/// Live transcription is falling behind, and so the note will take longer after stop.
pub fn behind_warning(behind_s: f32) -> String {
    let why = if crate::awake::low_power_mode() { " Low Power Mode is on, which slows it down." } else { "" };
    format!("Live transcription is {} behind, so the note will take longer after stop.{why}", describe_seconds(behind_s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_what_is_left() {
        assert_eq!(describe_left(0.2), "almost done");
        assert_eq!(describe_left(42.0), "about 42 s of audio left");
        assert_eq!(describe_left(150.0), "about 3 min of audio left");
    }
}
