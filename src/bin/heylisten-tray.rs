//! The tray / menu bar app: one more Viewer of the Recorder (see docs/adr/0003). It sets
//! heyListen up on first launch, starts and stops recordings, and lists recent notes.
//! Closing it never stops a recording.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Local;
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use heylisten::config::{Config, SummaryEngine};
use heylisten::meeting::Meeting;
use heylisten::pipeline::{self, Event as PipelineEvent, Mode};
use heylisten::summarize::Progress as SummaryProgress;
use heylisten::recorder::{self, Status};
use heylisten::setup::{self, Needs, Progress};
use heylisten::update::{self, Available, BrewCask, Channel, InstallMethod};

const RECENT: usize = 10;

enum UserEvent {
    Menu(MenuEvent),
    /// From the background checker, every few seconds.
    Checked(Needs, Vec<PathBuf>),
    /// From the update checker (launch, every ~6 h, or Check now).
    Update(Result<Option<Available>, String>),
    Started(Result<Meeting, String>),
    /// A step of whatever long-running job is going on.
    Busy(String),
    Done(Result<Option<PathBuf>, String>),
    /// Quit after a successful direct update so the new build can open.
    Relaunch(PathBuf),
    /// The Stop button on the "still recording?" notification.
    StopFromNotification,
}

/// What the tray shows.
enum State {
    Idle,
    Starting,
    Recording(Meeting),
    /// The recorder stopped without being asked (a crash); its audio is saved. Stop finishes
    /// the meeting, and a new recording waits until then.
    Died(Meeting),
    /// Making the note after stop, or downloading models. `String` is the current step.
    Busy(Job, String),
}

/// What a busy tray is doing.
#[derive(Clone, Copy)]
enum Job {
    Setup,
    Note,
    Update,
}

/// The menu's items. The menu shows only what can be done right now: it's rebuilt from these
/// whenever that changes (see `Tray::refresh`).
struct Items {
    /// What's going on, in a few words: "Ready to record", "Recording "Standup"".
    headline: MenuItem,
    /// Under it, only when there's something to add: elapsed time, progress, a hint, an error.
    detail: MenuItem,
    start: MenuItem,
    download: MenuItem,
    install_ollama: MenuItem,
    stop: MenuItem,
    /// Stop with only the transcript: no speakers, names or summary.
    stop_quick: MenuItem,
    recent: Submenu,
    /// Summary model, notes folder, updates and debug mode, out of the way of everyday use.
    settings: Submenu,
    summary: Submenu,
    notes_dir: MenuItem,
    updates: Submenu,
    channel_stable: CheckMenuItem,
    channel_nightly: CheckMenuItem,
    update_check: CheckMenuItem,
    check_now: MenuItem,
    /// Shown among actions when a newer build is waiting and heyListen is idle.
    update_available: MenuItem,
    debug: CheckMenuItem,
    about: MenuItem,
    report: MenuItem,
    quit: MenuItem,
}

struct Tray {
    icon: TrayIcon,
    menu: Menu,
    items: Items,
    state: State,
    /// While recording: seconds of audio the live transcript hasn't got to yet.
    behind_s: f32,
    /// While recording: seconds since anyone spoke.
    quiet_s: f32,
    /// Teams call detected while recording.
    teams_mode: bool,
    /// Best-effort mute from the Teams log.
    muted: Option<bool>,
    /// Whether this quiet stretch has had its reminder.
    reminded: bool,
    /// For stopping by itself after a long quiet.
    proxy: EventLoopProxy<UserEvent>,
    needs: Option<Needs>,
    error: Option<String>,
    /// Newer build from GitHub, if any and not skipped.
    update: Option<Available>,
    recent: Vec<PathBuf>,
    recent_ids: HashMap<MenuId, PathBuf>,
    /// Summary model choices: None is the built-in engine, Some is an Ollama model.
    summary_ids: HashMap<MenuId, Option<String>>,
    /// What the Summary model submenu was last built from.
    summary_shown: Option<(SummaryEngine, String, Vec<String>)>,
    shown_icon: Look,
    /// Idle icon with a centre mark when an update is waiting.
    update_waiting: bool,
    /// The breathing animations, and which frame is showing.
    busy: Vec<Icon>,
    recording: Vec<Icon>,
    frame: usize,
    started: Instant,
    /// What the menu holds right now: the actions offered, and whether there's a detail line.
    shape: (Vec<MenuId>, bool),
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Idle,
    Recording,
    Busy,
}

/// The tray's own log, for what would otherwise vanish with the menu bar icon: startup errors,
/// failed actions, crashes. Errors only, never meeting content.
fn log(message: &str) {
    use std::io::Write as _;
    let path = heylisten::config::data_dir().join("tray.log");
    // Kept small: start over past 1 MB.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{}] {message}", Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

fn main() -> Result<()> {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(&format!("crashed: {info}"));
        default_hook(info);
    }));
    run().inspect_err(|e| log(&format!("couldn't start: {e:#}")))
}

