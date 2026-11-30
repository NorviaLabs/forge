# Release notes

## Unreleased (after 0.1.0-beta.11)

Forge now runs on Apple Silicon and Intel Macs only. Linux and Windows,
including WSL2, are no longer supported locally or as SSH execution targets.

### New: browser control

The agent can drive an installed Chromium-family browser (Google Chrome,
Chromium, Brave, Microsoft Edge or Vivaldi) page by page: `browser_navigate`,
`browser_snapshot`, `browser_screenshot`, `browser_click` (including double
clicks), `browser_type`, `browser_press_key`, `browser_scroll`,
`browser_select`, `browser_submit` and `browser_tabs`.

- Off by default; turn it on in **Settings → Computer use** or with
  `[browser] enabled = true` in your user config. A project's `forge.toml`
  cannot turn it on.
- The browser starts with a fresh profile (none of your cookies, logins or
  extensions) and is driven over a private pipe, not a debugging port.
- All of its traffic goes through the session's network gateway, `localhost`
  included: hosts your network permissions do not allow are asked about or
  blocked, as for shell commands. No direct WebRTC, DNS or QUIC.
- **Submitting a form asks you first**, showing what would be sent where. A
  click or Enter that would submit is refused. The agent never types into a
  password field, and downloads are refused.
- A "Browser open" strip above the composer, **Close browser** there and in
  the command palette.

### New: desktop control

The agent can see your primary display and use your mouse and keyboard:
`desktop_screenshot`, `desktop_click`, `desktop_move`, `desktop_scroll`,
`desktop_type` and `desktop_key`.

- Off by default; needs a model that can see images.
- The first use in a turn asks you; control lasts until the turn ends.
  Approve all never answers it, and child agents never inherit it.
- **Move the mouse to take control back.** **Stop** above the composer and
  the command palette end it too. One session holds the screen at a time.
- The agent can never click or type into Forge's own window, nor into a
  window whose owner cannot be told.
- macOS needs Screen Recording (capture) and
  Accessibility (input) permission; turning the setting on shows both prompts.

### New: web check — the agent proves its web UI works

After changing a web app, the agent can run it and check its pages.

- **`app_start {command, port}`** starts the app **in the sandbox** (same
  network permissions and approval rules as `bash`), waits until it answers,
  and offers it on the app’s own `127.0.0.1` port.
  If it exits or never answers, the agent gets its last output lines and a
  hint when the output names another port.
- **`web_check`** opens pages of that app in a separate headless browser that
  can reach **only the app** (other hosts and local services are blocked and
  listed, not counted). Per page it waits for the page to settle, runs
  optional steps (`click`, `type`, `press`, by CSS selector or `text=Label`)
  and expectations (visible text, visible selector, title), at 1280×800 and
  optionally 390×844. It fails on an HTTP error, a console error, an uncaught
  exception, a failed request to the app, a step that cannot be done or an
  unmet expectation, and answers with the evidence and a screenshot. Results
  are recorded as verification steps in turn records.
- **`app_stop`** stops the app and its checker browser.
- The app appears in **Activity** with **Stop** and **Open in your browser**;
  the command palette has **Stop the app** and **Open the app in your
  browser**. One app runs at a time; it stops with the session.
- **On by default** with a Chrome-family browser. Turn it off in **Settings → Computer use**
  or with `[web_check] enabled = false` in your user config.
- A project can describe its app in `forge.toml` (shown to the agent as the
  project's own words; only plain values are accepted):

  ```toml
  [web]
  start = "npm run dev"
  port = 5173
  path = "/"
  ready_timeout_secs = 60
  ```

### Smaller requests

- Built-in tool schemas are compacted (no generator boilerplate): about 700
  tokens less on every request, with validation unchanged.
- Computer-use and web check tool definitions are kept short (web check adds
  about 665 tokens per request while it is offered); old screenshots are
  dropped from requests in batches (a request carries the latest three to
  five), so the provider's prompt cache is reused.

### Desktop app

- **Settings → Computer use**: the browser program (shared by browser control
  and web check), Web check, Browser control with Show the browser window,
  and Desktop control, each saying why when it cannot run here.
- Approval cards for form submits and screen control, the "Browser open" and
  "Controlling your screen" strips, and palette entries for each.
- Custom agents can be given the `browser` and `desktop` capabilities. The web
  app tools are never given to child or custom agents.

### Security

- Screenshots from browser control, desktop control and web check are written
  to a private folder no sandbox can see, never through a link or over
  another file.
- The checker browser reaches only the app's exact address.
- See SECURITY.md for the full boundaries.

### Requirements

- Browser control and web check: an installed Chromium-family browser.
- Web check: a working macOS Seatbelt sandbox.
- Desktop control: macOS Screen Recording and Accessibility permission.

### Known limitations

- On macOS, a sandboxed command's process group is stopped, but a child that
  leaves the group can outlive it (there are no process namespaces there).
- On macOS a web app listening on `0.0.0.0` or `::1` is refused by the
  sandbox; start it on `127.0.0.1`.
- App output and console messages are marked as untrusted data for the model
  but are not scrubbed of secrets, like command output.
