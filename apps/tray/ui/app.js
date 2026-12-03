// clipmesh pairing window. Plain JS, no bundler. Everything that comes from
// other devices (names) is set with textContent, never as HTML.
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const boxes = Array.from(document.querySelectorAll("#boxes input"));

function say(text, isError) {
  const m = $("message");
  m.textContent = text || "";
  m.classList.toggle("error", !!isError);
}

function tab(show) {
  $("tab-show").classList.toggle("active", show);
  $("tab-enter").classList.toggle("active", !show);
  $("pane-show").hidden = !show;
  $("pane-enter").hidden = show;
  say("");
}

// ---- status ----

// The pairing state last reported by the engine (never set locally, so a
// status event that was already on its way when a code was shown cannot hide
// the new code).
let lastPairing = "idle";

// The newest view shown so far: a status event and the reply to the
// "status" command can arrive out of order, and an older view must never
// paint over a newer one (e.g. hide a "Not saved" notice).
let lastSeq = 0;
// Forget asks for a second click within 4 s: { id, until } of the armed one.
let forgetArmed = null;

function render(s) {
  if (typeof s.seq === "number") {
    if (s.seq < lastSeq) return;
    lastSeq = s.seq;
  }
  $("headline").textContent = s.headline;
  $("dot").classList.toggle("on", !!s.connected);

  // Save errors, "pair again", a held-back password: shown until over.
  const notices = $("notices");
  notices.replaceChildren();
  for (const n of s.notices || []) {
    const li = document.createElement("li");
    li.textContent = n;
    notices.append(li);
  }
  notices.hidden = !(s.notices && s.notices.length);

  // Always the engine's value: switching on waits for the confirmation, and a
  // "Cancel" leaves it off.
  $("passwords").checked = !!s.passwords;
  const pwLine = $("passwords-line");
  pwLine.hidden = !s.passwords_line;
  pwLine.textContent = s.passwords_line || "";
  pwLine.classList.toggle("warn", !!s.passwords_warn);

  const list = $("devices");
  // Redrawn on every status change: an armed Forget stays armed across it.
  const armedNow = forgetArmed && forgetArmed.until > Date.now() ? forgetArmed.id : null;
  list.replaceChildren();
  if (s.devices.length === 0) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = "No devices yet - pair one above.";
    list.append(li);
  }
  for (const d of s.devices) {
    const li = document.createElement("li");
    const name = document.createElement("span");
    name.className = "name";
    name.textContent = d.name;
    name.title = d.id;
    const state = document.createElement("span");
    state.className = "state";
    state.textContent = d.state;
    li.append(name, state);
    if (d.paired) {
      // In-page confirmation: the webview's confirm() is not available
      // everywhere (macOS WKWebView in wry).
      const b = document.createElement("button");
      b.textContent = armedNow === d.id ? "Click again to forget" : "Forget";
      b.addEventListener("click", async () => {
        const armed = forgetArmed && forgetArmed.id === d.id && forgetArmed.until > Date.now();
        if (!armed) {
          forgetArmed = { id: d.id, until: Date.now() + 4000 };
          b.textContent = "Click again to forget";
          setTimeout(() => {
            if (forgetArmed && forgetArmed.id === d.id && forgetArmed.until <= Date.now()) {
              forgetArmed = null;
              b.textContent = "Forget";
            }
          }, 4000);
          return;
        }
        forgetArmed = null;
        try {
          await invoke("forget", { id: d.id });
        } catch (e) {
          say(String(e), true);
        }
      });
      li.append(b);
    }
    list.append(li);
  }

  // A shown code stops working as soon as the engine leaves "waiting" for any
  // reason: paired, failed, cancelled, replaced by "Enter code" (joining), or
  // the engine restarted (idle). Hide it then. Outcome messages only for a
  // code shown here; "Enter code" reports directly.
  if (s.pairing !== lastPairing) {
    if (lastPairing === "waiting") {
      $("code-box").hidden = true;
      if (s.pairing === "paired") {
        say(`Paired with ${s.pairing_detail}.`);
      } else if (s.pairing === "failed") {
        say(s.pairing_detail, true);
      }
    }
    lastPairing = s.pairing;
  }
}

