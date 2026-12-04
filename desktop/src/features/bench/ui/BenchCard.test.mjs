/**
 * Production-seam pins for the Bench card in #bench: the real `BenchCard`
 * and `useBenchCardForMessage` mounted against a mocked Tauri IPC boundary.
 *
 * - Agent-written text stays inert: markdown and HTML in the title, body and
 *   options render as literal text, and only https links become anchors.
 * - A click sends `bench_answer` with the 0-based option, shows "Saving..."
 *   until the snapshot's `recorded` moves, then "Recorded: n. option"; a
 *   click on the recorded option sends `option: null` (undo).
 * - A command error shows inline; read-only cards send nothing.
 * - The row hook matches only the live card signed by the writer key.
 * - Plain fields and labels a writer typed show as bold-labelled fields in
 *   the phone's order, the action as the command one tap approves, details
 *   apart (long ones folded); a card without them renders as before.
 * - Open thread shows on every card that has a thread, with when the card
 *   was created at the right of its row.
 * - A retired post is read-only, from its own text: the card's layout, no
 *   answer buttons, a link to the live card when there is one.
 */

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { after, afterEach, before, test } from "node:test";

import { JSDOM } from "jsdom";

import {
  ANSWER,
  REPLY,
  hold,
  shipAllCheck,
} from "../lib/benchShipAll.test-support.mjs";

const dom = new JSDOM("<!doctype html><html><body></body></html>", {
  url: "http://localhost",
});

const clients = [];
const ipcCalls = [];
const ipcHandlers = new Map();

let act;
let cleanup;
let fireEvent;
let render;
let screen;
let waitFor;
let createElement;
let QueryClient;
let QueryClientProvider;
let TooltipProvider;
let RouterContextProvider;
let createMemoryHistory;
let createRootRoute;
let createRouter;
let router;
let BenchCard;
let BenchShipAllDetails;
let clearBenchWhys;
let formatBenchCreated;
let useBenchCardForMessage;

const CHANNEL = "8f6c1a52-3f0b-4f5e-9a51-0e2f5c7d9b10";
const WRITER = "a".repeat(64);
const OWNER = "b".repeat(64);
const CARD_ID = "e".repeat(64);

function card(overrides = {}) {
  return {
    id: "dreamforge/ship-it",
    writer: "dreamforge",
    kind: "pending",
    title: "Ship the release?",
    body: "Two options.",
    area: "release",
    severity: "critical",
    options: ["Ship it", "Hold"],
    state: null,
    decidedBy: null,
    deadline: null,
    links: [],
    order: 0,
    validity: "current",
    cardEventId: CARD_ID,
    answer: null,
    recorded: null,
    updatedAt: "2026-10-12T10:00:00Z",
    channelId: null,
    project: null,
    scoped: false,
    needs: "you",
    answerers: [],
    ownerName: null,
    recommend: null,
    recommender: null,
    reply: null,
    request: null,
    ...overrides,
  };
}

function wrap(element) {
  const client = new QueryClient({
    defaultOptions: {
      mutations: { gcTime: 0 },
      queries: { gcTime: 0, retry: false },
    },
  });
  clients.push(client);
  // Only the router context useAppNavigation reads (Give me details).
  router = createRouter({
    routeTree: createRootRoute(),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  return createElement(
    RouterContextProvider,
    { router },
    createElement(
      QueryClientProvider,
      { client },
      createElement(TooltipProvider, null, element),
    ),
  );
}

function benchCard(props) {
  return createElement(BenchCard, {
    ownerPubkey: OWNER,
    viewerPubkey: OWNER,
    ...props,
  });
}

function answerCalls() {
  return ipcCalls.filter((c) => c.cmd === "bench_answer").map((c) => c.args);
}

/** The bold field labels a card shows, in order. */
function labels(root) {
  return [...root.querySelectorAll("p > span.font-semibold")].map(
    (span) => span.textContent,
  );
}

function optionButton(name) {
  return screen.getByRole("button", { name: new RegExp(`^${name}`) });
}

before(async () => {
  Object.assign(globalThis, {
    document: dom.window.document,
    window: dom.window,
    self: dom.window,
    IS_REACT_ACT_ENVIRONMENT: true,
  });
  for (const key of Object.getOwnPropertyNames(dom.window)) {
    if (key === "window" || key === "document" || key === "globalThis")
      continue;
    const value = dom.window[key];
    if (
      typeof value === "function" &&
      /^(HTML|SVG)|Element$|Event$|EventTarget$|^Node|^Document|Observer$/.test(
        key,
      )
    ) {
      globalThis[key] = value;
    }
  }
  globalThis.getComputedStyle = dom.window.getComputedStyle.bind(dom.window);
  Object.defineProperty(globalThis, "navigator", {
    configurable: true,
    value: dom.window.navigator,
    writable: true,
  });
  dom.window.matchMedia = () => ({
    matches: false,
    addEventListener() {},
    removeEventListener() {},
  });
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  dom.window.__TAURI_INTERNALS__ = {
    invoke: (cmd, args) => {
      ipcCalls.push({ cmd, args });
      const handler = ipcHandlers.get(cmd);
      if (handler) return handler(args);
      return Promise.reject(new Error(`unmocked Tauri command: ${cmd}`));
    },
    transformCallback: () => Math.random(),
  };

  ({ act, cleanup, fireEvent, render, screen, waitFor } = await import(
    "@testing-library/react"
  ));
  ({ createElement } = await import("react"));
  ({ QueryClient, QueryClientProvider } = await import(
    "@tanstack/react-query"
  ));
  ({ TooltipProvider } = await import("@/shared/ui/tooltip"));
  ({
    RouterContextProvider,
    createMemoryHistory,
    createRootRoute,
    createRouter,
  } = await import("@tanstack/react-router"));
  ({ BenchCard } = await import("./BenchCard.tsx"));
  ({ BenchShipAllDetails } = await import("./BenchShipAllDetails.tsx"));
  ({ clearBenchWhys } = await import("./BenchWhyBox.tsx"));
  ({ formatBenchCreated } = await import("../lib/benchCards.ts"));
  ({ useBenchCardForMessage } = await import("../useBenchCards.ts"));
});

afterEach(() => {
  cleanup?.();
  clearBenchWhys?.();
  for (const client of clients.splice(0)) {
    client.cancelQueries();
    client.clear();
  }
  ipcHandlers.clear();
  ipcCalls.length = 0;
});

after(() => dom.window.close());

test("agent text renders inert: no markdown, no HTML, no unsafe links", async () => {
  const hostile = card({
    title: "**Bold** <b>x</b> # heading",
    body: "[click](https://evil.example) ![](https://evil.example/p.png)\n@alice #general <img src=x onerror=alert(1)> `code` ~~strike~~ \\(x\\)",
    options: ["<i>Ship</i> *now*", "| a | b |"],
    links: [
      { label: "PR 42", url: "https://github.com/block/buzz/pull/42" },
      { label: "Evil", url: "javascript:alert(1)" },
      { label: "Plain", url: "http://github.com/x" },
    ],
  });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: hostile })));
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  assert.ok(root, "the card renders");
  for (const tag of ["img", "b", "i", "strong", "em", "code", "del", "h1"]) {
    assert.equal(root.querySelector(tag), null, `no <${tag}> from agent text`);
  }
  assert.ok(root.textContent.includes("**Bold** <b>x</b> # heading"));
  assert.ok(root.textContent.includes("<img src=x onerror=alert(1)>"));
  assert.ok(root.textContent.includes("[click](https://evil.example)"));
  assert.ok(root.textContent.includes("<i>Ship</i> *now*"));
  const anchors = [...root.querySelectorAll("a")];
  assert.deepEqual(
    anchors.map((a) => [a.textContent, a.getAttribute("href")]),
    [["PR 42", "https://github.com/block/buzz/pull/42"]],
  );
  assert.ok(
    screen.getByText("Your decision"),
    "severity chip has a readable label",
  );
});

