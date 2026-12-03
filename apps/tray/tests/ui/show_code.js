// Runs the real ui/app.js in node with a tiny stand-in DOM and Tauri API,
// and checks the "Show a code" flow (Sol, review of 1b1eaf8): replies that
// arrive out of order, or after a Cancel, never show an obsolete code.
// Run by `cargo test -p clipmesh-tray` (tests/ui.rs); also `node show_code.js`.
"use strict";

const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

function element(id) {
  const handlers = {};
  return {
    id,
    textContent: "",
    hidden: id === "code-box",
    disabled: false,
    checked: false,
    value: "",
    title: "",
    className: "",
    dataset: {},
    classList: { toggle() {} },
    addEventListener(type, f) {
      handlers[type] = f;
    },
    // Like a browser: a disabled button gets no click.
    click() {
      if (!this.disabled && handlers.click) return handlers.click({ target: this });
    },
    focus() {},
    append() {},
    replaceChildren() {},
  };
}

function load() {
  const els = {};
  const byId = (id) => (els[id] = els[id] || element(id));
  const boxes = Array.from({ length: 6 }, (_, i) => element(`box${i}`));
  const calls = [];
  const pending = [];
  const invoke = (cmd, args) => {
    calls.push(cmd);
    if (cmd === "show_code") {
      return new Promise((resolve, reject) => pending.push({ resolve, reject }));
    }
    if (cmd === "status") return new Promise(() => {});
    return Promise.resolve(null);
  };
  const sandbox = {
    window: { __TAURI__: { core: { invoke }, event: { listen() {} } } },
    document: {
      getElementById: byId,
      querySelectorAll: () => boxes,
      createElement: () => element("new"),
    },
    setTimeout,
    console,
  };
  const src = fs.readFileSync(path.join(__dirname, "..", "..", "ui", "app.js"), "utf8");
  vm.runInNewContext(src, sandbox);
  return { $: byId, calls, pending };
}

const tick = () => new Promise((r) => setImmediate(r));
const code = (pin) => ({ pin, code: `conn-${pin}` });

async function main() {
  // Two quick clicks: one request only.
  {
    const ui = load();
    ui.$("show-code").click();
    ui.$("show-code").click();
    assert.strictEqual(ui.calls.filter((c) => c === "show_code").length, 1, "one request at a time");
    ui.pending[0].resolve(code("111111"));
    await tick();
    assert.strictEqual(ui.$("pin").textContent, "111 111");
    assert.strictEqual(ui.$("code-box").hidden, false);
    assert.strictEqual(ui.$("show-code").disabled, false, "free again after the reply");
  }
  // Show, Cancel, Show again; the replies arrive in reverse order: the
  // cancelled code must never be shown.
  {
    const ui = load();
    ui.$("show-code").click();
    ui.$("cancel").click();
    ui.$("show-code").click();
    assert.strictEqual(ui.pending.length, 2);
    ui.pending[1].resolve(code("222222"));
    await tick();
    ui.pending[0].resolve(code("111111"));
    await tick();
    assert.strictEqual(ui.$("pin").textContent, "222 222", "the newest code stays");
    assert.strictEqual(ui.$("conn-code").textContent, "conn-222222");
    assert.strictEqual(
      ui.calls.filter((c) => c === "cancel_pairing").length,
      1,
      "a newer code replaced the old one: nothing more to cancel"
    );
  }
  // Show, Cancel, then the reply: stays hidden, and the code is cancelled
  // again (the first cancel may have reached the engine before it).
  {
    const ui = load();
    ui.$("show-code").click();
    ui.$("cancel").click();
    ui.pending[0].resolve(code("333333"));
    await tick();
    assert.strictEqual(ui.$("code-box").hidden, true, "a cancelled code is not shown");
    assert.notStrictEqual(ui.$("pin").textContent, "333 333");
    assert.strictEqual(ui.calls.filter((c) => c === "cancel_pairing").length, 2);
  }
  // A superseded error does not overwrite the newer state either.
  {
    const ui = load();
    ui.$("show-code").click();
    ui.$("cancel").click();
    ui.$("show-code").click();
    ui.pending[1].resolve(code("444444"));
    await tick();
    ui.pending[0].reject("replaced by a new code");
    await tick();
    assert.strictEqual(ui.$("message").textContent, "Waiting for the other device (up to 5 minutes)...");
    assert.strictEqual(ui.$("pin").textContent, "444 444");
  }
  console.log("show_code: ok");
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
