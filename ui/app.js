"use strict";

const $ = (id) => document.getElementById(id);

/** Makes an element. Text always goes in as text, never as HTML. */
function h(tag, props = {}, ...children) {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (value === undefined || value === null || value === false) continue;
    if (key.startsWith("on")) el.addEventListener(key.slice(2), value);
    else if (key in el && typeof value !== "string") el[key] = value;
    else el.setAttribute(key === "className" ? "class" : key, value === true ? "" : value);
  }
  el.append(...children.filter((c) => c !== null && c !== undefined && c !== false));
  return el;
}

// ---- the key -------------------------------------------------------------

let key = sessionStorage.getItem("key");

/** The address carries a code that works once. It is swapped for the key. */
async function enter() {
  const code = new URLSearchParams(location.hash.slice(1)).get("code");
  if (!code) return;
  history.replaceState(null, "", "/");
  const response = await fetch("/local/enter", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code }),
  });
  if (!response.ok) return;
  key = (await response.json()).key;
  sessionStorage.setItem("key", key);
}

async function call(method, path, body, signal) {
  const response = await fetch(path, {
    method,
    signal,
    headers: {
      Authorization: `Bearer ${key}`,
      ...(body ? { "Content-Type": "application/json" } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
  });
  if (response.status === 401) {
    sessionStorage.removeItem("key");
    lock();
  }
  if (!response.ok) {
    const problem = await response.json().catch(() => ({}));
    throw new Error(problem.error || `The hub answered with error ${response.status}`);
  }
  return response;
}
const getJson = async (path) => (await call("GET", path)).json();
const postJson = async (path, body = {}) => (await call("POST", path, body)).json();

function lock() {
  $("app").hidden = true;
  $("locked").hidden = false;
}

// ---- what is known -------------------------------------------------------

let state = { rooms: [], chats: [], agents: [], apps: [], busy: [], pipelines: [], runs: {}, human: "Human" };
let info = {};
/** A room's name, the id of a chat, or "new:claude" for a chat that starts with the next message. */
let room = localStorage.getItem("room") || "";
/** AI -> its chats from its own app, newest first, or what went wrong */
const past = new Map();
/** chat -> what was said in the AI's own app */
const earlier = new Map();
/** AIs of which the whole list is shown */
const expanded = new Set();
/** room -> messages, for rooms that have been opened */
const history_ = new Map();
/** "room agent" -> what an AI has written so far */
const live = new Map();
/** room -> what is being fetched for it right now */
const loading = new Map();
/** room -> newest message id that was counted as unread */
const counted = {};
/** hub and room -> newest message id that was on screen */
const seen = JSON.parse(localStorage.getItem("seen") || "{}");
const unread = {};
/** AIs that are switched off for the next message */
const muted = new Set(JSON.parse(localStorage.getItem("muted") || "[]"));

// Another computer has rooms with the same names and its own numbering.
const seenKey = (r) => `${info.hub || "own"} ${r}`;
const liveKey = (r, agent) => `${r} ${agent}`;
const agentOf = (id) => state.agents.find((a) => a.id === id);
const chatOf = (r) => state.chats.find((c) => c.id === r);
const draftOf = (r) => (r.startsWith("new:") ? r.slice(4) : undefined);
/** The one AI of a chat. Undefined for a room. */
const partner = (r) => chatOf(r)?.agent || draftOf(r);
const labelOf = (id) => agentOf(id)?.label || id;
const exists = (r) =>
  state.rooms.includes(r) || Boolean(chatOf(r)) || (!state.guest && enabled().some((a) => a.id === draftOf(r)));
const firstRoom = () => (state.guest || !enabled().length ? "main" : `new:${enabled()[0].id}`);
const enabled = () => state.agents.filter((a) => a.enabled);
const tone = (id) => {
  const kind = agentOf(id)?.kind;
  return kind === "claude" || kind === "chatgpt" ? kind : "other";
};

// ---- Markdown, only as much as chats need ---------------------------------

/** Deeper than this, or longer, is not something a person wrote to be read. */
const MAX_DEPTH = 12;
const MAX_LINE = 20000;

function inline(text, depth = 0) {
  if (depth > MAX_DEPTH || text.length > MAX_LINE) return [text];
  const out = [];
  const pattern =
    /(`+)([\s\S]+?)\1|\*\*([\s\S]+?)\*\*|\*(?=\S)([^*\n]*?\S)\*|\[([^\]\n]{1,500})\]\((https?:\/\/[^\s)]+)\)|(https?:\/\/[^\s<>"')\]]*[^\s<>"')\].,;:!?])/g;
  let at = 0;
  for (const m of text.matchAll(pattern)) {
    if (m.index > at) out.push(text.slice(at, m.index));
    if (m[2] !== undefined) out.push(h("code", {}, m[2].trim() || m[2]));
    else if (m[3] !== undefined) out.push(h("strong", {}, ...inline(m[3], depth + 1)));
    else if (m[4] !== undefined) out.push(h("em", {}, ...inline(m[4], depth + 1)));
    else {
      const url = m[6] || m[7];
      out.push(h("a", { href: url, target: "_blank", rel: "noopener noreferrer", title: url }, m[5] || url));
    }
    at = m.index + m[0].length;
  }
  if (at < text.length) out.push(text.slice(at));
  return out;
}

const isSeparator = (line = "") =>
  line.length < 1000 && line.includes("|") && line.includes("-") && /^[\s:|-]+$/.test(line);

/** What to show for a message. No text may ever stop the page from working. */
function body(text) {
  try {
    return markdown(text);
  } catch {
    return [h("p", {}, text)];
  }
}

function markdown(text, depth = 0) {
  if (depth > MAX_DEPTH) return [text];
  const out = [];
  const lines = text.replace(/\r/g, "").split("\n");
  const cells = (line) =>
    line.trim().replace(/^\||\|$/g, "").split("|").map((c) => c.trim());
  const starts = /^(\s*(```|~~~)|#{1,6}\s|\s*([-*+]|\d+[.)])\s|>)/;
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const fence = line.match(/^\s*(`{3,}(?!.*`)|~{3,})/);
    if (fence) {
      const code = [];
      i++;
      while (i < lines.length && !lines[i].trim().startsWith(fence[1])) code.push(lines[i++]);
      i++;
      out.push(h("pre", { tabindex: "0" }, h("code", {}, code.join("\n"))));
      continue;
    }
    if (!line.trim()) {
      i++;
      continue;
    }
    const heading = line.match(/^(#{1,6})\s+(.*)/);
    if (heading) {
      out.push(h(`h${Math.min(5, heading[1].length + 2)}`, {}, ...inline(heading[2])));
      i++;
      continue;
    }
    if (line.startsWith(">")) {
      const quote = [];
      while (i < lines.length && lines[i].startsWith(">")) quote.push(lines[i++].replace(/^>\s?/, ""));
      out.push(h("blockquote", {}, ...markdown(quote.join("\n"), depth + 1)));
      continue;
    }
    if (line.includes("|") && isSeparator(lines[i + 1])) {
      const head = cells(line);
      const rows = [];
      i += 2;
      while (i < lines.length && lines[i].includes("|")) rows.push(cells(lines[i++]));
      out.push(
        h("div", { className: "scroll", tabindex: "0" },
          h("table", {},
            h("thead", {}, h("tr", {}, ...head.map((c) => h("th", {}, ...inline(c))))),
            h("tbody", {}, ...rows.map((r) => h("tr", {}, ...r.map((c) => h("td", {}, ...inline(c))))))))
      );
      continue;
    }
    const item = line.match(/^(\s*)([-*+]|\d+[.)])\s+/);
    if (item) {
      const indent = item[1].length;
      const ordered = /\d/.test(item[2]);
      const list = h(ordered ? "ol" : "ul", ordered ? { start: String(parseInt(item[2], 10)) } : {});
      while (i < lines.length) {
        const m = lines[i].match(/^(\s*)([-*+]|\d+[.)])\s+(.*)/);
        if (!m || m[1].length !== indent || /\d/.test(m[2]) !== ordered) break;
        const inner = [m[3]];
        const width = m[1].length + m[2].length + 1;
        i++;
        // Deeper lines belong to this item.
        while (i < lines.length) {
          const deeper = lines[i].match(/^\s*/)[0].length > indent;
          const gap = !lines[i].trim() && (lines[i + 1] || "").match(/^\s*/)[0].length > indent;
          if (!(lines[i].trim() && deeper) && !gap) break;
          inner.push(lines[i].slice(Math.min(width, lines[i].match(/^\s*/)[0].length)));
          i++;
        }
        const parts = inner.length > 1 ? markdown(inner.join("\n"), depth + 1) : inline(m[3]);
        list.append(h("li", {}, ...parts));
        while (i + 1 < lines.length && !lines[i].trim() && /^(\s*)([-*+]|\d+[.)])\s/.test(lines[i + 1])) i++;
      }
      out.push(list);
      continue;
    }
    const paragraph = [line];
    i++;
    const table = (n) => lines[n].includes("|") && isSeparator(lines[n + 1]);
    while (i < lines.length && lines[i].trim() && !starts.test(lines[i]) && !table(i)) paragraph.push(lines[i++]);
    const p = h("p", {});
    paragraph.forEach((l, n) => p.append(...(n ? [h("br")] : []), ...inline(l)));
    out.push(p);
  }
  return out;
}

