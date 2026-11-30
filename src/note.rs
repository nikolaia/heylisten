//! The meeting note: a Markdown file with YAML frontmatter, then summary and transcript.
//! User-facing text is Norwegian.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::meeting::Meeting;
use crate::transcript::Transcript;

/// A finished summary and the short name of the model that wrote it.
pub struct Summary {
    pub model: String,
    pub text: String,
}

pub fn render(meeting: &Meeting, transcript: &Transcript, transcription_model: &str, summary: Option<&Summary>) -> String {
    let duration_min = ((meeting.end - meeting.start).num_seconds() as f64 / 60.0).round() as i64;
    let people: Vec<String> = transcript.people().into_iter().map(|w| transcript.label(w)).collect();

    let mut out = String::new();
    // Titles go through JSON quoting, which is valid YAML and survives colons and quotes.
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: {}", serde_json::to_string(&meeting.title).unwrap());
    let _ = writeln!(out, "date: {}", meeting.start.format("%Y-%m-%d"));
    let _ = writeln!(out, "start: \"{}\"", meeting.start.format("%H:%M"));
    let _ = writeln!(out, "end: \"{}\"", meeting.end.format("%H:%M"));
    let _ = writeln!(out, "duration_min: {duration_min}");
    let _ = writeln!(out, "speakers: [{}]", people.join(", "));
    let named = transcript.named();
    if !named.is_empty() {
        // So a wrong name is easy to fix, by hand or by asking an LLM.
        let _ = writeln!(out, "# Speaker names were found in the transcript. To fix one, replace it everywhere in this note.");
        let _ = writeln!(out, "speaker_names:");
        for (who, naming) in named {
            let _ = writeln!(out, "  - name: {}", serde_json::to_string(&naming.name).unwrap());
            let _ = writeln!(out, "    label: \"{}\"", who.label());
            let _ = writeln!(out, "    evidence: {}", serde_json::to_string(&naming.evidence).unwrap());
        }
    }
    if let Some(app) = &meeting.source_app {
        let _ = writeln!(out, "source_app: {app}");
    }
    if let Some(capture) = &meeting.capture {
        let _ = writeln!(out, "# Capture scope and mute stretches (Teams mode silences the mic while muted when direction is trusted).");
        let _ = writeln!(out, "capture:");
        let scope = match capture.scope {
            crate::teams::CaptureScope::App => "app",
            crate::teams::CaptureScope::System => "system",
        };
        let _ = writeln!(out, "  scope: {scope}");
        if !capture.muted.is_empty() {
            let _ = writeln!(out, "  muted: [{}]", capture.muted.iter().map(|i| format!("\"{}\"", i.format_clock())).collect::<Vec<_>>().join(", "));
        }
        if !capture.unconfirmed.is_empty() {
            let _ = writeln!(
                out,
                "  unconfirmed: [{}]",
                capture.unconfirmed.iter().map(|i| format!("\"{}\"", i.format_clock())).collect::<Vec<_>>().join(", ")
            );
        }
    }
    let _ = writeln!(out, "type: meeting");
    let _ = writeln!(out, "transcription_model: {transcription_model}");
    if let Some(summary) = summary {
        let _ = writeln!(out, "summary_model: {}", summary.model);
    }
    let mut tags = vec!["møte".to_string()];
    if meeting.source_app.as_deref() == Some("teams") {
        tags.push("teams".into());
    }
    let _ = writeln!(out, "tags: [{}]", tags.join(", "));
    let _ = writeln!(out, "---\n");

    if let Some(summary) = summary {
        let _ = writeln!(out, "{}\n", tasks_as_checkboxes(summary.text.trim()));
    }

    let _ = writeln!(out, "## Transkripsjon\n");
    // Placeholders for muted stretches, then ordinary paragraphs (muted segments omitted).
    let mut muted_shown = std::collections::BTreeSet::new();
    if let Some(capture) = &meeting.capture {
        for interval in &capture.muted {
            muted_shown.insert(interval.start_ms);
            let _ = writeln!(out, "*(dempet {})*\n", interval.format_clock());
        }
    }
    let _ = muted_shown;
    for p in transcript.paragraphs() {
        let _ = writeln!(out, "**{}** [{}]\n{}\n", transcript.label(p.who), timestamp(p.start_ms), p.text);
    }
    out
}
/// Takes the "## Tittel" section out of a summary and returns the title in it, if it's a
/// sensible one: one line, at most `MAX_TITLE` characters, without quotes or Markdown.
pub fn take_title(summary: &mut String) -> Option<String> {
    const MAX_TITLE: usize = 80;
    let lines: Vec<&str> = summary.lines().collect();
    let start = lines.iter().position(|l| l.trim().eq_ignore_ascii_case("## tittel"))?;
    let end = lines[start + 1..].iter().position(|l| l.starts_with("## ")).map_or(lines.len(), |i| start + 1 + i);
    let title = lines[start + 1..end].iter().map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("");
    let title = title.trim_start_matches("Tittel:").trim().trim_matches(|c: char| "\"'«»*#_`.".contains(c)).trim().to_string();
    let rest: Vec<&str> = lines[..start].iter().chain(&lines[end..]).copied().collect();
    *summary = rest.join("\n").trim().to_string();
    (!title.is_empty() && title.chars().count() <= MAX_TITLE).then_some(title)
}

