// The Project screen: what nodewise sees of one project, context first and detail on demand.
//   Level 1: the modules as blocks in their crate (or mod), sized by code, with "uses" arrows.
//   Level 2: one module opened in place: its types as class boxes, its functions, the calls among
//            them, and stubs for calls that leave it or come in.
//   Level 3: one node in the side drawer: code, signature, contract, users and uses, pictures,
//            notes, and the changes that touched it.
// Layout is by fixed rules (ranks by dependency, then names): the same project lands the same.
import { api, el, when, shortMod, who, whoWhere, sentence, status, projectName, projectSpace } from "./util.js";
import { edgePath, kindMark } from "./graph.js";

let S = null; // the screen's state

const OVERLAYS = [
  ["", "nothing"],
  ["changed", "changed lately"],
  ["unused", "never used"],
  ["unknown", "links nodewise marks unknown"],
  ["breaches", "rule breaches and notes"],
  ["size", "size"],
];

export async function mountProject(main, root, sel) {
  const keep = S && S.root === root ? S : null;
  S = {
    root, main, model: null, txns: [],
    open: null, node: null,
    overlay: keep ? keep.overlay : "", flow: keep ? keep.flow : [], query: keep ? keep.query : "",
  };
  if (sel && sel.startsWith("m:")) { S.open = sel.slice(2); S.node = null; }
  if (sel && sel.startsWith("n:")) { S.node = sel.slice(2); }
  S.side = el("aside", { class: "pside" });
  S.map = el("div", { class: "pmap" });
  S.drawer = el("aside", { class: "pdrawer" });
  main.replaceChildren(el("div", { class: "project" }, S.side, S.map, S.drawer));
  try {
    [S.model, S.txns] = await Promise.all([api("model", { project: root }), api("txns", { project: root, limit: 400 })]);
  } catch (e) {
    S.map.replaceChildren(el("div", { class: "note", style: "padding:24px" }, `This project cannot be shown: ${e.message}`));
    return;
  }
  index();
  // A node is seen in its module, opened around it.
  if (S.node && S.byId.has(S.node)) S.open = S.byId.get(S.node).module;
  draw();
}

/** A change recorded in this project: the model is read again, the view kept. */
let pending = null;
export function onProjectTxn(s) {
  if (!S || s.project !== S.root || s.status === "running") return;
  clearTimeout(pending);
  pending = setTimeout(async () => {
    try {
      [S.model, S.txns] = await Promise.all([api("model", { project: S.root }), api("txns", { project: S.root, limit: 400 })]);
      index();
      // The node in view was renamed or moved by the change: follow it.
      if (S.node && !S.byId.has(S.node)) {
        const old = S.node;
        const i = (s.from || []).findIndex(f => f && `${f.split("|")[1]}::${f.split("|")[0]}` === old);
        if (i >= 0) { const [, name, , module] = s.nodes[i]; go("n:" + `${module}::${name}`); return; }
        S.node = null;
      }
      if (S.open && !S.modById.has(S.open)) S.open = null;
      draw();
    } catch { /* the next change tries again */ }
  }, 400);
}

function go(sel) {
  location.hash = `#/project/${encodeURIComponent(S.root)}${sel ? "/" + encodeURIComponent(sel) : ""}`;
}

function index() {
  const m = S.model;
  S.byId = new Map(m.nodes.map(n => [n.id, n]));
  S.modById = new Map(m.modules.map(x => [x.id, x]));
  // Who uses whom, per node.
  S.users = new Map(); S.uses = new Map();
  for (const l of m.links) {
    if (!S.byId.has(l.from) || !S.byId.has(l.to)) continue;
    if (!S.uses.has(l.from)) S.uses.set(l.from, []);
    if (!S.users.has(l.to)) S.users.set(l.to, []);
    S.uses.get(l.from).push(l); S.users.get(l.to).push(l);
  }
  // How often each node changed in the recorded changes (newest 400), and by which.
  // A node's history goes with it through the renames and moves made after each change.
  const kept = S.txns.filter(t => t.status !== "error" && !t.undone).sort((a, b) => a.started - b.started);
  const renames = kept.map(t => {
    const m = new Map();
    t.nodes.forEach(([, name, , module], i) => {
      const f = (t.from || [])[i];
      if (f) m.set(`${f.split("|")[1]}::${f.split("|")[0]}`, `${module}::${name}`);
    });
    return m;
  });
  const now = (id, from) => { for (let k = from + 1; k < kept.length; k++) if (renames[k].has(id)) id = renames[k].get(id); return id; };
  S.touched = new Map();
  for (const [ti, t] of kept.entries()) {
    for (const [change, name, , module] of t.nodes) {
      const id = now(`${module}::${name}`, ti);
      if (!S.touched.has(id)) S.touched.set(id, []);
      S.touched.get(id).push({ t, change });
    }
  }
}

// ---------- overlays ----------