fn run() -> Result<()> {
    let mut config = Config::load()?;
    // `start` launches the recorder through the CLI binary, which sits next to this one.
    let cli = std::env::current_exe()?.with_file_name("heylisten");
    if !cli.is_file() {
        anyhow::bail!("can't find the heylisten CLI next to the tray app ({})", cli.display());
    }

    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        // Menu bar only, no Dock icon.
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }
    let proxy = event_loop.create_proxy();
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |e| {
        let _ = menu_proxy.send_event(UserEvent::Menu(e));
    }));
    spawn_checker(proxy.clone());
    spawn_update_checker(proxy.clone(), false);
    let notified = std::sync::Mutex::new(proxy.clone());
    notify::setup(Box::new(move || {
        let _ = notified.lock().unwrap().send_event(UserEvent::StopFromNotification);
    }));

    let items = Items {
        headline: MenuItem::new("Checking setup…", false, None),
        detail: MenuItem::new("", false, None),
        start: MenuItem::new("Start recording", true, None),
        download: MenuItem::new("Download models…", true, None),
        install_ollama: MenuItem::new("Install Ollama for summaries…", true, None),
        stop: MenuItem::new("Stop and make note", true, None),
        stop_quick: MenuItem::new("Stop with transcript only", true, None),
        recent: Submenu::new("Recent notes", false),
        settings: Submenu::new("Settings", true),
        summary: Submenu::new("Summary model", true),
        notes_dir: MenuItem::new("Change notes folder…", true, None),
        updates: Submenu::new("Updates", true),
        channel_stable: CheckMenuItem::new("Channel: Stable", true, config.update_channel == Channel::Stable, None),
        channel_nightly: CheckMenuItem::new("Channel: Nightly", true, config.update_channel == Channel::Nightly, None),
        update_check: CheckMenuItem::new("Check for updates automatically", true, config.update_check, None),
        check_now: MenuItem::new("Check now", true, None),
        update_available: MenuItem::new("Update available…", true, None),
        debug: CheckMenuItem::new("Keep recordings for 7 days (debug)", true, config.debug, None),
        about: MenuItem::new("About heyListen", true, None),
        report: MenuItem::new("Report a problem…", true, None),
        quit: MenuItem::new("Quit heyListen", true, None),
    };
    items.updates.append_items(&[
        &items.channel_stable,
        &items.channel_nightly,
        &PredefinedMenuItem::separator(),
        &items.update_check,
        &items.check_now,
    ])?;
    items.settings.append_items(&[
        &items.summary,
        &items.notes_dir,
        &items.updates,
        &PredefinedMenuItem::separator(),
        &items.debug,
    ])?;
    // Filled in by the first refresh.
    let menu = Menu::new();
    menu.append(&items.headline)?;

    let mut items = Some(items);
    let mut tray: Option<Tray> = None;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1));
        // Redraw on the timer and on our own events only. Redrawing on every event would loop:
        // changing menu text makes AppKit redraw, which is an event too.
        let wake = matches!(event, Event::NewEvents(_) | Event::UserEvent(_));
        match event {
            // The tray icon must be created once the event loop runs (macOS).
            Event::NewEvents(StartCause::Init) => {
                let icon = TrayIconBuilder::new()
                    .with_menu(Box::new(menu.clone()))
                    .with_tooltip("heyListen")
                    .with_icon_templated(idle_icon())
                    .build()
                    .expect("can't create the tray icon");
                let cached = update::cached_available(&config);
                tray = Some(Tray {
                    icon,
                    menu: menu.clone(),
                    items: items.take().unwrap(),
                    state: State::Idle,
                    behind_s: 0.0,
                    quiet_s: 0.0,
                    teams_mode: false,
                    muted: None,
                    reminded: false,
                    proxy: proxy.clone(),
                    needs: None,
                    error: None,
                    update: cached,
                    recent: Vec::new(),
                    recent_ids: HashMap::new(),
                    summary_ids: HashMap::new(),
                    summary_shown: None,
                    shown_icon: Look::Idle,
                    update_waiting: false,
                    busy: breathing(BUSY_BREATH, FRAME, ([255, 205, 60], 0.55), ([245, 135, 25], 1.0)),
                    recording: breathing(RECORDING_BREATH, SLOW_FRAME, ([230, 50, 50], 0.85), ([230, 50, 50], 1.0)),
                    frame: 0,
                    started: Instant::now(),
                    shape: (Vec::new(), false),
                });
            }
            Event::UserEvent(UserEvent::Menu(e)) => {
                let Some(t) = tray.as_mut() else { return };
                let id = &e.id;
                if id == t.items.start.id() {
                    t.state = State::Starting;
                    t.error = None;
                    spawn_start(cli.clone(), proxy.clone());
                } else if id == t.items.stop.id() || id == t.items.stop_quick.id() {
                    let mode = if id == t.items.stop.id() { Mode::Full } else { Mode::TranscriptOnly };
                    t.state = State::Busy(Job::Note, "Stopping…".into());
                    spawn_stop(config.clone(), mode, proxy.clone());
                } else if id == t.items.download.id() {
                    t.state = State::Busy(Job::Setup, "Starting download…".into());
                    t.error = None;
                    spawn_setup(config.clone(), proxy.clone());
                } else if id == t.items.install_ollama.id() {
                    open(Path::new(setup::OLLAMA_DOWNLOAD));
                } else if id == t.items.notes_dir.id() {
                    let picked = rfd::FileDialog::new()
                        .set_title("Where should heyListen put meeting notes?")
                        .set_directory(&config.notes_dir)
                        .pick_folder();
                    if let Some(dir) = picked
                        && let Err(e) = config.set_notes_dir(&dir)
                    {
                        t.error = Some(format!("Couldn't save the notes folder: {e:#}"));
                    }
                } else if id == t.items.debug.id() {
                    // The checkbox has already toggled itself.
                    if let Err(e) = config.set_debug(t.items.debug.is_checked()) {
                        t.error = Some(format!("Couldn't save debug mode: {e:#}"));
                    }
                } else if id == t.items.channel_stable.id() || id == t.items.channel_nightly.id() {
                    let channel = if id == t.items.channel_stable.id() { Channel::Stable } else { Channel::Nightly };
                    match config.set_update_channel(channel) {
                        Ok(()) => {
                            t.items.channel_stable.set_checked(channel == Channel::Stable);
                            t.items.channel_nightly.set_checked(channel == Channel::Nightly);
                            t.update = update::cached_available(&config);
                            explain_brew_channel_switch(channel);
                            spawn_update_checker(proxy.clone(), true);
                        }
                        Err(e) => {
                            t.items.channel_stable.set_checked(config.update_channel == Channel::Stable);
                            t.items.channel_nightly.set_checked(config.update_channel == Channel::Nightly);
                            t.error = Some(format!("Couldn't save the update channel: {e:#}"));
                        }
                    }
                } else if id == t.items.update_check.id() {
                    if let Err(e) = config.set_update_check(t.items.update_check.is_checked()) {
                        t.error = Some(format!("Couldn't save update checks: {e:#}"));
                    }
                } else if id == t.items.check_now.id() {
                    spawn_update_checker(proxy.clone(), true);
                } else if id == t.items.update_available.id() {
                    offer_update(t, &mut config, &proxy);
                } else if id == t.items.about.id() {
                    about(&cli, &config);
                } else if id == t.items.report.id() {
                    report_problem(&config);
                } else if id == t.items.quit.id() {
                    *control_flow = ControlFlow::Exit;
                } else if let Some(note) = t.recent_ids.get(id) {
                    open(note);
                } else if let Some(choice) = t.summary_ids.get(id).cloned() {
                    let engine = if choice.is_some() { SummaryEngine::Ollama } else { SummaryEngine::Builtin };
                    match config.set_summary(engine, choice.as_deref()) {
                        Ok(()) => t.needs = Some(Needs::check(&config)),
                        Err(e) => t.error = Some(format!("Couldn't save the summary model: {e:#}")),
                    }
                }
            }
            // Opening heyListen while it runs. If its icon is hidden (behind the camera notch, in a
            // full menu bar), this is the only way to reach it.
            Event::Reopen { .. } => {
                if let Some(t) = tray.as_mut()
                    && let Some(mode) = reopened(t)
                {
                    t.state = State::Busy(Job::Note, "Stopping…".into());
                    spawn_stop(config.clone(), mode, proxy.clone());
                }
            }
            Event::UserEvent(UserEvent::StopFromNotification) => {
                if let Some(t) = tray.as_mut()
                    && matches!(t.state, State::Recording(_))
                {
                    t.state = State::Busy(Job::Note, "Stopping…".into());
                    spawn_stop(config.clone(), Mode::Full, proxy.clone());
                }
            }
            Event::UserEvent(UserEvent::Checked(needs, recent)) => {
                if let Some(t) = tray.as_mut() {
                    t.needs = Some(needs);
                    t.set_recent(recent);
                }
            }
            Event::UserEvent(UserEvent::Update(result)) => {
                if let Some(t) = tray.as_mut() {
                    match result {
                        Ok(offer) => t.update = offer,
                        Err(e) => log(&format!("update check failed: {e}")),
                    }
                }
            }
            Event::UserEvent(UserEvent::Relaunch(app)) => {
                let _ = Command::new("open").arg(&app).spawn();
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::Started(result)) => {
                let Some(t) = tray.as_mut() else { return };
                match result {
                    Ok(meeting) => t.state = State::Recording(meeting),
                    Err(e) => {
                        log(&format!("start failed: {e}"));
                        t.state = State::Idle;
                        t.error = Some(e);
                    }
                }
            }
            Event::UserEvent(UserEvent::Busy(step)) => {
                if let Some(t) = tray.as_mut() {
                    let job = if let State::Busy(job, _) = t.state { job } else { Job::Note };
                    t.state = State::Busy(job, step);
                }
            }
            Event::UserEvent(UserEvent::Done(result)) => {
                let Some(t) = tray.as_mut() else { return };
                t.state = State::Idle;
                match result {
                    Ok(Some(note)) => {
                        let older = t.recent.iter().filter(|n| **n != note).cloned();
                        let recent = std::iter::once(note.clone()).chain(older).collect();
                        t.set_recent(recent);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log(&e);
                        t.error = Some(e);
                    }
                }
            }
            _ => {}
        }
        if let Some(t) = tray.as_mut()
            && wake
        {
            t.refresh(&config);
            let frame = match t.shown_icon {
                Look::Idle => None,
                Look::Busy => Some(FRAME),
                Look::Recording => Some(SLOW_FRAME),
            };
            if let Some(frame) = frame {
                // Wake often enough to animate.
                *control_flow = ControlFlow::WaitUntil(Instant::now() + frame);
            }
        }
    })
}

