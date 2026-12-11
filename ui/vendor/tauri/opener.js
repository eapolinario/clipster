// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT
import { invoke } from './core.js';

/**
 * Opens a url with the system's default app, or the one specified with {@linkcode openWith}.
 *
 * @param url The URL to open.
 * @param openWith The app to open the URL with. If not specified, defaults to the system default application for the specified url type.
 *
 * @since 2.0.0
 */
async function openUrl(url, openWith) {
    await invoke('plugin:opener|open_url', {
        url,
        with: openWith
    });
}

export { openUrl };
