import test from "node:test";
import assert from "node:assert/strict";
import { selectionFor, selectionPayload, selected, inlineAt, pendingComments, sessionTarget, fileStats, pathParts, commentStatus, commentLocation, reviewSummary, sendHint, visibleComments, unreadItems, snapshotFailure, diffReaderEntries, splitRows, contextGaps, reviewTargetReady, reviewTotals, editorLine, editorArgs, rangeText, entryText, dragSide, searchMatches, fullPreferences, shortRelativeDate, expandTabs } from "../mods/annotator/review.js";

test("fullPreferences accepts commit mode and migrates legacy last_commit", () => {
  assert.equal(fullPreferences({ mode: "commit" }).mode, "commit");
  assert.equal(fullPreferences({ mode: "last_commit" }).mode, "commit");
  assert.equal(fullPreferences({ mode: "unknown" }).mode, "branch");
  assert.equal(shortRelativeDate("17 minutes ago"), "17m");
  assert.equal(shortRelativeDate("5 hours ago"), "5h");
  assert.equal(shortRelativeDate("2 days ago"), "2d");
  assert.equal(shortRelativeDate("3 weeks ago"), "3w");
  assert.equal(shortRelativeDate("4 months ago"), "4mo");
  assert.equal(shortRelativeDate("1 year ago"), "1y");
  assert.equal(shortRelativeDate("custom"), "custom");
});

test("diff search matches either side, ignoring case, and skips headers", () => {
  const entries = [{ row: { kind: "hunk", text: "@@ fee @@" } }, { row: { kind: "delete", old: 2, text: "Fee / 10" } },
    { comments: [] }, { row: { kind: "change", old: { text: "a" }, new: { text: "new fee" } } }, { gap: "↕" }];
  assert.deepEqual(searchMatches(entries, "FEE"), [1, 3]);
  assert.deepEqual(searchMatches(entries, "  "), []);
});

test("drag copy covers rows in either direction and skips headers and notes", () => {
  const entries = [{ row: { kind: "hunk", text: "@@" } }, { row: { kind: "context", old: 1, new: 1, text: "a" } },
    { comments: [] }, { row: { kind: "add", new: 2, text: "  b" } }];
  const lines = entries.map(e => entryText(e));
  assert.equal(rangeText(lines, 3, 0), "a\n  b");
  const pair = { kind: "change", old: { text: "old" }, new: { text: "new" } };
  assert.equal(entryText({ row: pair }, "old"), "old");
  assert.equal(dragSide({ local_position: { x: 10 }, bounds: { width: 100 } }), "old");
  assert.equal(dragSide({}), "new");
});

test("VS Code opens the selected or first changed line, remotely through Remote-SSH", () => {
  const file = { rows: [{ kind: "hunk" }, { kind: "context", old: 4, new: 4 }, { kind: "add", new: 5 }] };
  assert.equal(editorLine(file, null), 5);
  assert.equal(editorLine(file, { side: "new", start: 9, end: 12 }), 9);
  assert.equal(editorLine(file, { side: "old", start: 2, end: 2 }), 5);
  assert.equal(editorLine({ rows: [] }, null), 1);
  assert.deepEqual(editorArgs("/repo/", "src/a b.rs", 5), ["/repo/", "-g", "/repo/src/a b.rs:5"]);
  assert.deepEqual(editorArgs("/home/j/repo", "x.rs", 2, "manjaro"),
    ["--remote", "ssh-remote+manjaro", "/home/j/repo", "-g", "/home/j/repo/x.rs:2"]);
});

test("review totals use Git's counts and fall back to loaded rows", () => {
  const files = [
    { path: "a", added: 10, removed: 2, rows: [] },
    { path: "b", added: null, removed: null, rows: [{ kind: "add" }, { kind: "delete" }, { kind: "context" }] },
    { path: "c", added: 5, removed: 0, rows: [{ kind: "add" }] },
    { path: "draft", rows: [], draftOnly: true },
  ];
  assert.deepEqual(fileStats(files[2]), { added: 5, removed: 0 }, "a context-limited preview never undercounts");
  assert.deepEqual(reviewTotals(files), { added: 16, removed: 3 });
  assert.deepEqual(reviewTotals([]), { added: 0, removed: 0 });
});

