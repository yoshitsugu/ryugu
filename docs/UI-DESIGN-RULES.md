# Ryugu UI design rules

Ryugu uses one compact size throughout: size coordinates padding,
gaps, and spacing across the interface rather than
being chosen independently for each component. Padding changes only a
component's own inset; gap changes only the space between siblings. Emphasis
and surface depth carry hierarchy before extra borders or colors are added.

## Size tokens

All layout values come from this scale. Do not introduce one-off values.

| Token | Value | Use |
| --- | ---: | --- |
| `space-2xs` | 2px | optical adjustment inside a control |
| `space-xs` | 4px | icon-to-label and tab-close gaps |
| `space-sm` | 6px | gaps between sibling controls and stacked sections |
| `space-md` | 8px | pane inset, content inset, control horizontal padding |
| `space-lg` | 12px | settings grid gaps |
| `space-xl` | 16px | dialog inset and pane text alignment offset |

Derived sizes:

- Control height: **28px** for entries, buttons, tabs, and icon buttons.
- Tertiary inline action: **24×24px**; tab close: **20×20px**.
- Single-line list row: **28px**; two-line list row: **46px** at the default
  13px content font.
- Diff line: **20px**; diff file header: **28px**, with `space-md` above it.
- Corner radius: **4px** for controls, tabs, and list rows. Diff data rows are
  square because they form a continuous grid.
- Border: **1px**. Selection indicator: **2px**.
- Space rail: **48px** wide, darker than depth −1. Each space is a
  **36×36px** button with an **8px** radius at the lower left of a 40px
  square, 6px from either side of the rail. The squares are 8px apart, so
  the buttons are 12px apart. A 2px contrasting bar left of the button marks the
  shown space. The square's top right corner holds a 16px
  amber count of what needs you, or a 10px blue dot for something new.
  A muted space's button is drawn at 45% opacity and shows no dot; its
  count stays at full strength. Right-click, the Menu key or Shift+F10
  opens the space's menu, which hangs to the right of the button.
- Fixed control widths are multiples of 8px: icon 28px (height-derived),
  Send 80px, Allow/Deny 96px, diff anchor 128px. The diff gutter is
  adaptive (32–64px) based on the largest line number shown, so code gets
  the remaining width.

## Alignment

- Every pane has an 8px inset.
- Pane titles, tab labels, list-row text, and detail text start 16px from the
  column edge: 8px pane inset plus 8px content inset.
- Sibling controls use a 6px gap. Stacked sections use a 6px gap.
- Bottom control rows in adjacent columns share the 28px control height and
  the same bottom inset, so their baselines align.

## Typography

- Chrome (tabs, buttons, entries, pane titles, status): system sans.
- Content (chat, lists, detail, terminal, diff): the user's configured font.
- Sizes: caption 10px, metadata 11px, body/control 13px. The configured
  content size replaces 13px for content only; chrome stays fixed so controls
  do not change height when the content font changes.
- Content line height defaults to 1.30 times the configured font size,
  rounded to whole pixels (18px at 14px, following the medium size used
  by [Density UI](https://densityui.com/docs/components/content/)).
  Settings → Line height (×) adjusts it from 1.10 to 2.00 and saves
  `line_height` in `~/.config/ryugu/app.json`.
- Pane titles are 10px semibold uppercase with slight letter spacing.
  Hierarchy comes from size, weight, and color, not additional boxes.

## Appearance

Settings → Theme applies System (default), Light or Dark immediately.
The choice persists as `theme` in `~/.config/ryugu/app.json`. System
follows the desktop preference reported by libadwaita.

The light and dark surfaces are based on the [Rex for Mac screenshots](https://www.superlogical.com/rex).
Keep text, accents, and diff colors in the shared palette in
`crates/ryugu-app/src/theme.rs` so GTK styles and Pango labels switch together.

## Emphasis and depth

- Depth −1: detail/diff reading surface.
- Depth 0: manager, workers, queue, and inbox panes.
- Depth +1: entries, buttons, checked tabs, file headers, and hover states.
- Primary emphasis is reserved for the main send action and focus/selection.
  Allow and Deny use semantic colors at secondary emphasis.
- Ghost/inline actions have no border or fill until hover.
- Attention cues use two colors outside the violet accent: amber
  for what waits on the operator (a 2px left bar on the row and
  the waiting time) and blue for an unseen result. Selection
  wins over the amber bar. A seen result is dimmed, except while selected.
- In a worker's conversation, an open permission request of the space
  shown is the one framed block (1px amber, 4px radius). It shows the
  action, background, impact and proposal, then Today's note and Deny and
  Allow once as Today's buttons, left-aligned, and is answered in place.
  Only the background is muted. Allow once, usually the riskier answer, is
  drawn in the danger red as a caution; Deny stays plain.

## Clipping

Long content must not push neighboring controls out of alignment.

- Worker, inbox, queue, and schedule rows: fixed line count, ellipsis.
- Chat and detail: wrap, because the text itself is the content.
- Diff and terminal: no wrap; horizontal scrolling.
- Tab titles: truncate to a fixed character budget; full names remain in the
  underlying data and tooltips where applicable.

## Review checklist

Before adding or changing UI:

1. Can every margin, padding, gap, height, and width be named with a token
   above?
2. Does the new control align with the 16px text edge and 28px control row?
3. Is hierarchy expressed by emphasis/depth before a new border or color?
4. What happens with a long Japanese title, a long path, and an empty state?
5. Verify in a screenshot at the default window size, not only by building.