impl Tray {
    /// Follows recordings started or stopped elsewhere (the CLI), then redraws.
    fn refresh(&mut self, config: &Config) {
        if matches!(self.state, State::Idle | State::Recording(_) | State::Died(_)) {
            let status = recorder::status();
            if let Ok(Status::Died { meeting }) = &status
                && !matches!(&self.state, State::Died(m) if m.id == meeting.id)
            {
                log(&format!("recorder for {} stopped unexpectedly; see recorder.log in its meeting folder", meeting.id));
            }
            self.state = match status {
                Ok(Status::Recording { meeting, behind_s, quiet_s, teams_mode, muted, .. }) => {
                    self.behind_s = behind_s;
                    self.quiet_s = quiet_s;
                    self.teams_mode = teams_mode;
                    self.muted = muted;
                    State::Recording(meeting)
                }
                Ok(Status::Died { meeting }) => {
                    self.teams_mode = false;
                    self.muted = None;
                    State::Died(meeting)
                }
                _ => {
                    self.teams_mode = false;
                    self.muted = None;
                    State::Idle
                }
            };
        }
        self.remind_or_stop(config);
        let ready = self.needs.as_ref().is_some_and(|n| !n.whisper_model);
        let behind = (self.behind_s >= recorder::BEHIND_WARNING_S).then(|| {
            let power = if heylisten::awake::low_power_mode() { " (Low Power Mode is on)" } else { "" };
            format!("transcription {} behind{power}", recorder::describe_seconds(self.behind_s))
        });
        // Only in the menu, never next to the icon: a wider menu bar item is the first that
        // macOS hides behind the camera notch when the menu bar is full.
        let (headline, detail, actions): (String, Option<String>, Vec<&MenuItem>) = match &self.state {
            State::Idle if self.needs.is_none() => ("Checking setup…".into(), None, vec![]),
            State::Idle if !ready => {
                let n = self.needs.as_ref().unwrap();
                set_text(&self.items.download, &format!("Download models ({:.1} GB)…", n.download_bytes() as f64 / 1e9));
                let mut actions = vec![&self.items.download];
                if n.ollama_missing {
                    actions.push(&self.items.install_ollama);
                }
                ("Setup needed".into(), Some(self.error.clone().unwrap_or_else(|| "Download the models to start recording".into())), actions)
            }
            State::Idle => {
                let n = self.needs.as_ref().unwrap();
                let hint = if n.ollama_missing {
                    Some("Summaries need Ollama running".to_string())
                } else if n.engine || n.summary_model {
                    Some("Download the summary model for summaries".to_string())
                } else if let Some(u) = &self.update {
                    Some(format!("Update available: {}", u.title))
                } else {
                    None
                };
                let mut actions = vec![&self.items.start];
                if self.update.is_some() {
                    set_text(&self.items.update_available, "Update available…");
                    actions.push(&self.items.update_available);
                }
                if n.downloadable() {
                    set_text(&self.items.download, &format!("Download summary model ({:.1} GB)…", n.download_bytes() as f64 / 1e9));
                    actions.push(&self.items.download);
                }
                if n.ollama_missing {
                    actions.push(&self.items.install_ollama);
                }
                ("Ready to record".into(), self.error.clone().or(hint), actions)
            }
            State::Starting => ("Starting…".into(), None, vec![]),
            State::Recording(m) => {
                set_text(&self.items.stop, "Stop and make note");
                set_text(&self.items.stop_quick, "Stop with transcript only");
                let quiet = (self.quiet_s >= recorder::REMIND_AFTER_S).then(|| format!("no one has spoken for {}", recorder::describe_seconds(self.quiet_s)));
                let teams = self.teams_mode.then(|| {
                    match self.muted {
                        Some(true) => "Teams mode · muted",
                        Some(false) => "Teams mode · unmuted",
                        None => "Teams mode",
                    }
                    .to_string()
                });
                let detail = [Some(elapsed(m)), teams, quiet, behind].into_iter().flatten().collect::<Vec<_>>().join(", ");
                (format!("Recording \u{201c}{}\u{201d}", m.title), Some(detail), vec![&self.items.stop, &self.items.stop_quick])
            }
            State::Died(m) => {
                set_text(&self.items.stop, "Finish and make note");
                set_text(&self.items.stop_quick, "Finish with transcript only");
                let detail = format!("\u{201c}{}\u{201d}: the audio so far is saved", m.title);
                ("Recording stopped unexpectedly".into(), Some(detail), vec![&self.items.stop, &self.items.stop_quick])
            }
            State::Busy(Job::Setup, step) => ("Setting up".into(), Some(step.clone()), vec![]),
            State::Busy(Job::Note, step) => ("Making the note".into(), Some(step.clone()), vec![]),
            State::Busy(Job::Update, step) => ("Updating".into(), Some(step.clone()), vec![]),
        };
        set_text(&self.items.headline, &headline);
        set_text(&self.items.detail, &detail.as_deref().map(one_line).unwrap_or_default());
        let shape = (actions.iter().map(|a| a.id().clone()).collect::<Vec<_>>(), detail.is_some());
        if shape != self.shape {
            self.rebuild(&actions, detail.is_some());
            self.shape = shape;
        }
        self.set_summary_choices(config);
        let dir = config.notes_dir.file_name().map_or_else(|| config.notes_dir.display().to_string(), |n| n.to_string_lossy().into());
        set_text(&self.items.notes_dir, &format!("Change notes folder (\u{201c}{dir}\u{201d})…"));
        self.items.channel_stable.set_checked(config.update_channel == Channel::Stable);
        self.items.channel_nightly.set_checked(config.update_channel == Channel::Nightly);
        if self.items.update_check.is_checked() != config.update_check {
            self.items.update_check.set_checked(config.update_check);
        }

        let look = match self.state {
            State::Recording(_) => Look::Recording,
            State::Starting | State::Busy(..) => Look::Busy,
            State::Idle | State::Died(_) => Look::Idle,
        };
        let update_waiting = matches!(look, Look::Idle) && self.update.is_some();
        let frames = match look {
            Look::Idle => None,
            Look::Busy => Some((&self.busy, FRAME)),
            Look::Recording => Some((&self.recording, SLOW_FRAME)),
        };
        match frames {
            Some((frames, every)) => {
                // The frame follows the clock, however often the event loop happens to run.
                let frame = (self.started.elapsed().as_millis() / every.as_millis()) as usize % frames.len();
                if frame != self.frame || look != self.shown_icon {
                    let _ = self.icon.set_icon(Some(frames[frame].clone()));
                    self.frame = frame;
                }
            }
            None if look != self.shown_icon || update_waiting != self.update_waiting => {
                let _ = self.icon.set_icon_templated(Some(idle_icon_marked(update_waiting)));
            }
            None => {}
        }
        self.shown_icon = look;
        self.update_waiting = update_waiting;
    }

