---
name: Discord AI Bot
description: A dark dashboard for monitoring and configuring a self-hosted Discord bot.
colors:
  ground: "#14171c"
  rail: "#111318"
  surface: "#1b1f26"
  raised: "#232933"
  line: "#353d49"
  ink: "#edf0f5"
  muted: "#aab4c3"
  accent: "#9de8d1"
  accent-hover: "#c0f1e2"
  input: "#66d8bf"
  output: "#a5a2ff"
  warning: "#fac487"
  danger: "#ffabae"
typography:
  display:
    fontFamily: 'Barlow Semi Condensed, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: "2.65rem"
    fontWeight: 600
    lineHeight: 1.06
    letterSpacing: "-.02em"
  display-compact:
    fontFamily: 'Barlow Semi Condensed, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: "1.85rem"
    fontWeight: 600
    lineHeight: 1.06
    letterSpacing: "-.02em"
  headline:
    fontFamily: 'Barlow Semi Condensed, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: "1.32rem"
    fontWeight: 600
    lineHeight: 1.2
    letterSpacing: "-.01em"
  title:
    fontFamily: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: "1rem"
    fontWeight: 650
    lineHeight: 1.5
  body:
    fontFamily: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: ".9375rem"
    fontWeight: 400
    lineHeight: 1.5
  label:
    fontFamily: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: ".86rem"
    fontWeight: 590
    lineHeight: 1.5
  control:
    fontFamily: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: ".84rem"
    fontWeight: 620
    lineHeight: 1.5
  status:
    fontFamily: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: ".84rem"
    fontWeight: 610
    lineHeight: 1.5
  metric:
    fontFamily: 'system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif'
    fontSize: "1.6rem"
    fontWeight: 640
    lineHeight: 1.5
    letterSpacing: "-.035em"
  mono:
    fontFamily: 'ui-monospace, "SF Mono", Consolas, monospace'
    fontSize: ".79rem"
rounded:
  bar: "2px 2px 0 0"
  swatch: "2px"
  segment: "5px"
  control: "6px"
  notice: "7px"
  range: "8px"
  panel: "12px"
  dot: "50%"
spacing:
  panel-inset: "1.15rem"
  panel-gap: "1.25rem"
  form-gap: ".6rem"
  mobile-gutter: ".95rem"
components:
  button-primary:
    backgroundColor: "{colors.accent}"
    textColor: "{colors.rail}"
    typography: "{typography.control}"
    rounded: "{rounded.control}"
    padding: ".36rem .78rem"
  button-primary-hover:
    backgroundColor: "{colors.accent-hover}"
  button-secondary:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.ink}"
    typography: "{typography.control}"
    rounded: "{rounded.control}"
    padding: ".36rem .78rem"
  button-danger:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.danger}"
    typography: "{typography.control}"
    rounded: "{rounded.control}"
    padding: ".36rem .78rem"
  field:
    backgroundColor: "{colors.ground}"
    textColor: "{colors.ink}"
    typography: "{typography.body}"
    rounded: "{rounded.control}"
    padding: ".65rem .72rem"
    width: "100%"
  nav-item:
    textColor: "{colors.muted}"
    typography: "{typography.body}"
    rounded: "{rounded.control}"
    padding: ".5rem .65rem"
  nav-item-active:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.ink}"
  range-control:
    rounded: "{rounded.range}"
    padding: ".19rem"
  range-option-active:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.ink}"
    rounded: "{rounded.segment}"
    padding: ".38rem .72rem"
  status-good:
    textColor: "{colors.accent}"
    typography: "{typography.status}"
  status-pending:
    textColor: "{colors.warning}"
    typography: "{typography.status}"
  status-bad:
    textColor: "{colors.danger}"
    typography: "{typography.status}"
  panel:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.ink}"
    rounded: "{rounded.panel}"
  panel-heading:
    typography: "{typography.headline}"
    padding: "1.05rem 1.15rem"
  chart-bar-input:
    backgroundColor: "{colors.input}"
    rounded: "{rounded.bar}"
  chart-bar-output:
    backgroundColor: "{colors.output}"
    rounded: "{rounded.bar}"
  table-header:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.muted}"
    padding: ".62rem .85rem"
---

# Design System: Discord AI Bot

## Overview

**Creative North Star: "Dark operations"**

A graphite workspace for a bot operator reading activity and making configuration changes. Light slate text and compact, condensed headings make sections easy to scan. The shared navigation and gateway status stay in the same place across the dashboard.

Fine dividers separate totals, tables, and form panels. Color identifies a data series, a state, or an available action. Shared spacing and aligned edges connect the denser monitoring views with the configuration screens.

**Key Characteristics**

- Flat graphite layers with fine dividers.
- Condensed headings and tabular figures.
- Labeled states and chart series.
- The same navigation and gateway status across dashboard pages.

## Colors

Cool graphite and slate make up most of the interface. Pale mint marks emphasis, and a brighter mint and violet identify token series.

### Primary

- **Pale Mint** (`accent`) marks primary actions, links, focus, selection, the current section, and healthy or completed states. **Light Mint** (`accent-hover`) brightens primary buttons on hover.

### Secondary

- **Chart Mint** (`input`) belongs to input bars and their legend swatch. **Chart Violet** (`output`) belongs to output bars and their legend swatch.

### Tertiary

- **Amber** (`warning`) marks pending states, flagged notices, and failed attempts.
- **Rose** (`danger`) marks a gateway fault and destructive action text.

### Neutral