// ---- drawing -------------------------------------------------------------

const time = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit" });
const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });

function when(ts) {
  const date = new Date(ts);
  const today = date.toDateString() === new Date().toDateString();
  return today ? time.format(date) : `${day.format(date)}, ${time.format(date)}`;
}

function drawMessage(m) {
  const other = m.chat && chatOf(m.chat);
  const link = (text) => h("button", { type: "button", className: "link", onclick: () => openRoom(m.chat).catch(showProblem) }, text);
  if (m.kind === "system") {
    if (m.step) {
      return h("div", { className: "system" },
        h("strong", {}, `Step ${m.step.step} of ${m.step.of}, ${m.to.map(labelOf).join(", ")}`),
        h("div", { className: "body" }, ...body(m.text)));
    }
    return h("p", { className: "system" }, m.text, other && " ", other && link("Open that chat"));
  }
  const person = m.kind === "human";
  const label = m.via === "hub" ? labelOf(m.from) : m.from;
  const to = (m.to || []).map((id) => agentOf(id)?.label || id).join(", ");
  const step = m.step && `step ${m.step.step} of ${m.step.of}`;
  const notes = [to && `to ${to}`, m.via === "mcp" && !m.chat && "from its own app", step, when(m.ts)];
  return h("article", { className: `message ${person ? "person" : m.via === "hub" ? tone(m.from) : "other"}` },
    h("header", {},
      h("span", { className: "who" }, other ? link(label) : label),
      h("span", { className: "note" }, notes.filter(Boolean).join(" · ")),
      m.via === "hub" && passOnButton(label, m.text)),
    h("div", { className: "body" }, ...body(m.text)));
}

function passOnButton(label, text) {
  if (state.guest) return null;
  return h("button", { type: "button", className: "pass-on", onclick: () => passOnDialog(label, text) }, "Pass on");
}

/** One message from the AI's own app. */
function drawLine(chat, l) {
  const label = l.person ? state.human : l.from || labelOf(chat.agent);
  return h("article", { className: `message ${l.person ? "person" : l.from ? "other" : tone(chat.agent)}` },
    h("header", {},
      h("span", { className: "who" }, label),
      l.ts && h("span", { className: "note" }, when(l.ts)),
      !l.person && !l.from && passOnButton(label, l.text)),
    h("div", { className: "body" }, ...body(l.text)));
}

/**
 * Everything in a chat, oldest first. Each piece has a key that stays the same,
 * a stamp that changes when it has to be drawn again, and a way to draw it.
 */
function piecesOf(chat, messages) {
  const own = (m) => ({ key: `m${m.id}`, ts: m.ts, draw: () => drawMessage(m) });
  // Once the original is gone, only what was said here is left.
  const old = chat?.past && earlier.get(chat.id);
  if (!old) return messages.map(own);
  const label = labelOf(chat.agent);
  const say = (text, className = "system") => ({ key: text, ts: 0, draw: () => h("p", { className }, text) });
  if (old.loading) return [say("Loading the chat"), ...messages.map(own)];
  if (old.problem) return [say(`The chat in the ${label} app cannot be shown: ${old.problem}`), ...messages.map(own)];

  // Their order is always right, also where a time is missing.
  let time = 0;
  const lines = old.lines.map((l) => {
    const known = l.ts ? new Date(l.ts).getTime() : NaN;
    time = Math.max(time, known || 0);
    return { ts: time, known, line: l };
  });
  const cut = old.cut ? [say(`Only the newest part is shown. ${label} still knows all of it.`)] : [];
  // An answer comes in pieces, with work in between that is not shown.
  const join = (pieces) => {
    const out = [];
    for (const piece of pieces) {
      const { line: l } = piece;
      const last = out.at(-1);
      if (l && !l.person && !l.from && last?.line && !last.line.person && !last.line.from) {
        const whole = { ...last.line, text: `${last.line.text}\n\n${l.text}` };
        Object.assign(last, { line: whole, stamp: String(whole.text.length), draw: () => drawLine(chat, whole) });
      } else {
        out.push(l ? { ...piece, key: `l${piece.known} ${l.person} ${l.text}`, stamp: String(l.text.length), draw: () => drawLine(chat, l) } : piece);
      }
    }
    return out;
  };
  if (!chat.original) {
    return [...cut, ...join(lines), say(`This is a copy from an earlier version of Partyline. What you write here is not in the ${label} app.`, "divider"), ...messages.map(own)];
  }

  // The hub posts an answer when it is in the original, so from the next look
  // on, that one shows both the message and the answer.
  const done = new Set(messages.filter((m) => m.via === "hub" && m.kind === "ai" && m.ts < old.checked).flatMap((m) => [m.id, m.reply_to]));
  // A message that has no answer yet is there as soon as the app has taken it.
  const used = new Set();
  const isThere = (m) => {
    if (m.kind === "system") return false;
    const text = m.text.trim();
    if (m.via === "hub") {
      const asked = messages.find((q) => q.id === m.reply_to)?.ts ?? m.ts;
      return done.has(m.id) || lines.some(({ line: l, ts }) => !l.person && !l.from && ts >= asked - 1000 && text.endsWith(l.text));
    }
    const n = lines.findIndex(({ line: l, known }, n) =>
      !used.has(n) && l.text === text && (m.kind === "human" ? l.person : l.from) && !(known < m.ts - 5000));
    if (n >= 0) used.add(n);
    return n >= 0 || done.has(m.id);
  };
  const start = lines[0]?.ts || 0;
  const rest = messages.filter((m) => m.ts >= start && !isThere(m)).map(own);
  return [...cut, ...join([...lines, ...rest].sort((a, b) => a.ts - b.ts))];
}

/** What an AI is writing, without what the original chat shows already. */
function unwritten(agent) {
  const text = live.get(liveKey(room, agent)) || "";
  const chat = chatOf(room);
  const last = chat?.original && earlier.get(room)?.lines?.at(-1);
  if (!last || last.person || last.from) return text;
  const end = last.text.split("\n\n").at(-1);
  const at = text.lastIndexOf(end);
  if (at >= 0) return text.slice(at + end.length).trim();
  // The original can also be a step ahead.
  const newest = text.trim().split("\n\n").at(-1);
  const recent = earlier.get(room).lines.slice(-20);
  return newest && recent.some((l) => !l.person && !l.from && l.text.split("\n\n").includes(newest)) ? "" : text;
}

function drawLive(agent) {
  const text = unwritten(agent);
  return h("article", { className: `message ${tone(agent)}`, "data-live": agent },
    h("header", {},
      h("span", { className: "who" }, agentOf(agent)?.label || agent),
      h("span", { className: "note" }, text ? "writing" : "thinking")),
    h("div", { className: "body typing" }, ...body(text)));
}

function drawEmpty() {
  const own = agentOf(partner(room));
  const addOne = !state.guest && !info.joined
    && h("p", {}, h("button", { className: "secondary", onclick: () => addDialog().catch(showProblem) }, "Add another AI"));
  if (own) {
    // One of the apps that could ask it something.
    const app = enabled().find((a) => a.found && a.kind !== "openai");
    return h("div", { className: "empty" },
      h("h2", {}, `New chat with ${own.label}`),
      own.kind === "openai"
        ? h("p", {}, `Only you and ${own.label} are in it.${app ? ` Your other AIs can ask it something too: write “ask ${own.label} what it thinks” in a chat with ${app.label}.` : ""}`)
        : own.found
        ? h("p", {}, `Only you and ${own.label} are in it. It can still talk to your other AIs and chats: write “ask ${enabled().find((a) => a.id !== own.id)?.label || own.label} what it thinks”, or “ask my chat about the logo what we decided”.`)
        : h("p", {}, `${own.label} was not found on this computer. Install the app and sign in, or switch it off in Settings.`),
      !own.found && addOne);
  }
  const ready = enabled().filter((a) => a.found).map((a) => a.label);
  const missing = enabled().filter((a) => !a.found).map((a) => a.label);
  return h("div", { className: "empty" },
    h("h2", {}, "Say something to the room"),
    ready.length > 0 && h("p", {}, `${ready.join(" and ")} will answer, and can read each other's answers.`),
    missing.length > 0 && h("p", {}, `${missing.join(" and ")} was not found on ${info.joined || "this computer"}. Install the app and sign in, or switch it off in Settings.`),
    ready.length === 0 && addOne);
}

