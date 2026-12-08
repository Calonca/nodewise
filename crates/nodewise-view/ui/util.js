// Small helpers shared by the screens.

export async function api(path, params = {}) {
  const q = new URLSearchParams(params).toString();
  const r = await fetch(`/api/${path}${q ? "?" + q : ""}`);
  const v = await r.json();
  if (!r.ok) throw new Error(v.error || r.statusText);
  return v;
}

/** Makes an element: el("div", {class: "x", onclick: f}, child, "text", ...). */
export function el(tag, attrs = {}, ...kids) {
  const e = tag.includes(":") ? document.createElementNS("http://www.w3.org/2000/svg", tag.split(":")[1]) : document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "text") e.textContent = v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  for (const k of kids.flat()) if (k !== null && k !== undefined && k !== false) e.append(k instanceof Node ? k : String(k));
  return e;
}

export function clock(ms) {
  const d = new Date(ms);
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false });
}

export function when(ms) {
  const d = new Date(ms), now = new Date();
  if (d.toDateString() === now.toDateString()) return clock(ms);
  return d.toLocaleDateString([], { month: "short", day: "numeric" }) + " " + clock(ms).slice(0, 5);
}

export function seconds(ms) {
  if (ms == null) return "";
  return ms < 10000 ? (ms / 1000).toFixed(1) + " s" : Math.round(ms / 1000) + " s";
}

/** The last part of a module path: `calc_core::format` -> `format`. */
export function shortMod(m) {
  if (!m) return "";
  const parts = m.split("::");
  return parts[parts.length - 1];
}

// The projects as the server names them: root -> {name, space, temporary, ...}.
const PROJECTS = new Map();
const pref = (k, d) => { try { const v = localStorage.getItem("nodewise." + k); return v === null ? d : JSON.parse(v); } catch { return d; } };
const keep = (k, v) => { try { localStorage.setItem("nodewise." + k, JSON.stringify(v)); } catch { /* private mode */ } };
export const prefs = {
  get temporary() { return pref("temporary", false); },
  set temporary(v) { keep("temporary", v); },
  get newestFirst() { return pref("newestFirst", false); },
  set newestFirst(v) { keep("newestFirst", v); },
};

export function setProjects(list) {
  PROJECTS.clear();
  for (const p of list) PROJECTS.set(p.root, p);
}
export function projectOf(root) { return PROJECTS.get(root); }

/** A project's name in the owner's terms (repository · branch · subfolder), from the server. */
export function projectName(root) {
  if (!root) return "";
  const p = PROJECTS.get(root);
  if (p) return p.name;
  const parts = root.split("/").filter(Boolean);
  return parts.slice(-2).join("/");
}

/** The owner's space (such as a terminal or editor workspace) the project's folder belongs to. */
export function projectSpace(root) {
  const p = PROJECTS.get(root);
  return p ? p.space || "" : "";
}

/** Shown in "every project": temporary projects only while their switch is on. */
export function shown(root) {
  const p = PROJECTS.get(root);
  return !p || !p.temporary || prefs.temporary;
}

/** Who ran a change, short: the program, the session's first characters, and the agent's name. */
export function who(w) {
  if (!w) return "";
  const agent = (w.agent || "").split("_")[0];
  const s = w.session ? w.session.slice(0, 8) : "";
  const base = [agent, s].filter(Boolean).join(" ") || "unknown";
  return w.name && w.name !== w.agent ? `${base} (${w.name})` : base;
}

/** "Who, where": who ran it, and the space it ran in when the project's folder has one. */
export function whoWhere(w, root) {
  const sp = projectSpace(root);
  return sp ? `${who(w)}, in ${sp}` : who(w);
}

/** A change's one time figure: from its start to its end, as the owner waited for it. */
export function wall(r) {
  return r.ended && r.started ? r.ended - r.started : null;
}

/** The status shown: a change left running by a process that died is interrupted. */
export function status(s) {
  if (s.status === "running" && (s.running_dead)) return "interrupted";
  return s.status;
}

const plural = (n, one, many) => `${n} ${n === 1 ? one : many || one + "s"}`;
const kindWord = k => (k === "function" || k === "method" || k === "type" || k === "component" || k === "constant" || k === "test" || k === "macro") ? k : "node";

