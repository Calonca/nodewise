// Drawings as SVG, laid out by fixed rules (no forces): the same input always lands the same.
import { el, shortMod } from "./util.js";

const KIND = { function: "f", method: "m", type: "T", component: "C", constant: "K", test: "t", macro: "!", manifest: "M", "build script": "B" };
const ORDER = { added: 0, renamed: 1, moved: 2, changed: 3, removed: 4, ghost: 5, ctx: 6 };

export function kindMark(k) { return KIND[k] || "·"; }

function fit(s, n) { return s.length > n ? s.slice(0, n - 1) + "…" : s; }

/** Arrowheads, one per edge class. */
function defs() {
  const d = el("svg:defs");
  for (const [id, color] of [["kept", "#4a5868"], ["added", "#4fc7a6"], ["removed", "#e5707a"], ["move", "#77a3ff"], ["unknown", "#4a5868"]]) {
    d.append(el("svg:marker", { id: "ah-" + id, viewBox: "0 0 8 8", refX: 7, refY: 4, markerWidth: 7, markerHeight: 7, orient: "auto-start-reverse" },
      el("svg:path", { d: "M0,0 L8,4 L0,8 z", fill: color })));
  }
  return d;
}

/** A curve from box a to box b (each {x, y, w, h}), leaving and entering by the sides facing. */
export function edgePath(a, b) {
  const ay = a.y + a.h / 2, by = b.y + b.h / 2;
  if (Math.abs(a.x - b.x) < 4) {
    const x = a.x + a.w, bend = 26 + Math.min(60, Math.abs(ay - by) / 4);
    return `M${x},${ay} C${x + bend},${ay} ${x + bend},${by} ${x},${by}`;
  }
  const right = b.x > a.x;
  const x1 = right ? a.x + a.w : a.x, x2 = right ? b.x : b.x + b.w;
  const dx = Math.max(24, Math.abs(x2 - x1) / 2) * (right ? 1 : -1);
  return `M${x1},${ay} C${x1 + dx},${ay} ${x2 - dx},${by} ${x2},${by}`;
}

/**
 * The change to the model as one before-and-after drawing: modules as columns (callers' modules
 * left, the callees' right), touched nodes coloured by what happened to them, a removed node
 * struck through where it was, a moved node with a dashed ghost where it was and an arrow to
 * where it is, and links kept (grey), added (green) and removed (red, dashed).
 * Returns {svg, mark(id)}; `onPick(id)` is called when a node is chosen.
 */