    /// A recording nobody has spoken in for a while was probably forgotten: a reminder after
    /// REMIND_AFTER_S, and after AUTO_STOP_AFTER_S it stops and makes the note.
    fn remind_or_stop(&mut self, config: &Config) {
        let State::Recording(m) = &self.state else { return };
        if self.quiet_s >= recorder::AUTO_STOP_AFTER_S {
            let body = format!("No one had spoken for {} in \u{201c}{}\u{201d}. Making the note.", recorder::describe_seconds(self.quiet_s), m.title);
            notify::show("heyListen stopped recording", &body, false);
            log(&format!("stopped {} after {:.0} s without speech", m.id, self.quiet_s));
            self.state = State::Busy(Job::Note, "Stopping…".into());
            spawn_stop(config.clone(), Mode::Full, self.proxy.clone());
        } else if self.quiet_s >= recorder::REMIND_AFTER_S && !self.reminded {
            let body = format!("No one has spoken for {} in \u{201c}{}\u{201d}. If the meeting is over, stop to make the note.", recorder::describe_seconds(self.quiet_s), m.title);
            notify::show("Still recording", &body, true);
            self.reminded = true;
        } else if self.quiet_s < recorder::REMIND_AFTER_S {
            self.reminded = false;
        }
    }

    /// Puts the menu together: what's going on, what can be done now, then the same few
    /// things every time. The items keep their text and state between rebuilds.
    fn rebuild(&self, actions: &[&MenuItem], detail: bool) {
        while self.menu.remove_at(0).is_some() {}
        let _ = self.menu.append(&self.items.headline);
        if detail {
            let _ = self.menu.append(&self.items.detail);
        }
        if !actions.is_empty() {
            let _ = self.menu.append(&PredefinedMenuItem::separator());
            for action in actions {
                let _ = self.menu.append(*action);
            }
        }
        let i = &self.items;
        let _ = self.menu.append_items(&[
            &PredefinedMenuItem::separator(),
            &i.recent,
            &i.settings,
            &PredefinedMenuItem::separator(),
            &i.about,
            &i.report,
            &i.quit,
        ]);
    }

    /// Rebuilds the Summary model submenu: the built-in Borealis, plus whatever Ollama has.
    fn set_summary_choices(&mut self, config: &Config) {
        let models = self.needs.as_ref().map(|n| n.ollama_models.clone()).unwrap_or_default();
        let wanted = (config.summary_engine, config.ollama_model.clone(), models);
        if self.summary_shown.as_ref() == Some(&wanted) {
            return;
        }
        while self.items.summary.remove_at(0).is_some() {}
        self.summary_ids.clear();
        let builtin = config.summary_engine == SummaryEngine::Builtin;
        let item = CheckMenuItem::new("Built-in: Borealis (Norwegian)", true, builtin, None);
        let _ = self.items.summary.append(&item);
        self.summary_ids.insert(item.id().clone(), None);
        if !wanted.2.is_empty() {
            let _ = self.items.summary.append(&PredefinedMenuItem::separator());
        }
        for model in &wanted.2 {
            let checked = !builtin && ollama_matches(model, &config.ollama_model);
            let item = CheckMenuItem::new(format!("Ollama: {model}"), true, checked, None);
            let _ = self.items.summary.append(&item);
            self.summary_ids.insert(item.id().clone(), Some(model.clone()));
        }
        self.summary_shown = Some(wanted);
    }