test("inline context controls cover leading, middle and trailing gaps without changing rows", () => {
  const rows = [
    { kind: "hunk", text: "@@ -10,4 +10,4 @@" },
    { kind: "add", new: 10, text: "changed" },
    ...[11, 12, 13].map(n => ({ kind: "context", old: n, new: n, text: "same" })),
    { kind: "hunk", text: "@@ -30,4 +30,4 @@" },
    { kind: "delete", old: 30, text: "old" },
    { kind: "add", new: 30, text: "new" },
    ...[31, 32, 33].map(n => ({ kind: "context", old: n, new: n, text: "same" })),
  ];
  const before = JSON.stringify(rows), gaps = contextGaps(rows, 3);
  assert.deepEqual([...gaps.keys()], [0, 5, rows.length]);
  assert.match(gaps.get(0), /9 hidden/);
  assert.match(gaps.get(5), /16 hidden/);
  assert.equal(JSON.stringify(rows), before);
  assert.equal(contextGaps(rows, 1000000).size, 0);
  assert.equal(contextGaps([], 3).size, 0);
  assert.equal(contextGaps([{ kind: "hunk", text: "@@ -0,0 +1,2 @@" }, { kind: "add", text: "new" }], 3).size, 0);
});

test("ordinary folders are a distinct empty-checkout state, including remote diagnostics", () => {
  const diagnostic = "fatal: not a git repository (or any of the parent directories): .git";
  for (const error of [
    `Git command failed (128): ${diagnostic}`,
    `Command failed (128): ${diagnostic}`,
    `Git command failed (1): ${JSON.stringify({ error: { kind: "command_failed", message: diagnostic } })}`,
  ]) assert.equal(snapshotFailure(error, "manjaro").kind, "not-repository");
});

test("permission, corrupt-repository, and connectivity failures never masquerade as empty folders", () => {
  for (const error of [
    "fatal: detected dubious ownership in repository at '/checkout'",
    "fatal: unable to read tree: deadbeef",
    "fatal: cannot change to '/checkout': Permission denied",
    "fatal: bad object HEAD",
  ]) assert.equal(snapshotFailure(error).kind, "error");
  assert.equal(snapshotFailure("Connection timed out", "manjaro").kind, "offline");
});

test("resolved visibility composes with unread filtering without changing saved notes or eligibility", () => {
  const items = [
    { id: "open", resolved: false, read: false },
    { id: "closed", resolved: true, read: false },
    { id: "read", resolved: false, read: true },
    { id: "legacy" },
  ];
  assert.deepEqual(visibleComments(items).map(c => c.id), ["open", "read", "legacy"]);
  assert.deepEqual(unreadItems(visibleComments(items), true).map(c => c.id), ["open", "legacy"]);
  assert.equal(visibleComments(items, true), items);
  assert.equal(items.length, 4);
  assert.equal(pendingComments(items).some(c => c.id === "closed"), false);
});

test("line selection supports either side and Shift-click ranges", () => {
  const first = selectionFor(null, { old: 2, new: 3 });
  assert.deepEqual(selectionPayload(first), { side: "new", start: 3, end: 3 });
  const extended = selectionFor(first, { new: 7 }, true);
  assert.deepEqual(selectionPayload(extended), { side: "new", start: 3, end: 7 });
  assert.equal(selected({ new: 4 }, extended), true);
  assert.equal(selected({ old: 4 }, extended), false);
  assert.deepEqual(selectionPayload(selectionFor(extended, { old: 5 }, true)), { side: "old", start: 5, end: 5 });
  assert.equal(selectionFor(first, { kind: "hunk" }), first);
});

test("session routing follows the focused chat and survives composer focus", () => {
  const list = [
    { address: "t7", pane: "p7", space: "s", tab: "a", status: "idle" },
    { address: "t8", pane: "p8", space: "s", tab: "a", status: "working" },
    { address: "t9", pane: "p9", space: "s", tab: "b", status: "idle" },
  ];
  const ctx = { scope: { machine: null }, space: "s", tab: "a" };
  assert.equal(sessionTarget(list, ctx, { terminal: "t7" }).address, "t7");
  assert.equal(sessionTarget(list, ctx, {}, "t8").address, "t8");
  assert.equal(sessionTarget(list, ctx, {}), null); // No guessing between two chats.
  assert.equal(sessionTarget(list, ctx, { terminal: "t9" }), null); // No cross-tab send.
  assert.equal(sessionTarget(list, { ...ctx, tab: "b" }, {}).address, "t9");
});

test("same-numbered local and remote terminals are never interchangeable", () => {
  const list = [
    { address: "t7", space: "s", tab: "a" },
    { address: "server/t7", space: "s", tab: "a" },
  ];
  const ctx = { scope: { machine: "server" }, space: "s", tab: "a" };
  assert.equal(sessionTarget(list, ctx, { terminal: "t7" }).address, "server/t7");
  assert.equal(sessionTarget(list, { ...ctx, tab: "missing" }, {}), null);
});