function nodeValue(n) {
  switch (S.overlay) {
    case "changed": return (S.touched.get(n.id) || []).length;
    case "unused": return n.unused ? 1 : 0;
    case "unknown": return (S.model.links.filter(l => l.unknown && (l.from === n.id || l.to === n.id)).length) + (n.unsure ? 1 : 0);
    case "breaches": return (n.failing ? n.failing.length : 0) + (n.notes ? n.notes.length : 0);
    case "size": return n.lines[1] - n.lines[0] + 1;
    default: return 0;
  }
}
const OVER_COLOR = { changed: "226,180,90", unused: "133,148,165", unknown: "119,163,255", breaches: "229,112,122", size: "79,140,199" };

function modValue(mod) {
  if (!S.overlay) return 0;
  const ns = S.model.nodes.filter(n => n.module === mod.id);
  if (S.overlay === "size") return mod.lines;
  return ns.reduce((s, n) => s + nodeValue(n), 0);
}

function tint(v, max) {
  if (!S.overlay || !v) return null;
  const a = 0.12 + 0.5 * Math.min(1, v / Math.max(1, max));
  return `rgba(${OVER_COLOR[S.overlay]},${a.toFixed(2)})`;
}

// ---------- level 1 and 2: the map ----------

const BW = 210;

function isTests(mod) { return /(^|::)tests?$/.test(mod.id); }

/** Ranks by "uses": what uses comes left of what it uses; a cycle is cut where it closes. */
function ranks(ids, edges) {
  const r = new Map(ids.map(i => [i, 0]));
  for (let k = 0; k < ids.length; k++) {
    let moved = false;
    for (const e of edges) {
      if (e.from === e.to || !r.has(e.from) || !r.has(e.to)) continue;
      const want = r.get(e.from) + 1;
      if (want > r.get(e.to) && want < ids.length) { r.set(e.to, want); moved = true; }
    }
    if (!moved) break;
  }
  return r;
}

function aggregate() {
  const m = S.model;
  const modEdges = new Map();
  for (const l of m.links) {
    const a = S.byId.get(l.from), b = S.byId.get(l.to);
    if (!a || !b || a.module === b.module) continue;
    const k = a.module + ">" + b.module;
    if (!modEdges.has(k)) modEdges.set(k, { from: a.module, to: b.module, n: 0, unknown: 0 });
    const e = modEdges.get(k);
    if (l.unknown) e.unknown++; else e.n++;
  }
  // Shared code: one block, linked to every module (or mod) that holds a copy.
  const holds = [];
  for (const n of m.nodes) {
    if (!n.placements) continue;
    for (const f of n.placements) {
      const holder = m.modules.find(x => x.files.includes(f) && x.id !== n.module);
      const cont = holder ? null : m.containers.find(c => f.split("/").includes(c.id));
      holds.push({ from: holder ? holder.id : null, cont: cont ? cont.id : null, to: n.module, file: f });
    }
  }
  return { modEdges: [...modEdges.values()], holds };
}

function layoutMap(agg) {
  const m = S.model;
  const mods = m.modules.filter(x => x.nodes > 0);
  const contOf = x => x.crate || "workspace";
  const conts = [...new Set(mods.map(contOf))];
  const contEdges = [];
  for (const e of agg.modEdges) {
    const a = S.modById.get(e.from), b = S.modById.get(e.to);
    if (a && b && contOf(a) !== contOf(b)) contEdges.push({ from: contOf(a), to: contOf(b) });
  }
  for (const h of agg.holds) {
    const from = h.from ? contOf(S.modById.get(h.from)) : h.cont;
    const to = S.modById.get(h.to);
    if (from && to) contEdges.push({ from, to: contOf(to) });
  }
  const cr = ranks(conts.sort(), contEdges);
  const anyOpen = !!S.open;
  const size = mod => {
    if (mod.id === S.open) return S.inner ? { w: S.inner.w, h: S.inner.h + 34 } : { w: BW, h: 80 };
    const pic = !anyOpen && modPicture(mod);
    if (anyOpen) return { w: 170, h: 26 + Math.min(30, Math.round(Math.sqrt(mod.lines) * 1.2)) };
    return { w: BW, h: 46 + Math.min(110, Math.round(Math.sqrt(mod.lines) * 4)) + (pic ? 96 : 0) };
  };
  const MAXH = anyOpen ? 900 : 620;
  const frames = [];
  const boxes = new Map();
  const cols = new Map();
  for (const c of conts) {
    const r = cr.get(c);
    if (!cols.has(r)) cols.set(r, []);
    cols.get(r).push(c);
  }
  let x = 16;
  for (const r of [...cols.keys()].sort((a, b) => a - b)) {
    let y = 16, colW = 0;
    for (const c of cols.get(r).sort()) {
      const inC = mods.filter(mm => contOf(mm) === c);
      const mr = ranks(inC.map(mm => mm.id).sort(), agg.modEdges);
      inC.sort((a, b) => (isTests(a) - isTests(b)) || mr.get(a.id) - mr.get(b.id) || a.id.localeCompare(b.id));
      // Modules in sub-columns, each up to MAXH tall (an opened module stands alone in its own).
      const sub = [];
      let cur = [], curH = 0;
      for (const mod of inC) {
        const s = size(mod);
        if (cur.length && (curH + s.h > MAXH || mod.id === S.open || (cur.length === 1 && cur[0].mod.id === S.open))) { sub.push(cur); cur = []; curH = 0; }
        cur.push({ mod, s });
        curH += s.h + 10;
      }
      if (cur.length) sub.push(cur);
      let fx = x + 10, fh = 0;
      for (const col of sub) {
        let fy = y + 30, w = 0;
        for (const { mod, s } of col) {
          boxes.set(mod.id, { x: fx, y: fy, w: s.w, h: s.h, mod });
          fy += s.h + 10;
          w = Math.max(w, s.w);
        }
        fx += w + 14;
        fh = Math.max(fh, fy - y);
      }
      const fw = fx - x - 4;
      frames.push({ id: c, x, y, w: fw, h: fh + 2 });
      y += fh + 30;
      colW = Math.max(colW, fw);
    }
    x += colW + 70;
  }
  const W = Math.max(...frames.map(f => f.x + f.w), 400) + 20;
  const H = Math.max(...frames.map(f => f.y + f.h), 300) + 20;
  return { frames, boxes, W, H };
}

