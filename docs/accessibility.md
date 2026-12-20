# Desktop accessibility

## What gpui 0.2.2 provides and lacks

The app is pinned to gpui 0.2.2 and upstream is unchanged. gpui 0.2.2 has no AccessKit
integration, so controls are not published to Windows UI Automation (UIA), Narrator or NVDA.
A `FocusHandle` routes keyboard focus inside GPUI but does not expose role, name, value or
focus state to assistive technology. Screen-reader support has not been verified and is not
claimed. Hover tooltips and the accessible-name manifest are the only names available today.

## Implemented behavior

- Every interactive control has a stable `FocusHandle` (created once per control id and kept
  in `AppState::controls`), an accessible name from `crate::a11y::CONTROLS` or an
  `a11y_dyn` call site, and a deliberate tab index.
- Tab order per surface: sidebar, toolbar, banners, filters, downloads table (rows, row
  actions, retry), inspector, status bar. Dialogs sort after the window so background stops
  leave the tab order while a dialog is open.
- Add, Edit, Grabber, Queue/Scheduler and Settings dialogs: body controls precede footer
  actions; the close X is last. Capture popup A orders URL, body fields, footer actions, X;
  progress popup B has its close button; completion popup C orders copy path, opt-out,
  footer copy/open folder/open file, X.
- Enter and Space activate the focused control. Controls carry the `Control` key context and
  `TABLE_BINDING_CONTEXT` excludes it, so Space/Delete on a focused row action never leaks to
  table shortcuts. Text inputs keep their own editing keys.
- A 2 px `palette.focus_ring` ring is painted as the focused control's border (gpui 0.2.2's
  zero-blur shadow renders nothing on Windows), and tests check it reaches at least 3:1
  contrast on Mocha and Latte surfaces. Clickable divs and interactive targets are at least
  24x24 logical px.
- Opening a modal focuses its first interactive field (or the active Settings tab) and
  closing it restores focus to the search box when search owned focus, otherwise to the
  downloads table. Add URL focus is also set directly on open.
- New user-visible labels use `TextKey` entries with both English and Vietnamese strings.

## Cost and risk of upgrading gpui

Planning estimate for one engineer, assuming usable upstream Windows and text-input support:
1–3 days dependency migration, 3–6 days AccessKit semantics and action wiring, and 2–4 days
assistive-technology testing and corrections. The main risks are API churn across
`gpui-component` (pinned to the matching gpui version), Windows text-input/IME behavior and
non-activating popup windows, and regressions in the existing custom-drawn controls. If an
upstream release lacks Windows AccessKit or compatible text-input support, the work can take
longer and cannot be priced reliably before evaluating that release. Keep the existing
keyboard handling and focus styling unless upstream replaces it with verified equivalents.
