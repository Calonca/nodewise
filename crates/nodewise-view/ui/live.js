// The Live screen: changes as they happen in every project, and one change opened.
import { api, el, clock, when, seconds, who, whoWhere, wall, status, sentence, summaryOf, projectName, shortMod, shown, prefs } from "./util.js";
import { drawChange, LEGEND, kindMark } from "./graph.js";

let txns = [];
let view = null;

const order = () => prefs.newestFirst ? (a, b) => b.started - a.started : (a, b) => a.started - b.started;
const keyOf = t => `${t.project}\n${t.id}`;
const isOpen = t => view.open && view.open[1] === t.id && view.open[0] === t.project;

/** Mounts the screen; `project` filters ("" for all), `open` is [root, id] or null. */
export async function mountLive(main, project, open) {
  view = {
    main, project, open, rows: new Map(),
    stream: el("div", { class: "stream", role: "listbox", "aria-label": "Changes, oldest first" }),
    list: el("div", { class: "rows" }),
    below: el("button", { class: "newbelow", hidden: true }),
    detail: el("div", { class: "detail" }),
  };
  view.below.addEventListener("click", () => toEdge(true));
  const switcher = el("div", { class: "streamhead" },
    el("span", { class: "hint", title: "The arrow keys step through the changes from anywhere on this screen; Home and End go to the first and the last." }, "↑ ↓ Home End to step through"),
    el("button", { class: "linkish", onclick: () => { prefs.newestFirst = !prefs.newestFirst; drawStream(); toEdge(false); } },
      prefs.newestFirst ? "newest first" : "oldest first"));
  view.stream.append(switcher, view.list, view.below);
  view.stream.addEventListener("scroll", () => { if (atEdge()) view.below.hidden = true; });
  main.replaceChildren(el("div", { class: "live" }, view.stream, view.detail));
  const got = await api("txns", project ? { project, limit: 300 } : { limit: 300 });
  txns = got.filter(t => project || shown(t.project));
  drawStream();
  toEdge(false);
  if (open) openTxn(open[0], open[1]);
  else view.detail.append(el("div", { class: "placeholder" }, txns.length ? "Choose a change to see what it did to the model and to the code, or step through them with the arrow keys." : ""));
  if (open) requestAnimationFrame(() => { const r = selectedRow(); if (r) r.scrollIntoView({ block: "center" }); });
}

export function liveMounted(project) {
  return !!view && document.body.contains(view.stream) && view.project === project;
}

/** Opens a change in the mounted screen (from the address), keeping the list as it is. */
export function openInLive(project, id) {
  openTxn(project, id);
}

/** The newest end of the list: the bottom when oldest come first. */
function atEdge() {
  const st = view.stream;
  return prefs.newestFirst ? st.scrollTop < 30 : st.scrollTop + st.clientHeight >= st.scrollHeight - 30;
}
function toEdge(smooth) {
  const st = view.stream;
  st.scrollTo({ top: prefs.newestFirst ? 0 : st.scrollHeight, behavior: smooth ? "smooth" : "auto" });
  view.below.hidden = true;
}

/** A record written or rewritten (server-sent): a new row, or the row brought up to date. */
export function onTxn(s) {
  if (!view) return;
  if (view.project ? s.project !== view.project : !shown(s.project)) return;
  const i = txns.findIndex(t => t.id === s.id && t.project === s.project);
  const edge = atEdge();
  const newestOpen = view.open && txns.length && isOpen([...txns].sort(order()).at(prefs.newestFirst ? 0 : -1));
  if (i >= 0) txns[i] = s;
  else txns.push(s);
  drawStream(i < 0 ? s.id : null);
  // Follow new changes while the newest is in view or open; never pull the owner away from an older one.
  if (i < 0) {
    if (edge || newestOpen) toEdge(true);
    else {
      view.below.hidden = false;
      view.below.textContent = prefs.newestFirst ? "new changes above" : "new changes below";
    }
  }
  if (view.open && view.open[1] === s.id && view.open[0] === s.project) openTxn(s.project, s.id, true);
}