test("a click answers, shows Saving... until recorded, then the Recorded line", async () => {
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: card() })));
  });

  await act(async () => {
    fireEvent.click(optionButton("1. Ship it"));
  });
  assert.deepEqual(answerCalls(), [
    { itemId: "dreamforge/ship-it", cardEventId: CARD_ID, option: 0 },
  ]);
  assert.ok(screen.getByText("Saving..."));
  assert.equal(optionButton("1. Ship it").getAttribute("aria-busy"), "true");
  assert.equal(optionButton("2. Hold").disabled, true, "others wait");

  // A second click while saving sends nothing.
  await act(async () => {
    fireEvent.click(optionButton("1. Ship it"));
  });
  assert.equal(answerCalls().length, 1);

  const answeredAt = Math.floor(Date.now() / 1000);
  await act(async () => {
    view.rerender(
      wrap(
        benchCard({
          card: card({ recorded: 0, answer: { option: 0, answeredAt } }),
        }),
      ),
    );
  });
  assert.equal(screen.queryByText("Saving..."), null);
  const recorded = screen.getByTestId("bench-card-recorded");
  assert.match(recorded.textContent, /^Recorded: 1\. Ship it · \S/);
  assert.equal(optionButton("1. Ship it").getAttribute("aria-pressed"), "true");
  assert.equal(optionButton("2. Hold").getAttribute("aria-pressed"), "false");
});

test("clicking the recorded option undoes it with option: null", async () => {
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  const answered = card({ recorded: 1, answer: { option: 1, answeredAt: 1 } });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: answered })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  assert.deepEqual(answerCalls(), [
    { itemId: "dreamforge/ship-it", cardEventId: CARD_ID, option: null },
  ]);
  assert.ok(screen.getByText("Saving..."));
  await act(async () => {
    view.rerender(wrap(benchCard({ card: card() })));
  });
  assert.equal(screen.queryByText("Saving..."), null);
  assert.equal(screen.queryByTestId("bench-card-recorded"), null);
});

test("a command error shows inline and re-enables the options", async () => {
  ipcHandlers.set("bench_answer", () =>
    Promise.reject("owner identity changed; refusing to answer"),
  );
  await act(async () => {
    render(wrap(benchCard({ card: card() })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  assert.equal(screen.queryByText("Saving..."), null);
  assert.ok(
    screen.getByText(
      "Couldn't save: owner identity changed; refusing to answer",
    ),
  );
  assert.equal(optionButton("1. Ship it").disabled, false);
});

test("read-only cards send nothing; decision cards have no options", async () => {
  await act(async () => {
    render(wrap(benchCard({ card: card(), viewerPubkey: "c".repeat(64) })));
  });
  assert.equal(optionButton("1. Ship it").disabled, true);
  assert.ok(screen.getByText("Only the Bench owner can answer this card."));
  await act(async () => {
    fireEvent.click(optionButton("1. Ship it"));
  });
  assert.equal(answerCalls().length, 0);
  cleanup();

  await act(async () => {
    render(
      wrap(
        benchCard({
          card: card({ kind: "decision", options: [], decidedBy: "russell" }),
        }),
      ),
    );
  });
  assert.equal(screen.queryAllByRole("button").length, 0);
  assert.ok(screen.getByText("Decided by russell"));
});

function RowProbe({ message, onMatch }) {
  onMatch(useBenchCardForMessage(message));
  return null;
}

test("row hook: only the writer-signed live card in #bench is a match", async () => {
  const snapshot = {
    enabled: true,
    channelId: CHANNEL,
    writerPubkey: WRITER,
    ownerPubkey: OWNER,
    lastError: null,
    lastTick: "2026-10-12T10:00:00Z",
    items: [card()],
  };
  ipcHandlers.set("bench_cards", () => Promise.resolve(snapshot));
  const rows = {
    card: { channelId: CHANNEL, id: CARD_ID, kind: 9, signerPubkey: WRITER },
    forged: { channelId: CHANNEL, id: CARD_ID, kind: 9, signerPubkey: OWNER },
    elsewhere: {
      channelId: "1d2c3b4a-0000-4000-8000-000000000000",
      id: CARD_ID,
      kind: 9,
      signerPubkey: WRITER,
    },
  };
  const seen = {};
  await act(async () => {
    render(
      wrap(
        createElement(
          "div",
          null,
          ...Object.entries(rows).map(([name, message]) =>
            createElement(RowProbe, {
              key: name,
              message,
              onMatch: (match) => {
                seen[name] = match;
              },
            }),
          ),
        ),
      ),
    );
  });
  await waitFor(() => assert.equal(seen.card?.card.id, "dreamforge/ship-it"));
  assert.equal(seen.card?.ownerPubkey, OWNER);
  assert.equal(seen.forged, null, "another signer is plain chat");
  assert.equal(seen.elsewhere, null, "another channel is plain chat");
  assert.equal(
    ipcCalls.filter((c) => c.cmd === "bench_cards").length,
    1,
    "rows share one snapshot fetch",
  );
});

const CRAIG = "d".repeat(64);

function scoped(overrides = {}) {
  return card({
    channelId: "105f15cc-1d5a-431a-9826-9402fba1a12b",
    project: "reset",
    scoped: true,
    answerers: [{ pk: CRAIG, name: "Craig", role: "decider", agent: false }],
    ownerName: "Quicksilver",
    recommend: 2,
    recommender: "Reset Worker",
    ...overrides,
  });
}

test("a scoped card shows who it is for, the recommendation and Other", async () => {
  let others = 0;
  await act(async () => {
    render(
      wrap(
        benchCard({
          card: scoped(),
          onOther: () => {
            others += 1;
          },
        }),
      ),
    );
  });
  assert.ok(screen.getByText("For Craig · Decider"));
  const recommended = optionButton("2. Hold");
  assert.equal(recommended.getAttribute("aria-label"), "2. Hold, recommended");
  assert.ok(recommended.textContent.includes("Recommended"));
  assert.equal(
    optionButton("1. Ship it").getAttribute("aria-label"),
    "1. Ship it",
  );
  await act(async () => {
    fireEvent.click(
      screen.getByRole("button", {
        name: "Other: reply in this card's thread",
      }),
    );
  });
  assert.equal(others, 1);
  assert.equal(answerCalls().length, 0, "Other answers nothing itself");
});

test("Other is absent on a legacy card and without a thread to open", async () => {
  const other = () => screen.queryByRole("button", { name: /^Other: reply/ });
  for (const props of [
    { card: card(), onOther: () => {} },
    { card: scoped() },
    { card: scoped({ cardEventId: null }), onOther: () => {} },
  ]) {
    await act(async () => {
      render(wrap(benchCard(props)));
    });
    assert.equal(other(), null);
    cleanup();
  }
});

test("Craig's recorded answer: the owner overrides it, never undoes it", async () => {
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  const craigs = scoped({
    recorded: 0,
    answer: {
      option: 0,
      answeredAt: 1,
      by: CRAIG,
      byName: "Craig",
      byOwner: false,
      source: "tap",
    },
  });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: craigs })));
  });
  assert.ok(screen.getByText("Answer as owner (overrides)"));
  assert.match(
    screen.getByTestId("bench-card-recorded").textContent,
    /^Recorded: 1\. Ship it · Craig · \S/,
  );
  await act(async () => {
    fireEvent.click(optionButton("1. Ship it"));
  });
  assert.deepEqual(answerCalls(), [
    { itemId: "dreamforge/ship-it", cardEventId: CARD_ID, option: 0 },
  ]);
  // Craig's 1 still shows: not yet the owner's answer.
  assert.ok(screen.getByText("Saving..."));
  await act(async () => {
    view.rerender(
      wrap(
        benchCard({
          card: scoped({
            recorded: 0,
            answer: {
              option: 0,
              answeredAt: 2,
              by: OWNER,
              byName: null,
              byOwner: true,
              source: "tap",
            },
          }),
        }),
      ),
    );
  });
  assert.equal(screen.queryByText("Saving..."), null);
  assert.equal(screen.queryByText("Answer as owner (overrides)"), null);
  assert.match(
    screen.getByTestId("bench-card-recorded").textContent,
    /^Recorded: 1\. Ship it · Quicksilver · \S/,
  );
});

