const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");

const source = readFileSync(join(__dirname, "..", "app.js"), "utf8");
const start = source.indexOf("function effectiveQuery()");
const end = source.indexOf("async function loadLabels()", start);
assert.ok(start >= 0 && end > start, "find the actual search and sort handlers");

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

function ui() {
  const calls = [];
  const renders = [];
  const errors = [];
  const attributes = {};
  let click;
  const sortToggleEl = {
    disabled: false,
    textContent: "Recency",
    setAttribute(name, value) { attributes[name] = value; },
    addEventListener(name, handler) {
      assert.equal(name, "click");
      click = handler;
    },
  };
  const context = vm.createContext({
    clips: [],
    selected: 0,
    searchToken: 0,
    loadedQuery: null,
    hasMore: false,
    loadingHistory: false,
    historyError: "",
    loadMoreEl: { addEventListener() {} },
    historyErrorEl: {},
    listEl: { setAttribute() {} },
    frecencyEnabled: false,
    activeLabels: new Set(),
    searchEl: { value: "" },
    sortToggleEl,
    sortErrorEl: { hidden: true, textContent: "" },
    invoke(command, args) {
      const result = deferred();
      calls.push({ command, args, ...result });
      return command === "search_clips_page"
        ? result.promise.then((page) => Array.isArray(page) ? { clips: page, has_more: false } : page)
        : result.promise;
    },
    console: { error(...args) { errors.push(args); } },
  });
  context.render = () => renders.push(Array.from(context.clips, (c) => c.id));
  // Execute the production handlers with controlled IPC promises and DOM state.
  vm.runInContext(source.slice(start, end), context);
  return { context, calls, renders, errors, attributes, click: () => click() };
}

test("a delayed search success cannot replace a newer query", async () => {
  const state = ui();
  state.context.searchEl.value = "old";
  const old = state.context.refresh();
  state.context.searchEl.value = "new";
  const current = state.context.refresh();
  assert.equal(state.calls[0].args.query, "old");
  assert.equal(state.calls[1].args.query, "new");
  state.calls[1].resolve([{ id: 2 }]);
  await current;
  state.calls[0].resolve([{ id: 1 }]);
  await old;
  assert.deepEqual(state.renders, [[2]]);
  assert.equal(state.context.clips[0].id, 2);
});

test("a delayed search error cannot clear newer results", async () => {
  const state = ui();
  const old = state.context.refresh();
  const current = state.context.refresh();
  state.calls[1].resolve([{ id: 2 }]);
  await current;
  state.calls[0].reject(new Error("stale search failure"));
  await old;
  assert.deepEqual(state.renders, [[2]]);
  assert.equal(state.errors.length, 0);
});

test("switching modes ignores a delayed success or error from Recency", async () => {
  for (const failOldSearch of [false, true]) {
    const state = ui();
    state.context.activeLabels.add("work");
    state.context.searchEl.value = "query";
    const old = state.context.refresh();
    const toggle = state.click();
    assert.equal(state.calls[1].command, "set_frecency_enabled");
    assert.equal(state.calls[1].args.enabled, true);
    state.calls[1].resolve();
    await new Promise(setImmediate);
    assert.equal(state.calls[2].command, "search_clips_page");
    assert.equal(state.calls[2].args.query, 'label:"work" query');
    state.calls[2].resolve([{ id: 3 }]);
    await toggle;
    if (failOldSearch) state.calls[0].reject(new Error("stale failure"));
    else state.calls[0].resolve([{ id: 1 }]);
    await old;
    assert.deepEqual(state.renders, [[3]]);
    assert.equal(state.context.sortToggleEl.textContent, "Frequency");
    assert.equal(state.attributes["aria-pressed"], "true");
  }
});

test("failed mode saves preserve the previous mode and allow a retry", async () => {
  for (const enabled of [false, true]) {
    const state = ui();
    state.context.frecencyEnabled = enabled;
    state.context.renderSortToggle();
    const toggle = state.click();
    assert.equal(state.context.sortToggleEl.disabled, true);
    state.calls[0].reject(new Error("database write failed"));
    await toggle;
    assert.equal(state.context.frecencyEnabled, enabled);
    assert.equal(state.attributes["aria-pressed"], String(enabled));
    assert.equal(state.context.sortToggleEl.disabled, false);
    assert.equal(state.context.sortErrorEl.hidden, false);
    assert.match(state.context.sortErrorEl.textContent, /Cannot change/);
    assert.equal(state.calls.length, 1);
    assert.equal(state.errors.length, 1);
    const retry = state.click();
    assert.equal(state.context.sortErrorEl.hidden, true);
    state.calls[1].resolve();
    await new Promise(setImmediate);
    state.calls[2].resolve([]);
    await retry;
    assert.equal(state.context.frecencyEnabled, !enabled);
    assert.equal(state.context.sortToggleEl.disabled, false);
  }
});