const log = $("log");
const atEnd = () => log.scrollHeight - log.scrollTop - log.clientHeight < 60;
/** Whether the newest message was in view, before anything changed around it. */
let following = true;
function toEnd() {
  log.scrollTop = log.scrollHeight;
  $("to-end").hidden = true;
  following = true;
}

/** Changes the log and keeps the view at the end, if that is where it was. */
function change(edit) {
  const follow = following;
  const isNew = edit();
  if (follow) toEnd();
  else if (isNew !== false) $("to-end").hidden = false;
}

function busyHere() {
  return state.busy.filter((b) => b.room === room).map((b) => b.agent);
}

function drawLog() {
  log.replaceChildren();
  updateLog();
  toEnd();
}

/** Draws only what is different from what is on screen, so that a selection survives. */
function updateLog() {
  const pieces = piecesOf(chatOf(room), history_.get(room) || []);
  // The same words at the same moment are still two messages.
  const count = new Map();
  for (const piece of pieces) {
    const n = (count.get(piece.key) || 0) + 1;
    count.set(piece.key, n);
    if (n > 1) piece.key += ` ${n}`;
  }
  const keys = new Set(pieces.map((piece) => piece.key));
  // What the person is reading stays where it is.
  const inView = (e) => keys.has(e.dataset.piece) && e.offsetTop + e.offsetHeight > log.scrollTop;
  const mark = [...log.children].find(inView);
  const [reading, before] = [mark?.dataset.piece, mark?.offsetTop];
  for (const e of [...log.children]) {
    if (!keys.has(e.dataset.piece)) e.remove();
  }
  const there = new Map([...log.children].map((e) => [e.dataset.piece, e]));
  let next = log.firstElementChild;
  let isNew = false;
  for (const { key, stamp = "", draw } of pieces) {
    let e = there.get(key);
    if (e && e === next) next = next.nextElementSibling;
    else if (e) log.insertBefore(e, next);
    if (e && e.dataset.stamp === stamp) continue;
    const fresh = draw();
    fresh.dataset.piece = key;
    fresh.dataset.stamp = stamp;
    if (e) e.replaceWith(fresh);
    else log.insertBefore(fresh, next);
    there.set(key, fresh);
    isNew = true;
  }
  log.append(...busyHere().map(drawLive));
  if (!log.childElementCount) log.append(drawEmpty());
  const moved = reading ? there.get(reading).offsetTop - before : 0;
  if (moved) log.scrollTop += moved;
  return isNew;
}

const FEW = 5;

function listButton(target, title, props = {}) {
  const working = state.busy.some((b) => b.room === target);
  return h("button", {
    className: "room",
    "data-key": target,
    title,
    "aria-current": target === room ? "page" : undefined,
    onclick: () => openRoom(target).catch(showProblem),
    ...props,
  },
  h("span", {}, title),
  unread[target] > 0
    ? h("span", { className: "badge", "aria-label": `${unread[target]} new` }, String(unread[target]))
    : working && h("span", { className: "working", role: "img", "aria-label": "writing" }));
}

/** A copy has the same title as its original. */
const nameOf = (c) => (c.title || "New chat") + (c.past && !c.original ? " (copy)" : "");

/** One AI's chats: those that are open here and those in its own app. */
function drawSection(agent) {
  const mine = state.chats.filter((c) => c.agent === agent.id);
  const known = past.get(agent.id);
  const open = new Set(mine.filter((c) => c.original).map((c) => c.past));
  const inApp = new Map((known?.list || []).map((p) => [p.id, p]));
  const items = [
    ...mine.map((c) => ({
      updated: Math.max(c.updated, (c.original && inApp.get(c.past)?.updated) || 0),
      id: c.id,
      title: nameOf(c),
    })),
    ...(known?.list || []).filter((p) => !open.has(p.id)).map((p) => ({ updated: p.updated, title: p.title, past: p })),
  ].sort((a, b) => b.updated - a.updated);
  const all = expanded.has(agent.id) || items.length <= FEW + 1;
  const shown = items.filter((item, n) => all || n < FEW || item.id === room || unread[item.id] > 0);
  const start = `new:${agent.id}`;
  return h("section", { "aria-label": agent.label },
    h("header", {},
      h("h2", { className: tone(agent.id) }, agent.label),
      h("button", {
        className: "add",
        "data-key": `add ${agent.id}`,
        title: `New chat with ${agent.label}`,
        "aria-label": `New chat with ${agent.label}`,
        "aria-current": room === start ? "page" : undefined,
        onclick: () => openRoom(start).catch(showProblem),
      }, "+")),
    ...shown.map((item) => item.past
      ? listButton("", item.title, {
          "aria-current": undefined,
          "data-key": `past ${item.past.id}`,
          title: item.past.folder ? `${item.title}\n${item.past.folder}` : item.title,
          onclick: () => openPast(agent.id, item.past).catch(showProblem),
        })
      : listButton(item.id, item.title)),
    !items.length && h("p", { className: "note" }, known ? "No chats yet" : "Looking for your chats"),
    !all && h("button", { className: "more", "data-key": `more ${agent.id}`, onclick: () => { expanded.add(agent.id); drawRooms(); } }, `Show all ${items.length}`),
    all && items.length > FEW + 1 && h("button", { className: "more", "data-key": `more ${agent.id}`, onclick: () => { expanded.delete(agent.id); drawRooms(); } }, "Show fewer"),
    known?.problem && h("p", { className: "note", title: known.problem }, `The chats in the ${agent.label} app could not be read.`));
}

function drawRooms() {
  const lists = document.querySelector(".lists");
  const focused = lists.contains(document.activeElement) ? document.activeElement.dataset.key : undefined;
  $("sections").replaceChildren(...(state.guest
    ? [h("p", { className: "note" }, `Your own chats are back when you leave ${info.joined || "the other computer"}.`)]
    : enabled().map(drawSection)));
  $("add-ai").hidden = Boolean(state.guest || info.joined);
  $("rooms").replaceChildren(...state.rooms.map((name) => listButton(name, name)));
  // The buttons are new, and whoever uses the keyboard should not notice.
  if (focused) lists.querySelector(`[data-key="${CSS.escape(focused)}"]`)?.focus({ preventScroll: true });
}

/** Opens a chat from the AI's own app. */
async function openPast(agent, item) {
  const chat = await postJson("/api/chats", { agent, past: { id: item.id, title: item.title } });
  if (!chatOf(chat.id)) state.chats.push(chat);
  await openRoom(chat.id);
}

let pastLoaded = 0;
const pastLoading = new Set();
/** Reads the lists of the AIs' own apps, or only those that are not here yet. */
async function loadPast(onlyNew = false) {
  if (state.guest) return;
  if (!onlyNew) pastLoaded = Date.now();
  const wanted = enabled().filter((a) => !pastLoading.has(a.id) && !(onlyNew && past.has(a.id)));
  await Promise.all(wanted.map(async (a) => {
    pastLoading.add(a.id);
    try {
      past.set(a.id, { list: await getJson(`/api/past/${encodeURIComponent(a.id)}`) });
    } catch (problem) {
      past.set(a.id, { list: past.get(a.id)?.list || [], problem: problem.message });
    }
    pastLoading.delete(a.id);
    drawRooms();
  }));
}
// Chats may have been added in the other apps meanwhile.
const loadPastAgain = () => {
  if (key && pastLoaded && !document.hidden && Date.now() - pastLoaded > 60000) loadPast();
};
window.addEventListener("focus", loadPastAgain);
setInterval(loadPastAgain, 10000);