export function drawChange(rec, onPick, avail = 900) {
  const m = rec.model;
  const items = new Map();
  for (const n of m.nodes) items.set(n.id, { id: n.id, name: n.name, kind: n.kind, module: n.module, change: n.change, from: n.from });
  for (const n of m.nodes) {
    if (n.change === "moved" && n.from && n.from.module !== n.module) {
      items.set("ghost:" + n.from.id, { id: "ghost:" + n.from.id, name: n.from.name, kind: n.kind, module: n.from.module, change: "ghost", target: n.id });
    }
  }
  for (const c of m.context) if (!items.has(c.id)) items.set(c.id, { ...c, change: "ctx" });
  // Edges, each once, the strongest state wins.
  const edges = new Map();
  const put = (from, to, cls) => {
    if (!items.has(from) || !items.has(to) || from === to) return;
    const k = from + ">" + to;
    if (!edges.has(k) || cls !== "kept") edges.set(k, { from, to, cls });
  };
  for (const l of m.links_kept) put(l.from, l.to, "kept");
  for (const n of m.nodes) {
    for (const u of n.used_by || []) put(u, n.id, "kept");
    for (const u of n.uses || []) put(n.id, u, "kept");
  }
  for (const l of m.links_added) put(l.from, l.to, "added");
  for (const l of m.links_removed) put(l.from, l.to, "removed");
  for (const it of items.values()) if (it.change === "ghost") edges.set(it.id + ">" + it.target, { from: it.id, to: it.target, cls: "move" });

  // Columns: a module's place is where its nodes sit in the flow of calls.
  const touched = new Set(m.nodes.map(n => n.id));
  const score = new Map();
  for (const it of items.values()) {
    let s = 0;
    if (it.change === "ctx") {
      const out = [...edges.values()].some(e => e.from === it.id && touched.has(e.to));
      const inn = [...edges.values()].some(e => e.to === it.id && touched.has(e.from));
      s = out && !inn ? -1 : inn && !out ? 1 : 0;
    } else if (it.change === "ghost") s = -0.5;
    const a = score.get(it.module) || [];
    a.push(s);
    score.set(it.module, a);
  }
  const mods = [...score.keys()].sort((a, b) => {
    const avg = k => score.get(k).reduce((x, y) => x + y, 0) / score.get(k).length;
    return avg(a) - avg(b) || a.localeCompare(b);
  });
  // Lanes wrap into rows to fit the width given, in the same order (left to right, then down).
  const W = 168, H = 24, GX = 34, GY = 8, TOP = 26, PAD = 8, ROWGAP = 16;
  const cols = Math.max(1, Math.min(mods.length, Math.floor((avail - 2 * PAD + GX) / (W + GX))));
  const lists = mods.map(mod => [...items.values()].filter(i => i.module === mod).sort((a, b) => ORDER[a.change] - ORDER[b.change] || a.name.localeCompare(b.name)));
  const pos = new Map();
  const lanes = [];
  let y0 = 4;
  for (let r = 0; r * cols < mods.length; r++) {
    const row = mods.slice(r * cols, r * cols + cols);
    const rows = Math.max(...row.map((_, i) => lists[r * cols + i].length));
    const hh = TOP + rows * (H + GY) + 4;
    row.forEach((mod, ci) => {
      const x = PAD + ci * (W + GX);
      lanes.push({ mod, x, y: y0, h: hh });
      lists[r * cols + ci].forEach((it, ri) => pos.set(it.id, { x: x + 8, y: y0 + TOP + ri * (H + GY), w: W - 16, h: H }));
    });
    y0 += hh + ROWGAP;
  }
  const width = PAD * 2 + cols * (W + GX) - GX;
  const height = y0 - ROWGAP + 4;
  const svg = el("svg:svg", { viewBox: `0 0 ${Math.max(width, 200)} ${Math.max(height, 60)}`, role: "img", "aria-label": "Nodes and links this change touched" });
  svg.setAttribute("style", `width:${Math.max(width, 200)}px;max-width:none`);
  svg.append(defs());
  for (const l of lanes) {
    const g = el("svg:g", { class: "lane" });
    g.append(el("svg:rect", { x: l.x, y: l.y, width: W, height: l.h, rx: 6 }));
    g.append(el("svg:text", { x: l.x + 8, y: l.y + 16 }, el("svg:title", {}, l.mod), fit(shortMod(l.mod) + "  " + l.mod.split("::")[0], 25)));
    svg.append(g);
  }
  for (const e of edges.values()) {
    const a = pos.get(e.from), b = pos.get(e.to);
    if (!a || !b) continue;
    svg.append(el("svg:path", { class: `e ${e.cls}`, d: edgePath(a, b), "marker-end": `url(#ah-${e.cls})` }));
  }
  const groups = new Map();
  for (const it of items.values()) {
    const p = pos.get(it.id);
    const g = el("svg:g", { class: `n ${it.change}`, tabindex: 0, "data-id": it.id });
    const label = it.change === "renamed" && it.from && it.from.name !== it.name ? `${it.from.name} → ${it.name}` : it.name;
    g.append(el("svg:title", {}, `${it.change === "ctx" ? "neighbour" : it.change}: ${it.kind} ${it.module}::${it.name}`));
    g.append(el("svg:rect", { x: p.x, y: p.y, width: p.w, height: p.h }));
    g.append(el("svg:text", { class: "k", x: p.x + 7, y: p.y + 16 }, kindMark(it.kind)));
    g.append(el("svg:text", { x: p.x + 20, y: p.y + 16 }, fit(label, 21)));
    const pick = () => onPick && onPick(it.target || it.id);
    g.addEventListener("click", pick);
    g.addEventListener("keydown", ev => { if (ev.key === "Enter") pick(); });
    svg.append(g);
    groups.set(it.id, g);
  }
  return {
    svg,
    mark(id) {
      for (const [k, g] of groups) g.classList.toggle("hl", k === id);
    },
  };
}

export const LEGEND = [["added", "var(--add)"], ["changed", "var(--chg)"], ["renamed", "var(--ren)"], ["moved", "var(--mov)"], ["removed", "var(--rem)"], ["neighbour", "#3a4757"]];
