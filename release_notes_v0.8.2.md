# YAAS Android v0.8.2

Downloads never hang invisibly anymore, and the Downloads screen finally fits a phone.

## Fixes

### Downloads stuck at 0% (the big one)
The downloader's HTTP client had **no timeouts anywhere** and transient retries were
**unbounded**. A server that accepted the connection but stalled — or a source that was
simply unreachable — left the task sitting at 0% forever with no error and no way out.

- 10 s connect timeout on the downloader client
- 30 s deadline for response headers
- 30 s read-idle guard on both staged and streamed body loops (a stalled transfer now
  errors into the retry path instead of waiting forever)
- transient retries capped at 8 attempts per request and per range — a dead source now
  **fails with the actual error** instead of spinning
- task list shows the live status message ("Downloading (45%) · 3.1 MB/s",
  "Waiting for network (resuming download)", or the real failure reason, in red) on its
  own line, with a % label next to the progress bar
- the bottom status bar shows the running download's status inline instead of a bare
  "1 active task"

### Downloads screen layout on phones
Each entry reserved a fixed 160 dp badge column plus a ~230 dp labeled action row on
every width. On a phone those fixed widths alone exceeded the card, so the text column
was squeezed to zero width — rendering "Dec 18, 2026 80.26 MB" one character per line —
and the Install button was clipped off the right edge.

- narrow layout: name + actions row, metadata line, then a wrapping row of date, size
  and status chips — nothing can overflow
- Install is an icon-only button on phones (tooltip on long-press)
- desktop/wide layout is unchanged

### Status bar
The live download message drops its speed suffix so it fits the narrow bar without
truncating to "Downloadin...".

## Notes

- Installable upgrade over v0.8.1 (same release signing key, higher versionCode 82).
- 214 Rust tests pass in CI; release builds assert the stable signer fingerprint
  `e457b7f6ae630ae4652dea2234a9948d467281daf1416205b8f1e71e1fdfd88d`.