test("comments attach to the correct diff side and only current notes export", () => {
  const note = { position: { side: "old", end: 3 }, stale: false, resolved: false, delivery: null };
  assert.equal(inlineAt(note, { old: 3, new: null }), true);
  assert.equal(inlineAt(note, { new: 3 }), false);
  assert.equal(inlineAt({ ...note, stale: true }, { old: 3 }), false);
  assert.equal(pendingComments([note, { ...note, resolved: true }, { ...note, delivery: "uncertain" }, { ...note, stale: true }]).length, 1);
});

test("confirmed sends hide with resolved history; uncertain and failed delivery stay visible", () => {
  const items = [
    { id: "ready", resolved: false, delivery: null },
    { id: "sent", resolved: false, delivery: "sent" },
    { id: "uncertain", resolved: false, delivery: "uncertain" },
    { id: "resolved", resolved: true, delivery: null },
  ];
  assert.deepEqual(visibleComments(items).map(c => c.id), ["ready", "uncertain"]);
  assert.equal(visibleComments(items, true), items);
  assert.deepEqual(pendingComments(items).map(c => c.id), ["ready"]);
  assert.equal(items[1].resolved, false, "hiding does not claim the feedback was fixed");
});

for (const split of [false, true]) test(`${split ? "split" : "unified"} reader keeps stable native slots across comment changes`, () => {
  const source = [{ kind: "delete", old: 2, new: null, text: "old" }, { kind: "add", old: null, new: 2, text: "new" }];
  const rows = split ? splitRows(source) : source;
  const comments = [
    { id: "file", position: null },
    { id: "old", position: { side: "old", start: 2, end: 2 } },
    { id: "new", position: { side: "new", start: 2, end: 2 } },
    { id: "same-line", position: { side: "new", start: 2, end: 2 } },
    { id: "stale", stale: true, position: null },
  ];
  const keys = items => diffReaderEntries(rows, items, split).map(entry => entry.key);
  assert.deepEqual(keys([]), keys(comments));
  assert.deepEqual(keys(comments), keys(comments.slice(1)), "deleting a note cannot splice the source list");
  const entries = diffReaderEntries(rows, comments, split);
  assert.deepEqual(entries.flatMap(entry => entry.comments ?? []).map(c => c.id), comments.map(c => c.id));
  assert.equal(entries.length, 2 * rows.length + 1);
});

test("presentation separates ready, outdated, sent and resolved comments", () => {
  const ready = { resolved: false, stale: false, delivery: null };
  const outdated = { ...ready, stale: true };
  const sent = { ...ready, delivery: "sent" };
  const resolved = { ...outdated, resolved: true };
  assert.deepEqual(reviewSummary([ready, outdated, sent, resolved]), { total: 4, ready: 1, outdated: 1, sent: 1 });
  assert.equal(commentStatus(ready).label, "Ready to send");
  assert.equal(commentStatus(outdated).label, "Outdated");
  assert.equal(commentStatus(sent).label, "Sent");
  assert.equal(commentStatus(resolved).label, "Resolved");
  assert.equal(commentStatus({ ...ready, delivery: "uncertain" }).label, "Check delivery");
  assert.match(sendHint([outdated], { status: "idle" }, false), /outdated.*excluded/);
  assert.match(sendHint([ready], { status: "working" }, false), /Send review while the source is working/);
  assert.match(sendHint([ready], { status: "blocked" }, false), /Answer its prompt/);
  assert.match(sendHint([ready], { status: "done" }, false), /submits with Enter/, "Claude Code rests in done, not idle");
  assert.equal(reviewTargetReady({ status: "done" }), true);
  assert.equal(reviewTargetReady({ status: "blocked" }), false);
  assert.match(sendHint([ready], { status: "idle" }, true), /Save your draft/);
});

test("file statistics and comment locations make anchors legible", () => {
  assert.deepEqual(pathParts("src/jobs/test.rs"), { name: "test.rs", folder: "src/jobs" });
  assert.deepEqual(fileStats({ rows: [{ kind: "add" }, { kind: "delete" }, { kind: "context" }] }), { added: 1, removed: 1 });
  assert.equal(commentLocation({ position: { side: "new", start: 2, end: 4 } }), "L2–4");
  assert.equal(commentLocation({ stale: true, anchor: { lines: { selection: { side: "old", start: 3, end: 3 } } } }), "Was old L3");
  assert.equal(commentLocation({ position: null }), "File comment");
});

test("tabs expand to the same columns across syntax tokens", () => {
  assert.deepEqual(expandTabs([{ text: "\tab", kind: "plain" }, { text: "\tc", kind: "string" }]),
    [{ text: "    ab", kind: "plain" }, { text: "  c", kind: "string" }]);
});