function drawAround() {
  const chat = chatOf(room);
  const own = partner(room);
  $("room-name").textContent = chat ? nameOf(chat) : own ? "New chat" : room;
  $("where").textContent = chat?.original ? `${labelOf(own)}, also in its app` : own ? labelOf(own) : info.joined ? `on ${info.joined}` : "";
  const remove = $("delete-room");
  remove.hidden = Boolean(state.guest) || (own && !chat);
  remove.textContent = chat?.original ? "Close here" : chat?.past ? "Delete copy" : chat ? "Delete chat" : room === "main" ? "Clear room" : "Delete room";

  const chips = enabled();
  $("chips").replaceChildren(
    ...chips.map((a) =>
      h("button", {
        type: "button",
        className: `chip ${tone(a.id)}`,
        "aria-pressed": String(!muted.has(a.id)),
        onclick: () => {
          if (!muted.delete(a.id)) muted.add(a.id);
          localStorage.setItem("muted", JSON.stringify([...muted]));
          drawAround();
        },
      }, a.label))
  );
  const picked = chips.filter((a) => !muted.has(a.id));
  drawMode(picked);
  const pipeline = chosenPipeline();
  $("ask-label").textContent = chips.length ? "Ask" : "No AI is switched on";
  $("ask-label").hidden = Boolean(own || pipeline);
  $("chips").hidden = Boolean(own || pipeline);
  const run = state.runs[room];
  $("text").placeholder = own
    ? `Message ${labelOf(own)}`
    : run?.state === "check"
      ? `Tell ${labelOf(run.steps[run.at].agent)} what to change`
      : pipeline
        ? `What should “${pipeline.name}” work on?`
        : picked.length
          ? `Message ${picked.map((a) => a.label).join(" and ")}`
          : "Leave a note in the room";
  drawRun();
  $("stop").hidden = busyHere().length === 0;

  const apps = state.apps.filter((a) => !a.name.startsWith("terminal"));
  $("apps").replaceChildren(
    ...(apps.length
      ? [h("h2", {}, "Connected apps"), ...apps.map((a) => h("p", {}, `${a.name}, ${ago(a.seen)}`))]
      : [])
  );
}

const chosenPipeline = () =>
  $("mode").hidden || $("mode").disabled ? undefined : state.pipelines.find((p) => $("mode").value === `run ${p.name}`);

/** The choice of what a message in a room sets off. */
function drawMode(picked) {
  const select = $("mode");
  select.hidden = Boolean(partner(room));
  select.disabled = Boolean(state.runs[room]);
  const options = [["", "Everyone answers"]];
  if (picked.length > 1) for (const n of [2, 4, 6, 10]) options.push([`discuss ${n}`, `Discuss, ${n} messages`]);
  for (const p of state.pipelines) options.push([`run ${p.name}`, `Pipeline: ${p.name}`]);
  const now = JSON.stringify(options);
  if (select.dataset.options === now) return;
  const before = select.value;
  select.dataset.options = now;
  select.replaceChildren(...options.map(([value, text]) => h("option", { value }, text)));
  select.value = options.some(([value]) => value === before) ? before : "";
}
$("mode").addEventListener("change", () => drawAround());

/** Where the pipeline in this room is, and what the person can do about it. */
function drawRun() {
  const bar = $("run");
  const run = state.runs[room];
  bar.hidden = !run;
  if (!run) return bar.replaceChildren();
  const ai = labelOf(run.steps[run.at].agent);
  const last = run.at + 1 === run.steps.length;
  const words = {
    working: `${ai} is working on step ${run.at + 1} of ${run.steps.length}.`,
    check: `Step ${run.at + 1} of ${run.steps.length} is ready for you to check. Write below what ${ai} should change, or ${last ? "finish" : "continue"}.`,
    failed: `Step ${run.at + 1} of ${run.steps.length} did not finish.`,
  };
  const go = (label) => action(label, "primary", async () => {
    await postJson("/api/continue", { room, after: run.after });
  });
  bar.replaceChildren(
    h("strong", {}, run.name),
    h("ol", {}, ...run.steps.map((step, n) =>
      h("li", {
        className: n < run.at ? "done" : n === run.at ? "now" : "",
        title: step.task,
        "aria-current": n === run.at ? "step" : undefined,
      }, labelOf(step.agent)))),
    h("p", {}, words[run.state]),
    h("div", { className: "row" },
      run.state === "check" && go(last ? "Finish" : "Continue"),
      run.state === "failed" && go("Try again"),
      run.state !== "working" && action("Stop pipeline", "secondary", () => postJson("/api/stop", { room }))));
}

function ago(seconds) {
  if (seconds < 90) return "active now";
  if (seconds < 5400) return `${Math.round(seconds / 60)} min ago`;
  return `${Math.round(seconds / 3600)} h ago`;
}

function markSeen() {
  const last = (history_.get(room) || []).at(-1);
  if (last && !draftOf(room)) seen[seenKey(room)] = last.id;
  unread[room] = 0;
  localStorage.setItem("seen", JSON.stringify(seen));
}

// ---- loading -------------------------------------------------------------

async function loadState() {
  // The second one last: this one can take seconds, and what the hub reports
  // in the meantime must not be undone by an older picture.
  const newInfo = await getJson("/local/info");
  state = await getJson("/api/state");
  info = newInfo;
  state.chats ||= [];
  state.pipelines ||= [];
  state.runs ||= {};
  loadPast(true);
  if (!exists(room)) {
    await openRoom(firstRoom());
    return;
  }
  drawRooms();
  drawAround();
  // The original of a chat may be gone.
  if (history_.has(room)) change(updateLog);
}

/** Several changes close together need only one reload. */
let reload;
function loadStateSoon() {
  clearTimeout(reload);
  reload = setTimeout(() => loadState().catch(() => {}), 80);
}

/** Gets a room's messages. Whoever asks meanwhile shares the same request. */
function loadRoom(name) {
  let entry = loading.get(name);
  if (!entry) {
    entry = { late: [] };
    loading.set(name, entry);
    entry.done = getJson(`/api/messages?room=${encodeURIComponent(name)}`)
      .then((messages) => {
        // Out of date when everything was thrown away in the meantime.
        if (loading.get(name) !== entry) return;
        const known = new Set(messages.map((m) => m.id));
        history_.set(name, [...messages, ...entry.late.filter((m) => !known.has(m.id))]);
      })
      .finally(() => {
        if (loading.get(name) === entry) loading.delete(name);
      });
  }
  return entry.done;
}

function setRoom(name) {
  room = name;
  localStorage.setItem("room", name);
  drawRooms();
  drawAround();
}

/** Gets what was said in the AI's own app. That can take a while, so nothing waits for it. */
function loadEarlier(name) {
  const chat = chatOf(name);
  const known = earlier.get(name);
  if (!chat?.past || (known && !known.problem)) return;
  const entry = { loading: true };
  const checked = Date.now();
  earlier.set(name, entry);
  getJson(pathOf(chat))
    .catch((problem) => ({ problem: problem.message }))
    .then((old) => {
      if (earlier.get(name) !== entry) return;
      earlier.set(name, { ...old, checked });
      if (room === name && history_.has(name)) drawLog();
    });
}

const pathOf = (chat) => `/api/past/${encodeURIComponent(chat.agent)}/${encodeURIComponent(chat.past)}`;

/** Follows what happens in the AI's own app while the chat is on screen. */
async function followOriginal() {
  const name = room;
  const chat = chatOf(name);
  const known = earlier.get(name);
  if (!key || document.hidden || !chat?.original || !known) return;
  // One that could not be read is tried again now and then.
  if (!known.lines && !(known.problem && Date.now() - known.checked > 20000)) return;
  const checked = Date.now();
  const now = await getJson(`${pathOf(chat)}?version=${encodeURIComponent(known.version || "")}`)
    .catch((problem) => (known.lines ? Promise.reject(problem) : {}));
  if (earlier.get(name) !== known) return;
  earlier.set(name, { ...(now.lines ? now : known), checked });
  if (room === name && history_.has(name)) change(updateLog);
}
(async () => {
  let [name, rest] = [null, 0];
  for (;;) {
    await new Promise((r) => setTimeout(r, 1500));
    if (name === room && Date.now() < rest) continue;
    name = room;
    const start = Date.now();
    // Gone, or the hub is away. Both show elsewhere.
    await followOriginal().catch(() => {});
    // Reading a long chat again and again would keep the computer busy.
    rest = Date.now() + Math.min(5 * (Date.now() - start), 20000);
  }
})();

