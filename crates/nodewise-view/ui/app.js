// The page: two screens (Live, Project) chosen by the address's hash, and the live stream.
import { api, el, projectName, setProjects, prefs } from "./util.js";
import { mountLive, onTxn, openInLive, liveMounted } from "./live.js";
import { mountProject, onProjectTxn } from "./project.js";

const main = document.getElementById("main");
const select = document.getElementById("project");
const conn = document.getElementById("conn");
const tempBox = document.getElementById("temporary");
const tempLabel = document.getElementById("templabel");
const tempSwitch = document.getElementById("tempswitch");
let projects = [];
let screen = "";

async function loadProjects() {
  projects = await api("projects");
  setProjects(projects);
  projects.sort((a, b) => b.last - a.last || a.name.localeCompare(b.name));
  const cur = select.value;
  const option = p => el("option", { value: p.root, title: p.root }, `${p.name}${p.space ? "  ·  " + p.space : ""}  (${p.records})`);
  const main = projects.filter(p => !p.temporary), temp = projects.filter(p => p.temporary);
  // Temporary projects (scratch copies under /tmp) come last, and only while their switch is on.
  const showTemp = prefs.temporary;
  select.replaceChildren(el("option", { value: "" }, "every project"), ...main.map(option),
    temp.length && (showTemp || temp.some(p => p.root === cur)) ? el("optgroup", { label: "temporary" }, temp.map(option)) : null);
  select.value = projects.some(p => p.root === cur) ? cur : "";
  tempSwitch.hidden = !temp.length;
  tempBox.checked = showTemp;
  tempLabel.textContent = `temporary (${temp.length})`;
  select.title = select.value || "every project";
}

/** `#/live`, `#/live/<root>/<id>`, `#/project/<root>[/<node>]`. */
function parse() {
  const h = location.hash.replace(/^#\/?/, "");
  const [name, a, b] = h.split("/");
  return { name: name || "live", a: a ? decodeURIComponent(a) : "", b: b ? decodeURIComponent(b) : "" };
}

async function route() {
  const r = parse();
  document.getElementById("nav-live").classList.toggle("on", r.name === "live");
  document.getElementById("nav-project").classList.toggle("on", r.name === "project");
  screen = r.name;
  document.title = select.value ? `${projectName(select.value)} · nodewise web` : "nodewise web";
  if (r.name === "project") {
    const root = r.a || select.value || (projects[0] && projects[0].root) || "";
    if (root) select.value = root;
    if (!root) { main.replaceChildren(el("div", { class: "placeholder", style: "padding:24px" }, "No project has nodewise active on this machine yet: `nodewise setup` in a project puts it on the list.")); return; }
    document.title = `${projectName(root)} · nodewise web`;
    await mountProject(main, root, r.b);
    return;
  } else {
    if (r.a && r.b && liveMounted(select.value)) openInLive(r.a, r.b);
    else if (r.a && r.b) await mountLive(main, select.value, [r.a, r.b]);
    else await mountLive(main, select.value, null);
  }
}

tempBox.addEventListener("change", async () => {
  prefs.temporary = tempBox.checked;
  await loadProjects();
  if (parse().name === "live") await mountLive(main, select.value, null);
});

select.addEventListener("change", () => {
  select.title = select.value || "every project";
  const r = parse();
  if (r.name === "project" && select.value) location.hash = `#/project/${encodeURIComponent(select.value)}`;
  else route();
});

function listen() {
  const es = new EventSource("/api/events");
  es.addEventListener("open", () => { conn.textContent = "live"; conn.classList.add("on"); });
  es.addEventListener("error", () => { conn.textContent = "reconnecting"; conn.classList.remove("on"); });
  es.addEventListener("txn", e => {
    const s = JSON.parse(e.data);
    if (screen === "live") onTxn(s);
    else onProjectTxn(s);
    const p = projects.find(p => p.root === s.project);
    if (!p) loadProjects();
  });
  es.addEventListener("projects", () => loadProjects());
}

window.addEventListener("hashchange", route);
await loadProjects();
await route();
listen();