function drawStream(fresh) {
  const list = view.list;
  const top = view.stream.scrollTop;
  txns.sort(order());
  list.replaceChildren();
  view.rows.clear();
  view.stream.setAttribute("aria-label", prefs.newestFirst ? "Changes, newest first" : "Changes, oldest first");
  if (!txns.length) {
    list.append(el("div", { class: "empty" },
      "No changes recorded yet. Each change script an agent runs with nodewise (nodewise run) appears here as it starts, and again with its verdict."));
    return;
  }
  for (const t of txns) {
    const s = status(t);
    const w = wall(t);
    const dur = w != null ? seconds(w) : "";
    const mark = { passed: "passed", failed: "check failed", error: "stopped", running: "running", interrupted: "interrupted" }[s] || s;
    const sel = isOpen(t);
    const row = el("div", {
      class: `row${sel ? " sel" : ""}${t.undone ? " undone" : ""}${t.id === fresh ? " fresh" : ""}`, role: "option", "aria-selected": sel ? "true" : "false", tabindex: -1,
      onclick: () => choose(t),
    },
      el("span", { class: "t", title: new Date(t.started).toString() }, when(t.started)),
      el("span", { class: "meta", title: `${t.project}\n${whoWhere(t.who, t.project)}` }, view.project ? "" : el("span", { class: "pn" }, projectName(t.project)), el("span", { class: "ww" }, whoWhere(t.who, t.project))),
      el("span", { class: `st ${s}` }, mark, t.undone ? el("span", { class: "undonebadge" }, " undone") : "", dur && s !== "running" ? el("span", { style: "color:var(--muted)" }, "  " + dur) : ""),
      el("span", { class: "sum" }, rowSentence(t, s)),
    );
    view.rows.set(keyOf(t), row);
    list.append(row);
  }
  view.stream.scrollTop = top;
}

function selectedRow() {
  return view && view.open ? view.rows.get(`${view.open[0]}\n${view.open[1]}`) : null;
}

/** Opens a change without reloading the list; the address follows, the history does not grow. */
function choose(t) {
  history.replaceState(null, "", `#/live/${encodeURIComponent(t.project)}/${t.id}`);
  openTxn(t.project, t.id);
  const r = selectedRow();
  if (r) r.scrollIntoView({ block: "nearest" });
}

// The arrow keys step through the list from anywhere on the Live screen, except while typing.
document.addEventListener("keydown", e => {
  if (!view || !document.body.contains(view.stream) || !txns.length) return;
  if (e.altKey || e.ctrlKey || e.metaKey) return;
  const tag = (e.target && e.target.tagName) || "";
  if (/^(INPUT|TEXTAREA|SELECT)$/.test(tag) || (e.target && e.target.isContentEditable)) return;
  const i = view.open ? txns.findIndex(isOpen) : -1;
  let j = null;
  if (e.key === "ArrowDown") j = i < 0 ? 0 : Math.min(txns.length - 1, i + 1);
  else if (e.key === "ArrowUp") j = i < 0 ? txns.length - 1 : Math.max(0, i - 1);
  else if (e.key === "Home") j = 0;
  else if (e.key === "End") j = txns.length - 1;
  if (j === null) return;
  e.preventDefault();
  if (j !== i) choose(txns[j]);
});

/** A stopped change wrote nothing: what it tried and why it stopped. */
function rowSentence(t, s) {
  if (s === "running") return `Running: ${t.script_head || "a change script"}`;
  if (s !== "error") return sentence(t);
  const ops = [...new Set(t.ops || [])].filter(o => !["find", "node", "show", "callers", "callees", "nodes", "grep"].includes(o));
  const why = (t.line || "").replace(/^error:\s*/, "").replace(/^nodewise:\s*/, "");
  return `Stopped${ops.length ? " during " + ops.join(", ") : ""}: ${why.length > 140 ? why.slice(0, 137) + "…" : why}`;
}