async function openRoom(name) {
  const before = room;
  setRoom(name);
  setMenu(false);
  if (draftOf(name)) history_.set(name, []);
  loadEarlier(name);
  if (!history_.has(name)) {
    if (before !== name) log.replaceChildren(h("p", { className: "system" }, "Loading"));
    try {
      await loadRoom(name);
    } catch (problem) {
      // Back to the room that can be shown.
      if (room === name && history_.has(before)) {
        setRoom(before);
        drawLog();
      }
      throw problem;
    }
  }
  if (room !== name || !history_.has(name)) return;
  markSeen();
  drawRooms();
  drawAround();
  drawLog();
  if (!dialog.open) $("text").focus();
}

async function countUnread() {
  await Promise.all(
    [...state.rooms, ...state.chats.filter((c) => c.last > (seen[seenKey(c.id)] || 0)).map((c) => c.id)].filter((r) => r !== room).map(async (r) => {
      const after = seen[seenKey(r)] || 0;
      const messages = await getJson(`/api/messages?room=${encodeURIComponent(r)}&after=${after}&limit=99`);
      counted[r] = messages.at(-1)?.id || after;
      unread[r] = messages.length;
    })
  );
  drawRooms();
}

// ---- live events ---------------------------------------------------------

const waiting = new Set();
function drawLiveSoon(agent) {
  // Many small pieces arrive every second. One drawing per frame is enough.
  if (waiting.size === 0) {
    // A hidden window gets no frames, so there is a timer as well.
    let done = false;
    const draw = () => {
      if (done) return;
      done = true;
      const agents = [...waiting];
      waiting.clear();
      for (const a of agents) {
        const old = log.querySelector(`[data-live="${CSS.escape(a)}"]`);
        if (old) change(() => old.replaceWith(drawLive(a)));
      }
    };
    requestAnimationFrame(draw);
    setTimeout(draw, 250);
  }
  waiting.add(agent);
}

const removeLive = (agent) => log.querySelector(`[data-live="${CSS.escape(agent)}"]`)?.remove();

const handlers = {
  async ready() {
    history_.clear();
    loading.clear();
    live.clear();
    // This may be another hub, with its own numbers.
    for (const known of [counted, unread]) for (const r of Object.keys(known)) delete known[r];
    await loadState();
    await openRoom(room);
    loadPast();
    await countUnread();
  },
  changed: loadStateSoon,
  message({ message: m }) {
    if (m.via === "hub") live.delete(liveKey(m.room, m.from));
    const chat = chatOf(m.room);
    if (chat) chat.updated = m.ts;
    const messages = history_.get(m.room);
    if (messages) {
      if (messages.some((known) => known.id === m.id)) return;
      messages.push(m);
    } else {
      loading.get(m.room)?.late.push(m);
    }
    if (m.room !== room) {
      if (m.id <= (counted[m.room] || 0)) return;
      counted[m.room] = m.id;
      unread[m.room] = (unread[m.room] || 0) + 1;
      drawRooms();
      return;
    }
    if (!messages) return;
    change(() => {
      if (m.via === "hub") removeLive(m.from);
      return updateLog();
    });
    markSeen();
    if (chat) drawRooms();
    if (m.via === "window" && !document.hidden) toEnd();
  },
  async cleared({ room: r }) {
    history_.delete(r);
    loading.delete(r);
    delete seen[seenKey(r)];
    unread[r] = 0;
    // When the room itself is gone, the list that comes next says so.
    if (r === room) await openRoom(r);
  },
  run({ room: r, run }) {
    if (run) state.runs[r] = run;
    else delete state.runs[r];
    if (r === room) drawAround();
  },
  delta({ room: r, agent, text }) {
    const k = liveKey(r, agent);
    live.set(k, (live.get(k) || "") + text);
    if (r === room) drawLiveSoon(agent);
  },
  status({ room: r, agent, busy }) {
    state.busy = state.busy.filter((b) => !(b.room === r && b.agent === agent));
    if (busy) state.busy.push({ room: r, agent });
    drawRooms();
    live.delete(liveKey(r, agent));
    if (r !== room) return;
    change(() => {
      removeLive(agent);
      if (busy) {
        log.querySelector(".empty")?.remove();
        log.append(drawLive(agent));
      }
    });
    $("stop").hidden = busyHere().length === 0;
  },
};

async function listen() {
  for (;;) {
    try {
      const response = await call("GET", "/api/events");
      const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
      let buffer = "";
      for (;;) {
        // The hub sends a sign of life every 15 seconds.
        const quiet = new Promise((_, no) => setTimeout(() => no(new Error("The hub went quiet")), 40000));
        const { value, done } = await Promise.race([reader.read(), quiet]);
        if (done) break;
        buffer += value;
        const parts = buffer.split("\n\n");
        buffer = parts.pop();
        for (const part of parts) {
          const data = part.split("\n").filter((l) => l.startsWith("data:")).map((l) => l.slice(5).trim()).join("");
          if (!data) continue;
          const event = JSON.parse(data);
          await handlers[event.type]?.(event);
          $("trouble").hidden = true;
        }
      }
      throw new Error("The connection to the hub closed");
    } catch (problem) {
      if (!sessionStorage.getItem("key")) return;
      const offline = problem instanceof TypeError || /connection|quiet/.test(problem.message);
      $("trouble").textContent = offline ? "Reconnecting to the hub." : `${problem.message}. Trying again.`;
      $("trouble").hidden = false;
      await new Promise((r) => setTimeout(r, 1500));
    }
  }
}

// ---- writing -------------------------------------------------------------

const box = $("text");
function fit() {
  box.style.height = "auto";
  box.style.height = `${box.scrollHeight}px`;
}
box.addEventListener("input", fit);
box.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
    e.preventDefault();
    $("composer").requestSubmit();
  }
});

/** Turns the empty page of a new chat into a real chat, and shows it. */
async function startChat(agent) {
  const chat = await postJson("/api/chats", { agent });
  if (!chatOf(chat.id)) state.chats.push(chat);
  history_.set(chat.id, []);
  setRoom(chat.id);
  return chat.id;
}

let sending = false;
$("composer").addEventListener("submit", async (e) => {
  e.preventDefault();
  const text = box.value;
  if (!text.trim() || sending || !history_.has(room)) return;
  sending = true;
  // Emptied now, so that the next message can be typed while this one goes out.
  box.value = "";
  fit();
  $("send").disabled = true;
  $("send-error").hidden = true;
  // Writing @name asks only that AI, whatever the buttons say.
  const named = enabled().some((a) => new RegExp(`(^|[^\\w-])@${a.id}(?![\\w-])`, "i").test(text));
  const own = partner(room);
  const pipeline = chosenPipeline();
  const to = named || own || pipeline ? [] : enabled().filter((a) => !muted.has(a.id)).map((a) => a.id);
  const [mode, turns] = $("mode").hidden || $("mode").disabled ? [] : $("mode").value.split(" ");
  try {
    if (draftOf(room)) await startChat(own);
    await postJson("/api/messages", {
      room,
      text,
      to,
      discuss: mode === "discuss" ? Number(turns) : 0,
      pipeline: pipeline?.name,
      name: info.joined ? info.human : undefined,
    });
    toEnd();
  } catch (problem) {
    box.value = box.value ? `${text}\n${box.value}` : text;
    fit();
    $("send-error").textContent = `Not sent: ${problem.message}`;
    $("send-error").hidden = false;
  } finally {
    sending = false;
    $("send").disabled = false;
    box.focus();
  }
});

$("stop").addEventListener("click", () => postJson("/api/stop", { room }).catch(showProblem));
$("to-end").addEventListener("click", toEnd);
log.addEventListener("scroll", () => {
  following = atEnd();
  if (following) $("to-end").hidden = true;
});
// The pipeline and a longer text box take room away from the messages.
new ResizeObserver(() => { if (following) toEnd(); }).observe(log);

function showProblem(problem) {
  $("trouble").textContent = problem.message;
  $("trouble").hidden = false;
}

// ---- rooms ---------------------------------------------------------------

function setMenu(open) {
  $("side").classList.toggle("open", open);
  $("menu").setAttribute("aria-expanded", String(open));
}
$("menu").addEventListener("click", () => setMenu(!$("side").classList.contains("open")));
document.querySelector("main").addEventListener("click", (e) => {
  if (e.target !== $("menu")) setMenu(false);
});