function bumpCalls() {
  return ipcCalls.filter((c) => c.cmd === "bench_bump").map((c) => c.args);
}

test("a queued card says why, and a tap posts it next instead of answering", async () => {
  ipcHandlers.set("bench_bump", () => Promise.resolve(null));
  // Hold the 30 s wait so the test can run it out.
  const waits = [];
  const realSetTimeout = dom.window.setTimeout;
  dom.window.setTimeout = (fn, ms, ...rest) =>
    ms === 30_000 ? waits.push(fn) : realSetTimeout(fn, ms, ...rest);
  try {
    const queued = card({ cardEventId: null, waitsFor: "slot" });
    await act(async () => {
      render(wrap(benchCard({ card: queued, maxCards: 30 })));
    });
    const reason = screen.getByText(
      "Queued: the Bench posts a new card only while fewer than 30 slots are in use; this one posts when a slot frees. Tap an option to post it now.",
    );
    assert.equal(optionButton("1. Ship it").disabled, false, "not grey");
    // The button says what a tap does: it posts the card.
    assert.equal(
      optionButton("1. Ship it").getAttribute("aria-describedby"),
      reason.id,
    );
    await act(async () => {
      fireEvent.click(optionButton("1. Ship it"));
    });
    assert.deepEqual(bumpCalls(), [{ itemId: "dreamforge/ship-it" }]);
    assert.deepEqual(answerCalls(), [], "a bump answers nothing");
    assert.ok(
      screen.getByText(
        "Posting this card now. Tap your answer again once it's live.",
      ),
    );
    // The tapped option keeps focus, busy; the rest wait: one bump at a time.
    assert.equal(optionButton("1. Ship it").disabled, false);
    assert.equal(optionButton("1. Ship it").getAttribute("aria-busy"), "true");
    assert.equal(optionButton("2. Hold").disabled, true);
    assert.equal(
      screen.getByRole("group", { name: "Answer" }).getAttribute("aria-busy"),
      "true",
    );
    // It never waits on nothing: past 30 s it says so and may go again.
    assert.equal(waits.length, 1);
    await act(async () => waits[0]());
    assert.ok(
      screen.getByText(
        "Not posted after 30 s. The Bench may be offline; try again.",
      ),
    );
    assert.equal(optionButton("2. Hold").disabled, false);
  } finally {
    dom.window.setTimeout = realSetTimeout;
  }
});