async function openTxn(project, id, quiet) {
  view.open = [project, id];
  for (const [k, r] of view.rows) {
    const on = k === `${project}\n${id}`;
    r.classList.toggle("sel", on);
    r.setAttribute("aria-selected", on ? "true" : "false");
  }
  let rec;
  try {
    rec = await api("txn", { project, id });
  } catch (e) {
    if (view.open[1] === id) view.detail.replaceChildren(el("div", { class: "placeholder" }, `This change cannot be shown: ${e.message}`));
    return;
  }
  // Stepping fast: only the change still chosen is drawn.
  if (view.open[0] !== project || view.open[1] !== id) return;
  const s = status(rec.verdict.status === "running" ? { status: "running", running_dead: rec.running_dead } : rec.verdict);
  const d = view.detail;
  const top = el("div", {},
    el("h1", {}, rowSentence({ ...summaryOf(rec), line: rec.verdict.line }, s)),
    el("div", { class: "sub" },
      el("span", { class: s }, { passed: "passed", failed: "a check failed: the files stay", error: "stopped: nothing was written", running: "running", interrupted: "interrupted: the process ended before its verdict" }[s] || s),
      rec.undone ? el("span", { class: "undonebadge" }, `undone at ${clock(rec.undone)}`) : "",
      el("span", { title: rec.project }, projectName(rec.project)),
      el("span", {}, whoWhere(rec.who, rec.project)),
      el("span", {}, `${when(rec.started)}${wall(rec) != null ? ", " + seconds(wall(rec)) : ""}`),
      el("span", { title: "What keeping this record cost the change" }, `record ${rec.record_ms} ms`),
      el("a", { href: `#/project/${encodeURIComponent(rec.project)}` }, "open the project"),
    ));
  // Model and code, side by side, each pointing at the other.
  const codeBox = el("div", { class: "box" }, el("h2", {}, "Code", el("span", { class: "hint" }, "the diff per file, under the node each line belongs to")));
  const modelBox = el("div", { class: "box modelbox" }, el("h2", {}, "Model", el("span", { class: "hint" }, "touched nodes and their neighbours, by module")));
  let drawing = null;
  const code = drawCode(rec, id => drawing && drawing.mark(id));
  if (rec.model.nodes.length) {
    const avail = Math.max(300, (d.clientWidth - 40) / (window.innerWidth > 1100 ? 2 : 1) - 24);
    drawing = drawChange(rec, nid => { drawing.mark(nid); code.show(nid); }, avail);
    modelBox.append(el("div", { style: "overflow-x:auto" }, drawing.svg));
    modelBox.append(el("div", { class: "legend" }, LEGEND.map(([n, c]) => el("span", {}, el("i", { style: `background:${c}` }), n)),
      el("span", {}, el("i", { style: "background:var(--add);height:2px" }), "link added"),
      el("span", {}, el("i", { style: "background:var(--rem);height:2px" }), "link removed")));
    modelBox.append(nodeList(rec, nid => { drawing.mark(nid); code.show(nid); }));
  } else {
    modelBox.append(el("div", { class: "note" }, rec.model.note || (rec.verdict.status === "running" ? "The change is running: its model change is known at its end." : "No node changed (the change touched no code nodewise keeps as nodes).")));
  }
  codeBox.append(code.root);
  const below = el("div", { class: "below" }, scriptBox(rec), el("div", {}, verdictBox(rec), opsBox(rec)));
  d.replaceChildren(top, el("div", { class: "pair" }, modelBox, codeBox), below);
  if (!quiet) d.scrollTop = 0;
}