    /// Rebuilds the Recent notes submenu if the list changed.
    fn set_recent(&mut self, recent: Vec<PathBuf>) {
        let recent: Vec<PathBuf> = recent.into_iter().take(RECENT).collect();
        if recent == self.recent {
            return;
        }
        while self.items.recent.remove_at(0).is_some() {}
        self.recent_ids.clear();
        for note in &recent {
            let label = note.file_stem().map_or_else(|| note.display().to_string(), |s| s.to_string_lossy().into());
            let item = MenuItem::new(label, true, None);
            let _ = self.items.recent.append(&item);
            self.recent_ids.insert(item.id().clone(), note.clone());
        }
        self.items.recent.set_enabled(!recent.is_empty());
        self.recent = recent;
    }
}

/// Changing a menu item makes AppKit redraw it, so only change what actually changed.
fn set_text(item: &MenuItem, text: &str) {
    if item.text() != text {
        item.set_text(text);
    }
}

/// A detail line fits the menu: the first line, cut at about 80 characters.
fn one_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    match line.char_indices().nth(80) {
        Some((cut, _)) => format!("{}…", line[..cut].trim_end()),
        None => line.to_string(),
    }
}

/// Ollama lists `name:latest` for models pulled without a tag.
fn ollama_matches(listed: &str, configured: &str) -> bool {
    listed == configured || listed.strip_suffix(":latest") == Some(configured)
}

fn elapsed(m: &Meeting) -> String {
    let secs = (Local::now() - m.start).num_seconds().max(0);
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Shows what heyListen is doing when it's opened while already running, with a way to stop a
/// recording. Returns how to stop, if the person chose to.
fn reopened(t: &Tray) -> Option<Mode> {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult};
    const HIDDEN: &str = "If you can't see heyListen's ring in the menu bar, macOS is probably hiding it behind \
        the camera notch because the menu bar is full. Quitting a few other menu bar apps makes room.";
    let (what, stop) = match &t.state {
        State::Recording(m) => (format!("heyListen is recording '{}' ({}).", m.title, elapsed(m)), Some("Stop recording")),
        State::Died(m) => (format!("Recording '{}' stopped unexpectedly. The audio so far is saved.", m.title), Some("Finish it")),
        State::Busy(_, step) => (format!("heyListen is busy: {step}"), None),
        State::Starting => ("heyListen is starting a recording.".into(), None),
        State::Idle => ("heyListen is running.".into(), None),
    };
    let dialog = MessageDialog::new().set_title("heyListen").set_description(format!("{what}\n\n{HIDDEN}"));
    match stop {
        Some(stop) => {
            let answer = dialog.set_buttons(MessageButtons::OkCancelCustom(stop.into(), "Not now".into())).show();
            (answer == MessageDialogResult::Custom(stop.into())).then_some(Mode::Full)
        }
        None => {
            dialog.set_buttons(MessageButtons::Ok).show();
            None
        }
    }
}

const GITHUB: &str = "https://github.com/nikolaia/heylisten";

/// Which heyListen this is, with links to its page and this version's release notes.
fn about(cli: &Path, config: &Config) {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult};
    // The CLI's own answer, so it's the version of the command line too.
    let version = Command::new(cli)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|v| v.trim().strip_prefix("heylisten ").map(str::to_string))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let info = update::about_info(config);
    let via = match (info.method, update::detect_brew_cask()) {
        (InstallMethod::Homebrew, Some(cask)) => format!("Homebrew ({})", cask.token()),
        (method, _) => method.label().to_string(),
    };
    let (github, notes) = ("Open on GitHub", "What's new");
    let notes_url = match info.channel {
        Channel::Nightly => format!("{GITHUB}/releases/tag/nightly"),
        Channel::Stable => format!("{GITHUB}/releases/tag/v{version}"),
    };
    let answer = MessageDialog::new()
        .set_title("About heyListen")
        .set_description(format!(
            "heyListen {version} ({})\nChannel: {} · Installed via {}\n\nMeeting notes for Norwegian meetings, made on your Mac: recording, transcription and summaries all stay on it.\n\nNotes go to {}\n\n{GITHUB}\nMIT license",
            info.commit_short,
            info.channel.label(),
            via,
            home_as_tilde(&config.notes_dir)
        ))
        .set_buttons(MessageButtons::YesNoCancelCustom(github.into(), notes.into(), "Close".into()))
        .show();
    if answer == MessageDialogResult::Custom(github.into()) {
        open(Path::new(GITHUB));
    } else if answer == MessageDialogResult::Custom(notes.into()) {
        open(Path::new(&notes_url));
    }
}

/// When a Homebrew install changes update channel, show the brew command to switch casks
/// (the two casks conflict; we never zip-replace a brew install).
fn explain_brew_channel_switch(wanted: Channel) {
    use rfd::{MessageButtons, MessageDialog};
    let Some(installed) = update::detect_brew_cask() else { return };
    if installed.channel() == wanted {
        return;
    }
    let target = match wanted {
        Channel::Stable => BrewCask::Stable,
        Channel::Nightly => BrewCask::Nightly,
    };
    MessageDialog::new()
        .set_title("Switch Homebrew cask")
        .set_description(format!(
            "Update checks will follow {}, but this copy is still the {} cask. heyListen never replaces a Homebrew install itself — run:\n\n{}\n\nThen reopen heyListen.",
            wanted.label(),
            installed.token(),
            target.switch_from_command()
        ))
        .set_buttons(MessageButtons::Ok)
        .show();
}