/**
 * A change in one plain line: "renamed parse to parse_line, 3 callers updated", "added function
 * clamp to module text", "moved 5 nodes from a to b". Takes a summary (nodes as [change, name,
 * kind, module], from as "name|module").
 */
export function sentence(s) {
  const nodes = (s.nodes || []).map((n, i) => {
    const [change, name, kind, module] = n;
    const f = (s.from || [])[i];
    const [fromName, fromMod] = f ? f.split("|") : [null, null];
    return { change, name, kind, module, fromName, fromMod };
  });
  const by = c => nodes.filter(n => n.change === c);
  const parts = [];
  // A class whose own methods changed counts once.
  const changed = by("changed").filter(n => !by("changed").some(m => m !== n && m.name.startsWith(n.name + ".")));
  const renamed = by("renamed");
  renamed.forEach((n, i) => {
    let p = `renamed ${n.fromName} to ${n.name}`;
    if (i === 0 && changed.length) p += `, ${plural(changed.length, "caller")} updated`;
    parts.push(p);
  });
  const groups = (list, key) => {
    const m = new Map();
    for (const n of list) { const k = key(n); if (!m.has(k)) m.set(k, []); m.get(k).push(n); }
    return [...m.entries()];
  };
  for (const [k, list] of groups(by("moved"), n => n.fromMod + ">" + n.module)) {
    const [a, b] = k.split(">");
    const what = list.length === 1 ? `${kindWord(list[0].kind)} ${list[0].name}` : plural(list.length, "node");
    const renamedToo = list.length === 1 && list[0].fromName && list[0].fromName !== list[0].name ? ` (was ${list[0].fromName})` : "";
    parts.push(`moved ${what}${renamedToo} from ${shortMod(a)} to ${shortMod(b)}`);
  }
  for (const [mod, list] of groups(by("added"), n => n.module)) {
    if (list.length === 1) parts.push(`added ${kindWord(list[0].kind)} ${list[0].name} to module ${shortMod(mod)}`);
    else parts.push(`added ${plural(list.length, "node")} to module ${shortMod(mod)} (${list.slice(0, 4).map(n => n.name).join(", ")}${list.length > 4 ? ", …" : ""})`);
  }
  for (const [mod, list] of groups(by("removed"), n => n.module)) {
    if (list.length === 1) parts.push(`removed ${kindWord(list[0].kind)} ${list[0].name} from module ${shortMod(mod)}`);
    else parts.push(`removed ${plural(list.length, "node")} from module ${shortMod(mod)}`);
  }
  if (!renamed.length && changed.length) {
    if (changed.length <= 2) parts.push(`changed ${changed.map(n => n.name).join(" and ")}`);
    else {
      const mods = [...new Set(changed.map(n => shortMod(n.module)))];
      parts.push(`changed ${plural(changed.length, "node")} in ${mods.slice(0, 3).join(", ")}${mods.length > 3 ? ", …" : ""}`);
    }
  }
  const [la, lr] = s.links || [0, 0];
  if (parts.length && (la || lr)) {
    const l = [la ? `${la} added` : "", lr ? `${lr} removed` : ""].filter(Boolean).join(", ");
    parts.push(`links: ${l}`);
  }
  if (!parts.length) {
    const files = (s.files || []).map(f => f[0].split("/").pop());
    if (files.length) parts.push(`edited ${files.slice(0, 3).join(", ")}${files.length > 3 ? ", …" : ""}`);
    else if ((s.ops || []).length) parts.push(`tried ${[...new Set(s.ops)].join(", ")}`);
    else parts.push("no change");
  }
  let out = parts.join("; ");
  return out.charAt(0).toUpperCase() + out.slice(1);
}

/** A full record as a summary, for `sentence`. */
export function summaryOf(r) {
  return {
    nodes: r.model.nodes.map(n => [n.change, n.name, n.kind, n.module]),
    from: r.model.nodes.map(n => n.from ? `${n.from.name}|${n.from.module}` : null),
    links: [r.model.links_added.length, r.model.links_removed.length],
    files: r.files.map(f => [f.path, f.added, f.removed]),
    ops: r.ops.map(o => o.op),
  };
}
