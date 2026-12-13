//! The operation table: every operation a script can call as `nodewise.<name>(...)`.
//!
//! One `Op` per operation: its description (`OpDef`, also the source of the TypeScript definitions
//! `nodewise api` prints) and its handler. A handler gets the arguments as JSON (the array of the call's
//! arguments) and returns JSON. To add an operation: write a handler and add one entry to `OPS`.

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::{index, query};
use nodewise_core::config::Project;
use nodewise_core::db::Db;

/// What a handler can reach: the project, and its database opened on first use.
pub struct Ctx {
    pub project: Project,
    db: RefCell<Option<Rc<Db>>>,
    /// The changes the script made, in order: each gets its line and one verdict after it.
    pub changes: RefCell<Vec<crate::edit::Change>>,
}

impl Ctx {
    pub fn new(project: Project) -> Self {
        Ctx { project, db: RefCell::new(None), changes: RefCell::new(vec![]) }
    }

    /// The database, read from disk on the first call and kept for the rest of the script.
    pub fn db(&self) -> Result<Rc<Db>> {
        if let Some(db) = &*self.db.borrow() {
            return Ok(db.clone());
        }
        let db = Rc::new(index::open(&self.project)?);
        *self.db.borrow_mut() = Some(db.clone());
        Ok(db)
    }

    /// The database with rust-analyzer's links around some nodes (`index::exact_around`), as the files
    /// are now: for what answers who uses them. Kept as loaded: the links of other nodes are not all there.
    pub fn exact_around(&self, ids: &[String], around: index::Around) -> Result<Rc<Db>> {
        let db = self.db()?;
        if db.js || (db.scip_ran && db.scip_stale.is_empty()) {
            return Ok(db);
        }
        let mut d = (*db).clone();
        index::exact_around(&self.project, &mut d, &ids.iter().cloned().collect(), around)?;
        Ok(Rc::new(d))
    }

    /// Forget the loaded database: an operation that changes it calls this so the next read sees the change.
    #[allow(dead_code)]
    pub fn reload(&self) {
        *self.db.borrow_mut() = None;
    }
}

/// An operation as the script sees it. `params` and `returns` are TypeScript type texts.
pub struct OpDef {
    pub name: &'static str,
    pub doc: &'static str,
    pub params: &'static [(&'static str, &'static str)],
    pub returns: &'static str,
}

pub type Handler = fn(&Ctx, Value) -> Result<Value>;

pub struct Op {
    pub def: OpDef,
    pub run: Handler,
}

