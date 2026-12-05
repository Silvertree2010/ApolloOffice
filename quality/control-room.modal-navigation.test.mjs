// Execute the production modal key handler without adding a DOM library.
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {test} from "node:test";
import {runInNewContext} from "node:vm";

const ui = readFileSync(new URL("../ui/control-room.js", import.meta.url), "utf8");
const start = ui.indexOf("  const onModalKeydown = (e) => {");
const end = ui.indexOf("  const handlers = {repos:", start);
assert.ok(start >= 0 && end > start, "production modal handler not found");

function scene({hidden = false, empty = false} = {}) {
  let handler;
  let closes = 0;
  let queries = 0;
  const document = {
    activeElement: null,
    addEventListener(type, cb) {
      assert.equal(type, "keydown");
      assert.equal(handler, undefined);
      handler = cb;
    }
  };
  const make = (flags = {}) => ({...flags, focus() { document.activeElement = this; }});
  const first = make(), middle = make(), last = make(), dialog = make(), outside = make();
  const buttons = empty ? [] : [make({hidden: true}), first, middle, last, make({disabled: true})];
  const overlay = {
    hidden,
    querySelector(selector) {
      assert.equal(selector, ".ao-agent-dialog");
      return dialog;
    },
    querySelectorAll(selector) {
      queries++;
      assert.equal(selector, "button:not([hidden]):not(:disabled)");
      return buttons.filter(button => !button.hidden && !button.disabled);
    }
  };
  runInNewContext(ui.slice(start, end), {
    document, overlay, hideAgent() { closes++; overlay.hidden = true; }
  });
  assert.equal(typeof handler, "function", "keydown handler must be registered");

  return {
    first, middle, last, dialog, outside,
    press(from, key, shiftKey = false) {
      from.focus();
      const before = queries;
      let prevented = false;
      handler({key, shiftKey, preventDefault() { prevented = true; }});
      return {focus: document.activeElement, prevented, closes, queried: queries > before};
    }
  };
}

test("Shift+Tab from the agent dialog or first button wraps to the last enabled button", () => {
  const s = scene();
  for (const from of [s.dialog, s.first]) {
    const result = s.press(from, "Tab", true);
    assert.equal(result.focus, s.last);
    assert.equal(result.prevented, true);
    assert.equal(result.queried, true);
  }
});

test("Tab from the last button wraps to the first visible button", () => {
  const s = scene();
  const result = s.press(s.last, "Tab");
  assert.equal(result.focus, s.first);
  assert.equal(result.prevented, true);
});

test("the middle button retains native navigation in both directions", () => {
  const s = scene();
  for (const shiftKey of [false, true]) {
    const result = s.press(s.middle, "Tab", shiftKey);
    assert.equal(result.focus, s.middle);
    assert.equal(result.prevented, false);
  }
});

test("a hidden modal does not capture Tab or Escape", () => {
  const s = scene({hidden: true});
  for (const key of ["Tab", "Escape"]) {
    assert.deepEqual(s.press(s.outside, key), {
      focus: s.outside, prevented: false, closes: 0, queried: false
    });
  }
});

test("an open modal consumes Tab when there are no usable buttons and closes on Escape", () => {
  const s = scene({empty: true});
  const tab = s.press(s.dialog, "Tab");
  assert.equal(tab.focus, s.dialog);
  assert.equal(tab.prevented, true);
  assert.equal(tab.closes, 0);
  const escape = s.press(s.dialog, "Escape");
  assert.equal(escape.prevented, true);
  assert.equal(escape.closes, 1);
});
