use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Who said something. See CONTEXT.md: Me, Others, Speaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Who {
    Me,
    Others,
    Speaker(u32),
}

impl Who {
    /// The Norwegian label shown in notes.
    pub fn label(self) -> String {
        match self {
            Who::Me => "Meg".into(),
            Who::Others => "Andre".into(),
            Who::Speaker(n) => format!("Taler {n}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub who: Who,
    pub text: String,
    /// When each word starts, so a segment can be split where the speaker changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<Word>,
    /// True when this Me segment overlaps a Teams-muted interval (safety net for export).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    pub at_ms: u64,
    pub text: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Transcript {
    pub segments: Vec<Segment>,
    /// Names found for speakers in this meeting, by speaker number. Only for this meeting:
    /// nothing about anyone's voice is kept.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<u32, Naming>,
    /// Your own name, if the meeting made it clear ("Over til deg, Torbjørn").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<Naming>,
}

/// A speaker's name, and the line in the transcript it was found from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Naming {
    pub name: String,
    pub evidence: String,
}

/// Consecutive segments from the same person, joined.
pub struct Paragraph {
    pub start_ms: u64,
    pub who: Who,
    pub text: String,
}

impl Transcript {
    /// Merges per-track segments into one transcript ordered by start time, dropping echo.
    pub fn merge(tracks: Vec<Vec<Segment>>) -> Transcript {
        let mut segments: Vec<Segment> = tracks.into_iter().flatten().collect();
        segments.sort_by_key(|s| s.start_ms);
        let echoes: Vec<bool> = segments.iter().map(|s| is_echo(s, &segments)).collect();
        let mut echoes = echoes.into_iter();
        segments.retain(|_| !echoes.next().unwrap());
        Transcript { segments, names: BTreeMap::new(), me: None }
    }

    /// Takes the names found for this meeting's speakers.
    pub fn set_names(&mut self, found: BTreeMap<Who, Naming>) {
        for (who, naming) in found {
            match who {
                Who::Me => self.me = Some(naming),
                Who::Speaker(n) => {
                    self.names.insert(n, naming);
                }
                Who::Others => {}
            }
        }
    }

    /// Everyone with a name: Me first, then the speakers in order.
    pub fn named(&self) -> Vec<(Who, &Naming)> {
        let me = self.me.iter().map(|n| (Who::Me, n));
        me.chain(self.names.iter().map(|(k, n)| (Who::Speaker(*k), n))).collect()
    }

    /// How someone is shown: their name if it was found, otherwise "Meg", "Andre", "Taler N".
    pub fn label(&self, who: Who) -> String {
        let named = match who {
            Who::Speaker(n) => self.names.get(&n),
            Who::Me => self.me.as_ref(),
            Who::Others => None,
        };
        named.map_or_else(|| who.label(), |n| n.name.clone())
    }

    /// The transcript as plain text, "Navn: tekst" per paragraph. Skips muted segments.
    pub fn text(&self) -> String {
        self.paragraphs().iter().map(|p| format!("{}: {}", self.label(p.who), p.text)).collect::<Vec<_>>().join("\n\n")
    }

    pub fn paragraphs(&self) -> Vec<Paragraph> {
        let mut out: Vec<Paragraph> = Vec::new();
        for s in self.segments.iter().filter(|s| !s.muted) {
            match out.last_mut() {
                Some(p) if p.who == s.who => {
                    p.text.push(' ');
                    p.text.push_str(&s.text);
                }
                _ => out.push(Paragraph { start_ms: s.start_ms, who: s.who, text: s.text.clone() }),
            }
        }
        out
    }

    /// Marks Me segments that overlap any muted interval.
    pub fn mark_muted(&mut self, muted: &[crate::teams::Interval]) {
        if muted.is_empty() {
            return;
        }
        for s in &mut self.segments {
            if s.who == Who::Me && muted.iter().any(|i| i.overlaps(s.start_ms, s.end_ms)) {
                s.muted = true;
            }
        }
    }

    /// Distinct people in order of first appearance.
    pub fn people(&self) -> Vec<Who> {
        let mut out = Vec::new();
        for s in &self.segments {
            if !out.contains(&s.who) {
                out.push(s.who);
            }
        }
        out
    }
}

/// Without headphones the mic hears the others through the speakers. A mic segment that
/// mostly repeats what the system track had at about the same time is that echo.
fn is_echo(segment: &Segment, all: &[Segment]) -> bool {
    if segment.who != Who::Me {
        return false;
    }
    let mine = words(&segment.text);
    if mine.len() < 3 {
        return false;
    }
    all.iter()
        .filter(|o| o.who != Who::Me)
        .filter(|o| o.start_ms <= segment.end_ms + 2_000 && segment.start_ms <= o.end_ms + 2_000)
        .any(|o| {
            let theirs = words(&o.text);
            let shared = mine.iter().filter(|w| theirs.contains(w)).count();
            shared as f32 / mine.len() as f32 >= 0.6
        })
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start_ms: u64, who: Who, text: &str) -> Segment {
        Segment { start_ms, end_ms: start_ms + 1000, who, text: text.into(), words: Vec::new(), muted: false }
    }

    #[test]
    fn drops_mic_echo_of_others() {
        let t = Transcript::merge(vec![
            vec![
                Segment { start_ms: 10_400, end_ms: 13_000, who: Who::Me, text: "Vi lanserer appen i november.".into(), words: Vec::new(), muted: false },
                Segment { start_ms: 20_000, end_ms: 22_000, who: Who::Me, text: "Det høres bra ut, Kari.".into(), words: Vec::new(), muted: false },
            ],
            vec![Segment { start_ms: 10_000, end_ms: 12_500, who: Who::Others, text: "Vi lanserer appen i november".into(), words: Vec::new(), muted: false }],
        ]);
        let texts: Vec<&str> = t.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["Vi lanserer appen i november", "Det høres bra ut, Kari."]);
    }

    #[test]
    fn muted_segments_skip_text_and_paragraphs() {
        let mut t = Transcript::merge(vec![vec![
            seg(0, Who::Me, "Hei."),
            seg(5_000, Who::Me, "hemmelig"),
            seg(10_000, Who::Others, "Hallo."),
        ]]);
        t.mark_muted(&[crate::teams::Interval { start_ms: 4_000, end_ms: 6_000 }]);
        assert!(t.segments[1].muted);
        assert_eq!(t.text(), "Meg: Hei.\n\nAndre: Hallo.");
        assert_eq!(t.paragraphs().len(), 2);
    }

    #[test]
    fn merges_tracks_and_groups_paragraphs() {
        let t = Transcript::merge(vec![
            vec![seg(0, Who::Me, "Hei."), seg(1000, Who::Me, "Hører dere meg?"), seg(5000, Who::Me, "Bra.")],
            vec![seg(3000, Who::Others, "Ja.")],
        ]);
        let p = t.paragraphs();
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].text, "Hei. Hører dere meg?");
        assert_eq!(p[1].who, Who::Others);
        assert_eq!(p[2].start_ms, 5000);
        assert_eq!(t.people(), vec![Who::Me, Who::Others]);
    }
}
