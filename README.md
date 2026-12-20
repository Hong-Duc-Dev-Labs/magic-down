# Magic Down

Windows download manager: a Rust daemon with an aria2 engine, plus a GPUI desktop UI
(`crates/magicdown-ui`) and a browser extension.

## Build

```sh
cargo build --workspace
powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1
```

## Category rules and remembered folders

- Category rules match URL, page URL, filename or extension globs; the first enabled match sets
  the category and optional dedicated save folder. After the probe, filename/extension rules are
  re-evaluated using the final URL and the probed filename (for example a `Content-Disposition`
  name), unless the caller explicitly chose a category. An explicit save folder always wins.
- Folders remembered with the capture popup's "Remember this folder" checkbox (`category_dirs`)
  apply to every add without an explicit save folder or matched rule folder — including CLI,
  aria2 RPC, batch and imported adds. Pass an explicit save folder to override.
- A rule or remembered category folder outside the default download folder is used by trusted
  clients (desktop UI with an explicit folder, CLI). Browser extension, MCP and untouched
  capture-popup adds stay inside the default download folder and fall back to it.

## Credits

Icons: Keyline Icons (MIT) — https://github.com/keyline-icons/keyline-icons