/// The title a meeting gets when it starts without one: "Møte 08:46".
const DEFAULT_TITLE: &str = "Møte %H:%M";

pub fn default_title(at: chrono::DateTime<chrono::Local>) -> String {
    at.format(DEFAULT_TITLE).to_string()
}

/// Whether a meeting still has the title it got when it started ("Møte 08:46"), so a title
/// from the summary may replace it. Exactly that form: chrono's parser alone would also take
/// "Møte 8:46" or "Møte  08:46", which a person may have typed.
pub fn has_default_title(meeting: &Meeting) -> bool {
    chrono::NaiveTime::parse_from_str(&meeting.title, DEFAULT_TITLE).is_ok_and(|t| t.format(DEFAULT_TITLE).to_string() == meeting.title)
}

/// Models don't always write tasks as `- [ ]`; make every list item under "## Oppgaver" one.
fn tasks_as_checkboxes(summary: &str) -> String {
    let mut in_tasks = false;
    let lines: Vec<String> = summary
        .lines()
        .map(|line| {
            if line.starts_with("## ") {
                in_tasks = line.trim() == "## Oppgaver";
            }
            match line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                Some(task) if in_tasks && !task.trim().eq_ignore_ascii_case("ingen") => {
                    let (mark, task) = match task.strip_prefix("[x] ") {
                        Some(done) => ("x", done),
                        None => (" ", task.strip_prefix("[ ] ").unwrap_or(task)),
                    };
                    format!("- [{mark}] {}", without_unknowns(task))
                }
                _ => line.to_string(),
            }
        })
        .collect();
    lines.join("\n")
}

/// Drops "frist: ikke oppgitt" and the like from a task's "(ansvarlig: …, frist: …)": models
/// write them although the prompt says to leave out what wasn't said.
fn without_unknowns(task: &str) -> String {
    const UNKNOWN: [&str; 7] = ["ikke oppgitt", "ikke angitt", "ikke nevnt", "ikke spesifisert", "ukjent", "ingen", "-"];
    let Some((text, details)) = task.trim_end().strip_suffix(')').and_then(|t| t.rsplit_once(" (")) else { return task.to_string() };
    let known: Vec<&str> = details
        .split(',')
        .map(str::trim)
        .filter(|part| part.split_once(':').is_none_or(|(_, value)| !UNKNOWN.contains(&value.trim().trim_end_matches('.').to_lowercase().as_str())))
        .collect();
    if known.is_empty() { text.to_string() } else { format!("{text} ({})", known.join(", ")) }
}

/// Writes `<dir>/<date> <title>.md`, never overwriting: adds ` (2)`, ` (3)`…
pub fn write(dir: &Path, meeting: &Meeting, contents: &str) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let title: String = meeting.title.chars().filter(|c| !r#"/\:*?"<>|"#.contains(*c)).collect();
    let base = format!("{} {}", meeting.start.format("%Y-%m-%d"), title.trim());
    let mut path = dir.join(format!("{base}.md"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} ({n}).md"));
        n += 1;
    }
    fs::write(&path, contents)?;
    Ok(path)
}