test("a bump the Bench refuses says why", async () => {
  const full =
    "all 40 card slots are in use, the Bench's limit; answer or close a card first";
  ipcHandlers.set("bench_bump", () => Promise.reject(full));
  const queued = card({ cardEventId: null, waitsFor: "slot" });
  await act(async () => {
    render(wrap(benchCard({ card: queued, maxCards: 30 })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  await waitFor(() => screen.getByText(`Couldn't post it: ${full}`));
  assert.equal(optionButton("1. Ship it").disabled, false);
  assert.deepEqual(answerCalls(), []);
});

test("the live card a tap posted says that tap answered nothing", async () => {
  ipcHandlers.set("bench_bump", () => Promise.resolve(null));
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  const queued = card({
    id: "dreamforge/posted",
    cardEventId: null,
    waitsFor: "slot",
  });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: queued, maxCards: 30 })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  // It posts: the Bench screen keys the row by its card, so a new row.
  const live = { ...queued, cardEventId: "e".repeat(64), waitsFor: null };
  await act(async () => {
    view.rerender(wrap(benchCard({ card: live, key: live.cardEventId })));
  });
  const posted =
    "Posted at your request. Your earlier tap didn't answer it; tap your answer now.";
  assert.ok(screen.getByText(posted));
  assert.equal(document.activeElement, optionButton("2. Hold"));
  assert.deepEqual(answerCalls(), [], "nothing answered on its own");
  assert.equal(
    screen.queryByRole("textbox", { name: "Why? (optional)" }),
    null,
  );
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  assert.equal(answerCalls().length, 1);
  assert.equal(screen.queryByText(posted), null);
  // Only the tap that answers asks why; the tap that posted it asked nothing.
  assert.ok(screen.getByRole("textbox", { name: "Why? (optional)" }));
});

test("a receipt shows the request, the answer and the outcome as inert text", async () => {
  const request = scoped({
    title: "Send the <b>new</b> email?",
    options: ["Send the new email", "Keep the old one"],
    cardEventId: null,
    recorded: 0,
    answer: {
      option: 0,
      answeredAt: 1,
      by: CRAIG,
      byName: "Craig",
      byOwner: false,
      source: "tap",
    },
  });
  const receipt = card({
    kind: "decision",
    severity: null,
    options: [],
    decidedBy: "claude",
    title: "Sent the **new** email",
    body: "Live since 14:20. <img src=x onerror=alert(1)>",
    links: [{ label: "PR 9", url: "https://github.com/x/y/pull/9" }],
    channelId: request.channelId,
    request,
  });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: receipt, onOther: () => {} })));
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  assert.equal(root.querySelector("img"), null);
  assert.equal(root.querySelector("b"), null);
  assert.ok(root.textContent.includes("Send the <b>new</b> email?"));
  const chosen = optionButton("1. Send the new email");
  assert.equal(chosen.disabled, true);
  assert.equal(chosen.getAttribute("aria-pressed"), "true");
  assert.equal(optionButton("2. Keep the old one").disabled, true);
  assert.match(
    screen.getByTestId("bench-card-answered").textContent,
    /^Answered: 1\. Send the new email · Craig · \S/,
  );
  // The outcome's own title leads the card; the question follows as asked.
  assert.equal(
    screen.getByTestId("bench-card-headline").textContent,
    "Sent the **new** email",
  );
  assert.equal(
    screen.getByTestId("bench-card-asked").textContent,
    "Asked: Send the <b>new</b> email?",
  );
  const outcome = screen.getByTestId("bench-card-outcome");
  assert.match(outcome.textContent, /^Outcome · \S/);
  assert.ok(!outcome.textContent.includes("Sent the **new** email"));
  assert.ok(outcome.textContent.includes("<img src=x onerror=alert(1)>"));
  assert.ok(outcome.textContent.includes("Decided by claude"));
  assert.deepEqual(
    [...outcome.querySelectorAll("a")].map((a) => a.getAttribute("href")),
    ["https://github.com/x/y/pull/9"],
  );
  assert.equal(screen.queryByRole("button", { name: /^Other: reply/ }), null);
});

test("a closed card heads with its closing title, not its question's 'waits for you'", async () => {
  const request = card({
    kind: "pending",
    title: "talos PR 2 waits for you, read first: Fork and rename",
    options: ["Ship it", "Hold"],
    cardEventId: null,
  });
  const closed = (title) =>
    card({
      kind: "status",
      state: "done",
      severity: null,
      options: [],
      title,
      body: "Shipped: pull request 2 rode a train into main.",
      request,
    });
  let view;
  await act(async () => {
    view = render(
      wrap(benchCard({ card: closed("Shipped: talos PR 2: Fork and rename") })),
    );
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  const titles = [...root.querySelectorAll("p.font-semibold")].map(
    (p) => p.textContent,
  );
  assert.deepEqual(titles, ["Shipped: talos PR 2: Fork and rename"]);
  assert.equal(
    screen.getByTestId("bench-card-asked").textContent,
    "Asked: talos PR 2 waits for you, read first: Fork and rename",
  );
  const outcome = screen.getByTestId("bench-card-outcome");
  assert.ok(outcome.textContent.includes("rode a train into main"));
  assert.ok(!outcome.textContent.includes("Shipped: talos PR 2"));
  view.unmount();

  // A close that kept the question's title (any card from before the kit
  // retitled its closes), or differs only in spaces, shows as it always did:
  // the question bold on top, then the outcome.
  for (const title of [request.title, `${request.title} `, "  "]) {
    await act(async () => {
      view = render(wrap(benchCard({ card: closed(title) })));
    });
    const top = view.container.querySelector(
      "[data-testid='bench-card'] p.font-semibold",
    );
    assert.equal(top.textContent, request.title, JSON.stringify(title));
    assert.equal(screen.queryByTestId("bench-card-headline"), null);
    assert.equal(screen.queryByTestId("bench-card-asked"), null);
    view.unmount();
  }
});

test("a receipt's header shows where the decision stands, not the request's urgency", async () => {
  const request = card({
    kind: "pending",
    severity: "critical",
    options: ["Merge it", "Hold"],
    cardEventId: null,
    recorded: 1,
  });
  const receipt = card({
    kind: "status",
    state: "blocked",
    severity: null,
    options: [],
    title: "Held",
    request,
  });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: receipt, onOther: () => {} })));
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  const header = root.firstElementChild.textContent;
  assert.ok(header.includes("Blocked"), header);
  assert.ok(!header.includes("Your decision"), header);
  assert.ok(!header.includes("Pending"), header);
});

