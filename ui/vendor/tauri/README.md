# Vendored `@tauri-apps/api` (ESM)

These files are the **prebuilt ES module** distribution of
[`@tauri-apps/api`](https://www.npmjs.com/package/@tauri-apps/api), vendored so
the frontend can `import` the Tauri API directly in the browser **without Node,
a bundler, or `withGlobalTauri`** (see security issue #4 / the A1+B2 hardening).

- **Package:** `@tauri-apps/api`
- **Version:** `2.11.1`
- **License:** MIT OR Apache-2.0 (© Tauri Programme within The Commons Conservancy)

Also included, vendored the same way: `opener.js` from
[`@tauri-apps/plugin-opener`](https://www.npmjs.com/package/@tauri-apps/plugin-opener)
`2.5.4`, trimmed to the single `openUrl` export the UI uses (its `open_path`
and `reveal_item_in_dir` commands aren't exposed by this app's capability).

## What's here

Only the modules the UI actually imports, plus their transitive closure:

```
core.js                      window.js depends on -> core, dpi, event, image
event.js                     event/dpi/image     -> core
dpi.js                       core                -> external/tslib
image.js
window.js
opener.js                    -> core
external/tslib/tslib.es6.js
```

Unused modules from the upstream package (`path.js`, `menu/*`, `tray.js`,
`webview*.js`, `mocks.js`, `app.js`, `index.js`) were intentionally removed.

## Updating

```powershell
npm pack @tauri-apps/api@<version>      # download the tarball (no install)
tar -xzf tauri-apps-api-<version>.tgz   # extract ./package
# copy the .js files listed above (preserving external/tslib/) into this folder
```

Keep the set in sync with the imports in `ui/app.js`. If you start importing a
new API module, copy it (and anything it imports) here too.