fn timestamp(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Segment, Who};
    use chrono::{Local, TimeZone};

    #[test]
    fn renders_frontmatter_and_transcript() {
        let meeting = Meeting {
            id: "x".into(),
            title: "Kundemøte: X".into(),
            start: Local.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap(),
            end: Local.with_ymd_and_hms(2026, 10, 1, 9, 47, 0).unwrap(),
            live_complete: false,
            note: None,
            source_app: None,
            capture: None,
        };
        let transcript = Transcript::merge(vec![vec![
            Segment { start_ms: 4_000, end_ms: 6_000, who: Who::Me, text: "Hei.".into(), words: Vec::new(), muted: false },
            Segment { start_ms: 3_725_000, end_ms: 3_726_000, who: Who::Speaker(1), text: "Hallo.".into(), words: Vec::new(), muted: false },
        ]]);
        let summary = Summary { model: "borealis-12b".into(), text: "## Sammendrag\nKort.\n".into() };
        let note = render(&meeting, &transcript, "nb-whisper-large-q5_0", Some(&summary));
        assert!(note.contains("title: \"Kundemøte: X\"\n"));
        assert!(note.contains("duration_min: 47\n"));
        assert!(note.contains("speakers: [Meg, Taler 1]\n"));
        assert!(note.contains("summary_model: borealis-12b\n"));
        // Teams mode off: no Teams frontmatter or tag leakage on ordinary notes.
        assert!(!note.contains("source_app:"));
        assert!(!note.contains("\ncapture:"));
        assert!(note.contains("tags: [møte]\n"));
        assert!(!note.contains("teams"));
        assert!(note.contains("---\n\n## Sammendrag\nKort.\n\n## Transkripsjon\n"));
        assert!(note.contains("**Meg** [00:00:04]\nHei.\n"));
        assert!(note.contains("**Taler 1** [01:02:05]\nHallo.\n"));
    }

    #[test]
    fn renders_teams_capture_frontmatter_and_muted_placeholder() {
        use crate::teams::{CaptureInfo, CaptureScope, Interval};
        let meeting = Meeting {
            id: "x".into(),
            title: "Standup".into(),
            start: Local.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap(),
            end: Local.with_ymd_and_hms(2026, 10, 1, 9, 30, 0).unwrap(),
            live_complete: true,
            note: None,
            source_app: Some("teams".into()),
            capture: Some(CaptureInfo {
                scope: CaptureScope::App,
                muted: vec![Interval { start_ms: 12_030, end_ms: 14_400 }],
                unconfirmed: vec![],
            }),
        };
        let transcript = Transcript::merge(vec![vec![Segment {
            start_ms: 1_000,
            end_ms: 2_000,
            who: Who::Me,
            text: "Hei.".into(),
            words: Vec::new(),
            muted: false,
        }]]);
        let note = render(&meeting, &transcript, "nb-whisper-large-q5_0", None);
        assert!(note.contains("source_app: teams\n"));
        assert!(note.contains("scope: app\n"));
        assert!(note.contains("muted: [\"00:00:12–00:00:14\"]\n"));
        assert!(note.contains("tags: [møte, teams]\n"));
        assert!(note.contains("*(dempet 00:00:12–00:00:14)*\n"));
    }

    #[test]
    fn tasks_become_checkboxes() {
        let summary = "## Beslutninger\n- Øke budsjettet\n\n## Oppgaver\n- Forberede tall (ansvarlig: Taler 2)\n- [ ] Booke rom\n* Sende referat\n\n## Tema\n- Budsjett";
        let out = tasks_as_checkboxes(summary);
        assert!(out.contains("- Øke budsjettet"));
        assert!(out.contains("- [ ] Forberede tall (ansvarlig: Taler 2)"));
        assert!(out.contains("- [ ] Booke rom"));
        assert!(out.contains("- [ ] Sende referat"));
        assert!(out.contains("## Tema\n- Budsjett"));
        assert_eq!(tasks_as_checkboxes("## Oppgaver\n- Ingen"), "## Oppgaver\n- Ingen");
    }

    #[test]
    fn takes_the_title_out_of_the_summary() {
        let mut summary = "## Tittel\n«Planlegging av høstlanseringen.»\n\n## Sammendrag\nKort.\n".to_string();
        assert_eq!(take_title(&mut summary).as_deref(), Some("Planlegging av høstlanseringen"));
        assert_eq!(summary, "## Sammendrag\nKort.");
        let mut without = "## Sammendrag\nKort.".to_string();
        assert_eq!(take_title(&mut without), None);
        assert_eq!(without, "## Sammendrag\nKort.");
    }

    #[test]
    fn only_the_start_time_title_is_default() {
        let mut meeting = Meeting {
            id: "x".into(),
            title: "Møte 08:46".into(),
            start: Local.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap(),
            end: Local.with_ymd_and_hms(2026, 10, 1, 9, 30, 0).unwrap(),
            live_complete: false,
            note: None,
            source_app: None,
            capture: None,
        };
        assert!(has_default_title(&meeting));
        meeting.title = "Møte med kunden".into();
        assert!(!has_default_title(&meeting));
        meeting.title = "Møte 8:46".into();
        assert!(!has_default_title(&meeting));
        assert!(has_default_title(&Meeting { title: default_title(meeting.start), ..meeting }));
    }

    #[test]
    fn tasks_leave_out_what_was_not_said() {
        let summary = "## Oppgaver\n- [ ] Teste tilgang (ansvarlig: Taler 4, frist: ikke oppgitt)\n- Sende referat (ansvarlig: Ukjent, frist: Ikke oppgitt.)\n- [ ] Booke rom (frist: fredag)";
        assert_eq!(
            tasks_as_checkboxes(summary),
            "## Oppgaver\n- [ ] Teste tilgang (ansvarlig: Taler 4)\n- [ ] Sende referat\n- [ ] Booke rom (frist: fredag)"
        );
    }
}
