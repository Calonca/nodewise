//! `nodewise help`: what an agent reads when it needs it, beyond the short skill (`skill/help/`).

/// The topics: name, what it holds, the text.
pub const TOPICS: [(&str, &str, &str); 11] = [
    (
        "flow",
        "a feature in few calls: plan, batch, one verdict; the examples are the tests",
        include_str!("../help/flow.md"),
    ),
    ("change", "the plain change format, and every op that changes code", include_str!("../help/change.md")),
    ("read", "reading through nodewise: show, find, callers, shape", include_str!("../help/read.md")),
    (
        "contracts",
        "what a contract holds, and what trips agents up in one",
        include_str!("../help/contracts.md"),
    ),
    ("ui", "UI examples, how the harness names what it sees, the stage", include_str!("../help/ui.md")),
    ("app", "an app from an empty folder, a feature in three calls, adopt", include_str!("../help/app.md")),
    ("parallel", "agents in worktrees, merging, the target folder", include_str!("../help/parallel.md")),
    ("debug", "debug, time, isolate, slow on purpose", include_str!("../help/debug.md")),
    ("js", "JavaScript: a project of mods, shared modules, their verdict", include_str!("../help/js.md")),
    (
        "notes",
        "notes after each change and the project's rules ([notes], [[rule]] in nodewise.toml)",
        include_str!("../help/notes.md"),
    ),
    ("split", "a large crate split in two: the plan, the change, undo", include_str!("../help/split.md")),
];

/// The text of a topic, or with none the list of topics.
pub fn text(topic: Option<&str>) -> anyhow::Result<String> {
    match topic {
        None => {
            let mut out = String::from("nodewise help <topic>:\n");
            for (n, d, _) in TOPICS {
                out.push_str(&format!("  {n:<10} {d}\n"));
            }
            out.push_str("A command's flags: `nodewise <command> --help`.\n");
            Ok(out)
        }
        Some(t) => match TOPICS.iter().find(|(n, _, _)| *n == t) {
            Some((_, _, text)) => Ok(text.to_string()),
            None => anyhow::bail!(
                "no topic `{t}`: {} (a command's flags: nodewise {t} --help)",
                TOPICS.iter().map(|(n, _, _)| *n).collect::<Vec<_>>().join(", ")
            ),
        },
    }
}
