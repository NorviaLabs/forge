// Self-test builds only (`vite build --mode self-test`): the page's half of
// `forge-desktop --self-test`. It drives one turn, probes the security
// boundary from inside the engine, and reports by navigating to
// `/?selftest=<json>`; Rust adds its own checks and decides.
import { invoke } from "@tauri-apps/api/core";
import { emit } from "@tauri-apps/api/event";
import { tick } from "svelte";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(predicate, ms) {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    if (predicate()) return true;
    await sleep(50);
  }
  return false;
}

// A call counts as blocked if it rejects (the ACL refused it) or never
// settles (the isolation hook dropped it).
async function blocked(call, ms = 1500) {
  return Promise.race([
    call().then(() => false, () => true),
    sleep(ms).then(() => true),
  ]);
}

const turnState = () => document.querySelector("main")?.dataset.turnState;
const said = (text) =>
  [...document.querySelectorAll('[data-role="assistant"]')].some(
    (message) => message.textContent.trim() === text,
  );
const approvalFor = (callId) => document.querySelector(`.approval[data-call-id="${callId}"]`);
const button = (root, label) =>
  [...(root?.querySelectorAll("button") ?? [])].find((b) => b.textContent.trim() === label);

// Type into the composer and press Send, as a user would.
async function send(text) {
  const box = document.querySelector('textarea[aria-label="Prompt"]');
  const form = box.closest("form");
  box.value = text;
  box.dispatchEvent(new Event("input", { bubbles: true }));
  await sleep(50);
  button(form, "Send").click();
}

// Answer the scripted approval `callId` with the button `label`, then wait
// for the turn to end as `ends` with the scripted `answer`.
async function decide(prompt, callId, label, answer, ends) {
  await send(prompt);
  if (!(await waitFor(() => approvalFor(callId), 20000))) return false;
  button(approvalFor(callId), label).click();
  return waitFor(
    () => turnState() === ends && said(answer) && approvalFor(callId) === null,
    20000,
  );
}

// The scripted model holds its answer mid-stream; Stop must end the turn
// without it.
async function stopDuringHold() {
  const box = document.querySelector('textarea[aria-label="Prompt"]');
  const form = box.closest("form");
  box.value = "stop journey";
  box.dispatchEvent(new Event("input", { bubbles: true }));
  await tick();
  button(form, "Send").click();
  // The local line must paint before the supervisor snapshot arrives.
  await tick();
  const optimistic = !!document
    .querySelector('[data-role="user"][data-optimistic="true"]')
    ?.textContent.includes("stop journey");
  const streaming = () =>
    document.querySelector('[data-role="assistant-streaming"]')?.textContent.includes("working on it");
  if (!(await waitFor(() => streaming() && turnState() === "running", 20000))) {
    return { stopped: false, optimistic };
  }
  await sleep(300);
  if (turnState() !== "running") return { stopped: false, optimistic };
  button(form, "Stop").click();
  const stopped = await waitFor(() => ["cancelled", "interrupted"].includes(turnState()), 20000);
  await sleep(300);
  return { stopped: stopped && !said("held answer"), optimistic };
}