$("new-room").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = e.target.elements.room;
  if (!input.value.trim()) return input.focus();
  try {
    const made = await postJson("/api/rooms", { room: input.value });
    input.value = "";
    if (!state.rooms.includes(made.room)) state.rooms = [...state.rooms, made.room].sort();
    await openRoom(made.room);
  } catch (problem) {
    showProblem(problem);
  }
});

$("delete-room").addEventListener("click", () => {
  const name = room;
  const clear = name === "main";
  const chat = chatOf(name);
  const what = chat?.original ? "Close here" : chat?.past ? "Delete copy" : chat ? "Delete chat" : clear ? "Clear room" : "Delete room";
  const go = h("button", { className: "primary" }, what);
  go.addEventListener("click", async () => {
    try {
      await call("DELETE", `/api/rooms/${encodeURIComponent(name)}`);
      history_.delete(name);
      earlier.delete(name);
      delete seen[seenKey(name)];
      closeDialog();
      state.rooms = state.rooms.filter((r) => r !== name || clear);
      state.chats = state.chats.filter((c) => c.id !== name);
      await openRoom(chat ? `new:${chat.agent}` : "main");
    } catch (problem) {
      closeDialog();
      showProblem(problem);
    }
  });
  openDialog(chat?.original ? `Close “${chat.title}” here?` : chat ? `Delete ${chat.past ? "the copy of " : ""}“${chat.title || "New chat"}”?` : clear ? `Clear ${name}?` : `Delete ${name}?`,
    h("p", {}, chat?.original
      ? `The chat stays in the ${labelOf(chat.agent)} app with everything in it, and in the list here.`
      : chat?.past
      ? `What was written here is erased and cannot be brought back. The chat in the ${labelOf(chat.agent)} app stays.`
      : "Every message in it is erased from this computer. This cannot be undone."),
    h("div", { className: "row" }, go, h("button", { className: "secondary", onclick: closeDialog }, "Cancel")));
});

// ---- windows on top ------------------------------------------------------

const dialog = $("dialog");
/** The window for adding an AI, while it is open. */
let adding;
function openDialog(title, ...content) {
  adding = undefined;
  $("dialog-body").replaceChildren(h("h2", {}, title), ...content.filter(Boolean));
  if (!dialog.open) dialog.showModal();
}
function closeDialog() {
  dialog.close();
}
$("dialog-close").addEventListener("click", closeDialog);
/** Whether the mouse went down next to the window. Selecting text may end there too. */
let pressedOutside = false;
dialog.addEventListener("pointerdown", (e) => {
  const r = dialog.getBoundingClientRect();
  pressedOutside = e.target === dialog
    && (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom);
});
dialog.addEventListener("click", (e) => {
  if (e.target === dialog && pressedOutside) closeDialog();
});

/** Runs a slow action from a button, and shows what went wrong next to it. */
function action(label, className, run) {
  const error = h("span", { className: "error", role: "alert" });
  const button = h("button", { className }, label);
  button.addEventListener("click", async () => {
    button.disabled = true;
    error.textContent = "";
    try {
      await run(button);
    } catch (problem) {
      error.textContent = `${problem.message[0].toUpperCase()}${problem.message.slice(1)}`;
    } finally {
      button.disabled = false;
    }
  });
  return h("div", { className: "row" }, button, error);
}

/** Sends something from one chat to another by hand. */
function passOnDialog(label, text) {
  const target = h("select", { "aria-label": "Where it goes" },
    ...enabled().map((a) =>
      h("optgroup", { label: a.label },
        h("option", { value: `new:${a.id}` }, `New chat with ${a.label}`),
        ...state.chats
          .filter((c) => c.agent === a.id && c.id !== room)
          .sort((x, y) => y.updated - x.updated)
          .slice(0, 30)
          .map((c) => h("option", { value: c.id }, nameOf(c))))));
  const other = enabled().find((a) => a.id !== partner(room));
  if (other) target.value = `new:${other.id}`;
  const note = h("textarea", { rows: "3", "aria-label": "What to do with it", placeholder: "For example: what do you think of this?" });
  openDialog("Pass this on",
    h("blockquote", { className: "quote" }, text.length > 280 ? `${text.slice(0, 280)}…` : text),
    h("label", { className: "row field" }, "To", target),
    h("label", { className: "row field" }, "Your message", note),
    action("Send", "primary", async () => {
      const message = `${note.value.trim() || "What do you think of this?"}\n\n${label} wrote:\n\n${text}`;
      const agent = draftOf(target.value);
      // The person may look at something else while this is going on.
      const id = agent ? await startChat(agent) : target.value;
      await postJson("/api/messages", { room: id, text: message });
      closeDialog();
      await openRoom(id);
    }));
}

// ---- pipelines -----------------------------------------------------------

function pipelinesDialog() {
  const use = async (p) => {
    const target = partner(room) || state.runs[room] ? "main" : room;
    if (state.runs[target]) throw new Error(`“${state.runs[target].name}” is still going in ${target}. Finish or stop it first, or make a new room.`);
    closeDialog();
    if (target !== room) await openRoom(target);
    $("mode").value = `run ${p.name}`;
    drawAround();
    box.focus();
  };
  openDialog("Pipelines",
    h("p", {}, "A pipeline gives each AI its own step. You say what to work on, and every step carries on from the ones before it."),
    ...state.pipelines.map((p) => {
      const remove = action("Delete", "secondary", async (button) => {
        if (button.textContent === "Delete") {
          button.textContent = "Really delete?";
          return;
        }
        await call("DELETE", `/api/pipelines/${encodeURIComponent(p.name)}`);
        state.pipelines = state.pipelines.filter((other) => other !== p);
        pipelinesDialog();
      });
      return h("div", { className: "ai-setting" },
        h("strong", {}, p.name),
        h("ol", {}, ...p.steps.map((step) =>
          h("li", {}, `${labelOf(step.agent)}: ${step.task}`, step.check && h("span", { className: "note" }, " Then you check it.")))),
        h("div", { className: "row" },
          action("Use", "primary", () => use(p)),
          !state.guest && h("button", { className: "secondary", onclick: () => pipelineEditor(p) }, "Edit"),
          !state.guest && remove));
    }),
    !state.guest && h("div", { className: "ai-setting" },
      h("button", { className: "secondary", onclick: () => pipelineEditor() }, "New pipeline")));
}

function pipelineEditor(old) {
  const name = h("input", { type: "text", maxlength: "60" });
  name.value = old?.name || "";
  const first = enabled()[0]?.id || "";
  const steps = old ? old.steps.map((step) => ({ ...step })) : [{ agent: first, task: "", check: false }];
  const list = h("div", {});
  const draw = () => {
    list.replaceChildren(...steps.map((step, n) => {
      const who = h("select", { "aria-label": `AI for step ${n + 1}`, onchange: () => { step.agent = who.value; } },
        ...state.agents.filter((a) => a.enabled || a.id === step.agent).map((a) => h("option", { value: a.id }, a.label)));
      who.value = step.agent;
      const task = h("textarea", { rows: "3", "aria-label": `Task of step ${n + 1}`, placeholder: "What this AI should do", oninput: () => { step.task = task.value; } });
      task.value = step.task;
      const check = h("input", { type: "checkbox", onchange: () => { step.check = check.checked; } });
      check.checked = step.check;
      const move = (by) => () => {
        steps.splice(n + by, 0, ...steps.splice(n, 1));
        draw();
      };
      return h("fieldset", { className: "step" },
        h("legend", {}, `Step ${n + 1}`),
        h("div", { className: "row" }, who,
          h("span", { className: "spacer" }),
          h("button", { type: "button", className: "quiet", disabled: n === 0, "aria-label": `Move step ${n + 1} up`, onclick: move(-1) }, "↑"),
          h("button", { type: "button", className: "quiet", disabled: n === steps.length - 1, "aria-label": `Move step ${n + 1} down`, onclick: move(1) }, "↓"),
          h("button", { type: "button", className: "quiet", disabled: steps.length === 1, onclick: () => { steps.splice(n, 1); draw(); } }, "Remove")),
        task,
        h("label", { className: "row" }, check, "Let me check it before the next step"));
    }));
  };
  draw();
  openDialog(old ? "Edit pipeline" : "New pipeline",
    h("label", { className: "row field" }, "Name", name),
    list,
    h("div", { className: "row" }, h("button", {
      className: "secondary",
      onclick: () => {
        const before = steps.at(-1)?.agent;
        steps.push({ agent: enabled().find((a) => a.id !== before)?.id || first, task: "", check: false });
        draw();
      },
    }, "Add step")),
    action("Save", "primary", async () => {
      const pipeline = { name: name.value, steps };
      await postJson("/api/pipelines", { replaces: old?.name, pipeline });
      state = await getJson("/api/state");
      drawAround();
      pipelinesDialog();
    }));
}
$("pipelines").addEventListener("click", pipelinesDialog);