/** The touched nodes as a list under the drawing: what each is, where it went, who uses it. */
function nodeList(rec, pick) {
  const name = id => (rec.model.context.find(c => c.id === id) || rec.model.nodes.find(n => n.id === id) || { name: id.split("::").pop() }).name;
  const box = el("div", { class: "body", style: "border-top:1px solid var(--rule);font-size:12px" });
  for (const n of rec.model.nodes) {
    const bits = [];
    if (n.change === "added") bits.push(`in ${n.module}${n.owner ? ", on " + n.owner : ""}`);
    if (n.change === "moved") bits.push(`from ${n.from.module} to ${n.module}`);
    if (n.change === "renamed") bits.push(`was ${n.from.name}`);
    if (n.what && n.what.length) bits.push(n.what.join(", "));
    if (n.change !== "removed" && n.used_by && n.used_by.length) bits.push(`used by ${n.used_by.slice(0, 4).map(name).join(", ")}${n.used_by.length > 4 ? ` and ${n.used_by.length - 4} more` : ""}`);
    if (n.change === "added" && !(n.used_by || []).length) bits.push("nothing uses it yet");
    box.append(el("div", { style: "padding:2px 0;cursor:pointer", onclick: () => pick(n.id) },
      el("span", { class: `t-${n.change} mono` }, n.change.padEnd(8)), " ",
      el("span", { class: "mono", style: "color:var(--faint)" }, kindMark(n.kind)), " ",
      el("b", { class: "mono" }, n.name), "  ",
      el("span", { style: "color:var(--muted)" }, bits.join("; "))));
  }
  const pl = rec.model.placements || [];
  for (const p of pl) box.append(el("div", { style: "color:var(--muted);padding:2px 0" }, `shared: ${name(p.id)} written in ${p.files.length} placements (${p.files.join(", ")})`));
  return box;
}

/**
 * The diff of each file, its lines grouped under the touched node they fall in (by the node's
 * lines after the change, or before it for a removed line). Returns {root, show(id)}.
 */