/// Dialog for an available update: what's new, then Update now / Later / Skip.
fn offer_update(t: &mut Tray, config: &mut Config, proxy: &tao::event_loop::EventLoopProxy<UserEvent>) {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult};
    let Some(offer) = t.update.clone() else { return };
    if !matches!(t.state, State::Idle) {
        MessageDialog::new()
            .set_title("Update available")
            .set_description("heyListen will update when it isn't recording or making a note. Open the menu again when it's idle.")
            .set_buttons(MessageButtons::Ok)
            .show();
        return;
    }
    let notes = update::truncate_notes(&offer.notes, 900);
    let method = update::detect_install_method();
    let brew = update::detect_brew_cask();
    let how = match (method, brew, offer.channel) {
        (InstallMethod::Homebrew, Some(cask), channel) if cask.channel() == channel => {
            format!("Installed with Homebrew ({}). Update now runs `{}`.", cask.token(), cask.upgrade_command())
        }
        (InstallMethod::Homebrew, Some(cask), channel) => {
            let target = match channel {
                Channel::Stable => BrewCask::Stable,
                Channel::Nightly => BrewCask::Nightly,
            };
            format!(
                "This copy is the {} cask, but the update channel is {}. Switch casks with:\n\n{}\n\nUpdate now will show that command instead of replacing the app.",
                cask.token(),
                channel.label(),
                target.switch_from_command()
            )
        }
        (InstallMethod::Homebrew, None, _) => {
            "Installed with Homebrew. Update now runs brew upgrade for the matching cask.".into()
        }
        (InstallMethod::Dev, _, _) => {
            "This is a development build. Update now replaces the .app if you're running one; otherwise open the release page.".into()
        }
        (InstallMethod::Direct, _, _) => {
            "Update now downloads the zip, checks its SHA-256, replaces heyListen.app and relaunches.".into()
        }
    };
    let update_now = "Update now";
    let later = "Later";
    let skip = "Skip this version";
    let answer = MessageDialog::new()
        .set_title(&format!("Update available — {}", offer.title))
        .set_description(format!("{notes}\n\n{how}"))
        .set_buttons(MessageButtons::YesNoCancelCustom(update_now.into(), later.into(), skip.into()))
        .show();
    if answer == MessageDialogResult::Custom(skip.into()) {
        if let Err(e) = config.set_update_skip(Some(&offer.id)) {
            t.error = Some(format!("Couldn't save skipped update: {e:#}"));
        } else {
            t.update = None;
        }
    } else if answer == MessageDialogResult::Custom(update_now.into()) {
        start_update(t, offer, method, brew, proxy.clone());
    }
}

fn start_update(
    t: &mut Tray,
    offer: Available,
    method: InstallMethod,
    brew: Option<BrewCask>,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
) {
    use rfd::{MessageButtons, MessageDialog};

    // Never replace binaries under a live recorder.
    if matches!(recorder::status(), Ok(Status::Recording { .. })) {
        MessageDialog::new()
            .set_title("Can't update while recording")
            .set_description("Stop the recording first. heyListen never updates mid-meeting.")
            .set_buttons(MessageButtons::Ok)
            .show();
        return;
    }

    if method == InstallMethod::Homebrew {
        let Some(cask) = brew else {
            MessageDialog::new()
                .set_title("Homebrew update")
                .set_description("Couldn't tell which cask is installed. Try `brew upgrade --cask heylisten` or `brew upgrade --cask --greedy heylisten@nightly` in Terminal.")
                .set_buttons(MessageButtons::Ok)
                .show();
            return;
        };
        if cask.channel() != offer.channel {
            let target = match offer.channel {
                Channel::Stable => BrewCask::Stable,
                Channel::Nightly => BrewCask::Nightly,
            };
            MessageDialog::new()
                .set_title("Switch Homebrew cask")
                .set_description(format!(
                    "This install is {}. To follow {}, run:\n\n{}\n\nheyListen never zip-replaces a Homebrew install.",
                    cask.token(),
                    offer.channel.label(),
                    target.switch_from_command()
                ))
                .set_buttons(MessageButtons::Ok)
                .show();
            return;
        }
        t.state = State::Busy(Job::Update, "Running brew upgrade…".into());
        t.error = None;
        let args = cask.upgrade_args();
        thread::spawn(move || {
            let result = Command::new("brew")
                .args(args.iter().copied())
                .output()
                .map_err(|e| format!("couldn't run brew: {e}"))
                .and_then(|o| {
                    if o.status.success() {
                        Ok(())
                    } else {
                        let err = String::from_utf8_lossy(&o.stderr);
                        Err(format!("brew upgrade failed: {}", err.trim()))
                    }
                });
            match result {
                Ok(()) => {
                    let app = update::app_bundle(&std::env::current_exe().unwrap_or_default())
                        .unwrap_or_else(|| PathBuf::from("/Applications/heyListen.app"));
                    let _ = proxy.send_event(UserEvent::Busy("Relaunching…".into()));
                    let _ = proxy.send_event(UserEvent::Relaunch(app));
                }
                Err(e) => {
                    let _ = proxy.send_event(UserEvent::Done(Err(e)));
                }
            }
        });
        return;
    }

    let Some(app) = update::app_bundle(&std::env::current_exe().unwrap_or_default()) else {
        open(Path::new(&offer.html_url));
        return;
    };
    t.state = State::Busy(Job::Update, "Downloading update…".into());
    t.error = None;
    thread::spawn(move || {
        let progress = proxy.clone();
        let result = update::apply_direct(&offer, &app, |done, total| {
            if total > 0 {
                let _ = progress.send_event(UserEvent::Busy(format!(
                    "Downloading update… {}%",
                    done * 100 / total
                )));
            }
        });
        match result {
            Ok(app) => {
                let _ = proxy.send_event(UserEvent::Busy("Relaunching…".into()));
                let _ = proxy.send_event(UserEvent::Relaunch(app));
            }
            Err(e) => {
                let _ = proxy.send_event(UserEvent::Done(Err(format!("Update failed: {e:#}"))));
            }
        }
    });
}

/// "~/Desktop/meetings" rather than the full path.
fn home_as_tilde(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Asks first, then opens a draft GitHub issue in the browser. Nothing is sent from here: the
/// person reviews the draft on GitHub and decides whether to submit it.
fn report_problem(config: &Config) {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult};
    let open = "Open draft";
    let answer = MessageDialog::new()
        .set_title("Report a problem")
        .set_description(format!(
            "heyListen will open a draft GitHub issue in your browser with {}.\n\nNothing is sent: you review the \
             draft, remove anything you don't want public, and decide whether to submit it.",
            heylisten::report::CONTENTS
        ))
        .set_buttons(MessageButtons::OkCancelCustom(open.into(), "Cancel".into()))
        .show();
    if answer == MessageDialogResult::Custom(open.into())
        && let Err(e) = heylisten::report::open(&heylisten::report::draft(config))
    {
        log(&format!("couldn't open the problem report: {e}"));
    }
}