function inviteBox(code) {
  const area = h("textarea", { rows: "5", readonly: true, "aria-label": "Invite code" });
  area.value = code;
  area.addEventListener("focus", () => area.select());
  return h("div", {},
    h("p", {}, "On the other computer, open Partyline, go to Other computers and paste this code. It works on the same Wi-Fi and over the internet."),
    area,
    action("Copy code", "primary", async (button) => {
      await navigator.clipboard.writeText(code);
      button.textContent = "Copied";
    }),
    h("p", { className: "note" }, "Treat it like a password. Whoever has it can read and write in the rooms under Together and ask your AIs questions. Your separate chats stay private."));
}

async function computersDialog(invite) {
  info = await getJson("/local/info");
  if (info.joined) {
    openDialog("Other computers",
      h("p", {}, `This computer uses the rooms on ${info.joined}. Its own rooms and chats are kept and come back when you leave.`),
      action(`Leave ${info.joined}`, "primary", async () => {
        await postJson("/local/leave");
        closeDialog();
      }));
    return;
  }
  const code = h("textarea", { rows: "3", "aria-label": "Invite code from the other computer", placeholder: "partyline-..." });
  openDialog("Other computers",
    invite
      ? inviteBox(invite)
      : h("div", {},
        h("p", {}, info.sharing
          ? "Other computers can join this one."
          : "Let another computer use these rooms, so that its AI apps can join in."),
        action(info.sharing ? "Show invite code" : "Make invite code", "primary", async () => {
          computersDialog((await postJson("/local/share", { on: true })).invite);
        })),
    info.sharing && h("div", {},
      action("Make a new code and drop everyone", "secondary", async () => {
        computersDialog((await postJson("/local/invite/reset")).invite);
      }),
      action("Stop letting computers in", "secondary", async () => {
        await postJson("/local/share", { on: false });
        computersDialog();
      })),
    h("h3", {}, "Join another computer"),
    code,
    action("Join", "primary", async () => {
      await postJson("/local/join", { code: code.value });
      closeDialog();
    }));
}
$("computers").addEventListener("click", () => computersDialog().catch(showProblem));

async function settingsDialog() {
  info = await getJson("/local/info");
  const save = (body) => postJson("/local/settings", body);
  const field = (label, props, body, input = h("input", props)) => {
    const error = h("p", { className: "error", role: "alert" });
    input.addEventListener("change", async () => {
      try {
        await save(body(input.value));
        error.textContent = "";
      } catch (problem) {
        error.textContent = problem.message;
      }
    });
    return h("div", {}, h("label", { className: "row field" }, label, input), error);
  };
  const modelField = (a) => {
    const choice = h("select", {}, h("option", { value: a.model }, a.model));
    const note = h("p", { className: "note" });
    listModels(a.id, choice, note, a.model);
    return h("div", {}, field("Model", {}, (v) => ({ agent: { id: a.id, model: v } }), choice), note);
  };
  openDialog("Settings",
    field("Your name", { type: "text", value: info.human, maxlength: "32" }, (v) => ({ human_name: v })),
    !info.joined && field("AI-to-AI turns", { type: "number", min: "0", max: "50", value: String(info.max_ai_turns) },
      (v) => ({ max_ai_turns: Number(v) })),
    !info.joined && h("p", { className: "note" }, "How often the AIs may answer each other before you have to say something. It protects your subscriptions."),
    info.joined
      ? h("p", { className: "note" }, `The AIs run on ${info.joined} and are set up there.`)
      : h("div", {}, h("h3", {}, "Your AIs"),
        ...info.agents.map((a) => {
          const box_ = h("input", { type: "checkbox" });
          box_.checked = a.enabled;
          box_.addEventListener("change", () => save({ agent: { id: a.id, enabled: box_.checked } }).catch(showProblem));
          return h("div", { className: "ai-setting" },
            h("label", { className: "row on" }, box_, a.label),
            !a.found && h("p", { className: "error" }, "Its program was not found on this computer."),
            a.kind === "openai"
              ? modelField(a)
              : field("Model", { type: "text", value: a.model || "", placeholder: "Same as in its own app" },
                (v) => ({ agent: { id: a.id, model: v } })),
            a.kind === "openai" && action("Remove", "secondary", async (button) => {
              if (button.textContent === "Remove") {
                button.textContent = "Really remove?";
                button.after(h("span", { className: "note" }, "This erases its key. Your chats with it are kept but hidden, until you add it again."));
                return;
              }
              await call("DELETE", `/local/ais/${encodeURIComponent(a.id)}`);
              await loadState();
              if (partner(room) === a.id) await openRoom(firstRoom());
              await settingsDialog();
            }));
        }),
        h("div", { className: "row" }, h("button", { className: "secondary", onclick: () => addDialog().catch(showProblem) }, "Add an AI"))),
    h("h3", {}, "Use Partyline from the AI apps themselves"),
    h("p", {}, "Adds Partyline to the Claude and ChatGPT apps on this computer. After that you can write \"ask ChatGPT what it thinks\" in a Claude chat, and the other way round."),
    action("Connect my AI apps", "primary", (button) => connectApps(button, false)),
    action("Take Partyline out of them", "secondary", (button) => connectApps(button, true)),
    h("p", { id: "connect-result", role: "status" }),
    h("p", { className: "note" }, `Version ${info.version}. Settings are in ${info.settings_file}`));
}
/** Fills a list with the models an AI could use, and says in the note how that goes. */
async function listModels(id, list, note, chosen) {
  note.textContent = "Getting the list of models";
  try {
    const models = await getJson(`/local/ais/${encodeURIComponent(id)}`);
    list.append(...models.filter((m) => m.id !== chosen).map((m) => h("option", { value: m.id }, m.id)));
    note.textContent = "";
  } catch (problem) {
    note.textContent = `The other models could not be listed: ${problem.message}`;
  }
}

async function connectApps(button, remove) {
  const { apps } = await postJson("/local/connect", { remove });
  const lines = apps.map((a) => a.problem ? `${a.app}: ${a.problem}` : `${a.app}: ${remove ? "removed" : "connected"}`);
  lines.push(apps.length ? "Close and reopen the apps so that they notice." : "No Claude or ChatGPT app was found on this computer.");
  $("connect-result").replaceChildren(...lines.flatMap((l) => [l, h("br")]));
}
$("settings").addEventListener("click", () => settingsDialog().catch(showProblem));

// ---- adding an AI --------------------------------------------------------

const link = (text, href) => h("a", { href, target: "_blank", rel: "noopener noreferrer" }, text);
const gigabytes = (bytes) => `${(bytes / 1e9).toFixed(1)} GB`;

/** Leads to the first chat with an AI that was just added. */
async function startWith(id) {
  closeDialog();
  await loadState();
  await openRoom(`new:${id}`);
  box.focus();
}

/** Adds it, or lets the person say which model it should be. */
async function addAi(wanted, panel) {
  const mine = adding;
  // Trying it takes a moment, and the person may be doing something else by then.
  const here = () => adding === mine && dialog.open && panel.isConnected;
  let answer;
  try {
    answer = await postJson("/local/ais", wanted);
  } catch (problem) {
    if (here()) throw problem;
    return showProblem(new Error(`The AI was not added: ${problem.message}`));
  }
  if (answer.id) {
    await (here() ? startWith(answer.id) : loadState());
    if (answer.note) showProblem(new Error(answer.note));
    return;
  }
  if (!here()) return showProblem(new Error("The AI was not added yet. Try again and choose a model."));
  const byHand = !answer.choose.length;
  const model = byHand
    ? h("input", { type: "text", "aria-label": "Name of the model", placeholder: "Name of the model" })
    : h("select", { "aria-label": "Model" }, ...answer.choose.map((m) => h("option", { value: m.id }, m.id)));
  panel.replaceChildren(
    h("p", {}, byHand ? "It answers, but does not say which models it has. Which one do you want?" : "It works. Which model do you want?"),
    h("div", { className: "field" }, model),
    action("Add it", "primary", () => {
      if (!model.value.trim()) throw new Error("Write the name of the model.");
      return addAi({ ...wanted, model: model.value }, panel);
    }));
  model.focus();
}