// ---- passwords ----

$("passwords").addEventListener("change", async (e) => {
  const on = e.target.checked;
  // Shown as before until the engine says otherwise (status event).
  e.target.checked = !on;
  try {
    await invoke("set_passwords", { on });
  } catch (err) {
    say(String(err), true);
  }
});

// ---- show a code ----

// Numbers the "Show a code" requests; a Cancel counts too. Only the reply to
// the newest request may show its code: replies can arrive out of order, and
// a code from an older request was replaced or cancelled (Sol, review of
// 1b1eaf8). One request at a time: the button is off while one is under way.
let codeRequest = 0;
// The newest request that asked the engine for a code (not counting cancels).
let lastShow = 0;

$("show-code").addEventListener("click", async () => {
  const button = $("show-code");
  if (button.disabled) return;
  button.disabled = true;
  const mine = ++codeRequest;
  lastShow = mine;
  say("");
  try {
    const c = await invoke("show_code");
    if (mine !== codeRequest) {
      // Cancelled while it was on its way. If no newer code was asked for
      // since (that one replaces this one in the engine), make sure this
      // code does not stay valid with nothing on screen.
      if (mine === lastShow) invoke("cancel_pairing").catch(() => {});
      return;
    }
    $("pin").textContent = `${c.pin.slice(0, 3)} ${c.pin.slice(3)}`;
    $("conn-code").textContent = c.code;
    $("code-box").hidden = false;
    say("Waiting for the other device (up to 5 minutes)...");
  } catch (e) {
    if (mine === codeRequest) say(String(e), true);
  } finally {
    if (mine === codeRequest) button.disabled = false;
  }
});

$("cancel").addEventListener("click", async () => {
  codeRequest++;
  $("code-box").hidden = true;
  $("show-code").disabled = false;
  say("");
  await invoke("cancel_pairing");
});

// ---- enter a code (6 boxes) ----

function pinValue() {
  return boxes.map((b) => b.value).join("");
}

function updatePairButton() {
  $("pair").disabled = !/^\d{6}$/.test(pinValue());
}

function fillFrom(index, digits) {
  for (let i = 0; i < digits.length && index + i < boxes.length; i++) {
    boxes[index + i].value = digits[i];
  }
  const next = Math.min(index + digits.length, boxes.length - 1);
  boxes[next].focus();
  updatePairButton();
}

boxes.forEach((box, i) => {
  box.addEventListener("input", () => {
    const digits = box.value.replace(/\D/g, "");
    box.value = "";
    if (digits) fillFrom(i, digits);
    updatePairButton();
  });
  box.addEventListener("keydown", (e) => {
    if (e.key === "Backspace" && !box.value && i > 0) {
      boxes[i - 1].value = "";
      boxes[i - 1].focus();
      updatePairButton();
      e.preventDefault();
    } else if (e.key === "Enter" && !$("pair").disabled) {
      $("pair").click();
    }
  });
  box.addEventListener("paste", (e) => {
    const digits = (e.clipboardData.getData("text") || "").replace(/\D/g, "");
    if (digits) {
      e.preventDefault();
      fillFrom(i, digits);
    }
  });
});

$("pair").addEventListener("click", async () => {
  const pin = pinValue();
  const code = $("conn-input").value.trim() || null;
  $("pair").disabled = true;
  say(code ? "Connecting to the other device..." : "Looking for the other device on this network...");
  try {
    const name = await invoke("enter_code", { pin, code });
    boxes.forEach((b) => (b.value = ""));
    say(`Paired with ${name}.`);
  } catch (e) {
    say(String(e), true);
  } finally {
    updatePairButton();
  }
});

// ---- start ----

$("tab-show").addEventListener("click", () => tab(true));
$("tab-enter").addEventListener("click", () => {
  tab(false);
  boxes[0].focus();
});

listen("status", (event) => render(event.payload));
invoke("status").then(render).catch((e) => say(String(e), true));