/// Every few seconds: what's missing, and the recent notes (also those made from the CLI).
/// Reads the config each time, so changes from the menu or the CLI show up.
fn spawn_checker(proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        let mut last_prune: Option<Instant> = None;
        loop {
            // Kept audio is deleted after 7 days, even if heyListen is never used to record.
            if last_prune.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
                Meeting::prune_old_audio();
                last_prune = Some(Instant::now());
            }
            let Ok(config) = Config::load() else {
                thread::sleep(Duration::from_secs(5));
                continue;
            };
            let event = UserEvent::Checked(Needs::check(&config), Meeting::recent_notes(RECENT));
            if proxy.send_event(event).is_err() {
                return;
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
}

/// Background update check: once at launch (if due / forced), then about every six hours.
fn spawn_update_checker(proxy: EventLoopProxy<UserEvent>, force: bool) {
    thread::spawn(move || {
        if force {
            let result = Config::load()
                .map_err(|e| e.to_string())
                .and_then(|c| update::check(&c).map_err(|e| e.to_string()));
            let _ = proxy.send_event(UserEvent::Update(result));
            return;
        }
        // Surface a cached offer immediately so the menu is right before the first network check.
        if let Ok(config) = Config::load()
            && let Some(cached) = update::cached_available(&config)
            && proxy.send_event(UserEvent::Update(Ok(Some(cached)))).is_err()
        {
            return;
        }
        loop {
            let Ok(config) = Config::load() else {
                thread::sleep(Duration::from_secs(60));
                continue;
            };
            if config.update_check && update::due_for_check(std::time::SystemTime::now()) {
                let result = update::check(&config).map_err(|e| e.to_string());
                if proxy.send_event(UserEvent::Update(result)).is_err() {
                    return;
                }
            }
            // Sleep in one-minute slices; the process exit ends this thread with the tray.
            for _ in 0..(update::CHECK_EVERY.as_secs() / 60).max(1) {
                thread::sleep(Duration::from_secs(60));
                if let Ok(config) = Config::load()
                    && config.update_check
                    && update::due_for_check(std::time::SystemTime::now())
                {
                    break;
                }
            }
        }
    });
}

fn spawn_start(cli: PathBuf, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        let title = heylisten::note::default_title(Local::now());
        let result = recorder::spawn(&cli, title).map_err(|e| format!("{e:#}"));
        let _ = proxy.send_event(UserEvent::Started(result));
    });
}

fn spawn_stop(config: Config, mode: Mode, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        let result = (|| -> Result<PathBuf> {
            let _awake = heylisten::awake::Activity::begin("Making a meeting note");
            let progress = proxy.clone();
            let meeting = recorder::stop(move |left| {
                let _ = progress.send_event(UserEvent::Busy(format!("Transcribing the rest: {}…", recorder::describe_left(left))));
            })
            .context("couldn't stop")?;
            let p = proxy.clone();
            let on_event = Arc::new(move |e: PipelineEvent| {
                let step = match e {
                    PipelineEvent::LoadingModel | PipelineEvent::Transcribing { .. } => "Transcribing…".into(),
                    PipelineEvent::Diarizing(_) => "Telling speakers apart…".into(),
                    PipelineEvent::FindingNames => "Finding names…".into(),
                    PipelineEvent::Summarizing { .. } => "Summarizing…".into(),
                    PipelineEvent::SummaryProgress(SummaryProgress::Reading(percent)) => format!("Summarizing: reading the meeting {percent}%…"),
                    PipelineEvent::SummaryProgress(SummaryProgress::Writing(words)) => format!("Summarizing: {words} words written…"),
                    _ => return,
                };
                let _ = p.send_event(UserEvent::Busy(step));
            });
            pipeline::process(&meeting, &config, true, mode, on_event)
                .with_context(|| format!("couldn't make the note for '{}' (try again: heylisten process {})", meeting.title, meeting.id))
        })();
        let _ = proxy.send_event(UserEvent::Done(result.map(Some).map_err(|e| format!("{e:#}"))));
    });
}

/// Downloads the speech model, then the summary model if Ollama is running.
fn spawn_setup(config: Config, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        let mut last = String::new();
        let mut report = |p: Progress| {
            let step = match p {
                Progress::SpeechModel { done, total } => format!("Downloading speech model… {}", percent(done, total)),
                Progress::Engine { done, total } => format!("Downloading summary engine… {}", percent(done, total)),
                Progress::SummaryModel { done, total, .. } if total > 0 => {
                    format!("Downloading Norwegian summary model… {}", percent(done, total))
                }
                Progress::SummaryModel { status, .. } => format!("Summary model: {status}…"),
            };
            if step != last {
                let _ = proxy.send_event(UserEvent::Busy(step.clone()));
                last = step;
            }
        };
        let result = setup::download_speech_model(&config, &mut report).and_then(|()| {
            if Needs::check(&config).ollama_missing { Ok(()) } else { setup::get_summary_model(&config, &mut report) }
        });
        let _ = proxy.send_event(UserEvent::Done(result.map(|()| None).map_err(|e| format!("Setup failed: {e:#}"))));
    });
}

fn percent(done: u64, total: u64) -> String {
    let size = if total >= 1_000_000_000 { format!("{:.1} GB", total as f64 / 1e9) } else { format!("{} MB", total / 1_000_000) };
    format!("{}% of {size}", done * 100 / total.max(1))
}

fn open(target: &Path) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = Command::new(opener).arg(target).spawn();
}

const SIZE: u32 = 44; // 22 pt menu bar icons, drawn at 2x
/// The busy pulse runs at 24 frames a second; the faint recording pulse, which runs for the
/// whole meeting, at 12 to keep it cheap. Every frame is drawn up front.
const FRAME: Duration = Duration::from_millis(1000 / 24);
const SLOW_FRAME: Duration = Duration::from_millis(1000 / 12);
const BUSY_BREATH: Duration = Duration::from_millis(1600);
const RECORDING_BREATH: Duration = Duration::from_millis(2400);
const DOT_RADIUS: f32 = 0.6;

