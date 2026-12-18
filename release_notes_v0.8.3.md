# YAAS Android v0.8.3

Same squeeze, different screen: the **Available Apps** list (the page you download
from) rendered package names one character per line on phones.

The cause is the same as the Downloads screen: each card's trailing action row —
installed-badge stack + favorite + info + download icon buttons + a labeled
"Install" button — needs ~360 dp by itself. On a phone the card is narrower than
that, so Flutter crushed the text column to zero width and every character of the
package name wrapped onto its own line.

## What changed (phones only — desktop layout untouched)

- card layout on narrow screens: app name + compact icon actions on the first row,
  package name on its own full-width line, then size/date + installed/popularity
  chips on a wrapping row
- Install is an icon-only button; **Details** and **Download to computer** moved
  into the long-press menu (right-click on desktop)
- app name can wrap to 2 lines with ellipsis + tooltip instead of being crushed

Install straight over v0.8.2 (same signing key, versionCode now ascends per
release: base 82 → arm64 2082).
