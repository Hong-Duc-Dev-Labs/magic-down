# Desktop keyboard access

## Current limits

The pinned gpui 0.2.2 source and Cargo manifest provide no AccessKit integration.
Tracking a FocusHandle routes input inside GPUI. It does not publish a control
tree to Windows UI Automation. A visible label or hover tooltip alone cannot
announce a role, value, state or focus change to a screen reader. We have not
verified Narrator or NVDA support. This work uses upstream GPUI unchanged.

## Keyboard behavior

Text inputs use their component handles and come first in render order. The
search field is omitted while a modal is open. Custom controls use stable IDs
and the tab bands in src/a11y.rs. Equal indices follow GPUI insertion order.

- The main window follows search, sidebar, toolbar, banners, filters, download
  rows with their actions, then inspector and status bar. The sidebar speed card and status bar copy their summaries on activation.
- Add, Edit, Grabber, Queues and Settings exclude background button stops.
  Body controls precede footer commands and the close button. Edit confirmations
  follow the switches. Queue save and schedule actions precede Close.
- Opening a dialog focuses its first interactive field (or the active Settings
  tab); closing it restores focus to the search box if search owned focus,
  otherwise to the downloads table. The full behavior and upgrade risks are in
  docs/accessibility.md.
- Capture A starts on URL. Its field and option controls precede Cancel,
  Start and the header close button. Progress B has only the close button.
  Completion C orders copy path, opt-out, footer copy, folder, file and close.
  B and C open without taking focus. Click the card to activate its window.
- Space and Enter activate focused buttons. Table shortcuts check the focused
  context and modal state. Text editing remains with gpui-component.
- The focus outline uses the palette ring color. Row selection uses a tinted
  background and accent edge, distinct from hover and the active filter.
  Tab order tests check indices, not OS focus delivery, scrolling or clipping.

## When an upstream release supports AccessKit

First verify the published APIs and compatible gpui-component version. Reuse
ControlName keys, literal labels, dynamic row, category and queue names,
popup close labels, and visible form labels as naming inputs. Some literals
are English only. Disambiguate repeated names with row or section context.
Associate labels with fields explicitly and keep secrets out of exposed names.

Map controls to roles and actions, expose selected, checked and disabled states,
connect focus and modal boundaries, and report progress and errors without
announcing each speed sample. Check virtualized rows, text selection, password
fields and non-activating popup windows with UI Automation inspection, Narrator
and NVDA. Keep keyboard and focus styling unless upstream behavior duplicates it.

Planning estimate for one engineer assuming usable upstream Windows and text
input support: 1–3 days for dependency migration, 3–6 days for semantics and
action wiring, and 2–4 days for assistive technology testing and corrections.
These are estimates. Missing platform or text support could extend the work
and cannot be priced reliably before evaluating the release.