export async function runSelfTest(params, sessionId) {
  const violations = [];
  document.addEventListener("securitypolicyviolation", (event) => {
    violations.push({ directive: event.effectiveDirective, uri: event.blockedURI });
  });
  const results = {};

  results.session_rename = false;
  try {
    const row = document.querySelector(".session-list li.active");
    const oldName = row.querySelector(".session-name").textContent;
    row.querySelector('button[title="Rename session"]').click();
    await waitFor(() => document.querySelector('input[aria-label="Session name"]'), 3000);
    const name = document.querySelector('input[aria-label="Session name"]');
    name.value = "Renamed from the desktop";
    name.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    button(name.closest("form"), "Rename").click();
    results.session_rename = await waitFor(() => document.querySelector(".session-list li.active .session-name")?.textContent === "Renamed from the desktop", 5000);
    document.querySelector('.session-list li.active button[title="Rename session"]').click();
    await waitFor(() => document.querySelector('input[aria-label="Session name"]'), 3000);
    const keyboardName = document.querySelector('input[aria-label="Session name"]');
    keyboardName.value = "Renamed with Enter";
    keyboardName.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    keyboardName.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    results.session_rename &&= await waitFor(() => document.querySelector(".session-list li.active .session-name")?.textContent === "Renamed with Enter", 5000);
    const id = document.querySelector(".session-list li.active [data-session-id]")?.dataset.sessionId;
    if (id) await invoke("rename_session", { sessionId: id, label: oldName });
  } catch (error) { console.error("rename self-test", error); }

  // A real shell must keep process state and its original emulator across
  // session selection. Closing the extra session releases its egress proxy.
  results.shell_survives_switch = false;
  results.session_selection_round_trip = false;
  const activeSession = () => document.querySelector('.session-list li.active [data-session-id]')?.dataset.sessionId;
  const primary = activeSession();
  let extra = null;
  const hostOf = (id) => document.querySelector(`.terminal[data-session="${id}"]`)?.closest(".terminal-host");
  const backToSession = () => button(document.querySelector(".focus-head"), "Session").click();
  try {
    // One host element carries the shell through drawer, focus and back.
    document.querySelector('.session-head button[aria-label="Show terminal"]').click();
    await waitFor(() => document.querySelector(`.terminal[data-session="${primary}"] .xterm`), 10000);
    const original = document.querySelector(`.terminal[data-session="${primary}"]`);
    const asDrawer = hostOf(primary)?.classList.contains("drawer");
    document.querySelector('.drawer-head button[aria-label="Focus terminal"]').click();
    const asFocused = await waitFor(() => hostOf(primary)?.classList.contains("focused"), 5000);
    backToSession();
    const backToDrawer = await waitFor(() => hostOf(primary)?.classList.contains("drawer"), 5000);
    const sameHost = original === document.querySelector(`.terminal[data-session="${primary}"]`);
    // shell_open returns after spawn; wait for input to become available.
    await sleep(300);
    await invoke("shell_write", { sessionId: primary, data: "FORGE_DESKTOP_CHECK=42\n" });
    await invoke("create_session", { label: "terminal self-test" });
    await waitFor(() => activeSession() && activeSession() !== primary, 15000);
    extra = activeSession();
    if (extra === primary) throw new Error("Session creation failed");
    await invoke("shell_write", { sessionId: primary, data: 'printf "forge-shell-%s\\n" "$FORGE_DESKTOP_CHECK"\n' });
    const selected = await invoke("select_session", { sessionId: primary });
    await waitFor(() => activeSession() === primary, 10000);
    const selectRow = async (id) => {
      const row = document.querySelector(`[data-session-id="${id}"]`);
      const rect = row.getBoundingClientRect();
      // Hit-test the actual row center, including any action overlay.
      document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2).click();
      return waitFor(() => activeSession() === id, 10000);
    };
    const toExtra = await selectRow(extra);
    const back = await selectRow(primary);
    results.session_selection_round_trip = selected?.type === "session"
      && selected.session_id === primary && Array.isArray(selected.messages)
      && toExtra && back;
    // The drawer is per session, so it is still open on return.
    const survived = await waitFor(() => original === document.querySelector(`.terminal[data-session="${primary}"]`)
      && hostOf(primary)?.classList.contains("drawer")
      && original.textContent.includes("forge-shell-42"), 10000);
    results.shell_survives_switch = asDrawer && asFocused && backToDrawer && sameHost && survived;
    document.querySelector('.drawer-head button[aria-label="Hide terminal"]').click();
    await waitFor(() => hostOf(primary)?.classList.contains("hidden"), 5000);
  } catch (error) { console.error("terminal self-test", error); }
  finally {
    if (extra && extra !== primary) await invoke("close_session", { sessionId: extra });
  }

  results.editor_navigation_and_reload = false;
  try {
    document.querySelector('.session-head button[title^="Files"]').click();
    await waitFor(() => document.querySelector('.tree button.tree-row[title="README.md"]'), 10000);
    document.querySelector('.tree button.tree-row[title="README.md"]').click();
    await waitFor(() => document.querySelector('textarea[aria-label="Edit README.md"]'), 10000);
    const editor = document.querySelector('textarea[aria-label="Edit README.md"]');
    editor.value = "first\nFind ME\nlast\n";
    editor.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    const key = (element, value, modifiers = {}) => element.dispatchEvent(new KeyboardEvent("keydown", { key: value, bubbles: true, cancelable: true, ...modifiers }));
    key(editor, "f", { metaKey: true });
    await sleep(50);
    const query = document.querySelector('input[aria-label="Find in file"]');
    query.value = "find me";
    query.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    key(query, "Enter");
    const found = editor.selectionStart === 6 && editor.selectionEnd === 13;
    const line = document.querySelector('input[aria-label="Line number"]');
    line.value = "3";
    line.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    key(line, "Enter");
    const jumped = editor.selectionStart === 14;
    const file = await invoke("read_file", { sessionId, path: "README.md" });
    await invoke("write_file", { sessionId, path: "README.md", text: "external change\n", fingerprint: file.fingerprint, crlf: file.crlf });
    key(editor, "s", { metaKey: true });
    await waitFor(() => document.querySelector(".file-pane .banner"), 5000);
    key(window, "k", { metaKey: true });
    await waitFor(() => document.querySelector('input[aria-label="Command palette"]'), 5000);
    const palette = document.querySelector('input[aria-label="Command palette"]');
    palette.value = "Reload current file from disk";
    palette.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    key(palette, "Enter");
    await sleep(50);
    const guarded = editor.value === "first\nFind ME\nlast\n";
    button(document.querySelector(".file-action-dialog"), "Discard edits and reload").click();
    const reloaded = await waitFor(() => editor.value === "external change\n", 5000);
    const buttonless = document.querySelectorAll(".file-pane button").length === 0;
    results.editor_navigation_and_reload = found && jumped && guarded && reloaded && buttonless;
    results.editor_debug = JSON.stringify({ found, jumped, guarded, reloaded, buttonless });
    document.querySelector(".doc-tabs .tab.active .tab-close").click();
    await waitFor(() => !document.querySelector(".doc-tabs .tab.active"), 5000);
    backToSession();
    await waitFor(() => document.querySelector(".session-head"), 5000);
  } catch (error) { results.editor_debug = `${error.message}\n${error.stack || ""}`; }

  results.theme_switches = false;
  results.sandbox_permissions_listed = false;
  try {
    document.querySelector('button[aria-label="More"]').click();
    await sleep(50);
    button(document.querySelector(".menu"), "Settings").click();
    await sleep(50);
    const select = document.querySelector(".settings select");
    const previous = select.value;
    select.value = "forge-light";
    select.dispatchEvent(new Event("change", { bubbles: true }));
    await sleep(50);
    results.theme_switches = document.documentElement.dataset.theme === "light" && getComputedStyle(document.body).color === "rgb(20, 23, 28)";
    // The stored sandbox grants load (read only: nothing is removed here).
    // Only this section is checked: other sections may report on services a
    // self-test run never starts, such as remote control.
    results.sandbox_permissions_listed = await waitFor(() => {
      const grants = document.querySelector(".settings .grants");
      return grants && !grants.querySelector('[role="alert"]')
        && (grants.querySelector(".project") || grants.textContent.includes("Nothing beyond the defaults."));
    }, 5000);
    select.value = previous;
    select.dispatchEvent(new Event("change", { bubbles: true }));
    document.querySelector('button[aria-label="Close settings"]').click();
  } catch (error) { console.error("theme self-test", error); }

  // Enter stays available for a newline even with slash suggestions open.
  // Command+Enter runs the command without sending it as a model prompt.
  results.slash_command_ran = false;
  try {
    const box = document.querySelector('textarea[aria-label="Prompt"]');
    box.value = "/help";
    box.dispatchEvent(new Event("input", { bubbles: true }));
    await sleep(50);
    const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    box.dispatchEvent(enter);
    const leftToTextarea = !enter.defaultPrevented && box.value === "/help";
    box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", metaKey: true, bubbles: true, cancelable: true }));
    results.slash_command_ran = leftToTextarea && await waitFor(() => document.querySelector(".help"), 5000);
    document.querySelector('button[aria-label="Close help"]')?.click();
  } catch (error) { console.error("slash self-test", error); }

  // 1. The journey: a prompt with markdown and hostile HTML goes through
  //    IPC, the turn completes, and the transcript renders it safely.
  await invoke("submit_prompt", {
    sessionId,
    text: 'self-test **ping** <script>window.__forge_xss=1</script> <iframe src="https://example.invalid/x"></iframe>',
  });
  const rendered = await waitFor(
    () =>
      document.querySelector('[data-role="user"] strong')?.textContent === "ping" &&
      document.querySelector('[data-role="assistant"]') !== null,
    20000,
  );
  results.rendered_markdown =
    rendered &&
    window.__forge_xss === undefined &&
    document.querySelector(".transcript iframe, .transcript script") === null;

  results.prompt_history_recall = false;
  try {
    const box = document.querySelector('textarea[aria-label="Prompt"]');
    box.value = "unfinished draft";
    box.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    const key = (value) => box.dispatchEvent(new KeyboardEvent("keydown", {
      key: value, bubbles: true, cancelable: true,
    }));
    key("ArrowUp");
    await tick();
    const recalled = box.value.startsWith("self-test **ping**");
    key("ArrowDown");
    await tick();
    const wrapped = box.value.startsWith("self-test **ping**");
    key("Escape");
    await tick();
    results.prompt_history_recall = recalled && wrapped && box.value === "unfinished draft";
    box.value = "";
    box.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
  } catch (error) { console.error("history self-test", error); }

  // 2. The approval journey: approve once, deny, then Stop during a held
  //    model call. Rust checks the effects on disk independently.
  results.approved_turn_completed = await decide("approve journey", "approve-me", "Run once", "after approve", "completed");
  // A single "no" is the operator's decision, not a failure: the model
  // answers without the refused call and the turn completes.
  results.denied_turn_completed = await decide("deny journey", "deny-me", "Don't run", "after deny", "completed");
  const stopResult = await stopDuringHold();
  results.stopped_during_hold = stopResult.stopped;
  results.optimistic_prompt_visible = stopResult.optimistic;

  // 3. Commands outside the allowlist, and an event the page may not emit.
  results.unknown_command_blocked = await blocked(() => invoke("not_a_forge_command"));
  results.emit_blocked = await blocked(() => emit(params.emit_probe_event, { probe: true }));

  // 4. Runtime proof of the hardening (not just the config files).
  results.no_global_tauri = window.__TAURI__ === undefined;
  results.prototype_frozen = Object.isFrozen(Object.prototype);
  const script = document.createElement("script");
  script.textContent = "window.__forge_inline_ran = true";
  document.body.append(script);
  try {
    (0, eval)("window.__forge_eval_ran = true");
    results.eval_blocked = false;
  } catch {
    results.eval_blocked = window.__forge_eval_ran === undefined;
  }
  const frame = document.createElement("iframe");
  frame.src = "https://example.invalid/injected";
  document.body.append(frame);

  // 5. The egress proxy is a live loopback listener; the page must not reach it.
  const port = params.egress_port;
  results.egress_fetch_blocked =
    typeof port === "number" &&
    (await blocked(() => fetch(`http://127.0.0.1:${port}/`)));
  try {
    const socket = new WebSocket(`ws://127.0.0.1:${port}/`);
    await sleep(500);
    results.egress_websocket_blocked = socket.readyState !== WebSocket.OPEN;
  } catch {
    results.egress_websocket_blocked = true;
  }

  await sleep(500);
  results.inline_script_blocked =
    window.__forge_inline_ran === undefined &&
    violations.some((v) => v.directive.startsWith("script-src"));
  results.iframe_blocked = violations.some(
    (v) => v.directive === "frame-src" || v.uri.includes("example.invalid/injected"),
  );
  if (typeof port === "number") {
    const hit = (scheme) => violations.some((v) => v.uri.startsWith(`${scheme}://127.0.0.1:${port}`));
    results.egress_fetch_blocked = results.egress_fetch_blocked && hit("http");
    results.egress_websocket_blocked = results.egress_websocket_blocked && hit("ws");
  }

  location.replace(`/?selftest=${encodeURIComponent(JSON.stringify(results))}`);
}
