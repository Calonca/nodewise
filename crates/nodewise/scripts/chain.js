// Two dependent steps in one call: the callers of `evaluate`, then what each of them calls.
// Then a wrong node name: the operation throws, the script catches it and goes on.
const callers = nodewise.callers("evaluate").map(l => l.from);
const out = {};
for (const c of callers) {
  out[nodewise.node(c).node.name] = nodewise.callees(c).map(l => l.to.split("::").pop());
}
try {
  nodewise.node("no_such_node");
} catch (e) {
  print("caught:", e.message);
}
out