static OPS: &[Op] = &[
    Op {
        def: OpDef {
            name: "find",
            doc: "Nodes whose name or id contains the text (case ignored; `*` matches anything).",
            params: &[("text", "string")],
            returns: "Node[]",
        },
        run: op_find,
    },
    Op {
        def: OpDef {
            name: "node",
            doc: "One node by id, name (`parse`, `Expr.eval`) or end of id: the node, its callers, its callees and its source.",
            params: &[("name", "string")],
            returns: "NodeView",
        },
        run: op_node,
    },
    Op {
        def: OpDef {
            name: "show",
            doc: "What `nodewise show` prints: the node, its doc and attributes, its type's fields, its last checks, callers and callees with their signatures, and its code (dedented). A file path gives the file's overview instead.",
            params: &[("name", "string")],
            returns: "ShowView",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let name = str_arg(&args, 0, "name")?;
            if let Some(f) = db
                .files
                .iter()
                .find(|f| f.path == name || (name.ends_with(".rs") && f.path.ends_with(name.as_str())))
            {
                return crate::showing::file_view(&cx.project, &db, &f.path);
            }
            let n = db.resolve(&name)?;
            crate::showing::node_view(&cx.project, &db, n, true)
        },
    },
    Op {
        def: OpDef {
            name: "callers",
            doc: "Who calls or uses a node: links whose `to` is the node.",
            params: &[("node", "string")],
            returns: "Link[]",
        },
        run: op_callers,
    },
    Op {
        def: OpDef {
            name: "callees",
            doc: "What a node calls or uses: links whose `from` is the node.",
            params: &[("node", "string")],
            returns: "Link[]",
        },
        run: op_callees,
    },
    Op {
        def: OpDef {
            name: "shape",
            doc: "Functions by shape: `(text) -> number`, `(&str, ..) -> Result`, `-> View`.",
            params: &[("pattern", "string")],
            returns: "Node[]",
        },
        run: op_shape,
    },
    Op {
        def: OpDef {
            name: "nodes",
            doc: "All nodes, filtered: by kind, only those missing a contract, only in a module and those under it (`calc_core::parser`).",
            params: &[("filter?", "{ kind?: Kind; missing?: boolean; module?: string }")],
            returns: "Node[]",
        },
        run: op_nodes,
    },
    Op {
        def: OpDef {
            name: "contract_set",
            doc: "Add or change a node's contract. `text` is the block without comment marks: `in x: number\\nout number\\nexample f(1) = 2`; a first line `contract <name>` is optional.",
            params: &[("node", "string"), ("text", "string")],
            returns: "Change",
        },
        run: op_contract_set,
    },
    Op {
        def: OpDef {
            name: "example_add",
            doc: "Add one example to a node's contract: `f(1, 2) = 3`, `f(\"x\") = error(bad)`, or a UI example `on click(button(\"7\")) then line = \"7\"`.",
            params: &[("node", "string"), ("example", "string")],
            returns: "Change",
        },
        run: op_example_add,
    },
    Op {
        def: OpDef {
            name: "body_set",
            doc: "Replace a node's body: a function's block (`{ ... }`), or a type's whole item. Refused if the file would not parse.",
            params: &[("node", "string"), ("body", "string")],
            returns: "Change",
        },
        run: op_body_set,
    },
    Op {
        def: OpDef {
            name: "body_replace",
            doc: "Replace one piece of a node's code (or a doc/non-code file): `old` (white space loose) becomes `new` (empty deletes lines). Options `nth`, `near`, `all` pick among multiple matches.",
            params: &[
                ("node", "string"),
                ("old", "string"),
                ("new", "string"),
                ("options?", "{ nth?: number; near?: number; all?: boolean }"),
            ],
            returns: "Change",
        },
        run: op_body_replace,
    },
    Op {
        def: OpDef {
            name: "replace_in",
            doc: "Replace `old` with `new` across many targets in one step: `callers:<node>`, a module (`nodewise::query`), `all`, or a list/comma-separated list of nodes.",
            params: &[("targets", "string | string[]"), ("old", "string"), ("new", "string")],
            returns: "Change",
        },
        run: op_replace_in,
    },
    Op {
        def: OpDef {
            name: "grep",
            doc: "The lines of the project's code (every node: functions, types, tests, manifests, build scripts) that contain the text, each with its node, file and line.",
            params: &[("text", "string")],
            returns: "{ node: string; file: string; line: number; text: string }[]",
        },
        run: op_grep,
    },
    Op {
        def: OpDef {
            name: "file_set",
            doc: "Make or replace a file nodewise keeps whole: a Cargo.toml (the workspace's: profiles, `[workspace.package]`; or a crate's), a crate's build script (`build.rs`), or a program root (`src/main.rs`, `src/bin/<name>.rs`). Refused if the TOML or the Rust would not parse. Manifests and build scripts are nodes named by their path: `nodewise show crates/app/build.rs`, and `body_replace` changes a piece of one.",
            params: &[("path", "string"), ("text", "string")],
            returns: "Change",
        },
        run: op_file_set,
    },
    Op {
        def: OpDef {
            name: "node_add",
            doc: "Add code (items, each with its `// contract` block above it) to a module (`calc_core::convert`), at its end or after the node `after`. nodewise decides the file: a new module is made (with its `mod` line, `pub` when `public`), and its crate when that is new; `use` lines go with the module's own, and a `use` of another crate of the workspace makes it a dependency. It adds only new nodes: a name the module has already (a method by its type) is refused, with where that node is, and no file changed; an existing node is changed with body_set (a type's whole item too), signature_set, contract_set or rename.",
            params: &[
                ("module", "string"),
                ("code", "string"),
                ("options?", "{ after?: string; public?: boolean; doc?: string }"),
            ],
            returns: "Change",
        },
        run: op_node_add,
    },
    Op {
        def: OpDef {
            name: "node_remove",
            doc: "Remove nodes (a struct field or enum variant as `Type.field`) with their contract, doc, a type's impls, approved pictures, `use` lines only they needed, and a module or crate left empty. Refused while anything else uses them (the error lists who), unless those are in the same call or `with_callers` removes them too. Contracts elsewhere that name them are listed. `with_used` also removes everything only they used (`nodewise only <node>` lists it).",
            params: &[
                ("nodes", "string | string[]"),
                ("options?", "{ with_callers?: boolean, with_used?: boolean }"),
            ],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let mut names: Vec<String> = vec![];
            let mut opts = Value::Null;
            match &args {
                Value::Array(arr) => {
                    for v in arr {
                        match v {
                            Value::Array(a) => {
                                names.extend(a.iter().filter_map(|x| x.as_str().map(String::from)))
                            }
                            Value::String(s) => names.extend(
                                s.trim_matches(['[', ']'])
                                    .split(',')
                                    .map(|x| x.trim().trim_matches(['[', ']', '"', '\'']))
                                    .filter(|x| !x.is_empty())
                                    .map(String::from),
                            ),
                            Value::Object(_) => opts = v.clone(),
                            _ => {}
                        }
                    }
                }
                Value::Object(o) => {
                    if let Some(Value::Array(a)) = o.get("nodes") {
                        names.extend(a.iter().filter_map(|x| x.as_str().map(String::from)));
                    } else if let Some(Value::String(s)) = o.get("nodes") {
                        names.extend(s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from));
                    }
                    opts = args.clone();
                }
                Value::String(s) => names.push(s.clone()),
                _ => {}
            }
            if names.is_empty() {
                anyhow::bail!("node_remove takes a node's name or a list of them");
            }
            let with = opts["with_callers"].as_bool().unwrap_or(false);
            let used = opts["with_used"].as_bool().unwrap_or(false);
            let ch = crate::remove::node_remove_with(&cx.project, &db, &names, with, used)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "crate_split",
            doc: "Rust: make modules of a crate a crate of their own that it depends on: `nodewise.crate_split(\"app\", \"into\", \"app-core\", [\"db\", \"config\"])` or `{plan: 1}` (`nodewise crate split <crate> --plan`). Paths, `use` lines, visibility (only where the boundary needs it), manifests and the workspace follow; refused, naming the cycle, when the crates would depend on each other.",
            params: &[
                ("crate", "string"),
                ("into", "string"),
                ("new_crate", "string"),
                ("modules", "string[] | {plan: number}"),
            ],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let mut words: Vec<String> = vec![];
            let mut plan: Option<usize> = None;
            for v in args.as_array().cloned().unwrap_or_default() {
                match v {
                    Value::String(s) => words.push(s),
                    Value::Array(a) => words.extend(a.iter().filter_map(|x| x.as_str().map(String::from))),
                    Value::Object(o) => plan = o.get("plan").and_then(|p| p.as_u64()).map(|p| p as usize),
                    _ => {}
                }
            }
            if words.get(1).map(String::as_str) == Some("into") {
                words.remove(1);
            }
            if words.len() < 2 {
                bail!("crate_split <crate> into <new-crate> <modules...> (or plan=<n>)");
            }
            let krate = words.remove(0);
            let new = words.remove(0);
            let ch = crate::split::crate_split(&cx.project, &db, &krate, &new, &words, plan)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "node_move",
            doc: "Move one or more nodes (a type with its impls) together to another module of their crate (`calc_core::convert`, made when new); `use` lines and module/crate paths follow cleanly.",
            params: &[("nodes", "string | string[]"), ("module", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let (names, module): (Vec<String>, String) = match &args {
                Value::Array(arr) => {
                    let mut strs: Vec<String> = vec![];
                    let mut list: Vec<String> = vec![];
                    for v in arr {
                        match v {
                            Value::Array(a) => {
                                list.extend(a.iter().filter_map(|x| x.as_str().map(String::from)))
                            }
                            Value::String(s) => strs.push(s.clone()),
                            _ => {}
                        }
                    }
                    if !list.is_empty() {
                        let m = strs
                            .pop()
                            .ok_or_else(|| anyhow::anyhow!("missing target module for node_move"))?;
                        (list, m)
                    } else if strs.len() >= 2 {
                        let m = strs.pop().unwrap();
                        (strs, m)
                    } else {
                        anyhow::bail!("node_move takes node name(s) and a target module");
                    }
                }
                _ => (vec![str_arg(&args, 0, "node")?], str_arg(&args, 1, "module")?),
            };
            let ch = crate::remove::node_move_many(&cx.project, &db, &names, &module)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "contract_trim",
            doc: "Drop the lines the code already says (`calls`, `in`, `type`, a plain `out`) from the contracts of the nodes given, or of all.",
            params: &[("nodes?", "string[]")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let names: Vec<String> = arg(&args, 0, "nodes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let (ch, _, _) = crate::edit::contract_trim(&cx.project, &db, &names)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "links",
            doc: "The links between nodes, and where rust-analyzer and the name resolver disagree.",
            params: &[],
            returns: "{ links: number; only_scip: Link[]; only_names: Link[]; scip: boolean }",
        },
        run: |cx, _| {
            let db = cx.db()?;
            let (only_scip, only_names) = db.link_diff();
            Ok(
                serde_json::json!({"links": db.links.len(), "only_scip": only_scip, "only_names": only_names, "scip": db.scip_ran}),
            )
        },
    },
    Op {
        def: OpDef {
            name: "copies_join",
            doc: "JavaScript: make the copies of a shared node one again, the code of the copy in `file` written into the others that differ.",
            params: &[("name", "string"), ("file", "string")],
            returns: "Change",
        },
        run: |_, _| bail!("copies_join is for JavaScript projects (mods that hold copies of the same code)"),
    },
    Op {
        def: OpDef {
            name: "placements_from_use",
            doc: "JavaScript: set a shared node's placements from its uses (`all`: every node's): each mod that holds it without using it loses it. A change that removes a mod's last use does this by itself; this clears placements unused before.",
            params: &[("node", "string")],
            returns: "Change",
        },
        run: |_, _| {
            bail!("placements_from_use is for JavaScript projects (mods that hold copies of the same code)")
        },
    },
    Op {
        def: OpDef {
            name: "doc_set",
            doc: "Set the doc of a node (`///`) or of a module (`//!`, `calc_core::convert`).",
            params: &[("target", "string"), ("text", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let ch = crate::edit::doc_set(
                &cx.project,
                &db,
                &str_arg(&args, 0, "target")?,
                &str_arg(&args, 1, "text")?,
            )?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "use_add",
            doc: "Add a `use` line to a module: `use_add(\"calc_core::eval\", \"std::fmt::Write\")`.",
            params: &[("module", "string"), ("path", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let file = crate::modules::file_of(&cx.project, &str_arg(&args, 0, "module")?)?;
            let ch = crate::edit::use_add(&cx.project, &db, &file, &str_arg(&args, 1, "path")?)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "use_remove",
            doc: "Take a `use` line out of a module (the line that is, or names, the path).",
            params: &[("module", "string"), ("path", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let file = crate::modules::file_of(&cx.project, &str_arg(&args, 0, "module")?)?;
            let ch = crate::edit::use_remove(&cx.project, &db, &file, &str_arg(&args, 1, "path")?)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "example_set",
            doc: "Change one line of a node's contract in place: by its number (as a check names it) or text only it holds.",
            params: &[("node", "string"), ("which", "string"), ("line", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let which = arg(&args, 1, "which")
                .map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))
                .unwrap_or_default();
            let ch = crate::edit::example_set(
                &cx.project,
                &db,
                &str_arg(&args, 0, "node")?,
                &which,
                Some(&str_arg(&args, 2, "line")?),
            )?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "example_remove",
            doc: "Take one line out of a node's contract: by its number or text only it holds.",
            params: &[("node", "string"), ("which", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let which = arg(&args, 1, "which")
                .map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))
                .unwrap_or_default();
            let ch = crate::edit::example_set(&cx.project, &db, &str_arg(&args, 0, "node")?, &which, None)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "rename",
            doc: "Rename a node where it is defined, where its callers name it, in `use` lines and in contracts.",
            params: &[("node", "string"), ("new_name", "string")],
            returns: "Change",
        },
        run: op_rename,
    },
    Op {
        def: OpDef {
            name: "rewrite",
            doc: "Take a node's body out (a stand-in answers its examples meanwhile) and return the brief to write it again; set it with body_set, then check.",
            params: &[("node", "string"), ("lang?", "string")],
            returns: "Rewrite",
        },
        run: op_rewrite,
    },
    Op {
        def: OpDef {
            name: "check",
            doc: "Run the generated checks: of the given nodes (with their callers when a contract changed), of what changed since the last check (no nodes), or of all (`{all: true}`).",
            params: &[("what?", "string | string[] | { nodes?: string[]; all?: boolean }")],
            returns: "CheckResult[]",
        },
        run: op_check,
    },
    Op {
        def: OpDef {
            name: "debug",
            doc: "Wrap a node in a generated copy, run the checks that reach it, return every call (input, output, µs) and the checks.",
            params: &[("node", "string")],
            returns: "DebugReport",
        },
        run: |cx, args| {
            let db = cx.db()?;
            Ok(serde_json::to_value(crate::middleware::debug(
                &cx.project,
                &db,
                &str_arg(&args, 0, "node")?,
            )?)?)
        },
    },
    Op {
        def: OpDef {
            name: "time",
            doc: "Time a node and what it calls while its checks run (in a generated copy).",
            params: &[("node", "string")],
            returns: "DebugReport",
        },
        run: |cx, args| {
            let db = cx.db()?;
            Ok(serde_json::to_value(crate::middleware::time(&cx.project, &db, &str_arg(&args, 0, "node")?)?)?)
        },
    },
    Op {
        def: OpDef {
            name: "isolate",
            doc: "Run a node's checks with everything it calls replaced by stand-ins built from their contracts.",
            params: &[("node", "string")],
            returns: "{ standins: string[]; real: string[]; results: CheckResult[] }",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let (s, r, res) = crate::middleware::isolate(&cx.project, &db, &str_arg(&args, 0, "node")?)?;
            Ok(json!({"standins": s, "real": r, "results": res}))
        },
    },
    Op {
        def: OpDef {
            name: "view",
            doc: "The review data of the current change against a base commit (default: where the branch left main).",
            params: &[("base?", "string")],
            returns: "unknown",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let base = arg(&args, 0, "base").and_then(|v| v.as_str()).map(String::from);
            Ok(serde_json::to_value(crate::view::build(&cx.project, &db, base.as_deref())?)?)
        },
    },
    Op {
        def: OpDef {
            name: "signature_set",
            doc: "Change a function's head (`pub fn f(x: f64) -> f64`) or a constant's; returns the change, its callers, and the recheck of the node and its callers.",
            params: &[("node", "string"), ("signature", "string")],
            returns: "{ change: Change; callers: string[]; results: CheckResult[] }",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let (ch, callers) = crate::edit::signature_set(
                &cx.project,
                &db,
                &str_arg(&args, 0, "node")?,
                &str_arg(&args, 1, "signature")?,
            )?;
            reshaped(cx, ch, callers)
        },
    },
    Op {
        def: OpDef {
            name: "visibility_set",
            doc: "Set a node's visibility (`pub`, `crate`, `super`, `private`); returns the change, its callers, and their recheck.",
            params: &[("node", "string"), ("visibility", "string")],
            returns: "{ change: Change; callers: string[]; results: CheckResult[] }",
        },
        run: |cx, args| {
            let db = cx.db()?;
            let (ch, callers) = crate::edit::visibility_set(
                &cx.project,
                &db,
                &str_arg(&args, 0, "node")?,
                &str_arg(&args, 1, "visibility")?,
            )?;
            reshaped(cx, ch, callers)
        },
    },
    Op {
        def: OpDef {
            name: "crate_add",
            doc: "Add a crate under crates/<name> to the workspace (made when there is none). Deps: a workspace crate's name, or `name@version`, `+feature`, a trailing `-default`.",
            params: &[("name", "string"), ("options?", "{ bin?: boolean; deps?: string[]; doc?: string }")],
            returns: "Change",
        },
        run: |cx, args| {
            let o = arg(&args, 1, "options").cloned().unwrap_or(Value::Null);
            let deps: Vec<String> = o["deps"]
                .as_array()
                .map(|a| a.iter().filter_map(|d| d.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let ch = crate::cratecmd::add(
                &cx.project,
                &str_arg(&args, 0, "name")?,
                o["bin"].as_bool().unwrap_or(false),
                &deps,
                o["doc"].as_str(),
            )?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "crate_dep",
            doc: "One more dependency of a crate of the workspace (same forms as crate_add's deps).",
            params: &[("crate", "string"), ("spec", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let ch =
                crate::cratecmd::dep(&cx.project, &str_arg(&args, 0, "crate")?, &str_arg(&args, 1, "spec")?)?;
            changed(cx, ch)
        },
    },
    Op {
        def: OpDef {
            name: "crate_dep_remove",
            doc: "Take a dependency out of a crate (every table it is in, and the features that turn it on); refused while the crate's code uses it.",
            params: &[("crate", "string"), ("name", "string")],
            returns: "Change",
        },
        run: |cx, args| {
            let ch = crate::cratecmd::dep_remove(
                &cx.project,
                &str_arg(&args, 0, "crate")?,
                &str_arg(&args, 1, "name")?,
            )?;
            changed(cx, ch)
        },
    },
];

/// After a change of shape: reindex and record the change so the script's single verdict checks
/// the node and its callers together once all steps (including caller updates) have run.
fn reshaped(cx: &Ctx, ch: crate::edit::Change, callers: Vec<String>) -> Result<Value> {
    crate::edit::finish(&cx.project, &ch)?;
    cx.reload();
    cx.changes.borrow_mut().push(ch.clone());
    Ok(json!({"change": ch, "callers": callers, "results": []}))
}

/// Every operation, in the order `nodewise api` lists them.
pub fn ops() -> &'static [Op] {
    OPS
}

pub fn find_op(name: &str) -> Option<&'static Op> {
    OPS.iter().find(|o| o.def.name == name)
}

/// The shared TypeScript types the operations' signatures use.
#[allow(dead_code)]
pub const TYPES: &str = r#"type Kind = "function" | "method" | "type" | "component" | "constant";

interface Span { start_line: number; end_line: number; start_byte: number; end_byte: number }
interface Param { name: string; type: string }
interface Contract {
  /** The contract block's text, comment marks stripped. */
  text: string;
  span: Span;
  /** Why the block does not parse, if it does not. */
  error: string | null;
  fingerprint: string;
}
interface Node {
  /** `crate::module::name`, unique; methods: `crate::module::Type.method`. */
  id: string;
  /** `parse`, or `Expr.eval` for a method. */
  name: string;
  kind: Kind;
  crate: string;
  module: string;
  file: string;
  span: Span;
  body: Span;
  /** [line (1-based), column (0-based)] of the name. */
  name_at: [number, number];
  /** The signature as written, on one line. */
  signature: string;
  params: Param[];
  returns: string | null;
  /** For a method: its type. For a type: struct, enum, alias or trait. */
  owner: string | null;
  trait_impl: string | null;
  public: boolean;
  fingerprint: string;
  shape_fingerprint: string;
  contract: Contract | null;
  /** Enum variants or struct fields: [name, type]. */
  members: [string, string][];
  doc: string;
}
/** `from` calls or uses `to` (node ids). */
interface Link { from: string; to: string; kind: "calls" | "uses" }
interface Change { op: string; node: string; files: string[]; note: string }
interface Rewrite { node: string; language: string; signature: string; contract: string; callers: string[]; callees: string[]; old_body: string; next: string }
interface CheckResult {
  node: string;
  /** `shape`, `example <line>`, `rule <line>`, `ui <line>`. */
  check: string;
  text: string;
  status: "passed" | "failed" | "slow";
  ms: number;
  message: string | null;
}
interface DebugReport {
  wrapped: string[]; skipped: string[]; driven_by: string[];
  calls: { node: string; us: number; input: string; output: string }[]; calls_total: number;
  timings: { node: string; calls: number; total_ms: number; mean_us: number; max_us: number }[];
  checks: CheckResult[];
}
interface NodeView { node: Node; callers: Link[]; callees: Link[]; source: string }
interface ShowLink { id: string; kind: "calls" | "uses"; name: string; signature: string; at: string; contract: boolean }
interface ShowView {
  node: Node; doc: string[]; attributes: string[];
  owner: { name: string; signature: string; members: [string, string][] } | null;
  checks: { state: "never checked" | "current" | "changed since"; passed?: number; total?: number; not_passed?: unknown[] };
  callers: ShowLink[]; callees: ShowLink[]; source: string;
}
"#;

/// Compact one-line-per-op summary of everything a script can call (`nodewise api`).
pub fn dts() -> String {
    let mut s = String::from(
        "// `nodewise run - <<'EOF'` (plain `== <op> ...`) or `nodewise run <file.js>` (`nodewise.<op>(...)`):\n",
    );
    for op in ops() {
        let d = &op.def;
        let params: Vec<String> = d.params.iter().map(|(n, t)| format!("{n}: {t}")).collect();
        let brief = d.doc.split(". ").next().unwrap_or(d.doc).trim_end_matches('.');
        let brief: String = if brief.chars().count() > 84 {
            format!("{}...", brief.chars().take(81).collect::<String>())
        } else {
            brief.to_string()
        };
        s.push_str(&format!("  {}({}): {}  // {brief}\n", d.name, params.join(", "), d.returns));
    }
    s
}

/// Argument `i` named `name`: the i-th argument, or the field `name` of an object passed as the only argument.
pub fn arg<'a>(args: &'a Value, i: usize, name: &str) -> Option<&'a Value> {
    match args {
        Value::Object(o) => o.get(name),
        Value::Array(a) => match a.as_slice() {
            [Value::Object(o)] if o.contains_key(name) => o.get(name),
            _ => a.get(i),
        },
        _ if i == 0 => Some(args),
        _ => None,
    }
    .filter(|v| !v.is_null())
}

pub fn str_arg(args: &Value, i: usize, name: &str) -> Result<String> {
    match arg(args, i, name) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) => bail!("`{name}` must be a string, got {v}"),
        None => bail!("missing argument `{name}`"),
    }
}

fn op_find(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    Ok(serde_json::to_value(query::find(&db, &str_arg(&args, 0, "text")?))?)
}

fn op_node(cx: &Ctx, args: Value) -> Result<Value> {
    let id = cx.db()?.resolve(&str_arg(&args, 0, "name")?)?.id.clone();
    let db = cx.exact_around(std::slice::from_ref(&id), index::Around::NEAR)?;
    let n = db.resolve(&id)?;
    let src = std::fs::read_to_string(cx.project.root.join(&n.file))
        .with_context(|| format!("reading {}", n.file))?;
    let body = src.get(n.span.start_byte..n.span.end_byte).unwrap_or("");
    Ok(json!({"node": n, "callers": db.callers(&n.id), "callees": db.callees(&n.id), "source": body}))
}

fn op_callers(cx: &Ctx, args: Value) -> Result<Value> {
    let id = cx.db()?.resolve(&str_arg(&args, 0, "node")?)?.id.clone();
    let db = cx.exact_around(std::slice::from_ref(&id), index::Around { up: 1, down: 0 })?;
    let n = db.resolve(&id)?;
    Ok(serde_json::to_value(db.callers(&n.id))?)
}

fn op_callees(cx: &Ctx, args: Value) -> Result<Value> {
    let id = cx.db()?.resolve(&str_arg(&args, 0, "node")?)?.id.clone();
    let db = cx.exact_around(std::slice::from_ref(&id), index::Around { up: 0, down: 1 })?;
    let n = db.resolve(&id)?;
    Ok(serde_json::to_value(db.callees(&n.id))?)
}

fn op_shape(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    Ok(serde_json::to_value(query::by_shape(&db, &str_arg(&args, 0, "pattern")?))?)
}

fn op_nodes(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let kind = arg(&args, 0, "kind").and_then(Value::as_str).map(str::to_string);
    let missing = arg(&args, 0, "missing").and_then(Value::as_bool).unwrap_or(false);
    let module =
        arg(&args, 0, "module").and_then(Value::as_str).map(|m| m.trim_start_matches("crate::").to_string());
    let list: Vec<&nodewise_core::db::Node> = db
        .nodes
        .iter()
        .filter(|n| kind.as_deref().is_none_or(|k| n.kind.as_str() == k))
        .filter(|n| !missing || (n.kind.needs_contract() && n.contract.is_none()))
        .filter(|n| {
            module.as_deref().is_none_or(|m| {
                let full =
                    if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) };
                full == m || full.starts_with(&format!("{m}::"))
            })
        })
        .collect();
    Ok(serde_json::to_value(list)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_by_position_or_name() {
        let pos = json!(["evaluate"]);
        let named = json!([{"node": "evaluate"}]);
        assert_eq!(str_arg(&pos, 0, "node").unwrap(), "evaluate");
        assert_eq!(str_arg(&named, 0, "node").unwrap(), "evaluate");
        assert!(str_arg(&json!([]), 0, "node").is_err());
        assert_eq!(arg(&json!([{"kind": "type"}]), 0, "kind"), Some(&json!("type")));
        assert_eq!(arg(&json!([]), 0, "kind"), None);
    }

    #[test]
    fn every_op_is_declared() {
        let d = dts();
        for op in ops() {
            assert!(d.contains(&format!("  {}(", op.def.name)));
        }
    }
}

pub(crate) fn changed(cx: &Ctx, mut ch: crate::edit::Change) -> Result<Value> {
    crate::edit::finish(&cx.project, &ch)?;
    // A trait or a base class changed: what it gained, and who lacks it (only then is the index
    // read again here; every other change reads it once, at the end).
    let before = cx.db().ok().filter(|db| {
        db.node(&ch.node).is_some_and(|t| {
            t.kind != nodewise_core::db::Kind::Method
                && (t.signature.contains("trait ")
                    || (db.js && db.nodes.iter().any(|c| c.trait_impl.as_deref() == Some(t.name.as_str()))))
        })
    });
    cx.reload();
    if let Some(before) = before
        && let Ok(after) = cx.db()
    {
        for l in crate::query::family_gained(&before, &after, &ch.node) {
            ch.note.push('\n');
            ch.note.push_str(&l);
        }
    }
    cx.changes.borrow_mut().push(ch.clone());
    Ok(serde_json::to_value(ch)?)
}

fn op_contract_set(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let ch = crate::edit::contract_set(
        &cx.project,
        &db,
        &str_arg(&args, 0, "node")?,
        &str_arg(&args, 1, "text")?,
    )?;
    changed(cx, ch)
}

fn op_example_add(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let ch = crate::edit::example_add(
        &cx.project,
        &db,
        &str_arg(&args, 0, "node")?,
        &str_arg(&args, 1, "example")?,
    )?;
    changed(cx, ch)
}

fn op_body_set(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let ch =
        crate::edit::body_set(&cx.project, &db, &str_arg(&args, 0, "node")?, &str_arg(&args, 1, "body")?)?;
    changed(cx, ch)
}

fn op_body_replace(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let o = arg(&args, 3, "options").cloned().unwrap_or(Value::Null);
    let opts = crate::edit::ReplaceOpts {
        nth: o["nth"].as_u64().map(|v| v as usize),
        near: o["near"].as_u64().map(|v| v as usize),
        all: o["all"].as_bool().unwrap_or(false),
    };
    let old = str_arg(&args, 1, "old")?;
    let node = str_arg(&args, 0, "node")?;
    let ch = match crate::edit::body_replace_with(
        &cx.project,
        &db,
        &node,
        &old,
        &str_arg(&args, 2, "new")?,
        &opts,
    ) {
        Ok(ch) => ch,
        // Text that was in a match arm an earlier step took out with its variant: nothing to do.
        Err(e) => match crate::remove::gone_with_arm(&old) {
            Some(note) => crate::edit::Change { op: "body_replace".into(), node, files: vec![], note },
            None => return Err(e),
        },
    };
    changed(cx, ch)
}

fn op_replace_in(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let targets: Vec<String> = match arg(&args, 0, "targets") {
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => bail!("replace_in takes a target (`callers:<node>`, module, `all`, or node list)"),
    };
    let ch = crate::edit::replace_in(
        &cx.project,
        &db,
        &targets,
        &str_arg(&args, 1, "old")?,
        &str_arg(&args, 2, "new")?,
    )?;
    changed(cx, ch)
}

fn op_grep(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let text = str_arg(&args, 0, "text")?;
    Ok(Value::Array(crate::query::grep(&cx.project.root, &db, &text)))
}

fn op_file_set(cx: &Ctx, args: Value) -> Result<Value> {
    let ch = crate::edit::file_set(&cx.project, &str_arg(&args, 0, "path")?, &str_arg(&args, 1, "text")?)?;
    changed(cx, ch)
}

fn op_node_add(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let o = arg(&args, 2, "options").cloned().unwrap_or(Value::Null);
    // A plain text third argument is `after`.
    let opts = match &o {
        Value::String(a) => crate::edit::AddOptions { after: Some(a.clone()), ..Default::default() },
        _ => crate::edit::AddOptions {
            after: o["after"].as_str().map(String::from),
            public: o["public"].as_bool().unwrap_or(false),
            doc: o["doc"].as_str().map(String::from),
        },
    };
    let (module, code, placed) = place_args(cx, &db, &args)?;
    let mut opts = opts;
    if let Some((after, _)) = &placed {
        opts.after = opts.after.or(after.clone());
    }
    let mut ch = crate::edit::node_add(&cx.project, &db, &module, &code, &opts)?;
    if let Some((_, line)) = placed {
        ch.note = format!("{}; {line}", ch.note);
    }
    changed(cx, ch)
}

/// The module and code of a node_add, and, when no place was given, where it was placed (the
/// node to put it after, and the line that says so).
pub fn place_args(
    cx: &Ctx,
    db: &Db,
    args: &Value,
) -> Result<(String, String, Option<(Option<String>, String)>)> {
    let first = str_arg(args, 0, "module")?;
    match str_arg(args, 1, "code") {
        Ok(code) => Ok((first, code, None)),
        // One text: the code, with no place given.
        Err(_) if first.contains('(') || first.contains('\n') => {
            let (m, after, line) = place_new(cx, db, &first)?;
            Ok((m, first, Some((after, line))))
        }
        Err(e) => Err(e),
    }
}

/// Where a new function goes when the change names no place: beside its first caller (a node this
/// change touched first, then any node), else in the module the change touched most; with neither,
/// refused with two likely modules named. Returns (module, the caller to put it after, the line
/// that says so).
pub fn place_new(cx: &Ctx, db: &Db, code: &str) -> Result<(String, Option<String>, String)> {
    let name = code
        .lines()
        .find_map(|l| {
            let t = l.trim_start();
            let rest = ["pub(crate) fn ", "pub fn ", "fn ", "export function ", "async function ", "function "].iter().find_map(|k| t.strip_prefix(k))?;
            let n: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
            (!n.is_empty()).then_some(n)
        })
        .ok_or_else(|| anyhow::anyhow!("node_add with no place takes a function (the place of anything else must be given: `== node_add <module>`)"))?;
    let module_of = |n: &nodewise_core::db::Node| -> String {
        n.id.strip_suffix(&format!("::{}", n.name)).unwrap_or(&n.id).to_string()
    };
    let calls = |n: &nodewise_core::db::Node| -> bool {
        let src = std::fs::read_to_string(cx.project.root.join(&n.file)).unwrap_or_default();
        let body = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
        let toks = crate::notes::tokens(body, n.file.ends_with(".js"));
        toks.windows(2).any(|w| w[0].1 == name && w[1].1 == "(")
            && n.name.rsplit('.').next() != Some(name.as_str())
    };
    let touched: Vec<String> =
        cx.changes.borrow().iter().map(|c| c.node.clone()).filter(|n| !n.is_empty()).collect();
    let in_change = touched
        .iter()
        .filter_map(|t| db.nodes.iter().find(|n| n.id == *t || n.name == *t))
        .find(|n| calls(n));
    let caller = in_change
        .or_else(|| db.nodes.iter().filter(|n| n.kind != nodewise_core::db::Kind::Test).find(|n| calls(n)));
    if let Some(c) = caller {
        // A method's caller: beside its type's code, in its module.
        let m = module_of(c);
        let after =
            if c.kind == nodewise_core::db::Kind::Method { c.owner.clone() } else { Some(c.name.clone()) };
        return Ok((m.clone(), after, format!("`{name}` placed in {m}, beside its caller `{}`", c.name)));
    }
    let mut count: std::collections::BTreeMap<String, usize> = Default::default();
    for t in &touched {
        if let Some(n) = db.nodes.iter().find(|n| n.id == *t || n.name == *t) {
            *count.entry(module_of(n)).or_default() += 1;
        }
    }
    if let Some((m, _)) = count.iter().max_by_key(|(m, k)| (**k, std::cmp::Reverse((*m).clone()))) {
        return Ok((
            m.clone(),
            None,
            format!("`{name}` placed in {m}, the module this change touched most (nothing calls it yet)"),
        ));
    }
    let mut sizes: std::collections::BTreeMap<String, usize> = Default::default();
    for n in db.nodes.iter().filter(|n| {
        matches!(
            n.kind,
            nodewise_core::db::Kind::Function
                | nodewise_core::db::Kind::Method
                | nodewise_core::db::Kind::Component
        )
    }) {
        *sizes.entry(module_of(n)).or_default() += 1;
    }
    let mut likely: Vec<(&String, &usize)> = sizes.iter().collect();
    likely.sort_by_key(|(m, k)| (std::cmp::Reverse(**k), (*m).clone()));
    let two: Vec<&str> = likely.iter().take(2).map(|(m, _)| m.as_str()).collect();
    bail!(
        "where should `{name}` go? Nothing calls it and this change touched no module: give one, `== node_add <module>` (for example {})",
        two.join(" or ")
    )
}

fn op_rename(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let ch =
        crate::edit::rename(&cx.project, &db, &str_arg(&args, 0, "node")?, &str_arg(&args, 1, "new_name")?)?;
    changed(cx, ch)
}

fn op_rewrite(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let lang = arg(&args, 1, "lang").and_then(|v| v.as_str()).map(String::from);
    let r = crate::edit::rewrite(&cx.project, &db, &str_arg(&args, 0, "node")?, lang.as_deref())?;
    nodewise_core::log::record(&cx.project, "rewrite", json!({"node": r.node, "lang": r.language}))?;
    cx.reload();
    Ok(serde_json::to_value(r)?)
}

fn op_check(cx: &Ctx, args: Value) -> Result<Value> {
    let db = cx.db()?;
    let first = match &args {
        Value::Array(a) => a.first().cloned().unwrap_or(Value::Null),
        v => v.clone(),
    };
    let (nodes, all): (Vec<String>, bool) = match &first {
        Value::Null => (vec![], false),
        Value::String(s) => (vec![s.clone()], false),
        Value::Array(a) => (a.iter().filter_map(|v| v.as_str().map(String::from)).collect(), false),
        Value::Object(o) => (
            o.get("nodes")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            o.get("all").and_then(|v| v.as_bool()).unwrap_or(false),
        ),
        v => bail!("check takes a node, a list of nodes or {{nodes, all}}, not {v}"),
    };
    let (_, results) = crate::checking::check_scoped(&cx.project, &db, &nodes, all, false)?;
    Ok(serde_json::to_value(results)?)
}