function modPicture(mod) {
  const ns = S.model.nodes.filter(n => n.module === mod.id && n.pictures && n.pictures.length);
  if (!ns.length) {
    const c = S.model.containers.find(c => c.id === mod.crate);
    return c && c.picture && mod.id.endsWith("::main") ? c.picture : null;
  }
  const short = shortMod(mod.id);
  const best = ns.find(n => n.name === short) || ns[0];
  return best.pictures[0];
}

function pictureUrl(rel) {
  return `/api/picture?project=${encodeURIComponent(S.root)}&path=${encodeURIComponent(rel)}`;
}

/** Level 2: the opened module's diagram, laid out in its own coordinates. */
function layoutInner(modId) {
  const m = S.model;
  const ns = m.nodes.filter(n => n.module === modId && n.kind !== "manifest" && n.kind !== "build script");
  const ownerOf = n => n.kind === "method" ? (n.owner || (n.name.includes(".") ? n.name.split(".")[0] : null)) : null;
  const classes = new Map();
  for (const n of ns) if ((n.kind === "type" || n.kind === "component") && !n.name.includes(".")) classes.set(n.name, { head: n, rows: [] });
  const free = [];
  for (const n of ns) {
    const o = ownerOf(n);
    if (o) {
      if (!classes.has(o)) classes.set(o, { head: null, name: o, rows: [] });
      classes.get(o).rows.push(n);
    } else if (!classes.has(n.name) || classes.get(n.name).head !== n) free.push(n);
  }
  // Classes that hold methods first, then plain types; functions in their own column.
  const cls = [...classes.values()].sort((a, b) => (b.rows.length > 0) - (a.rows.length > 0) || (a.head ? a.head.name : a.name).localeCompare(b.head ? b.head.name : b.name));
  free.sort((a, b) => (a.kind === "test") - (b.kind === "test") || a.lines[0] - b.lines[0]);
  const CW = 200, RH = 17, HH = 24, IN = 150, OUT = 170, GAP = 18;
  const place = new Map(); // node id -> {x, y, w, h}
  const shapes = [];
  const left = IN + 20;
  let colX = [left, left + CW + GAP];
  let colY = [10, 10];
  for (const c of cls) {
    const i = colY[0] <= colY[1] ? 0 : 1;
    const h = HH + c.rows.length * RH + (c.rows.length ? 6 : 0);
    const box = { x: colX[i], y: colY[i], w: CW, h };
    shapes.push({ type: "class", c, box });
    if (c.head) place.set(c.head.id, { x: box.x, y: box.y, w: CW, h: HH });
    c.rows.forEach((n, ri) => place.set(n.id, { x: box.x, y: box.y + HH + 2 + ri * RH, w: CW, h: RH }));
    colY[i] += h + GAP;
  }
  const fx = cls.length ? left + 2 * (CW + GAP) : left;
  let fy = 10;
  for (const n of free) {
    const box = { x: fx, y: fy, w: CW, h: 22 };
    shapes.push({ type: "fn", n, box });
    place.set(n.id, box);
    fy += 22 + 6;
  }
  const innerW = (free.length ? fx + CW : Math.max(...colX.map((x, i) => colY[i] > 10 ? x + CW : left))) + 20;
  // Stubs: calls that leave (right) and come in (left), one per other module.
  const out = new Map(), inn = new Map();
  const internal = [];
  for (const l of m.links) {
    const a = S.byId.get(l.from), b = S.byId.get(l.to);
    if (!a || !b) continue;
    if (a.module === modId && b.module === modId) internal.push(l);
    else if (a.module === modId) { if (!out.has(b.module)) out.set(b.module, []); out.get(b.module).push(l); }
    else if (b.module === modId) { if (!inn.has(a.module)) inn.set(a.module, []); inn.get(a.module).push(l); }
  }
  const stubs = [];
  let sy = 10;
  for (const [mod, ls] of [...out.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
    stubs.push({ side: "out", mod, ls, box: { x: innerW, y: sy, w: OUT - 10, h: 22 } }); sy += 28;
  }
  let iy = 10;
  for (const [mod, ls] of [...inn.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
    stubs.push({ side: "in", mod, ls, box: { x: 4, y: iy, w: IN, h: 22 } }); iy += 28;
  }
  const w = innerW + (out.size ? OUT : 0) + 10;
  const h = Math.max(...colY, fy, sy, iy) + 6;
  return { w: Math.max(w, 260), h, shapes, place, internal, stubs };
}

function draw() {
  drawSide();
  if (S.open && S.modById.has(S.open)) S.inner = layoutInner(S.open); else { S.inner = null; S.open = null; }
  const agg = aggregate();
  const L = layoutMap(agg);
  const svg = el("svg:svg", { viewBox: `0 0 ${L.W} ${L.H}`, width: L.W, height: L.H, class: "map", role: "img", "aria-label": "The project's modules and what uses what" });
  svg.append(markers());
  const mods = [...L.boxes.values()];
  const max = Math.max(1, ...mods.map(b => modValue(b.mod)));
  for (const f of L.frames) {
    const c = S.model.containers.find(c => c.id === f.id) || { kind: "crate" };
    svg.append(el("svg:g", { class: "frame" },
      el("svg:rect", { x: f.x, y: f.y, width: f.w, height: f.h, rx: 8 }),
      el("svg:text", { x: f.x + 12, y: f.y + 20 }, `${f.id || "workspace"}`, el("svg:tspan", { class: "k", dx: 8 }, c.kind))));
  }
  // Uses between modules, thick by how many links.
  const edgeEls = [];
  for (const e of agg.modEdges) {
    const a = L.boxes.get(e.from), b = L.boxes.get(e.to);
    if (!a || !b) continue;
    const n = e.n + e.unknown;
    const wdt = (1 + Math.log2(n) * 1.1).toFixed(2);
    const tests = isTests(a.mod) || isTests(b.mod);
    const p = el("svg:path", { class: `me${e.n ? "" : " unknown"}${tests ? " tests" : ""}`, d: edgePath(a, b), "stroke-width": wdt, "marker-end": "url(#pm-arrow)", "data-a": e.from, "data-b": e.to },
      el("svg:title", {}, `${e.from} uses ${e.to}: ${e.n} link${e.n === 1 ? "" : "s"}${e.unknown ? `, ${e.unknown} unknown` : ""}`));
    edgeEls.push(p);
    svg.append(p);
  }
  for (const h of agg.holds) {
    const b = L.boxes.get(h.to);
    const a = h.from ? L.boxes.get(h.from) : L.frames.find(f => f.id === h.cont);
    if (!a || !b) continue;
    svg.append(el("svg:path", { class: "me holds", d: edgePath(a, b), "data-a": h.from || h.cont, "data-b": h.to }, el("svg:title", {}, `${h.file} holds a copy of the shared code in ${h.to}`)));
  }
  for (const b of mods) {
    if (b.mod.id === S.open) svg.append(drawOpen(b, L));
    else svg.append(drawBlock(b, max, edgeEls));
  }
  const wrap = el("div", { class: "mapwrap" }, svg);
  const bar = el("div", { class: "mapbar" },
    S.open ? el("button", { class: "btn", onclick: () => go("") }, "Close the module") : el("span", { class: "hint" }, "Choose a module to open it in place; choose a node to see it whole."),
    el("span", { class: "spacer" }),
    el("span", { class: "hint linksnote" }, linksNote(S.model)));
  S.map.replaceChildren(bar, wrap);
  // Keep the opened module in view.
  if (S.open) {
    const b = L.boxes.get(S.open);
    requestAnimationFrame(() => wrap.scrollTo({ left: Math.max(0, b.x - 120), top: Math.max(0, b.y - 60) }));
  }
  drawDrawer();
}

/** What the arrows on screen are worth, and what to do when they are only guesses. */
function linksNote(m) {
  switch (m.links_from) {
    case "typescript":
      return "Arrows are exact: the TypeScript server resolved each call. A call on a value whose type it could not tell is drawn dashed (unknown).";
    case "rust-analyzer":
      return "Arrows are exact: rust-analyzer resolved each call.";
    case "partly":
      return `Arrows are exact except in ${m.links_stale} file${m.links_stale === 1 ? "" : "s"} changed since rust-analyzer last read them: there they come from matching names. \`nodewise index\` in the project reads them again in the background.`;
    case "names":
      return "Arrows are guesses from matching names: rust-analyzer has not read this project yet. A call may point to another function of the same name, and calls through traits or closures may be missing. \`nodewise index\` in the project starts rust-analyzer in the background; the arrows become exact once it finishes.";
    default:
      return m.precise || "";
  }
}

function markers() {
  return el("svg:defs", {},
    el("svg:marker", { id: "pm-arrow", viewBox: "0 0 8 8", refX: 7, refY: 4, markerWidth: 5, markerHeight: 5, orient: "auto-start-reverse", markerUnits: "userSpaceOnUse" },
      el("svg:path", { d: "M0,0 L8,4 L0,8 z", fill: "#5d6b7b" })),
    el("svg:marker", { id: "pm-small", viewBox: "0 0 8 8", refX: 7, refY: 4, markerWidth: 6, markerHeight: 6, orient: "auto-start-reverse", markerUnits: "userSpaceOnUse" },
      el("svg:path", { d: "M0,0 L8,4 L0,8 z", fill: "#6b7a8c" })),
    el("svg:marker", { id: "pm-hot", viewBox: "0 0 8 8", refX: 7, refY: 4, markerWidth: 6, markerHeight: 6, orient: "auto-start-reverse", markerUnits: "userSpaceOnUse" },
      el("svg:path", { d: "M0,0 L8,4 L0,8 z", fill: "#77a3ff" })));
}

function drawBlock(b, max, edgeEls) {
  const mod = b.mod;
  const v = modValue(mod);
  const fill = tint(v, max);
  const tests = isTests(mod);
  const g = el("svg:g", { class: `mb${tests ? " tests" : ""}`, tabindex: 0, "data-id": mod.id });
  g.append(el("svg:title", {}, `${mod.id}\n${mod.nodes} nodes, ${mod.lines} lines${mod.roots ? `\n${mod.roots} entry points` : ""}`));
  g.append(el("svg:rect", { x: b.x, y: b.y, width: b.w, height: b.h, rx: 5, style: fill ? `fill:${fill}` : null }));
  const compact = !!S.open;
  g.append(el("svg:text", { class: "t", x: b.x + 10, y: b.y + (compact ? 17 : 20) }, fitText(modLabel(mod.id), compact ? 18 : 22)));
  if (mod.roots) g.append(el("svg:text", { class: "entry", x: b.x + b.w - 10, y: b.y + (compact ? 17 : 20), "text-anchor": "end" }, `▸${mod.roots}`, el("svg:title", {}, `${mod.roots} entry points: where the program or the host starts`)));
  if (!compact) {
    g.append(el("svg:text", { class: "m", x: b.x + 10, y: b.y + 37 }, `${mod.nodes} nodes, ${mod.lines} lines`));
    const pic = modPicture(mod);
    if (pic) g.append(el("svg:image", { href: pictureUrl(pic), x: b.x + 8, y: b.y + b.h - 102, width: b.w - 16, height: 94, preserveAspectRatio: "xMidYMid meet" }));
  }
  if (S.overlay && v) g.append(el("svg:text", { class: "ov", x: b.x + b.w - (compact && mod.roots ? 44 : 10), y: compact ? b.y + 17 : b.y + b.h - 8, "text-anchor": "end" }, S.overlay === "size" ? `${v} lines` : String(v)));
  const hot = on => { for (const p of edgeEls) if (p.dataset.a === mod.id || p.dataset.b === mod.id) p.classList.toggle("hot", on); };
  g.addEventListener("mouseenter", () => hot(true));
  g.addEventListener("mouseleave", () => hot(false));
  g.addEventListener("focus", () => hot(true));
  g.addEventListener("blur", () => hot(false));
  g.addEventListener("click", () => go("m:" + mod.id));
  g.addEventListener("keydown", e => { if (e.key === "Enter") go("m:" + mod.id); });
  return g;
}

/** A module's name in its block: the last part, or `eval tests` for a test module. */
function modLabel(id) {
  const p = id.split("::");
  return tests(p) ? `${p[p.length - 2] || ""} tests`.trim() : p[p.length - 1];
  function tests(p) { return p.length > 1 && /^tests?$/.test(p[p.length - 1]); }
}

function fitText(s, n) { return s.length > n ? s.slice(0, n - 1) + "…" : s; }

function drawOpen(b, L) {
  const I = S.inner;
  const mod = b.mod;
  const g = el("svg:g", { class: "open" });
  g.append(el("svg:rect", { class: "ob", x: b.x, y: b.y, width: b.w, height: b.h, rx: 6 }));
  g.append(el("svg:text", { class: "t", x: b.x + 12, y: b.y + 21 }, mod.id, el("svg:tspan", { class: "m", dx: 10 }, `${mod.nodes} nodes, ${mod.lines} lines`)));
  const ox = b.x, oy = b.y + 34;
  const at = r => ({ x: ox + r.x, y: oy + r.y, w: r.w, h: r.h });
  const nodes = S.model.nodes.filter(n => n.module === mod.id);
  const max = Math.max(1, ...nodes.map(nodeValue));
  // Calls inside the module, then stubs for those that leave or come in.
  for (const l of I.internal) {
    const a = I.place.get(l.from), c = I.place.get(l.to);
    if (!a || !c) continue;
    g.append(el("svg:path", { class: `ie${l.unknown ? " unknown" : ""}`, d: edgePath(at(a), at(c)), "marker-end": "url(#pm-small)" }));
  }
  for (const s of I.stubs) {
    const sb = at(s.box);
    const uniq = new Set(s.ls.map(l => s.side === "out" ? l.from : l.to));
    for (const id of uniq) {
      const p = I.place.get(id);
      if (!p) continue;
      g.append(el("svg:path", { class: "ie stub", d: s.side === "out" ? edgePath(at(p), sb) : edgePath(sb, at(p)), "marker-end": "url(#pm-small)" }));
    }
    const sg = el("svg:g", { class: `stub ${s.side}`, tabindex: 0 });
    sg.append(el("svg:rect", { x: sb.x, y: sb.y, width: sb.w, height: sb.h, rx: 11 }));
    const same = I.stubs.filter(o => modLabel(o.mod) === modLabel(s.mod)).length > 1;
    const name = same ? `${s.mod.split("::")[0]} ${modLabel(s.mod)}` : modLabel(s.mod);
    sg.append(el("svg:text", { x: sb.x + 10, y: sb.y + 15 }, `${s.side === "out" ? "→ " : "← "}${fitText(name, 15)} ${s.ls.length}`));
    sg.append(el("svg:title", {}, `${s.side === "out" ? "calls to" : "calls from"} ${s.mod}: ${s.ls.length}`));
    sg.addEventListener("click", () => go("m:" + s.mod));
    g.append(sg);
  }
  for (const sh of I.shapes) {
    if (sh.type === "class") {
      const bx = at(sh.box);
      const head = sh.c.head;
      const cg = el("svg:g", { class: "cls" });
      cg.append(el("svg:rect", { x: bx.x, y: bx.y, width: bx.w, height: bx.h, rx: 4 }));
      if (sh.c.rows.length) cg.append(el("svg:line", { x1: bx.x, x2: bx.x + bx.w, y1: bx.y + 24, y2: bx.y + 24 }));
      cg.append(nodeText(head, { x: bx.x, y: bx.y, w: bx.w, h: 24 }, head ? head.name : `${sh.c.name} (impl)`, true, max));
      for (const n of sh.c.rows) cg.append(nodeText(n, at(I.place.get(n.id)), n.name.includes(".") ? n.name.split(".").slice(1).join(".") : n.name, false, max));
      g.append(cg);
    } else {
      const bx = at(sh.box);
      const fg = el("svg:g", { class: `fn${sh.n.kind === "test" ? " test" : ""}` });
      fg.append(el("svg:rect", { x: bx.x, y: bx.y, width: bx.w, height: bx.h, rx: 4 }));
      fg.append(nodeText(sh.n, bx, sh.n.name, false, max));
      g.append(fg);
    }
  }
  return g;
}

/** One node's line in a class box or its own box: kind mark, name, marks for entry, overlay. */
function nodeText(n, bx, label, head, max) {
  const g = el("svg:g", { class: `nt${n && n.id === S.node ? " sel" : ""}${n && n.unused ? " unused" : ""}`, tabindex: n ? 0 : null });
  const v = n ? nodeValue(n) : 0;
  const fill = n ? tint(v, max) : null;
  g.append(el("svg:rect", { class: "hit", x: bx.x + 1, y: bx.y + 1, width: bx.w - 2, height: bx.h - 2, style: fill ? `fill:${fill}` : null }));
  const y = bx.y + bx.h / 2 + 4;
  if (n) g.append(el("svg:text", { class: "k", x: bx.x + 8, y }, kindMark(n.kind)));
  g.append(el("svg:text", { class: head ? "h" : "", x: bx.x + 22, y }, fitText(label, 24)));
  if (n && n.root && n.kind !== "test") g.append(el("svg:text", { class: "entry", x: bx.x + bx.w - 8, y, "text-anchor": "end" }, "▸", el("svg:title", {}, "entry point")));
  else if (n && S.overlay && v) g.append(el("svg:text", { class: "ov", x: bx.x + bx.w - 8, y, "text-anchor": "end" }, S.overlay === "size" ? String(v) : S.overlay === "unused" ? "unused" : String(v)));
  if (n) {
    g.append(el("svg:title", {}, `${n.kind} ${n.id}\n${n.signature}`));
    g.addEventListener("click", e => { e.stopPropagation(); go("n:" + n.id); });
    g.addEventListener("keydown", e => { if (e.key === "Enter") go("n:" + n.id); });
  }
  return g;
}

// ---------- the side panel: start, search, flow, overlays, outside ----------

function drawSide() {
  const m = S.model;
  const age = m.indexed ? when(m.indexed) : "unknown";
  const side = S.side;
  side.replaceChildren();
  side.append(el("div", { class: "sec" },
    el("div", { class: "pname", title: S.root }, projectName(S.root) || m.name),
    projectSpace(S.root) ? el("div", { class: "hint" }, `in the space ${projectSpace(S.root)}`) : "",
    el("div", { class: "mono small path", title: S.root }, S.root),
    el("div", { class: "hint" }, `${m.kind === "js" ? "mods" : "Rust"}, ${m.nodes.length} nodes in ${m.modules.filter(x => x.nodes).length} modules; nodewise's index as of ${age}`)));
  // Search by name.
  const results = el("div", { class: "results" });
  const input = el("input", { type: "search", placeholder: "Find a node by name", value: S.query, "aria-label": "Find a node by name" });
  const fill = () => {
    S.query = input.value;
    results.replaceChildren();
    const q = input.value.trim().toLowerCase();
    if (!q) return;
    const hits = m.nodes.filter(n => n.name.toLowerCase().includes(q) || n.id.toLowerCase().includes(q))
      .sort((a, b) => (a.name.toLowerCase().indexOf(q) - b.name.toLowerCase().indexOf(q)) || a.name.length - b.name.length).slice(0, 30);
    if (!hits.length) results.append(el("div", { class: "hint" }, "No node has that in its name."));
    for (const n of hits) results.append(nodeLink(n));
  };
  input.addEventListener("input", fill);
  side.append(el("div", { class: "sec" }, input, results));
  fill();
  // Where the outside reaches in, and a flow from there.
  const entries = m.nodes.filter(n => n.root && !["test", "manifest", "build script"].includes(n.kind)).sort((a, b) => a.module.localeCompare(b.module) || a.lines[0] - b.lines[0]);
  const flow = el("div", { class: "sec" }, el("h3", {}, "Follow a flow"));
  if (S.flow.length) {
    S.flow.forEach((id, i) => {
      const n = S.byId.get(id);
      if (!n) return;
      flow.append(el("div", { class: "step" }, el("span", { class: "no" }, String(i + 1)), nodeLink(n, () => { S.flow = S.flow.slice(0, i + 1); go("n:" + id); })));
    });
    const last = S.byId.get(S.flow[S.flow.length - 1]);
    const next = (S.uses.get(last.id) || []).map(l => S.byId.get(l.to)).filter((n, i, a) => n && a.indexOf(n) === i && n.kind !== "test");
    flow.append(el("div", { class: "hint", style: "margin:6px 0 2px" }, next.length ? "Next, it calls:" : "It calls nothing nodewise keeps: the flow ends here."));
    for (const n of next.slice(0, 16)) flow.append(nodeLink(n, () => { S.flow = [...S.flow, n.id]; go("n:" + n.id); }, "next"));
    flow.append(el("button", { class: "btn small", onclick: () => { S.flow = []; drawSide(); } }, "Start again"));
  } else {
    flow.append(el("div", { class: "hint" }, entries.length ? "Start at an entry point (where the program or the host comes in) and step through what it calls." : "nodewise found no entry point here."));
    for (const n of entries.slice(0, 24)) flow.append(nodeLink(n, () => { S.flow = [n.id]; go("n:" + n.id); }, "entry"));
  }
  side.append(flow);
  // Overlays, one at a time.
  const ov = el("div", { class: "sec" }, el("h3", {}, "Show over the map"));
  for (const [key, label] of OVERLAYS) {
    const count = key ? m.nodes.filter(n => { const o = S.overlay; S.overlay = key; const v = nodeValue(n); S.overlay = o; return v > 0; }).length : null;
    ov.append(el("label", { class: "radio" },
      el("input", { type: "radio", name: "overlay", value: key, checked: S.overlay === key, onchange: () => { S.overlay = key; draw(); } }),
      key === "unknown" && m.kind === "rust" ? "links known by name only" : label, key && key !== "size" ? el("span", { class: "hint" }, ` ${count}`) : ""));
  }
  side.append(ov);
  // Outside the model.
  const out = el("div", { class: "sec" }, el("h3", {}, "Not in the model"),
    el("div", { class: "hint" }, `${m.outside.count} file${m.outside.count === 1 ? "" : "s"} nodewise does not keep as nodes`));
  for (const f of m.outside.files.slice(0, 12)) out.append(el("div", { class: "mono small" }, f));
  if (m.outside.count > 12) out.append(el("div", { class: "hint" }, `and ${m.outside.count - 12} more`));
  for (const o of m.orphans) out.append(el("div", { class: "small bad" }, o));
  side.append(out);
}

function nodeLink(n, onclick, mark) {
  return el("a", { class: `nl${n.id === S.node ? " sel" : ""}`, href: "#", onclick: e => { e.preventDefault(); (onclick || (() => go("n:" + n.id)))(); }, title: n.id },
    el("span", { class: "k" }, kindMark(n.kind)), " ", el("span", {}, n.name), " ", el("span", { class: "hint" }, shortMod(n.module)),
    mark === "entry" ? el("span", { class: "entry" }, " ▸") : "");
}

// ---------- level 3: one node ----------

async function drawDrawer() {
  const d = S.drawer;
  if (!S.node) { d.classList.remove("on"); d.replaceChildren(); return; }
  d.classList.add("on");
  const id = S.node;
  let v;
  try { v = await api("node", { project: S.root, id }); }
  catch (e) { d.replaceChildren(el("div", { class: "note" }, `This node cannot be shown: ${e.message}`)); return; }
  if (S.node !== id) return;
  const n = v.node, mn = S.byId.get(id) || {};
  const close = el("button", { class: "btn small", onclick: () => go(S.open ? "m:" + S.open : "") }, "Close");
  const parts = [
    el("div", { class: "dh" }, el("div", {}, el("span", { class: "k" }, kindMark(n.kind)), " ", el("b", { class: "mono" }, n.name), el("div", { class: "hint" }, `${n.kind} in ${mn.module || n.module}, ${n.file}:${n.span.start_line}`)), close),
    el("pre", { class: "sig" }, n.signature),
  ];
  const raw = v.doc || n.doc || "";
  const doc = (Array.isArray(raw) ? raw.join("\n") : String(raw)).replace(/^\s*\/\/[\/!]\s?/gm, "").trim();
  if (doc) parts.push(el("div", { class: "doc" }, doc));
  const marks = [];
  if (mn.root) marks.push(el("span", { class: "entry" }, "entry point"));
  if (mn.unused) marks.push(el("span", { class: "hint" }, "nothing reaches it from an entry point"));
  if (mn.unsure) marks.push(el("span", { class: "hint" }, "its users are known by name only"));
  if (v.placements && v.placements.length > 1) marks.push(el("span", { class: "hint" }, `shared: one node in ${v.placements.length} placements (${v.placements.join(", ")})`));
  if (marks.length) parts.push(el("div", { class: "marks" }, marks));
  for (const f of mn.failing || []) parts.push(el("div", { class: "bad small" }, f));
  for (const f of mn.notes || []) parts.push(el("div", { class: "bad small" }, f));
  parts.push(neighbours(v));
  if (v.pictures && v.pictures.length) {
    parts.push(el("h3", {}, "What it draws"));
    parts.push(el("div", { class: "pics" }, v.pictures.slice(0, 6).map(p => el("img", { src: pictureUrl(p), alt: `${n.name}, one of its UI examples`, loading: "lazy" }))));
  }
  if (v.contract_text) parts.push(el("h3", {}, "Contract"), el("pre", { class: "code small" }, v.contract_text));
  if (v.source) {
    const start = v.code_start_line || n.span.start_line;
    parts.push(el("h3", {}, "Code"), el("pre", { class: "code" }, v.source.split("\n").map((l, i) => el("div", { class: "cl" }, el("span", { class: "no" }, String(start + i)), l))));
  }
  const ts = (S.touched.get(id) || []).slice().reverse();
  parts.push(el("h3", {}, "Changes that touched it"));
  if (!ts.length) parts.push(el("div", { class: "hint" }, "None recorded."));
  for (const { t, change } of ts.slice(0, 20)) {
    parts.push(el("a", { class: "tl", href: `#/live/${encodeURIComponent(S.root)}/${t.id}` },
      el("span", { class: "mono hint" }, when(t.started)), " ", el("span", { class: `t-${change}` }, change), " ", el("span", { class: status(t) }, status(t)), el("div", {}, sentence(t)), el("div", { class: "hint" }, whoWhere(t.who, t.project))));
  }
  d.replaceChildren(...parts);
  d.scrollTop = 0;
}

/** Who uses it and what it uses, one step each way, as a small drawing; any of them opens. */
function neighbours(v) {
  const n = v.node;
  const callers = dedupe(v.callers), callees = dedupe(v.callees);
  const unknown = v.unknown_callers || [];
  const H = 22, G = 6, W = 132;
  const rows = Math.max(callers.length, callees.length, 1);
  const h = rows * (H + G) + 10;
  const w = 3 * W + 60;
  const svg = el("svg:svg", { viewBox: `0 0 ${w} ${h}`, width: "100%", class: "nb", role: "img", "aria-label": "Who uses it and what it uses" });
  svg.append(markers());
  const mid = { x: W + 30, y: h / 2 - H / 2, w: W, h: H };
  const box = (b, label, id, cls) => {
    const g = el("svg:g", { class: `nbn ${cls}`, tabindex: id ? 0 : null });
    g.append(el("svg:rect", { x: b.x, y: b.y, width: b.w, height: b.h, rx: 4 }));
    g.append(el("svg:text", { x: b.x + 8, y: b.y + 15 }, fitText(label, 17)));
    if (id) {
      g.append(el("svg:title", {}, id));
      g.addEventListener("click", () => { if (S.flow.length) S.flow = [...S.flow, id]; go("n:" + id); });
    }
    return g;
  };
  callers.forEach((c, i) => {
    const b = { x: 4, y: 5 + i * (H + G), w: W, h: H };
    svg.append(el("svg:path", { class: "ie", d: edgePath(b, mid), "marker-end": "url(#pm-small)" }));
    svg.append(box(b, c.name || c.id.split("::").pop(), c.id, ""));
  });
  callees.forEach((c, i) => {
    const b = { x: 2 * W + 56, y: 5 + i * (H + G), w: W, h: H };
    svg.append(el("svg:path", { class: "ie", d: edgePath(mid, b), "marker-end": "url(#pm-small)" }));
    svg.append(box(b, c.name || c.id.split("::").pop(), c.id, ""));
  });
  svg.append(box(mid, n.name, null, "self"));
  const wrap = el("div", { class: "nbwrap" }, el("h3", {}, "Used by ", el("span", { class: "hint" }, `(${callers.length})`), el("span", { style: "flex:1" }), "Uses ", el("span", { class: "hint" }, `(${callees.length})`)), svg);
  if (!callers.length && !callees.length) wrap.append(el("div", { class: "hint" }, "No links: nothing uses it, and it uses nothing nodewise keeps."));
  if (unknown.length) wrap.append(el("div", { class: "hint" }, `Maybe also called by ${unknown.length} call${unknown.length === 1 ? "" : "s"} on a receiver nodewise could not resolve: ${[...new Set(unknown)].map(x => x.split("::").pop()).join(", ")}`));
  return wrap;
}

function dedupe(ls) {
  const seen = new Set();
  return (ls || []).filter(l => !seen.has(l.id) && seen.add(l.id));
}