test("rapid clicks cannot submit conflicting saves or reverse the mode", async () => {
  const state = ui();
  state.context.selected = 10;
  const toggle = state.click();
  await state.click();
  await state.click();
  assert.equal(state.calls.length, 1);
  assert.equal(state.context.selected, 0);
  state.calls[0].resolve();
  await new Promise(setImmediate);
  await state.click();
  assert.equal(state.calls.length, 2);
  state.calls[1].resolve([{ id: 2 }]);
  await toggle;
  assert.equal(state.context.frecencyEnabled, true);
  assert.equal(state.context.sortToggleEl.disabled, false);
  const next = state.click();
  assert.equal(state.calls[2].args.enabled, false);
  state.calls[2].resolve();
  await new Promise(setImmediate);
  state.calls[3].resolve([{ id: 1 }]);
  await next;
  assert.equal(state.context.frecencyEnabled, false);
  assert.deepEqual(state.renders, [[2], [1]]);
});

test("a search failure after a saved toggle does not undo the saved mode", async () => {
  const state = ui();
  const toggle = state.click();
  state.calls[0].resolve();
  await new Promise(setImmediate);
  state.calls[1].reject(new Error("search failed"));
  await toggle;
  assert.equal(state.context.frecencyEnabled, true);
  assert.equal(state.context.sortToggleEl.disabled, false);
  assert.equal(state.attributes["aria-pressed"], "true");
  assert.deepEqual(state.renders, [[]]);
  assert.equal(state.errors.length, 1);
});

test("switching modes discards an in-flight page from the previous mode", async () => {
  const state = ui();
  state.context.clips = [{ id: 1 }];
  state.context.loadedQuery = "";
  state.context.hasMore = true;
  const page = state.context.loadMore();
  assert.equal(state.calls[0].args.offset, 1);
  const toggle = state.click();
  state.calls[1].resolve();
  await new Promise(setImmediate);
  assert.equal(state.calls[2].args.offset, 0);
  state.calls[2].resolve({ clips: [{ id: 3 }], has_more: true });
  await toggle;
  state.calls[0].resolve({ clips: [{ id: 2 }], has_more: false });
  await page;
  assert.deepEqual(state.renders, [[3]]);
  assert.equal(state.context.hasMore, true);
  assert.equal(state.context.loadingHistory, false);
  assert.equal(state.context.frecencyEnabled, true);
});

test("Frequency rows show paste counts for text and images; Recency hides them", () => {
  const state = ui();
  function element() {
    return {
      children: [],
      className: "",
      textContent: "",
      append(...children) { this.children.push(...children); },
      appendChild(child) { this.children.push(child); },
      replaceChildren() { this.children = []; },
      setAttribute() {},
      addEventListener() {},
      scrollIntoView() {},
    };
  }
  state.context.document = {
    createElement: element,
    createElementNS: element,
  };
  state.context.listEl = element();
  state.context.emptyEl = element();
  state.context.statusEl = element();
  state.context.updatePreview = () => {};
  state.context.clips = [0, 1, 12, 1000000].flatMap((paste_count) =>
    ["text", "image"].map((kind) => ({
      id: paste_count + kind.length,
      kind,
      paste_count,
      labels: [],
      content: "text",
      width: 2,
      height: 2,
    }))
  );
  const renderStart = source.indexOf("function render(");
  const renderEnd = source.indexOf("async function updatePreview()", renderStart);
  assert.ok(renderStart >= 0 && renderEnd > renderStart);
  vm.runInContext(source.slice(renderStart, renderEnd), state.context);
  function counts() {
    return state.context.listEl.children.flatMap((row) =>
      row.children.filter((child) => child.className === "paste-count")
        .map((child) => child.textContent)
    );
  }
  state.context.render();
  assert.deepEqual(counts(), []);
  state.context.frecencyEnabled = true;
  state.context.render();
  assert.deepEqual(counts(), [
    "0 times", "0 times", "1 time", "1 time",
    "12 times", "12 times", "1000000 times", "1000000 times",
  ]);
  assert.ok(state.context.listEl.children.every((row) => row.className.includes(" frequency")));
  state.context.frecencyEnabled = false;
  state.context.render();
  assert.deepEqual(counts(), []);
  assert.ok(state.context.listEl.children.every((row) => !row.className.includes(" frequency")));
  assert.deepEqual(Array.from(state.context.clips, (clip) => clip.paste_count),
    [0, 0, 1, 1, 12, 12, 1000000, 1000000]);
});