test("a plain card shows its chips, lines, recommendation, action and folded details", async () => {
  const merge =
    "gh pr merge 711 --repo QuicksilverSlick/Metabolic-reset --squash";
  let view;
  await act(async () => {
    view = render(
      wrap(
        benchCard({
          card: scoped({
            options: ["Merge PR", "Hold"],
            recommend: 1,
            plain: {
              risk: "high",
              undo: "hard",
              reach: "3,089 members",
              whatChanges: "The <b>new</b> check goes live.",
              askedBy: "Reset Worker",
              ifYouWait: "Members keep the old check.",
              confidence: "high",
              why: "CI is green.",
              details: "Full notes **here**",
            },
            action: merge,
            backToYou: true,
            previousAnswer: {
              option: 1,
              label: "Hold",
              byName: null,
              answeredAt: 1,
            },
          }),
          onOther: () => {},
        }),
      ),
    );
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  assert.ok(screen.getByText("Back to you"));
  assert.match(root.textContent, /Earlier: Quicksilver chose Hold · \S/);
  assert.equal(root.querySelector("b"), null, "plain text stays inert");
  // The phone's order, each label bold with its colon, each its own line;
  // risk, undo and reach on one line as the card's text prints them.
  const fields = [
    "What changes: The <b>new</b> check goes live.",
    "Asked by: Reset Worker",
    "Risk: High · Undo: Hard · Reach: 3,089 members",
    "If you wait: Members keep the old check.",
    "Recommended: 1. Merge PR · high confidence · CI is green.",
  ];
  const at = fields.map((text) => root.textContent.indexOf(text));
  assert.ok(
    at.every((i, n) => i !== -1 && (n === 0 || i > at[n - 1])),
    String(at),
  );
  assert.deepEqual(labels(root), [
    "What changes:",
    "Asked by:",
    "Risk:",
    "Undo:",
    "Reach:",
    "If you wait:",
    "Recommended:",
  ]);
  for (const chip of ["High risk", "Hard to undo", "Reach: 3,089 members"]) {
    assert.equal(screen.queryByText(chip), null, chip);
  }
  const action = screen.getByTestId("bench-card-action");
  assert.equal(action.textContent, `If you choose Merge PR: ${merge}`);
  assert.equal(action.querySelector("code").textContent, merge);
  // Details apart, under a rule; ones that fit have no button.
  const details = screen.getByTestId("bench-card-details");
  assert.equal(details.textContent, "DetailsFull notes **here**");
  assert.equal(details.querySelector("button"), null);
});

/**
 * jsdom has no layout: every element measures as `lines` lines tall, and a
 * clamped one shows at most 4 of them. Returns the undo.
 */
function measureLines(lines) {
  const proto = dom.window.HTMLElement.prototype;
  Object.defineProperty(proto, "scrollHeight", {
    configurable: true,
    get: () => lines * 16,
  });
  Object.defineProperty(proto, "clientHeight", {
    configurable: true,
    get() {
      return (
        (this.classList.contains("line-clamp-4") ? Math.min(lines, 4) : lines) *
        16
      );
    },
  });
  return () => {
    delete proto.scrollHeight;
    delete proto.clientHeight;
  };
}

test("long details that fit in four lines offer no Show more", async () => {
  const restore = measureLines(3);
  try {
    await act(async () => {
      render(
        wrap(
          benchCard({
            card: card({
              plain: { details: "a fairly long line. ".repeat(16) },
            }),
          }),
        ),
      );
    });
    const details = screen.getByTestId("bench-card-details");
    assert.equal(details.querySelector("button"), null, "nothing is hidden");
  } finally {
    restore();
  }
});

test("labels a writer typed read as fields; long details fold behind Show more", async (t) => {
  const vector = JSON.parse(
    readFileSync(
      new URL(
        "../../../../src-tauri/src/bench/card_layout_vectors.json",
        import.meta.url,
      ),
      "utf8",
    ),
  );
  const long = "Every check passed on head a30d88a. ".repeat(12);
  t.after(measureLines(9));
  let view;
  await act(async () => {
    view = render(
      wrap(
        benchCard({
          card: card({
            ...vector.drop,
            writer: "orchestrator",
            body: `Stay or move?\nWhat happened: not a label\n${vector.drop.body} ${long}`,
          }),
          projectLabel: "28 Day Reset",
        }),
      ),
    );
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  // The header names the project once, by name.
  const header = root.firstElementChild.textContent;
  assert.ok(header.endsWith("Pending · 28 Day Reset · orchestrator"), header);
  assert.ok(!header.includes("28-day-reset"), header);
  // The same labels as the phone's text, in order; Details goes apart.
  assert.deepEqual(
    labels(root),
    vector.labels.filter((l) => l !== "Details").map((l) => `${l}:`),
  );
  assert.ok(root.textContent.includes("What happened: not a label"));
  assert.ok(
    root.textContent.includes(
      "Risk: Low · Undo: Easy · Reach: administrators using Production.",
    ),
  );
  const details = screen.getByTestId("bench-card-details");
  const text = details.querySelector("p:nth-of-type(2)");
  assert.ok(text.textContent.startsWith("PR #758 changes 1 file"));
  assert.ok(text.classList.contains("line-clamp-4"), "long details fold");
  const toggle = screen.getByRole("button", { name: "Show more" });
  assert.equal(toggle.getAttribute("aria-expanded"), "false");
  assert.equal(toggle.getAttribute("aria-controls"), text.id);
  await act(async () => {
    fireEvent.click(toggle);
  });
  assert.equal(toggle.getAttribute("aria-expanded"), "true");
  assert.equal(toggle.textContent, "Show less");
  assert.ok(!text.classList.contains("line-clamp-4"));
});

test("a card without plain fields shows none of them", async () => {
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: scoped({ recommend: 1 }) })));
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  assert.equal(screen.queryByTestId("bench-card-details"), null);
  assert.deepEqual(labels(root), []);
  assert.equal(screen.queryByTestId("bench-card-action"), null);
  assert.equal(screen.queryByText("Back to you"), null);
  assert.doesNotMatch(root.textContent, /risk|chose|What changes/);
});

test("Open thread is on question, status and receipt cards with a thread", async () => {
  const thread = () => screen.queryByRole("button", { name: "Open thread" });
  const receipt = card({
    kind: "status",
    options: [],
    state: "done",
    request: scoped({ cardEventId: null }),
  });
  for (const shown of [
    card(),
    card({ kind: "status", options: [], state: "blocked" }),
    receipt,
  ]) {
    let opened = 0;
    await act(async () => {
      render(
        wrap(
          benchCard({
            card: shown,
            onOther: () => {
              opened += 1;
            },
          }),
        ),
      );
    });
    await act(async () => {
      fireEvent.click(thread());
    });
    assert.equal(opened, 1, shown.kind);
    cleanup();
  }
  for (const props of [
    { card: card({ cardEventId: null }), onOther: () => {} },
    { card: { ...receipt, cardEventId: null }, onOther: () => {} },
    { card: card() },
  ]) {
    await act(async () => {
      render(wrap(benchCard(props)));
    });
    assert.equal(thread(), null);
    cleanup();
  }
});

test("when the card was created shows at the bottom right, on Open thread's row", async () => {
  const created = () => screen.getByTestId("bench-card-created");
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: card(), onOther: () => {} })));
  });
  const root = view.container.querySelector("[data-testid='bench-card']");
  const stamp = created();
  const button = screen.getByRole("button", { name: "Open thread" });
  assert.equal(stamp.dateTime, "2026-10-12T10:00:00.000Z");
  // The helper's own text: its format test pins the format, and a fixed
  // pattern would break when the clock leaves the fixture's year.
  assert.equal(
    stamp.textContent,
    formatBenchCreated(Date.parse("2026-10-12T10:00:00Z") / 1_000),
  );
  assert.equal(stamp.parentElement, button.parentElement, "one row");
  assert.equal(stamp.parentElement, root.lastElementChild, "the card's last");
  assert.equal(button.nextElementSibling, stamp, "Open thread at the left");
  assert.ok(stamp.className.includes("ml-auto"), "pushed to the right");
  cleanup();
  // No thread: the stamp alone. A receipt's is its question's.
  const receipt = card({
    kind: "status",
    options: [],
    state: "done",
    updatedAt: "2026-10-14T10:00:00Z",
    request: scoped({ cardEventId: null }),
  });
  await act(async () => {
    render(wrap(benchCard({ card: receipt })));
  });
  assert.equal(created().dateTime, "2026-10-12T10:00:00.000Z");
  assert.equal(screen.queryByRole("button", { name: "Open thread" }), null);
});

