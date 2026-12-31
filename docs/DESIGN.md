# Design

`e` is a reading surface first. A run produces a lot of output — streamed prose,
reasoning, tool cards, diffs — and the interface's job is to keep all of it
legible while telling you, at a glance, what the agent is doing.

Three rules follow from that:

- **One glance, one answer.** The agent's state should be readable in under a
  second, without parsing text.
- **Progressive disclosure.** The default view stays clean; detail is one click
  away. Tool cards collapse, reasoning folds, output truncates.
- **Colour communicates state.** Violet identifies the mark, focus, selection
  and primary actions. Body text stays high-contrast and plain.

Everything is one stylesheet, `src/style.css`, with no framework and no build
step beyond the bundler.

## Themes

Two themes, switched by `html[data-theme]` and persisted across restarts. Dark
is the default.

| token | dark | light | use |
|-------|------|-------|-----|
| `--bg` | `#0a0b0e` | `#f6f6f8` | app background |
| `--bg-2` | `#0e1015` | `#ffffff` | panels, cards |
| `--bg-3` | `#14171f` | `#ececf1` | raised surfaces, inputs |
| `--edge` | `#1d212b` | `#e2e2ea` | borders |
| `--text` | `#e7e9ee` | `#16171c` | body |
| `--text-dim` | `#9aa1af` | `#565a66` | secondary |
| `--text-faint` | `#9298a8` | `#606575` | hints, metadata |
| `--accent` | `#a78bfa` | `#6241c1` | primary — violet |
| `--accent-2` | `#6ee7b7` | `#047456` | secondary — mint, success |
| `--warn` | `#fbbf24` | `#885100` | pending, caution |
| `--err` | `#f87171` | `#b32537` | failure |
| `--code-bg` / `--code-fg` | `#12151c` / `#6ee7b7` | `#f0f0f5` / `#0f766e` | code |

## First run and settings

Without a model, offer four connection choices in place of a composer that
cannot send. The GitHub account and own-endpoint paths are both under
Copilot. Show only the fields a service needs. Keep existing model metadata
and automatic compaction out of the form and model picker.

Choosing a service on first run opens its form directly, without the Settings
sidebar. If the service lists multiple models, require an explicit selection.
Show the next missing prerequisite for private and Copilot chats near the draft.

Settings uses a native modal dialog. **Connections** and **Run settings** have
their own actions below the scrolling content. **Agent tools** and plugin
switches are immediate; **Project access** has a separate Windows confirmation
and sign-in per service. A Cancel button must never imply that it can roll back
a saved grant. Escape dismisses the current surface, not a run behind it.

## Layout

The transcript, prose and composer have separate width limits:

```css
--content-width: clamp(48rem, 64vw, 72rem);
--measure: 50rem;
--composer-width: 40rem;
```

`--content-width` lets code, tool output and tables use a wide window.
Short sent messages fit their text.

`--measure` caps user messages at `50rem`. Assistant prose uses the larger of
`--measure` and 88% of the turn's inner width, so it can fill narrow turns and
grow on wider ones. Code blocks, tool cards and tables can use the full turn.

The message field, controls, queue and activity strip share a centered
`--composer-width` column. The field starts at one line, grows to four lines
and scrolls for longer drafts.

The default panel radius is `--radius: 10px`.

## Typography

The body uses the platform's own UI stack — text should look native, not
branded. Monospace carries the machine-facing parts: tool names, model IDs,
destination URLs, token counts, and code.

```css
--font: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, …
--mono: ui-monospace, "Cascadia Code", "JetBrains Mono", SFMono-Regular, …
```

That split is the main typographic signal: prose is for you, mono is what the
machine did.

## State

Keep one row below the message box: the connection and model picker on the
left, reasoning effort beside it when supported, and context usage on the
right. Open the picker upward, including in a centered new chat. The context
readout distinguishes estimates and default limits. Its popover holds the
session totals and reported cost. Project access belongs in Settings.
Expanding a folder only browses it. The active chat owns the working path,
text draft, pasted images, queue and approval. Disable Send while images are
still loading. Stop returns queued content to the draft; steering is explicit.
A chat in a Git worktree shows that worktree, not just its parent project.
Show the engine and destination separately from the project grant. A saved
grant is not a sign-in indicator. **Protected** reports the effective startup
profile, not the checkbox awaiting restart. A disconnected chat stays visible
without silently picking another recipient. A second opinion previews its
exact diff and opens in its own read-only conversation. A remote operation
with no confirmed receipt needs a manual check, never a green success state.

Status is colour plus motion, consistently:

| state | colour | motion |
|-------|--------|--------|
| idle | faint | none |
| working | `--accent` | pulsing dot |
| tool pending | `--warn` | none, labelled Running |
| tool succeeded | `--accent-2` | none |
| tool failed / stopped | `--err` | none |
| awaiting approval | `--warn` | spinner hidden — it is waiting on you |
| retrying a throttled provider | `--warn` | spinner runs, wait counts down |

The last two are worth calling out: a run parked on an approval prompt is not
working, so its spinner stops; a run backing off a rate limit *is* still alive,
so its spinner continues and the strip counts the wait down rather than
appearing to hang.

## The mark

The lowercase `e` is generated, not drawn. Its bowl is a true logarithmic
spiral, `r(θ) = r₀·e^(bθ)`, with the growth rate tuned so the radius increases
by exactly φ across the sweep. [`design/logo.py`](../design/logo.py) emits every
asset — mark, tile, banner, favicon — from the same equations, and
`public/e.svg` is the single source of truth in the app. The empty state
tints it with a CSS mask so it follows the theme.

Keep state text and colours when reduced motion is requested. The status
pulse, activity spinner and caret should then stay still.