- **Graphite Ground** (`ground`) fills the workspace and form fields. **Dark Rail** (`rail`) fills navigation and serves as text on solid mint.
- **Graphite Surface** (`surface`) fills panels and notices. **Raised Slate** (`raised`) marks table headers, secondary buttons, and selected navigation or range options.
- **Slate Seam** (`line`) defines borders, row breaks, and chart rules.
- **Pale Slate** (`ink`) carries headings, foreground copy, and values. **Muted Slate** (`muted`) carries supporting copy, labels, inactive navigation, and axis markings.

**The Labeled Color Rule.** Pair series and status colors with text. Keep chart mint and violet paired with input and output in every range.

## Typography

Barlow Semi Condensed is served locally as a Latin-subset WOFF2 in normal style at weight 600, with the system sans stack as fallback. The font and its SIL Open Font License notice live together in `templates/fonts/`. The rest of the interface uses the system sans stack, with system monospace for identifiers, timestamps, and chart axes.

### Hierarchy

- **Display** sets the page title (600, 2.65rem, 1.06 line height). It drops to 1.85rem at 24rem and below.
- **Headline** sets panel headings (600, 1.32rem, 1.2 line height).
- **Title** sets entries within sections (650, 1rem, 1.5 line height).
- **Body** sets general copy (0.9375rem, 1.5 line height). Paragraphs cap at 68ch by default.
- **Label** sets form labels (590, 0.86rem). Buttons use 620 at 0.84rem, and status dots with labels use 610 at 0.84rem.
- **Metric** sets tabular totals (640, 1.6rem). Totals use 1.3rem at 43rem and below.
- **Monospace** sets identifiers and activity timestamps (0.79rem), chart ticks (0.7rem), and chart dates (0.68rem).

**The Section Heading Rule.** Reserve Barlow Semi Condensed for page and panel headings. Use the system sans for in-panel titles and controls.

## Layout

The desktop shell pairs a sticky navigation rail (13.75rem) with a fluid workspace. Center the main area within its available column and cap it at 90rem, with horizontal padding that scales between 1.25rem and 4rem. Panels use 1.15rem horizontal insets where content follows the standard panel header. Adjacent panels and columns use a 1.25rem gap.

Usage and prompt work use wider primary columns alongside narrower supporting panels. At 62rem and below, the rail narrows to 11.6rem and paired panels stack in source order. At 43rem and below, the rail becomes a two-row header with the brand and right-aligned gateway status above wrapping horizontal navigation. The workspace uses 0.95rem gutters and panel headers use 0.9rem horizontal padding. Tables have their own horizontal scroll containers so wide data stays inside its panel.

## Elevation & Depth

Flat graphite fills and 1px seams define the workspace, panels, and rows. Raised slate indicates table headers and control states. The current navigation item uses a 2px inset mint line on the left in the rail and along the bottom in the mobile header (`inset 2px 0 var(--accent)` and `inset 0 -2px var(--accent)`).

**The Flat Surface Rule.** Use tone and seams for panel hierarchy. Reserve the navigation inset for the current route.

## Shapes

Panels have a 12px radius. Buttons, fields, and navigation links use a 6px radius. The period selector has an 8px outline and 5px option corners. Small status dots are circular, legend squares have 2px corners, and chart bars use 2px top corners with a square base.

## Components

### Buttons

Compact text buttons use a 2.4rem minimum height and 0.36rem by 0.78rem padding. Primary buttons pair mint fill with dark text and lighten on hover. Secondary buttons use raised slate and pale text. Destructive buttons keep the secondary fill and use rose text. Button borders lighten on hover. Secondary and destructive buttons return to the panel tone while pressed.

Keyboard focus uses a mint 2px outline with a 3px offset. Disabled buttons have reduced opacity. Tests that take time replace the action text with a progress label, announce it in a status region, and suppress duplicate submissions.

### Fields

Text inputs, native selects, and vertically resizable textareas use the workspace fill, a 1px seam, and a 6px radius. They fill the form width. Visible labels sit above controls, placeholders use muted slate, and the caret and keyboard focus use mint.

### Panels and tables

Panel headings use the shared headline style with optional muted supporting copy. Tables use a raised header, seams between rows, and right-aligned tabular numbers for quantities. Inline status words and supporting detail sit directly in their rows. Native disclosures reveal optional data and controls within the relevant panel.

The MCP tool list shows the tool name, write classification, and current access targets together. A disclosure opens the grant selector for that tool. The scope selector groups channels and Discord groups in the native chooser. On mobile each tool's name and grants stack in the same row. The connection's policy import and export sit above the tool list.

### Navigation and range selection

Inactive links use muted slate. Main navigation hover and current-route states fill with raised slate and use pale text. The current route adds an inset mint indicator. Time-range links sit inside a single outlined control. The selected range uses raised slate and pale text, and hovering another range adds the panel tone. Both controls mark the current option with `aria-current`.

### Status labels

Gateway and active-version states pair a small dot with explicit text in the same semantic color. Operation outcomes and notices also convey their state in words.

### Token history

Two adjacent bars compare input and output against a shared scale for each day, with matching labeled totals in the legend. Monospace axis labels sit against fine horizontal rules. At 43rem and below, the chart drops from a 12rem to a 10rem plot and the legend moves below the title and range control. The 30-day axis shows the first date, weekly intervals, and the last date. A disclosure exposes exact UTC counts in a semantic table.

## Do's and Don'ts

### Do

- **Do** use the shared navigation and gateway state on each dashboard page.
- **Do** align quantities to the right in tables and use tabular figures for comparable counts.
- **Do** keep labels visible alongside state colors and chart series.

### Don't

- **Don't** use chart series colors for control states.
- **Don't** add cast shadows to standard panels.
- **Don't** use the heading face for form labels, table values, or navigation.