test("a retired post is read-only, from its own text, with a link to the live card", async () => {
  // The router reads `self`; its link is the jump to the live card.
  globalThis.self ??= dom.window;
  const {
    RouterContextProvider,
    createMemoryHistory,
    createRootRoute,
    createRouter,
  } = await import("@tanstack/react-router");
  const router = createRouter({
    routeTree: createRootRoute(),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  const vector = JSON.parse(
    readFileSync(
      new URL(
        "../../../../src-tauri/src/bench/card_layout_vectors.json",
        import.meta.url,
      ),
      "utf8",
    ),
  );
  for (const cardEventId of [CARD_ID, null]) {
    await act(async () => {
      render(
        createElement(
          RouterContextProvider,
          { router },
          wrap(
            benchCard({
              card: card({ cardEventId }),
              onOther: () => {},
              retiredPost: { channelId: CHANNEL, text: vector.closed },
            }),
          ),
        ),
      );
    });
    const root = screen.getByTestId("bench-card-retired");
    assert.equal(screen.queryByTestId("bench-card"), null);
    // The posted wording in the card's layout; the live card's is nowhere.
    assert.ok(root.textContent.includes("Which Production change goes first?"));
    assert.ok(!root.textContent.includes("Ship the release?"));
    assert.deepEqual(
      labels(root),
      vector.labels.filter((l) => l !== "Details").map((l) => `${l}:`),
    );
    assert.ok(screen.getByTestId("bench-card-details"));
    assert.deepEqual(
      [...root.querySelectorAll('ol[aria-label="Options"] li')].map(
        (li) => li.textContent,
      ),
      ["1. Merge it", "2. Hold"],
    );
    // No answer buttons, no Other, no Open thread button, no tap line.
    assert.equal(root.querySelector("fieldset"), null);
    assert.equal(root.querySelector("button"), null);
    assert.ok(!root.textContent.includes("Tap one number"));
    assert.ok(root.textContent.includes("Closed: a tap or reply here"));
    const jump = screen.queryByRole("link", { name: "Go to the newer card" });
    const badge = root.firstElementChild.firstElementChild.textContent;
    if (cardEventId) {
      assert.equal(badge, "Replaced");
      assert.ok(root.textContent.includes("Asked again on a newer card."));
      assert.equal(
        jump?.getAttribute("href"),
        `buzz://message?channel=${CHANNEL}&id=${CARD_ID}`,
      );
    } else {
      // Crowded out, withdrawn, or not posted yet: nothing was asked again.
      assert.equal(badge, "Closed");
      assert.ok(root.textContent.includes("No longer asked here."));
      assert.ok(!root.textContent.includes("Asked again"));
      assert.equal(jump, null, "no live card to go to");
    }
    cleanup();
  }
  assert.deepEqual(answerCalls(), []);

  // A receipt kept when a new question followed it: its Outcome is a
  // section of its own, as on the receipt card.
  const receipt = [
    "🔴 · Dreamforge · orchestrator",
    "**Relay choice**",
    "",
    "1. Stay",
    "2. Move",
    "",
    "Answered: 2. Move · Craig · 14:02",
    "",
    "Outcome · done · 15:10",
    "**Kept the old email**",
    "",
    "**What changes:** nothing was sent.",
    "",
    "PR: https://github.com/QuicksilverSlick/buzz/pull/1",
  ].join("\n");
  await act(async () => {
    render(
      createElement(
        RouterContextProvider,
        { router },
        wrap(
          benchCard({
            card: card(),
            retiredPost: { channelId: CHANNEL, text: receipt },
          }),
        ),
      ),
    );
  });
  const root = screen.getByTestId("bench-card-retired");
  const outcome = screen.getByTestId("bench-card-outcome");
  assert.ok(root.contains(outcome));
  assert.ok(root.textContent.includes("Answered: 2. Move · Craig · 14:02"));
  assert.ok(outcome.textContent.startsWith("Outcome · done · 15:10"));
  assert.ok(outcome.textContent.includes("Kept the old email"));
  assert.deepEqual(labels(outcome), ["What changes:"]);
  assert.equal(
    screen.getByRole("link", { name: "PR" }).closest("section"),
    outcome,
  );
  assert.equal(root.querySelector("button, fieldset"), null);
  cleanup();
});

test("Why? after a hold tap: survives a remount, keeps its text on a failed send, closes on undo", async () => {
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  ipcHandlers.set("bench_reply", () =>
    Promise.reject(
      '"2" reads as an answer on this card; say it in other words',
    ),
  );
  const held = card({
    cardEventId: "4".repeat(64),
    writer: "steward",
    repliesTold: true,
  });
  const why = () => screen.queryByRole("textbox", { name: "Why? (optional)" });
  await act(async () => {
    render(wrap(benchCard({ card: held })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  assert.ok(
    screen.getByText(
      "Sent to steward as a reply on this card. It's added to the PR as a comment; treat it as public. Send opens once the card records your tap.",
    ),
  );
  await act(async () => {
    fireEvent.change(why(), { target: { value: " 2 " } });
  });
  assert.equal(screen.getByRole("button", { name: "Send" }).disabled, true);
  // The Bench screen moves an answered card to another section: a remount.
  cleanup();
  const recorded = card({
    ...held,
    recorded: 1,
    answer: { option: 1, answeredAt: 1 },
  });
  await act(async () => {
    render(wrap(benchCard({ card: recorded })));
  });
  assert.equal(why().value, " 2 ");
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
  });
  assert.deepEqual(
    ipcCalls.map((c) => [c.cmd, c.args.text ?? c.args.option]),
    [
      ["bench_answer", 1],
      ["bench_reply", "2"],
    ],
  );
  assert.equal(
    screen.getByRole("alert").textContent,
    'Couldn\'t send the reason: "2" reads as an answer on this card; say it in other words',
  );
  assert.equal(why().value, " 2 ", "the text stays to retry");
  // Undoing the hold closes the box.
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  assert.equal(answerCalls().at(-1).option, null);
  assert.equal(why(), null);
});

test("Why? never sends before the tap is recorded, says no agent hears it, and says so when the card outran it", async () => {
  ipcHandlers.set("bench_answer", () => Promise.reject("relay unreachable"));
  const held = card({
    cardEventId: "5".repeat(64),
    options: ["Ship it", "Keep holding"],
  });
  const why = () => screen.queryByRole("textbox", { name: "Why? (optional)" });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: held })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Keep holding"));
  });
  assert.ok(screen.getByText("Couldn't save: relay unreachable"));
  await act(async () => {
    fireEvent.change(why(), { target: { value: "Waiting on Craig" } });
  });
  const send = screen.getByRole("button", { name: "Send" });
  assert.equal(send.disabled, true);
  assert.equal(send.title, "Waiting for the card to record your tap");
  assert.ok(
    screen.getByText(
      "Posted as a reply on this card; no agent is told for dreamforge. Send opens once the card records your tap.",
    ),
  );
  // Enter does nothing either: a failed tap never lets the reason go.
  await act(async () => {
    fireEvent.submit(why().closest("form"));
  });
  assert.deepEqual(
    ipcCalls.map((c) => c.cmd),
    ["bench_answer"],
  );
  // The card is replaced before the reason went: say so, never drop it.
  await act(async () => {
    view.rerender(
      wrap(benchCard({ card: { ...held, cardEventId: "6".repeat(64) } })),
    );
  });
  assert.equal(why(), null);
  const lost =
    'This card changed before your reason went, so it was not sent: "Waiting on Craig"';
  assert.ok(screen.getByText(lost));
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
  });
  assert.equal(screen.queryByText(lost), null);
});

