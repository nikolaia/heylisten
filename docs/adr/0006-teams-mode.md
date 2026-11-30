# Teams mode: app-scoped system audio and a log-based mute gate

## Context

During a Teams call, heyListen used to record all system audio and the mic continuously. Spotify, notifications, and a phone call taken while muted in Teams could end up in the transcript and summary. Org policy often disables Teams' local third-party API, so that cannot be the mute signal. Accessibility and Screen Recording are out of scope for meeting signals (see project preferences).

## Decision

1. **Detect an in-call Teams process** via Core Audio (`com.microsoft.teams2.modulehost` with input and output running). No window titles, a11y, or Screen Recording.
2. **While in a call, retap system audio** to Teams bundle process objects only (`Scope::Apps`). If the tap cannot be created, **fail open** to full system audio and log a warning.
3. **Watch Teams' local log** (`MSTeams_*.log` in the Group Container) for join / leave / `SetMuteState`. Timestamps are treated as UTC despite a labelled offset (measured). The log is written in ~4 KB blocks, so the mic gate waits on a watermark instead of a fixed back-buffer.
4. **Mute direction from toggle parity is not trusted yet.** A solo "Meet now" (join unmuted → mute → unmute → leave) has not confirmed whether an unmuted join emits `SetMuteState`. Until `TRUST_MUTE_PARITY` is flipped to true after that check, the mic gate **never silences** from the log; stretches after a toggle are exported as `capture.unconfirmed`. Unknown mute → record the mic (user choice in the plan).
5. **Export** `source_app: teams` and a `capture:` block (`scope`, `muted`, `unconfirmed`) for agent handoff. The plan's `teams:` YAML shape is folded into `capture` so one frontmatter schema covers all call apps later.

## Consequences

- Live "Me" lines can lag the log (typically 5–30 s) once parity-based silencing is enabled; others stay instant.
- A Teams update can change the log format; an unrecognised timeline fails open and is flagged.
- Manual start/stop unchanged; no pause-mic fallback; no IT pairing required.