function drawCode(rec, onNode) {
  const root = el("div", { class: "code" });
  const segs = new Map();
  if (!rec.files.length) {
    root.append(el("div", { class: "note" }, rec.verdict.status === "running" ? "The files are known at the change's end." : "No file changed."));
  }
  // A node several mods hold has its lines in each placement.
  const nodes = rec.model.nodes.slice();
  for (const p of rec.model.placements || []) {
    const n = rec.model.nodes.find(n => n.id === p.id);
    if (!n) continue;
    for (const [file, a, b] of p.spans || []) if (file !== n.file) nodes.push({ ...n, file, lines: [a, b], file_before: file, lines_before: n.lines_before ? [a, a + (n.lines_before[1] - n.lines_before[0])] : null });
  }
  // A comment or attribute line just above a node (its contract, its doc) is the node's too.
  const lead = t => /^\s*(\/\/|\/\*|\*|#\[|#!\[)/.test(t);
  const inNode = (file, no, before) => {
    let best = null;
    for (const n of nodes) {
      const f = before ? (n.file_before || n.file) : n.file;
      const span = before ? n.lines_before : n.lines;
      if (f !== file || !span) continue;
      if (no >= span[0] && no <= span[1] && (!best || span[1] - span[0] < best.span[1] - best.span[0])) best = { n, span };
    }
    return best ? { n: best.n, first: no === best.span[0] } : null;
  };
  /** Each line of a hunk with its node: its own, or the node its unbroken run of comments leads into. */
  const owners = (path, h) => {
    let o = h.old_start, nn = h.new_start;
    const rows = h.lines.map(([mark, text]) => {
      const hit = mark === "-" ? inNode(path, o, true) : inNode(path, nn, false);
      const row = { mark, text, o, nn, hit };
      if (mark !== "+") o++;
      if (mark !== "-") nn++;
      return row;
    });
    for (let i = rows.length - 2; i >= 0; i--) {
      const r = rows[i], next = rows[i + 1];
      if (!r.hit && lead(r.text) && next.hit && (next.hit.first || next.lead)) { r.hit = { n: next.hit.n, first: false }; r.lead = true; }
    }
    return rows;
  };
  for (const f of rec.files) {
    const fe = el("div", { class: "file" }, el("div", { class: "fh" }, el("span", {}, f.path), el("span", { class: "n" }, f.status === "changed" ? "" : f.status), el("span", { class: "t-added" }, "+" + f.added), el("span", { class: "t-removed" }, "−" + f.removed)));
    if (f.dropped) fe.append(el("div", { class: "note" }, "Lines not kept (the oldest records keep their counts only, and a file over 4000 lines is not diffed)."));
    let lastEnd = 0;
    for (const h of f.hunks) {
      if (h.new_start > lastEnd + 1) fe.append(el("div", { class: "gap" }, `line ${h.new_start}`));
      let seg = null, segNode, nn = h.new_start;
      for (const { mark, text, o, nn: lineNo, hit } of owners(f.path, h)) {
        nn = lineNo + (mark === "-" ? 0 : 1);
        const node = hit && hit.n;
        const key = node ? node.id : "";
        if (!seg || segNode !== key) {
          segNode = key;
          seg = el("div", { class: `seg${node ? " c-" + node.change : ""}`, "data-node": key });
          const head = node
            ? el("div", { class: "sh", onclick: () => { onNode(node.id); show(node.id, true); } }, el("span", { class: `t-${node.change}` }, node.change), el("b", {}, node.name), el("span", {}, node.kind))
            : el("div", { class: "sh" }, "outside the touched nodes");
          seg.append(head);
          fe.append(seg);
          if (node) { if (!segs.has(key)) segs.set(key, []); segs.get(key).push(seg); }
        }
        const cls = mark === "+" ? "add" : mark === "-" ? "rem" : "";
        seg.append(el("div", { class: `dl ${cls}` },
          el("span", { class: "no" }, mark === "+" ? "" : o), el("span", { class: "no" }, mark === "-" ? "" : lineNo),
          el("span", { class: "m" }, mark === " " ? "" : mark === "-" ? "−" : "+"), el("span", {}, text)));
      }
      lastEnd = nn - 1;
    }
    root.append(fe);
  }
  function show(id, noScroll) {
    for (const [k, list] of segs) for (const s of list) s.classList.toggle("hl", k === id);
    const first = segs.get(id);
    if (first && !noScroll) root.scrollTo({ top: first[0].offsetTop - 30, behavior: "smooth" });
  }
  return { root, show };
}

function scriptBox(rec) {
  return el("div", { class: "box" }, el("h2", {}, "Script", el("span", { class: "hint" }, `as the agent sent it${rec.script_name && rec.script_name !== "-" ? " (" + rec.script_name + ")" : ""}`)),
    el("pre", { class: "script" }, rec.script));
}

function argText(args) {
  const out = [];
  for (const a of Array.isArray(args) ? args : [args]) {
    if (typeof a === "string") out.push(a.includes("\n") ? `‹${a.split("\n").length} lines›` : a.length > 60 ? a.slice(0, 57) + "…" : a);
    else if (a && typeof a === "object") out.push(Object.entries(a).map(([k, v]) => `${k}=${typeof v === "string" && v.length > 30 ? v.slice(0, 27) + "…" : JSON.stringify(v)}`).join(" "));
    else out.push(JSON.stringify(a));
  }
  return out.join("  ");
}

function opsBox(rec) {
  const t = el("table", { class: "ops" });
  rec.ops.forEach(o => {
    t.append(el("tr", {},
      el("td", { class: "op" }, o.op),
      el("td", {}, el("div", { class: "mono", style: "overflow-wrap:anywhere" }, argText(o.args)),
        o.error ? el("div", { class: "res err" }, o.error) : o.note ? el("div", { class: "res" }, o.note) : ""),
      el("td", { class: "ms" }, `${o.ms} ms`, opParts(o))));
  });
  return el("div", { class: "box", style: "margin-top:14px" }, el("h2", {}, "Operations", el("span", { class: "hint" }, "in order, with what each said")), rec.ops.length ? t : el("div", { class: "note" }, "None yet."));
}

/** An operation's own time parts (index, edit, links...), when the record has them. */
function opParts(o) {
  const p = Array.isArray(o.parts) ? o.parts : Object.entries(o.parts || {});
  const shown = p.filter(([, ms]) => ms >= 0.5);
  if (!shown.length) return "";
  return el("div", { class: "opparts" }, shown.map(([n, ms]) => el("span", {}, `${n} ${ms < 10 ? ms.toFixed(1) : Math.round(ms)}`)));
}

const TIME_COLORS = ["#4e6a8a", "#6b5b8c", "#3f7a72", "#8a6b45", "#7a4f5a", "#5a6b3f", "#475569", "#64748b"];

function verdictBox(rec) {
  const v = rec.verdict;
  const box = el("div", { class: "box verdict" }, el("h2", {}, "Verdict"));
  box.append(el("div", { class: `line ${status(v.status === "running" ? { status: "running", running_dead: rec.running_dead } : v)}` }, v.line || (v.status === "running" ? "running…" : v.status)));
  if (v.message && v.message.trim() !== v.line) box.append(el("pre", {}, v.message));
  const bad = v.checks.filter(c => c.status !== "passed");
  const good = v.checks.filter(c => c.status === "passed");
  if (v.checks.length) {
    const n = good.reduce((s, c) => s + (parseInt(c.check) || 1), 0);
    const on = new Set(good.map(c => c.node)).size;
    box.append(el("div", { class: "checks" },
      el("span", {}, `${n} checks passed on ${on} nodes${bad.length ? `, ${bad.length} did not` : ""}`),
      ...bad.slice(0, 20).map(c => el("span", { class: "bad", title: c.message || "" }, `${c.node.split("::").pop()}: ${c.check}`))));
  }
  box.append(timeBox(rec));
  return box;
}

/**
 * Where the time went. One figure for the change, the same as in its row: from its start to its
 * end. The bar is drawn from the parts the change waited for, scaled to that figure; work that ran
 * beside it (the language server) is listed under it, not added in.
 */
const BACKGROUND = new Set(["lsp"]);
function timeBox(rec) {
  const w = wall(rec);
  const t = rec.verdict.time || {};
  if (w == null || !t.parts) return "";
  const total = w / 1000;
  const bg = t.background ? Object.entries(t.background) : Object.entries(t.parts).filter(([n]) => BACKGROUND.has(n));
  let fg = Object.entries(t.parts).filter(([n]) => !(t.background ? false : BACKGROUND.has(n))).filter(([, s]) => s >= 0.01).sort((a, b) => b[1] - a[1]);
  const sum = fg.reduce((s, p) => s + p[1], 0);
  // Parts that overlap can sum past the change's time: the bar shares the time out in proportion.
  const k = sum > total ? total / sum : 1;
  const rest = total - sum * k;
  if (rest >= 0.05) fg = [...fg, ["other (not timed apart)", rest]];
  const wrap = el("div", { class: "time" });
  const bar = el("div", { class: "timebar", role: "img", "aria-label": "Where the time went" });
  const leg = el("div", { class: "timelegend" }, el("span", {}, `${total.toFixed(1)} s from start to end`));
  fg.forEach(([name, s], i) => {
    const c = name.startsWith("other") ? "#2f3a47" : TIME_COLORS[i % TIME_COLORS.length];
    const shownS = name.startsWith("other") ? s : s * k;
    bar.append(el("span", { style: `width:${(100 * shownS / total).toFixed(2)}%;background:${c}`, title: `${name} ${s.toFixed(2)} s` }));
    leg.append(el("span", {}, el("i", { style: `background:${c}` }), `${name} ${s < 10 ? s.toFixed(2) : s.toFixed(0)} s`));
  });
  wrap.append(bar, leg);
  const bgs = bg.filter(([, s]) => s >= 0.01);
  if (bgs.length) wrap.append(el("div", { class: "background" }, "Meanwhile, in the background: ",
    bgs.map(([n, s]) => `${n === "lsp" ? "the language server (lsp)" : n} ${s.toFixed(1)} s`).join(", "),
    el("span", { class: "hint" }, ". It ran beside the change and is not counted in its time.")));
  return wrap;
}

export { shortMod };