test("Why?: Enter sends and focus goes back to the tap; Escape skips the same way", async () => {
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  ipcHandlers.set("bench_reply", () => Promise.resolve(null));
  const held = card({
    cardEventId: "7".repeat(64),
    writer: "steward",
    repliesTold: true,
  });
  const why = () => screen.queryByRole("textbox", { name: "Why? (optional)" });
  let view;
  await act(async () => {
    view = render(wrap(benchCard({ card: held })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  const recorded = {
    ...held,
    recorded: 1,
    answer: { option: 1, answeredAt: 1 },
  };
  await act(async () => {
    view.rerender(wrap(benchCard({ card: recorded })));
  });
  const input = why();
  assert.equal(document.activeElement, input);
  assert.equal(
    document.getElementById(input.getAttribute("aria-describedby")).textContent,
    "Sent to steward as a reply on this card. It's added to the PR as a comment; treat it as public. Skip, and only your tap goes.",
  );
  await act(async () => {
    fireEvent.change(input, { target: { value: "Waiting on Craig" } });
  });
  await act(async () => {
    fireEvent.submit(input.closest("form"));
  });
  assert.deepEqual(ipcCalls.at(-1), {
    cmd: "bench_reply",
    args: {
      itemId: held.id,
      cardEventId: "7".repeat(64),
      text: "Waiting on Craig",
    },
  });
  assert.equal(
    screen.getByTestId("bench-card-why-sent").textContent,
    "Your reason went to steward as a reply on this card.",
  );
  assert.equal(document.activeElement, optionButton("2. Hold"));

  cleanup();
  await act(async () => {
    render(wrap(benchCard({ card: card({ id: "steward/other" }) })));
  });
  await act(async () => {
    fireEvent.click(optionButton("2. Hold"));
  });
  let kept;
  await act(async () => {
    kept = fireEvent.keyDown(why(), { key: "Escape" });
  });
  assert.equal(kept, false, "the box takes Escape, not mark-as-read");
  assert.equal(why(), null);
  assert.equal(document.activeElement, optionButton("2. Hold"));
  assert.equal(ipcCalls.filter((c) => c.cmd === "bench_reply").length, 1);
});

test("Why? on a steward card says the reason goes on the PR, and public unless the repo is known private", async () => {
  ipcHandlers.set("bench_answer", () => Promise.resolve(null));
  const hint = async (overrides) => {
    cleanup();
    const held = card({ cardEventId: "8".repeat(64), ...overrides });
    await act(async () => {
      render(wrap(benchCard({ card: held })));
    });
    await act(async () => {
      fireEvent.click(optionButton("2. Hold"));
    });
    const input = screen.getByRole("textbox", { name: "Why? (optional)" });
    return document.getElementById(input.getAttribute("aria-describedby"))
      .textContent;
  };
  const steward = (id) => ({ id, writer: "steward", repliesTold: true });
  const said = (pr) =>
    `Sent to steward as a reply on this card. ${pr} Send opens once the card records your tap.`;
  const onPublicPr = said(
    "It's added to the PR as a comment; treat it as public.",
  );
  const onPr = said("It's added to the PR as a comment.");
  const head = "a".repeat(12);
  assert.equal(
    await hint(steward(`steward/hold-buzz-104-${head}-${head}`)),
    onPublicPr,
  );
  assert.equal(
    await hint(steward(`steward/stack-buzz-7-11-${head}`)),
    onPublicPr,
  );
  // A repo new to the lane warns until it is known private.
  assert.equal(
    await hint(steward(`steward/hold-newrepo-104-${head}-${head}`)),
    onPublicPr,
  );
  assert.equal(
    await hint(steward(`steward/hold-reset-104-${head}-${head}`)),
    onPr,
  );
  assert.equal(
    await hint(steward(`steward/hold-talos-17-${head}-${head}`)),
    onPr,
  );
  assert.equal(
    await hint({ id: "dreamforge/hold-buzz-104", writer: "dreamforge" }),
    "Posted as a reply on this card; no agent is told for dreamforge. Send opens once the card records your tap.",
  );
});

// Ship all on the steward's digest (benchShipAll.ts): the bar, the confirm,
// the taps in the steward's order, and Give me details' thread block.
const DIGEST = card({
  id: "steward/digest-2026-11-15",
  writer: "steward",
  title: "Steward digest 2026-11-15: 2 taps would free 2 pull requests",
  options: ["Got it"],
});

/** Serves the snapshot; a bench_answer records on it, as the Bench would. */
function serveBench(items, { fail = null, onAnswer = () => {} } = {}) {
  const snapshot = {
    enabled: true,
    channelId: CHANNEL,
    writerPubkey: WRITER,
    ownerPubkey: OWNER,
    lastError: null,
    lastTick: new Date().toISOString(),
    items,
  };
  ipcHandlers.set("bench_cards", async () => structuredClone(snapshot));
  ipcHandlers.set("bench_answer", async ({ itemId, option }) => {
    if (itemId === fail) throw new Error("boom");
    const item = snapshot.items.find((i) => i.id === itemId);
    Object.assign(item, { recorded: option, answer: ANSWER });
    onAnswer(snapshot.items);
    return null;
  });
}

const shipAll = () => screen.getByRole("button", { name: /^Ship all \d/ });
const click = (name) =>
  act(async () => fireEvent.click(screen.getByRole("button", { name })));

async function renderDigest() {
  await act(async () => {
    render(wrap(benchCard({ card: DIGEST, onOther: () => {} })));
  });
}

test("the digest shows Ship all and Give me details; a stale check says why", async () => {
  const a = hold(901);
  const at = Date.now() - 26 * 60_000;
  serveBench([DIGEST, a, shipAllCheck([[a, true]], { at })]);
  await renderDigest();
  await waitFor(() => assert.equal(shipAll().textContent, "Ship all 1"));
  assert.equal(shipAll().disabled, true);
  assert.match(
    screen.getByTestId("bench-ship-all-reason").textContent,
    /^The steward's last check \(.*\) is too old to trust\. It checks every 15 minutes; if this stays, the tick may be failing \(see #steward\)\. Each card's own Ship it still works\.$/,
  );
  // Give me details opens the digest's thread, from the Inbox too.
  await click("Give me details");
  await waitFor(() =>
    assert.equal(router.history.location.pathname, `/channels/${CHANNEL}`),
  );
  assert.match(
    decodeURIComponent(router.history.location.search),
    new RegExp(`^\\?messageId="?${DIGEST.cardEventId}"?$`),
  );
  assert.ok(optionButton("1. Got it"), "Got it stays the only option");
});

test("Ship all asks once naming each card; Yes taps in the steward's order", async () => {
  const a = hold(901, { updatedAt: "2026-11-15T10:00:00Z" });
  const b = hold(902, { updatedAt: "2026-11-15T11:00:00Z", sha: "c" });
  const held = hold(903, { readFirst: true, sha: "d" });
  const listed = [
    [b, true],
    [held, false],
    [a, true],
  ];
  serveBench([DIGEST, a, b, held, shipAllCheck(listed)]);
  await renderDigest();
  await waitFor(() => assert.equal(shipAll().disabled, false));
  assert.equal(shipAll().textContent, "Ship all 2", "not the read-first card");
  assert.ok(
    screen.getByText(
      /^1 more is read first \(lane:hold, money, sign-in or database\), so it ships from Give me details\.$/,
    ),
  );

  await act(async () => fireEvent.click(shipAll()));
  const confirm = screen.getByTestId("bench-ship-all-confirm");
  assert.match(confirm.textContent, /^Ship these 2\?/);
  assert.deepEqual(
    [...confirm.querySelectorAll("li")].map((li) => li.textContent),
    [b, a].map((c) => `${c.title} · risk medium, undo easy`),
  );
  await click("Cancel");
  assert.equal(screen.queryByTestId("bench-ship-all-confirm"), null);
  assert.deepEqual(answerCalls(), []);

  await act(async () => fireEvent.click(shipAll()));
  await click("Yes, ship 2");
  await waitFor(() => screen.getByText(/^Recorded Ship it on 2 cards at /));
  assert.deepEqual(
    answerCalls(),
    [b, a].map((c) => ({
      itemId: c.id,
      cardEventId: c.cardEventId,
      option: 0,
    })),
  );
  assert.ok(screen.getByText(/To take one back, click its Ship it again\./));
});

test("Ship all stops at the first failure and names the card", async () => {
  const a = hold(901);
  const b = hold(902, { sha: "c" });
  const listed = [
    [a, true],
    [b, true],
  ];
  serveBench([DIGEST, a, b, shipAllCheck(listed)], { fail: a.id });
  await renderDigest();
  await waitFor(() => assert.equal(shipAll().disabled, false));
  await act(async () => fireEvent.click(shipAll()));
  await click("Yes, ship 2");
  await waitFor(() => screen.getByRole("alert"));
  assert.equal(
    screen.getByRole("alert").textContent,
    `Stopped at 1 of 2: ${a.title}: couldn't save: boom The rest were not tapped.`,
  );
  assert.equal(answerCalls().length, 1);
});

test("Ship all reads the Bench again before each tap: a card he answered meanwhile is not overwritten", async () => {
  const a = hold(901);
  const b = hold(902, { sha: "c" });
  const listed = [
    [a, true],
    [b, true],
  ];
  // While 901 records, he clicks Keep holding on 902 (or taps it on the phone).
  const keep = (items) =>
    Object.assign(
      items.find((i) => i.id === b.id),
      { recorded: 2, answer: { ...ANSWER, option: 2 } },
    );
  serveBench([DIGEST, a, b, shipAllCheck(listed)], { onAnswer: keep });
  await renderDigest();
  await waitFor(() => assert.equal(shipAll().disabled, false));
  await act(async () => fireEvent.click(shipAll()));
  await click("Yes, ship 2");
  await waitFor(() => screen.getByRole("alert"));
  assert.equal(
    screen.getByRole("alert").textContent,
    `Stopped at 2 of 2: ${b.title}: not tapped. You answered or wrote on it meanwhile, or the steward's check no longer clears it.`,
  );
  assert.deepEqual(
    answerCalls().map((c) => c.itemId),
    [a.id],
  );
});

test("a conflict the check names keeps Ship all off; other cards have none", async () => {
  const a = hold(901);
  const why = "reset PR 901 conflicts with main at cccccccccccc (2 files).";
  serveBench([
    DIGEST,
    a,
    shipAllCheck([], { digest: "not clear", held: [[a, why]] }),
  ]);
  await act(async () => {
    render(wrap(benchCard({ card: DIGEST, onOther: () => {} })));
    render(wrap(benchCard({ card: a })));
  });
  await waitFor(() => screen.getByTestId("bench-ship-all-reason"));
  const reason = screen.getByTestId("bench-ship-all-reason").textContent;
  assert.ok(reason.startsWith(`${why} It checks again by `), reason);
  assert.equal(screen.getAllByRole("button", { name: /^Ship all/ }).length, 1);
});

test("Give me details shows every waiting card, read first included, the bar below them, and what is left out", async () => {
  const a = hold(901);
  const held = hold(903, { readFirst: true, sha: "c" });
  const replied = hold(904, { reply: REPLY, sha: "d" });
  const red = hold(905, { sha: "f" });
  const listed = [
    [held, false],
    [a, true],
  ];
  const why = "reset PR 905 has red CI on the commit its card names.";
  serveBench([
    DIGEST,
    a,
    held,
    replied,
    red,
    shipAllCheck(listed, { held: [[red, why]] }),
  ]);
  const message = {
    id: DIGEST.cardEventId,
    kind: 9,
    signerPubkey: WRITER,
    tags: [],
  };
  const props = { channelId: CHANNEL, message, viewerPubkey: OWNER };
  // The thread head (no Open thread) and the block under it: one Ship all.
  await act(async () => {
    render(wrap(benchCard({ card: DIGEST })));
    render(wrap(createElement(BenchShipAllDetails, props)));
  });
  await waitFor(() => screen.getByText("Waiting on your tap (4)"));
  await waitFor(() => assert.equal(shipAll().disabled, false));
  assert.equal(shipAll().textContent, "Ship all 2");
  const block = screen.getByTestId("bench-ship-all-thread");
  const cards = [...block.querySelectorAll("[data-testid='bench-card']")];
  const titles = cards.map(
    (c) => c.querySelector("p.font-semibold").textContent,
  );
  assert.deepEqual(titles, [held.title, a.title, red.title, replied.title]);
  // Below the last card it ships, above what it leaves out.
  const bar = screen.getByTestId("bench-ship-all-details");
  const after = (x, y) =>
    Boolean(
      x.compareDocumentPosition(y) &
        dom.window.Node.DOCUMENT_POSITION_FOLLOWING,
    );
  assert.ok(after(cards[1], bar) && after(bar, cards[2]));
  assert.deepEqual(
    screen
      .getAllByTestId("bench-ship-all-left-reason")
      .map((p) => p.textContent),
    [why, "You wrote on its card: answer it there."],
  );
  assert.ok(screen.getByText(/^Typing in this thread ships nothing/));
});