/// A ring: black on transparent, used as a template so macOS tints it for light and dark menu bars.
fn idle_icon() -> Icon {
    idle_icon_marked(false)
}

/// Idle ring; with `marked`, a small centre fill hints that an update is waiting (still templated).
fn idle_icon_marked(marked: bool) -> Icon {
    draw(move |d| {
        let ring = edge(d - 0.55).min(edge(0.78 - d));
        let centre = if marked { edge(0.22 - d) } else { 0.0 };
        ([0, 0, 0], ring.max(centre))
    })
}

/// A dot that eases from one colour and opacity to another and back, once per `breath`.
fn breathing(breath: Duration, every: Duration, from: ([u8; 3], f32), to: ([u8; 3], f32)) -> Vec<Icon> {
    let frames = (breath.as_millis() / every.as_millis()).max(1) as usize;
    (0..frames)
        .map(|i| {
            // 0 → 1 → 0, eased at both ends.
            let t = 0.5 - 0.5 * (i as f32 / frames as f32 * std::f32::consts::TAU).cos();
            let lerp = |a: f32, b: f32| a + (b - a) * t;
            let rgb = [0, 1, 2].map(|c| lerp(from.0[c] as f32, to.0[c] as f32).round() as u8);
            let alpha = lerp(from.1, to.1);
            draw(move |d| (rgb, alpha * edge(DOT_RADIUS - d)))
        })
        .collect()
}

/// Anti-aliasing: how much of a pixel lies inside an edge, given its distance inside it
/// (in units of the icon's radius).
fn edge(inside: f32) -> f32 {
    (inside * SIZE as f32 / 2.0 + 0.5).clamp(0.0, 1.0)
}

/// Draws a square icon from a function of the distance from the centre (0 at the centre, 1 at
/// the edge) to a colour and opacity (0 to 1).
fn draw(paint: impl Fn(f32) -> ([u8; 3], f32)) -> Icon {
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let c = SIZE as f32 / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt() / c;
            let ([r, g, b], a) = paint(d);
            rgba.extend([r, g, b, (a.clamp(0.0, 1.0) * 255.0).round() as u8]);
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).expect("valid icon")
}

/// Notifications: the only platform-specific part of the "still recording?" reminder. macOS uses
/// Apple's UserNotifications; elsewhere this does nothing for now (on Linux, freedesktop
/// notifications later). The reminder also shows in the menu, so nothing depends on it.
mod notify {
    /// What a notification's Stop button does.
    pub type OnStop = Box<dyn Fn() + Send + Sync>;

    #[cfg(target_os = "macos")]
    pub use macos::{setup, show};

    #[cfg(not(target_os = "macos"))]
    pub fn setup(_on_stop: OnStop) {}
    #[cfg(not(target_os = "macos"))]
    pub fn show(_title: &str, _body: &str, _with_stop: bool) {}

    #[cfg(target_os = "macos")]
    mod macos {
        use std::sync::OnceLock;

        use block2::{DynBlock, RcBlock};
        use objc2::rc::Retained;
        use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
        use objc2::{AnyThread, define_class, msg_send};
        use objc2_foundation::{NSArray, NSBundle, NSError, NSSet, NSString};
        use objc2_user_notifications::{
            UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction, UNNotificationActionOptions,
            UNNotificationCategory, UNNotificationCategoryOptions, UNNotificationPresentationOptions, UNNotificationRequest,
            UNNotificationResponse, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
        };

        const CATEGORY: &str = "recording-quiet";
        const STOP: &str = "stop";
        static ON_STOP: OnceLock<super::OnStop> = OnceLock::new();

        define_class!(
            // SAFETY: NSObject has no subclassing requirements, and Delegate has no Drop.
            #[unsafe(super(NSObject))]
            #[name = "HeyListenNotificationDelegate"]
            struct Delegate;

            unsafe impl NSObjectProtocol for Delegate {}

            unsafe impl UNUserNotificationCenterDelegate for Delegate {
                #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
                fn did_receive(&self, _center: &UNUserNotificationCenter, response: &UNNotificationResponse, done: &DynBlock<dyn Fn()>) {
                    if response.actionIdentifier().to_string() == STOP
                        && let Some(on_stop) = ON_STOP.get()
                    {
                        on_stop();
                    }
                    done.call(());
                }

                // Shown as a banner even if heyListen happens to be the active app.
                #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
                fn will_present(&self, _center: &UNUserNotificationCenter, _notification: &UNNotification, done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>) {
                    done.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,));
                }
            }
        );

        /// The notification center, when running as an app: it needs a bundle.
        fn center() -> Option<Retained<UNUserNotificationCenter>> {
            NSBundle::mainBundle().bundleIdentifier()?;
            Some(UNUserNotificationCenter::currentNotificationCenter())
        }

        /// Sets up the Stop button and asks once whether heyListen may send notifications.
        pub fn setup(on_stop: super::OnStop) {
            let Some(center) = center() else { return };
            let _ = ON_STOP.set(on_stop);
            let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
            center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            // The center only holds its delegate weakly; this one lives as long as the app.
            std::mem::forget(delegate);
            let stop = UNNotificationAction::actionWithIdentifier_title_options(
                &NSString::from_str(STOP),
                &NSString::from_str("Stop and make note"),
                UNNotificationActionOptions::empty(),
            );
            let category = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                &NSString::from_str(CATEGORY),
                &NSArray::from_retained_slice(&[stop]),
                &NSArray::new(),
                UNNotificationCategoryOptions::empty(),
            );
            center.setNotificationCategories(&NSSet::from_retained_slice(&[category]));
            let asked = RcBlock::new(|_granted: Bool, _error: *mut NSError| {});
            center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &asked);
        }

        /// Shows a notification, optionally with the Stop button. One with the same title
        /// replaces the last.
        pub fn show(title: &str, body: &str, with_stop: bool) {
            let Some(center) = center() else { return };
            let content = UNMutableNotificationContent::new();
            content.setTitle(&NSString::from_str(title));
            content.setBody(&NSString::from_str(body));
            if with_stop {
                content.setCategoryIdentifier(&NSString::from_str(CATEGORY));
            }
            let id = NSString::from_str(&format!("heylisten {title}"));
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
            center.addNotificationRequest_withCompletionHandler(&request, None);
        }
    }
}