/** Where a key goes. Pasting it is enough. */
function keyPanel(service) {
  const panel = h("div", { className: "panel" });
  const input = h("input", { type: "password", autocomplete: "off", spellcheck: "false", "aria-label": `Key for ${service.name}`, placeholder: "Paste the key here" });
  const go = action("Add", "primary", async (button) => {
    button.textContent = "Trying it";
    try {
      await addAi({ service: service.id, key: input.value }, panel);
    } finally {
      button.textContent = "Add";
      input.select();
    }
  });
  const press = () => go.querySelector("button").click();
  // A new key takes the place of one that did not work.
  input.addEventListener("paste", () => {
    input.select();
    setTimeout(press);
  });
  input.addEventListener("keydown", (e) => e.key === "Enter" && press());
  panel.append(
    h("p", {}, "1. ", link(`Make a key at ${service.name}`, service.key_page), " and copy it."),
    h("p", {}, "2. Paste it here. That is all."),
    h("div", { className: "field" }, input),
    go);
  setTimeout(() => input.focus());
  return panel;
}

/** OpenRouter lets people in without a key. */
function signInPanel(service, problem) {
  const open = async () => {
    const { page } = await postJson("/local/sign-in");
    window.open(page, "_blank", "noopener");
    panel.replaceChildren(
      h("p", { className: "typing", role: "status" }, "Sign in on the page that opened in your browser and allow Partyline. This goes on by itself"),
      action("Open the page again", "secondary", open),
      byKey);
  };
  const byKey = h("p", {}, h("button", { className: "link", onclick: () => openPanel(service, "key", keyPanel) }, "Use a key instead"));
  const panel = h("div", { className: "panel" },
    problem && h("p", { className: "error", role: "alert" }, `That did not work: ${problem}`),
    action(problem ? "Try again" : "Open the sign-in page", "primary", open),
    byKey);
  if (!problem) open().catch(showProblem);
  return panel;
}

/** For a second model of a service that is connected already. */
function modelPanel(service) {
  const list = h("datalist", { id: "more-models" });
  const note = h("p", { className: "note" });
  listModels(service.added, list, note);
  const model = h("input", { type: "text", list: list.id, "aria-label": "Model", placeholder: "Click to see the models, or type to search" });
  const panel = h("div", { className: "panel" });
  panel.append(
    h("p", {}, `It is added next to the ${service.name} you have, with the same key.`),
    h("div", { className: "field" }, model, list), note,
    action("Add it", "primary", () => {
      if (!model.value.trim()) throw new Error("Choose a model first.");
      return addAi({ service: service.id, model: model.value }, panel);
    }));
  setTimeout(() => model.focus());
  return panel;
}

function otherPanel() {
  const input = (label, props) => {
    const el = h("input", { autocomplete: "off", spellcheck: "false", ...props });
    return [el, h("label", { className: "row field" }, label, el)];
  };
  const [address, addressRow] = input("Address", { type: "text", placeholder: "https://.../v1" });
  const [aiKey, keyRow] = input("Key, if it has one", { type: "password" });
  const [name, nameRow] = input("Name", { type: "text", maxlength: "32", placeholder: "What you want to call it" });
  const panel = h("div", { className: "panel" });
  panel.append(
    h("p", {}, "Nearly every AI service and program has an “OpenAI-compatible” address. That is the one to use."),
    addressRow, keyRow, nameRow,
    action("Add", "primary", () => addAi({ base_url: address.value, key: aiKey.value, name: name.value }, panel)));
  setTimeout(() => address.focus());
  return panel;
}

/** One line in the list, with what belongs to it below when it is open. */
function offer(id, name, about, ...buttons) {
  return h("div", { className: "offer" },
    h("div", { className: "offer-line" },
      h("div", {}, h("strong", {}, name), about && h("span", { className: "note" }, about)),
      h("div", { className: "row" }, ...buttons.filter(Boolean))),
    adding.open?.id === id && adding.open.panel);
}

/** Opens what belongs to a line, or closes it when it was open. */
function openPanel(service, kind, make) {
  const { open } = adding;
  const same = open?.id === service.id && open.kind === kind;
  adding.open = same ? undefined : { id: service.id, kind, panel: make(service) };
  drawOffers();
}

function drawOffers() {
  const { offers, body } = adding;
  const held = body.contains(document.activeElement) ? document.activeElement : undefined;
  const added = (id) => info.agents.find((a) => a.id === id)?.enabled
    ? h("button", { className: "secondary", onclick: () => startWith(id).catch(showProblem) }, "New chat")
    : h("button", { className: "primary", onclick: () => postJson("/local/settings", { agent: { id, enabled: true } }).then(() => startWith(id)).catch(showProblem) }, "Switch on");
  const apps = info.agents.filter((a) => a.kind !== "openai").map((a) =>
    offer(a.id, a.label,
      a.found ? "Uses the app you are signed in to. No key needed." : "Install the app and sign in. Then it is here by itself.",
      !a.found
        ? link("Get the app", a.kind === "claude" ? "https://claude.ai/download" : "https://chatgpt.com/download")
        : added(a.id)));
  const models = offers.programs.flatMap((p) => p.models.map((m) => ({ ...m, program: p })));
  const local = models.map((m) => {
    const id = `${m.program.base_url} ${m.id}`;
    const about = [m.program.program, m.cloud ? "runs in its cloud, not here" : m.size && gigabytes(m.size)].filter(Boolean).join(", ");
    const add = action("Add", "primary", () => addAi({ base_url: m.program.base_url, model: m.id }, body));
    return offer(id, m.name, about, m.added ? added(m.added) : add);
  });
  const empty = offers.programs.filter((p) => !p.models.length);
  const services = offers.services.map((s) => offer(s.id, s.name, s.about,
    s.added && added(s.added),
    s.added && h("button", { className: "secondary", onclick: () => openPanel(s, "model", modelPanel) }, "Another model"),
    h("button", { className: s.added ? "secondary" : "primary", onclick: () => (s.id === "openrouter" ? openPanel(s, "sign-in", signInPanel) : openPanel(s, "key", keyPanel)) },
      s.added ? "New key" : s.id === "openrouter" ? "Sign in" : "Add")));
  body.replaceChildren(...[
    ...apps,
    h("h3", {}, "On this computer"),
    ...local,
    ...empty.map((p) => h("p", { className: "note" }, `${p.program} is running but has no model yet. Choose one there and write it a message. It shows up here when it is ready.`)),
    !offers.programs.length && h("p", { className: "note" }, "Private and free, but it needs a good graphics card. Install ", link("Ollama", "https://ollama.com/download"), ", choose a model there and write it a message. It then shows up here by itself. LM Studio, Jan and others work too, once their local server is on."),
    h("h3", {}, "Online"),
    ...services,
    offer("other", "Another one", "Anything with an address.",
      h("button", { className: "secondary", onclick: () => openPanel({ id: "other" }, "address", otherPanel) }, "Add")),
  ].filter(Boolean));
  held?.focus({ preventScroll: true });
}

async function addDialog() {
  const body = h("div", {}, h("p", { className: "note" }, "Looking around"));
  openDialog("Add an AI", body);
  const mine = { body };
  adding = mine;
  let shown;
  while (adding === mine && dialog.open) {
    let offers;
    try {
      info = await getJson("/local/info");
      offers = await getJson("/local/ais");
    } catch {
      // The hub may be starting again. It is worth looking on.
      if (!shown) body.textContent = "Connecting to the hub";
      await new Promise((r) => setTimeout(r, 2500));
      continue;
    }
    if (adding !== mine || !dialog.open) return;
    // Back from signing in.
    const back = offers.services.find((s) => s.id === "openrouter");
    const cameBack = mine.offers && mine.offers.came_back !== offers.came_back;
    if (cameBack && mine.open?.kind === "sign-in") {
      if (!offers.problem) return startWith(back.added);
      mine.open.panel = signInPanel(back, offers.problem);
    }
    const now = JSON.stringify([offers, info.agents]);
    mine.offers = offers;
    // Only what is new is drawn, so that nothing moves while someone types.
    if (now !== shown) drawOffers();
    shown = now;
    await new Promise((r) => setTimeout(r, 2500));
  }
}
$("add-ai").addEventListener("click", () => addDialog().catch(showProblem));

// ---- start ---------------------------------------------------------------

enter()
  .catch(() => {})
  .then(() => {
    if (!key) return lock();
    $("app").hidden = false;
    listen();
    setInterval(loadStateSoon, 60000);
  });
