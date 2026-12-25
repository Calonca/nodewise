//! `nodewise`: the code ontology solver. A codebase as a database of nodes with contracts.

mod adopt;
use nodewise_core::background;
mod clones;
mod commands;
mod ecma;
use nodewise_core::help;
use nodewise_core::mcp;
mod notes;
mod own_tests;
mod reach;
use nodewise_core::profile;
mod api;
mod apidoc;
mod check;
mod journal;
mod modules;
mod nshharness;
mod promote;
mod prose;
mod remove;
mod split;
mod stale_tests;
mod store;
mod timing;
mod warm;
mod window;
use nodewise_core::registry;
mod checking;
mod cratecmd;
mod edit;
mod exceptions;
mod exports;
mod first;
mod format;
mod hook;
use nodewise_core::db;
mod index;
mod js;
use nodewise_core::log;
mod links;
mod lsp;
mod memory;
mod middleware;
mod query;
mod record;
mod resident;
use nodewise_core::rust;
mod semantic;
mod sessions_cmd;
mod showing;
mod standin;
mod uicheck;
mod unpassed;
mod view;
mod web;
mod work;
use nodewise_core::worktree;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use nodewise_core::config::Project;

#[derive(Parser)]
#[command(
    name = "nodewise",
    version,
    about = "A codebase as a database of nodes with contracts",
    disable_help_subcommand = true
)]
struct Cli {
    /// The project's folder (where nodewise.toml is). Default: found from the current folder.
    #[arg(long, global = true, env = "NODEWISE_PROJECT")]
    project: Option<PathBuf>,
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// After a change, do not run the checks it reaches (they run by default, with a one-line verdict).
    #[arg(long, global = true)]
    no_check: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Rebuild the database from the files (tree-sitter, then rust-analyzer's links).
    Index {
        /// Skip the language server: links from names only.
        #[arg(long)]
        names_only: bool,
        /// Also take rust-analyzer's links for every file now (else the next command that needs them does).
        #[arg(long)]
        wait: bool,
    },
    /// List the nodes.
    Nodes {
        /// Only this kind: function, method, type, component, constant.
        #[arg(long)]
        kind: Option<String>,
        /// Only nodes that need a contract and have none.
        #[arg(long)]
        missing: bool,
        /// Only nodes of this module and those under it (`calc_core::parser`).
        #[arg(long)]
        module: Option<String>,
        /// Print every node without capping.
        #[arg(long)]
        all: bool,
    },
    /// Semantic search: find nodes by what they do ("where is the build folder chosen").
    Search {
        /// Question or description of what the node does.
        #[arg(required = true)]
        query: Vec<String>,
        /// Maximum nodes to return.
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Find nodes by name, text in code/docs, or natural-language description (`*` matches anything).
    Find {
        text: String,
    },
    /// One or more nodes, fields (`Type.field`), modules, or docs (`nodewise.toml`, `crates/nodewise-core/help/flow.md`).
    Show {
        /// Node(s), `Type.field`, module, or doc path; `<node>:<start>-<end>` slices lines directly.
        #[arg(required = true)]
        nodes: Vec<String>,
        /// Also the whole code body.
        #[arg(long)]
        body: bool,
        /// Only lines matching this text (with 3 lines of context and file line numbers).
        #[arg(long, short = 'm')]
        r#match: Option<String>,
        /// Only this line range (`10-40`, file lines or node-relative lines).
        #[arg(long)]
        lines: Option<String>,
        /// Everything: doc, attributes, the type's fields, callers' signatures, the code.
        #[arg(long)]
        full: bool,
        /// (Old flag; the code is left out unless `--body`.)
        #[arg(long, hide = true)]
        no_body: bool,
    },
    /// Who calls or uses a node (or a struct field / enum variant `Type.field`).
    Callers {
        node: String,
        /// Also their callers, all the way up.
        #[arg(long)]
        all: bool,
        /// Show the matching call-site line(s) in each caller.
        #[arg(long)]
        lines: bool,
    },
    /// What a node calls or uses.
    Callees {
        node: String,
    },
    /// Nodes by shape: `(text) -> number`, `(&str, ..) -> Result`, `-> View`.
    Shape {
        pattern: String,
    },
    /// How the language server's links and the name resolver's links differ.
    Links,
    /// A web viewer of every project with nodewise active on this machine: the changes agents make,
    /// live, and each project's model. Read only, on 127.0.0.1 unless `--host` says otherwise.
    Web {
        #[arg(long, default_value_t = 7311)]
        port: u16,
        /// The address to listen on (default 127.0.0.1: this machine only).
        #[arg(long)]
        host: Option<String>,
        /// A project to show besides the machine's list (repeatable).
        #[arg(long = "show")]
        show: Vec<PathBuf>,
    },
    /// Make nodewise keep this project: a rules file, the hook that blocks plain edits of its source
    /// files, and the marker that turns it on.
    Setup {
        /// Where the agent's `.claude/settings.local.json` goes (default: the git repository's root).
        #[arg(long)]
        settings_dir: Option<PathBuf>,
        /// Turn it off (plain edits allowed again).
        #[arg(long)]
        off: bool,
        /// The UI harness nodewise ships: `nsh` for a Native Shell app (needs --app and --state), `mods`
        /// for a folder of JavaScript mods (finds the shared folder).
        #[arg(long)]
        ui: Option<String>,
        /// The app's crate, as code names it (`calc_app`).
        #[arg(long)]
        app: Option<String>,
        /// The app's state type, from the crate's root (`Calculator`).
        #[arg(long)]
        state: Option<String>,
        /// The root view, the component the window shows (`view::screen`; default `screen`).
        #[arg(long)]
        root_view: Option<String>,
        /// The window's title (default: from the crate's name).
        #[arg(long)]
        title: Option<String>,
        /// Keep contracts beside the code, in `.nodewise/` (the files hold plain code).
        #[arg(long)]
        sidecar: bool,
    },
    /// An existing Rust project made a nodewise project in one call: nodewise.toml, the hooks, the shipped
    /// harness for a Native Shell app, its tests as contract examples, what its public pure functions
    /// return today as `recorded` lines, each component's picture, one check and one report of what
    /// needs a mind.
    Adopt {
        /// Remove the tests that became examples.
        #[arg(long)]
        drop_tests: bool,
        /// Keep contracts beside the code, in `.nodewise/` (the files hold plain code).
        #[arg(long)]
        sidecar: bool,
        /// Where the agent's `.claude/settings.local.json` goes (default: the git repository's root).
        #[arg(long)]
        settings_dir: Option<PathBuf>,
    },
    /// The agent's PreToolUse hook: reads a tool call on stdin, blocks plain edits of guarded files.
    #[command(hide = true)]
    Hook {
        /// Block reading the kept source files (the second hook), not writing them.
        #[arg(long)]
        reads: bool,
    },
    /// The review data of the current change against a base commit: changed nodes in three groups
    /// (contracts changed, bodies changed, callers affected), each with its contract diff, checks,
    /// callers, callees and body diff. `--json` for the widget.
    /// Puts back every file the last change script wrote, as it was before it (once; refused when one
    /// of them changed since).
    /// Moves the contracts between comments in the code and `.nodewise/contracts.json` beside it
    /// (`--to sidecar`: the files hold plain code; `--to comments`: written back above their nodes).
    Convert {
        /// `sidecar` or `comments`.
        #[arg(long)]
        to: String,
        /// Also keep nodewise.toml and `.nodewise/` out of git in this clone only (`.git/info/exclude`).
        #[arg(long)]
        no_trace: bool,
    },
    /// Notes and the project's rules ([notes], [[rule]] in nodewise.toml) on the given nodes, or on every
    /// node (the debt): `nodewise notes --all`, `nodewise notes --all --rule no-anyhow`.
    Notes {
        nodes: Vec<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        rule: Option<String>,
    },
    /// JavaScript: ask the TypeScript server for the links and keep its answer (run in the background).
    #[command(hide = true)]
    TsLinks,
    /// JavaScript: the copies of a node several mods hold, and how the differing ones differ.
    Copies {
        /// A name; none: every copy that differs from its shared node.
        name: Option<String>,
    },
    Undo,
    /// The project's files against a commit (default HEAD), as a plain diff, new files whole.
    Diff {
        /// The commit to compare with.
        base: Option<String>,
    },
    View {
        /// The base commit (default: where this branch left main, else HEAD).
        #[arg(long)]
        base: Option<String>,
        /// Per node: contract, checks, callers, callees, body diff.
        #[arg(long)]
        full: bool,
    },
    /// Examples that repeat a callee's example through a caller with nothing new: one per caller
    /// and callee proves the wiring; the others are listed with the script line that drops them.
    Dups {
        #[arg(long)]
        json: bool,
    },
    /// Wrap a node (inputs, outputs, time) in a generated copy, run the checks that reach it, and
    /// print every call with the checks' results. The working files are not touched.
    Debug {
        node: String,
        /// How many calls to print.
        #[arg(long, default_value_t = 30)]
        calls: usize,
    },
    /// Time a node and what it calls while its checks run (in a generated copy).
    Time {
        node: String,
    },
    /// Run a node's checks with everything it calls replaced by stand-ins from their contracts.
    Isolate {
        node: String,
    },
    /// This checkout's build folder and build environment, as `export` lines: for a cargo
    /// run of your own, `eval "$(nodewise target)"` first, so it shares the dependencies.
    Target,
    /// Run the checks generated from contracts. No node: what changed since the last check (a body
    /// change checks that node, a contract change its callers too).
    Check {
        /// Nodes to check (with their callers when their contract changed).
        nodes: Vec<String>,
        /// Every node with a contract (results whose sources are unchanged are reused).
        #[arg(long)]
        all: bool,
        /// Run everything in scope, reusing no result (before a merge: `--all --fresh`).
        #[arg(long)]
        fresh: bool,
        /// Show passed checks too.
        #[arg(long, short)]
        verbose: bool,
        /// Keep the new pictures as the approved ones.
        #[arg(long)]
        approve: bool,
        /// Also leave a fast runnable trial binary of `[program]` in `.nodewise/trial/`.
        #[arg(long)]
        bin: bool,
    },
    /// What a change needs to read, in one call: compact by default (short named nodes whole; long
    /// or text-matched nodes as signature + matching lines with context); `--full` for whole bodies.
    Context {
        terms: Vec<String>,
        /// At most this many characters.
        #[arg(long, default_value_t = 10000)]
        budget: usize,
        /// Include whole bodies (up to 8,000 chars per node) instead of matching-line excerpts.
        #[arg(long)]
        full: bool,
    },
    /// nodewise's reads as tools for an agent's client (the Model Context Protocol, on stdin and stdout):
    /// `nodewise_context`, `nodewise_map`, `nodewise_find`, `nodewise_show`, `nodewise_callers`.
    Mcp,
    /// Every node's links as rust-analyzer gives them asked node by node: who uses each (`references`)
    /// and what each uses (definitions), apart, as JSON. For comparing with the full map.
    #[command(hide = true)]
    RaLinks,
    /// Dead code: the nodes nothing reaches from the entry points, public ones too (those with no
    /// caller, then those used only by such code).
    Unused,
    /// What only these nodes use (it would go with them): `nodewise only <node>...`.
    Only {
        nodes: Vec<String>,
    },
    /// The project at a glance: its modules, and the nodes most called, a line each, within a size
    /// limit (`nodewise map`, `nodewise map --budget 4000`).
    Map {
        /// At most this many characters.
        #[arg(long, default_value_t = 8000)]
        budget: usize,
    },
    /// What to read beyond the skill: `nodewise help` lists the topics, `nodewise help <topic>` prints one.
    Help {
        topic: Option<String>,
    },
    /// Run a change: plain text of steps (`== body_replace <node>`, see `nodewise help change`) or a
    /// JavaScript file calling `nodewise.<op>(...)` (see `nodewise api`); `-` reads it from standard input.
    /// All or nothing, with one check and one verdict at the end.
    Run {
        script: Option<PathBuf>,
        /// One line of script in place of a file: `nodewise run -e 'nodewise.body_set("f", "{ 1 }")'`.
        #[arg(short = 'e', long = "eval")]
        code: Option<String>,
        /// Run the full project check (including prose and command checks) as the final verdict.
        #[arg(long)]
        all: bool,
        /// Also leave a fast runnable trial binary of `[program]` in `.nodewise/trial/`.
        #[arg(long)]
        bin: bool,
    },
    /// Pictures of the app, headless, with its real code: one per line, each the start of a UI
    /// example (`'at 400 x 300 state new() |> edit("2") on click(button("+"))'`; none: as it starts).
    /// Then the components' UI checks: their pictures are compared, and new ones approved.
    Picture {
        lines: Vec<String>,
        /// The component to show (default: `[ui] app`, else the one no other component uses).
        #[arg(long)]
        of: Option<String>,
        /// Keep the components' changed pictures as the approved ones.
        #[arg(long)]
        approve: bool,
        /// The real program instead: built with its window (GTK) and shot headless, in the size
        /// and state each line gives (`[at W x H] [state <expr>]`).
        #[arg(long)]
        window: bool,
        /// With --window: seconds the program runs before its picture.
        #[arg(long, default_value_t = 4.0)]
        wait: f64,
    },
    /// The design first: a script of `nodewise.node_add` calls giving every crate, module and node with
    /// its signature and contract and no body (`fn f(x: f64) -> f64;`). nodewise checks it at once: the
    /// contracts parse, the skeleton builds (types and callees exist, signatures fit), and every
    /// example is answered by a stand-in (two that contradict each other fail). One verdict.
    #[command(subcommand)]
    Spec(SpecCmd),
    /// The dependency build in the background (setup and adopt start it): `--status` tells where
    /// it is; with neither flag, starts it unless one runs.
    Warm {
        #[arg(long)]
        status: bool,
        /// Wait for the background build to end (one call with a long time limit).
        #[arg(long)]
        wait: bool,
        /// The build itself (what the background process runs).
        #[arg(long, hide = true)]
        run: bool,
    },
    /// Build the program (`[program]` in nodewise.toml), check the project with it (`check --all
    /// --fresh`), and keep it when that passes; `--back` keeps the previous one again.
    Promote {
        #[arg(long)]
        back: bool,
        /// Build a fast trial binary in `.nodewise/trial/<bin>` without running `check --all --fresh`.
        #[arg(long)]
        trial: bool,
    },
    /// What nodewise keeps resident on this machine (language servers, with their memory).
    Status,
    /// Crates: `nodewise crate split <crate> --plan` shows how a crate could be split (read only).
    Crate {
        /// `split`.
        action: String,
        /// The crate.
        name: String,
        /// Show the plan (nothing is changed).
        #[arg(long)]
        plan: bool,
    },
    /// Background language-server daemon for fast precise references and links.
    #[command(hide = true)]
    Daemon {
        #[arg(long)]
        status: bool,
        #[arg(long)]
        stop: bool,
        #[arg(long, hide = true)]
        run: bool,
    },
    /// Print the TypeScript definitions of what a script can call; with a name, a page of that
    /// dependency's API from its source (`nodewise api nsh`: Native Shell's builders, style methods
    /// and events), also kept in .nodewise/api/<name>.md.
    Api {
        name: Option<String>,
    },
    /// The coding agent's saved sessions: calls, failures, repeated work, tokens, time.
    #[command(subcommand)]
    Sessions(sessions_cmd::SessionsCmd),
}

#[derive(Subcommand)]
enum SpecCmd {
    /// `nodewise spec add design.js`: the script's adds, all or nothing, then the spec's verdict.
    Add { script: PathBuf },
}

fn shell_quote(v: &str) -> String {
    if v.chars().all(|c| c.is_alphanumeric() || "/._-=:,".contains(c)) {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}

/// Contract blocks that belong to no node, with what to do.
fn print_orphans(db: &db::Db) {
    for (name, file, line) in &db.orphans {
        println!(
            "{file}:{line}: the contract block `{name}` belongs to no node: no fn, type or method of that name is in the file without a contract. Put it right above the item it names (`nodewise contract set <node>` writes it there)"
        );
    }
}

/// Where the project is and whether a change runs its checks, set once from the command line.
static AFTER_CHANGE: std::sync::OnceLock<(Option<PathBuf>, bool)> = std::sync::OnceLock::new();

/// `nodewise isolate` and `nodewise debug` run a node's logic checks only: a component's UI checks need the
/// harness, built from the real code. Said, so an empty result is not read as "nothing to check".
fn ui_not_run(db: &db::Db, node: &str, cmd: &str) {
    let Ok(n) = db.resolve(node) else { return };
    let ui = n
        .contract
        .as_ref()
        .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
        .is_some_and(|c| !c.ui.is_empty() || c.size.is_some());
    if ui {
        println!(
            "UI examples: not run by `nodewise {cmd}` (they need the harness, built from the real code); `nodewise check {}` runs them",
            n.name
        );
    }
}

/// Whether `nodewise run --all` asked for the full project check as its verdict.
static RUN_ALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether `nodewise run --bin` asked the verdict to leave a runnable trial binary in `.nodewise/trial/`.
static RUN_BIN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The changes whose checks run after them.
const CHECKED_OPS: &[&str] = &[
    "contract_set",
    "example_add",
    "example_set",
    "example_remove",
    "body_set",
    "node_add",
    "node_remove",
    "node_move",
    "rename",
    "contract_trim",
    "use_add",
    "use_remove",
    "body_replace",
    "replace_in",
    "file_set",
    "signature_set",
    "visibility_set",
    "crate_dep",
    "crate_dep_remove",
    "copies_join",
    "placements_from_use",
    "crate_split",
];

/// A change as one line.
fn change_line(ch: &edit::Change) -> String {
    format!("{}: {}", ch.op.replace('_', " "), without_check_hint(&ch.note))
}

/// A change note without its "`nodewise check X` runs its checks" sentence (a change is checked anyway); the lines after it stay.
fn without_check_hint(note: &str) -> String {
    let Some(i) = note.find(". `nodewise check") else { return note.to_string() };
    let end = note[i..].find(" runs its checks").map_or(note.len(), |j| i + j + " runs its checks".len());
    format!("{}{}", &note[..i], &note[end..])
}

/// After a script's changes: one line each, then one verdict for them all.
fn after_script(changes: &[edit::Change]) -> Result<()> {
    // The change's own verdict: a picture it redrew is kept, not a failure.
    uicheck::KEEP_CHANGED.store(true, std::sync::atomic::Ordering::Relaxed);
    // The files the script wrote, for its record, before the verdict writes any of its own.
    record::committed(&crate::journal::originals());
    for ch in changes {
        println!("{}", change_line(ch));
    }
    // What nodewise wrote beyond the texts the script gave, so nobody goes looking.
    if let Ok(p) = Project::find(AFTER_CHANGE.get().and_then(|(r, _)| r.clone()).as_deref()) {
        print!("{}", js::diff_text(&p.root, &crate::journal::originals()));
        // `nodewise undo` puts it back.
        crate::journal::save_undo(&p);
    }
    // Notes on the nodes the change wrote, and the project's rules: a refusal fails the change.
    if let Ok(p) = Project::find(AFTER_CHANGE.get().and_then(|(r, _)| r.clone()).as_deref())
        && changes.iter().any(|c| CHECKED_OPS.contains(&c.op.as_str()))
        && timing::part("notes", || notes::after_change(&p, &crate::journal::originals())).unwrap_or(false)
    {
        record::say(record::verdict_line("failed", "check: refused by the project's rules (above)"));
        timing::exit(2);
    }
    if changes.iter().any(|c| CHECKED_OPS.contains(&c.op.as_str())) {
        let files: Vec<String> = changes.iter().flat_map(|c| c.files.iter().cloned()).collect();
        let (root, no_check) = AFTER_CHANGE.get().cloned().unwrap_or((None, true));
        // The verdict at once, as always; with NODEWISE_DEFER_CHECK=1 (a trial, off unless set), a change
        // starts its check in the background and returns, and `nodewise check` gives the verdict.
        let defer = std::env::var("NODEWISE_DEFER_CHECK").is_ok_and(|v| v == "1");
        if !defer || edit::SPEC.load(std::sync::atomic::Ordering::Relaxed) {
            verdict(&files)?;
            // Passed (a failed verdict exits): the program the agent builds next, in the background.
            if let Ok(p) = Project::find(root.as_deref()) {
                warm::build_after_change(&p);
            }
        } else if !no_check {
            let p = Project::find(root.as_deref())?;
            background::pending_add(&p, &files)?;
            let line = if background::start(&p)? {
                "the build and checks of what it touched run in the background"
            } else {
                "a check from an earlier change is running; the next one takes this change too"
            };
            println!("check: {line}; `nodewise check` gives the verdict");
        }
    } else if !changes.is_empty() {
        // Always a verdict line, so a change never ends in silence.
        let mut ops: Vec<&str> = changes.iter().map(|c| c.op.as_str()).collect();
        ops.dedup();
        record::say(record::verdict_line(
            "passed",
            &format!("check: none needed ({} changes no code that runs)", ops.join(", ")),
        ));
    }
    Ok(())
}

/// One call for one change: the checks the change reaches, and their verdict.
fn verdict(files: &[String]) -> Result<()> {
    let (root, no_check) = AFTER_CHANGE.get().cloned().unwrap_or((None, true));
    if no_check {
        return Ok(());
    }
    let p = Project::find(root.as_deref())?;
    // JavaScript mods: every changed file parses.
    if ecma::is_js(&p) {
        return ecma::verdict(&p, files);
    }
    // The links as they are: where a file changed since the precise ones, the check takes the whole
    // crate it is in (more checks to run, the same build), never a language-server wait here.
    let db = index::open(&p)?;
    // What rust-analyzer says at once, before the compiler: said to be that, and no part of the verdict.
    match timing::part("first answer", || first::answer(&p, &db, files)) {
        Some(Ok(f)) => print!("{}", f.text()),
        Some(Err(e)) => println!("first answer: none, {e:#}"),
        None => {}
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let run_all = RUN_ALL.load(std::sync::atomic::Ordering::Relaxed);
    let (scope, results) = if run_all {
        checking::check_scoped_with(&p, &db, &[], true, false, false)?
    } else {
        timing::part("check prepare", || checking::check_after_change(&p, &db))?
    };
    // What no check built is compiled too: a compile error anywhere is the verdict.
    let build_bin = RUN_BIN.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var("NODEWISE_VERDICT_BIN").is_ok_and(|v| v == "1")
        || promote::auto_trial(&p.root);
    let tests_line;
    let results = {
        let mut r = results;
        // The program's own build covers only its binary: the crate's other targets are still
        // compiled here, so a verdict never passes code the program build skipped.
        // With what earlier changes left not compiling, in any crate.
        let (unpassed, was) = unpassed::add(&p, files, &crate::journal::originals())?;
        let compiled =
            timing::part("compile rest", || checking::compile_unbuilt(&p, &db, &unpassed, &was, &r));
        r.extend(compiled);
        if r.iter().all(|c| c.status != check::Status::Failed) {
            unpassed::clear(&p);
        }
        let broken = r
            .iter()
            .any(|c| c.status == check::Status::Failed && ["build", "compile"].contains(&c.check.as_str()));
        let ask = if broken {
            own_tests::Ask::Broken(files)
        } else if run_all {
            own_tests::Ask::All
        } else {
            own_tests::Ask::Change(files)
        };
        let (tests, line) = own_tests::run(&p, &db, ask);
        r.extend(tests);
        tests_line = line;
        r
    };
    print_orphans(&db);
    if let Some(l) = tests_line {
        println!("{l}");
    }
    let spec = edit::SPEC.load(std::sync::atomic::Ordering::Relaxed);
    let mut results = results;
    let mut spec_bad = 0;
    if spec {
        // A spec has no bodies: rules wait for them, and that is no failure here.
        let waiting = results.iter().filter(|r| r.check == "body").count();
        results.retain(|r| r.check != "body");
        let fresh = index::open(&p)?;
        let mut bare = vec![];
        for n in fresh.nodes.iter() {
            if let Some(e) = n.contract.as_ref().and_then(|c| c.error.as_ref()) {
                spec_bad += 1;
                println!("contract of {} does not parse: {e}", n.name);
            } else if n.contract.is_none()
                && matches!(n.kind, db::Kind::Function | db::Kind::Method | db::Kind::Component)
                && n.name != "main"
                && !registry::is_window(&p, n)
            {
                bare.push(n.name.clone());
            }
        }
        // Not a fault of the design (a type, a helper): only that nothing checks them yet.
        if !bare.is_empty() {
            println!(
                "no contract, so nothing checks them until their callers' examples run: {}",
                bare.join(", ")
            );
        }
        let stand_ins = results
            .iter()
            .filter(|r| r.status == check::Status::Passed && r.check.starts_with("example"))
            .count();
        // Examples that need a case of a callee its contract does not give, or a value a stand-in
        // cannot write (`error(domain)` with no message): they wait for the bodies.
        let mut needs: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            Default::default();
        let mut own_wait = 0;
        let mut no_stand_in = 0;
        results.retain(|r| {
            if r.status == check::Status::Passed {
                return true;
            }
            let m = r.message.as_deref().unwrap_or("");
            let own = fresh.node(&r.node).map(|n| n.name.clone()).unwrap_or_default();
            if let Some(rest) = m.split("the stand-in for ").nth(1)
                && let Some((callee, call)) = rest.split_once(" has no example for ")
            {
                let call = call
                    .split(" (its stand-in")
                    .next()
                    .unwrap_or(call)
                    .split(". Add one")
                    .next()
                    .unwrap_or(call)
                    .to_string();
                if callee != own {
                    needs.entry(callee.to_string()).or_default().insert(call);
                } else {
                    own_wait += 1;
                }
                return false;
            }
            if (m.contains("nodewise stand-in:") && m.contains("has no example for"))
                || m.contains("no body yet")
            {
                own_wait += 1;
                return false;
            }
            // A body with no contract reached: nodewise had nothing to make its stand-in from. That is
            // not the design failing, so it is not counted as a failure.
            if m.contains("not yet implemented") {
                no_stand_in += 1;
                return false;
            }
            true
        });
        println!(
            "spec: {stand_ins} examples answered by stand-ins; {waiting} node(s) with rules that run once their bodies are written"
        );
        if no_stand_in > 0 {
            // The nodes with no body and no contract: what those checks reached.
            let bare: Vec<String> = standin::missing(&p, &fresh)
                .iter()
                .filter_map(|id| fresh.node(id))
                .filter(|n| n.contract.is_none())
                .map(|n| n.name.clone())
                .collect();
            println!(
                "nodewise could not make a stand-in: {no_stand_in} checks reach a node with no body and no contract ({}); they run once those bodies are written, or now if those nodes get examples",
                if bare.is_empty() { "none found".to_string() } else { bare.join(", ") }
            );
        }
        if !needs.is_empty() || own_wait > 0 {
            let n: usize = needs.values().map(|c| c.len()).sum();
            println!(
                "waiting for bodies: {own_wait} checks that need a body (a UI check renders the real code; a value a stand-in cannot write), and {n} cases callers' examples use that their callees' contracts do not give:"
            );
            for (callee, calls) in &needs {
                let list: Vec<&str> = calls.iter().map(String::as_str).take(6).collect();
                println!(
                    "  {callee}: {}{} (examples of {callee} for these check them now)",
                    list.join(", "),
                    if calls.len() > 6 { format!(" and {} more", calls.len() - 6) } else { String::new() }
                );
            }
        }
    }
    apidoc::add_hints(&p, &mut results);
    // The verdict as one value: what it checked, printed and recorded the same.
    let value = |status: &str, line: String, message: Option<String>| nodewise_view::record::Verdict {
        status: status.into(),
        line,
        message,
        checks: record::check_runs(&results),
        nodes: scope.nodes.clone(),
        reused: scope.reused,
        ..Default::default()
    };
    let bad = results.iter().filter(|r| r.status != check::Status::Passed).count();
    // A large crate whose checks were slow to build: said on the change, once per session.
    let large = notes::large_crates(&p, &db);
    for n in &large {
        println!("note: {}", n.text);
    }
    record::more_notes(&large);
    if spec_bad > 0 && bad == 0 {
        println!("spec: {spec_bad} problem(s) above");
        timing::exit(2);
    }
    if results.is_empty() && !build_bin {
        record::say(value("passed", "check: nothing it reaches has checks".into(), None));
    } else if bad == 0 {
        let mut trial_note = String::new();
        if build_bin && promote::program(&p.root).is_some() {
            match promote::build_trial(&p) {
                Ok((exe, ms)) => {
                    let rel = exe.strip_prefix(&p.root).unwrap_or(&exe);
                    trial_note = format!("; program: {} ({:.1} s)", rel.display(), ms / 1000.0);
                }
                Err(e) => {
                    eprintln!("program build failed: {e:#}");
                    timing::exit(2);
                }
            }
        }
        let line = if results.is_empty() {
            format!("check: ok{trial_note}")
        } else {
            format!(
                "check: {} passed ({} nodes{}){trial_note}",
                results.len(),
                scope.nodes.len(),
                if scope.reused > 0 { format!(", {} reused", scope.reused) } else { String::new() }
            )
        };
        record::say(value("passed", line, None));
    } else {
        let text = check::report_text(&results, false);
        let line = text.lines().rev().find(|l| l.contains("checks:")).unwrap_or("check: failed").to_string();
        record::say(value("failed", line, Some(text)));
        timing::exit(2);
    }
    Ok(())
}

/// The changes the command line once had, by their words, with the script operation that makes
/// each now: a removed command typed anyway answers with the line that does it.
const REMOVED: &[(&str, &str)] = &[
    ("node add", "node_add"),
    ("node remove", "node_remove"),
    ("node move", "node_move"),
    ("body set", "body_set"),
    ("contract set", "contract_set"),
    ("contract trim", "contract_trim"),
    ("example add", "example_add"),
    ("example set", "example_set"),
    ("example remove", "example_remove"),
    ("signature set", "signature_set"),
    ("visibility set", "visibility_set"),
    ("doc set", "doc_set"),
    ("use add", "use_add"),
    ("use remove", "use_remove"),
    ("crate add", "crate_add"),
    ("crate dep", "crate_dep"),
    ("file add", "node_add"),
    ("rename", "rename"),
    ("rewrite", "rewrite"),
    ("eval", ""),
];

/// For a removed change command: the one line of script that does it.
fn removed_command(args: &[String]) -> Option<String> {
    // The words, less flags and the value of a flag that takes one (`--after x`).
    let mut words: Vec<&str> = vec![];
    let mut it = args.iter().skip(1).map(String::as_str);
    while let Some(a) = it.next() {
        if a == "--after" {
            it.next();
        } else if !a.starts_with('-') {
            words.push(a);
        }
    }
    let (said, op, rest) = REMOVED.iter().find_map(|(cmd, op)| {
        let n = cmd.split(' ').count();
        (words.len() >= n && words[..n].join(" ") == *cmd).then(|| (*cmd, *op, words[n..].to_vec()))
    })?;
    let quote = |t: &str| serde_json::to_string(t).unwrap_or_default();
    let line = if op.is_empty() {
        rest.first().map_or("<code>".to_string(), |c| c.to_string())
    } else {
        let mut parts: Vec<String> = match op {
            "node_remove" | "contract_trim" => {
                vec![format!("[{}]", rest.iter().map(|r| quote(r)).collect::<Vec<_>>().join(", "))]
            }
            _ => rest.iter().map(|r| quote(r)).collect(),
        };
        if args.iter().any(|a| a == "--with-callers") {
            parts.push("{ with_callers: true }".into());
        }
        if let Some(i) = args.iter().position(|a| a == "--after")
            && let Some(a) = args.get(i + 1)
        {
            parts.push(format!("{{ after: {} }}", quote(a)));
        }
        format!("nodewise.{op}({})", parts.join(", "))
    };
    Some(format!(
        "`nodewise {said}` is no command: every change is made through a script, all or nothing, with one verdict. As one line:\n  nodewise run -e '{}'\nMany changes: one `nodewise run script.js` (`nodewise api` lists what a script can call).",
        line.replace('\'', "'\\''")
    ))
}

fn main() {
    // `nodewise "node add" ...` (a command given as one word, as a loop over commands does): two words.
    let mut args: Vec<String> = std::env::args().collect();
    if let Some(first) = args.get(1).cloned().filter(|a| a.contains(' ') && !a.starts_with('-')) {
        let parts: Vec<String> = first.split_whitespace().map(String::from).collect();
        args.splice(1..2, parts);
    }
    if let Some(msg) = removed_command(&args) {
        eprintln!("{msg}");
        std::process::exit(2);
    }
    let cli = Cli::parse_from(args);
    let timed = !matches!(cli.command, Command::Hook { .. } | Command::Daemon { .. } | Command::Web { .. });
    if timed {
        timing::begin();
    }
    if let Err(e) = run(cli) {
        eprintln!("error: {e:#}");
        record::finish(1, Some(&format!("{e:#}")));
        timing::exit(1);
    }
    record::finish(0, None);
    timing::report();
}

fn project(cli: &Cli) -> Result<Project> {
    let p = Project::find(cli.project.as_deref())?;
    // A new worktree of a project kept on this machine starts from the state of another.
    if let Some(line) = timing::part("worktree", || worktree::start(&p)) {
        eprintln!("{line}");
    }
    // The first command in a project whose dependencies were never built starts that build.
    if !matches!(cli.command, Command::Warm { .. } | Command::Daemon { .. }) {
        warm::start_if_cold(&p);
        // Not for a command that runs checks itself: it would only stop them, or run them twice.
        if !matches!(
            cli.command,
            Command::Check { .. } | Command::Run { .. } | Command::Spec(_) | Command::Promote { .. }
        ) {
            warm::checks_if_cold(&p);
        }
        lsp::ensure_running(&p);
    }
    Ok(p)
}

fn print_json<T: serde::Serialize>(v: &T) -> Result<()> {
    // An object carries where the time went so far, as the line does.
    let mut v = serde_json::to_value(v)?;
    if let (Some(o), Some(t)) = (v.as_object_mut(), timing::json()) {
        o.insert("time".into(), t);
    }
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let _ = AFTER_CHANGE.set((cli.project.clone(), cli.no_check));
    match &cli.command {
        Command::Sessions(cmd) => sessions_cmd::run(cmd, cli.json)?,
        Command::Index { names_only, wait } => {
            let p = project(&cli)?;
            let t0 = std::time::Instant::now();
            let files = index::source_files(&p)?;
            let db = if *wait {
                index::build(&p, &files, true)?
            } else if *names_only {
                index::build(&p, &files, false)?
            } else {
                index::index_now(&p)?
            };
            let (only_scip, only_names) = db.link_diff();
            log::record(
                &p,
                "index",
                serde_json::json!({"ms": t0.elapsed().as_millis() as u64, "nodes": db.nodes.len()}),
            )?;
            if cli.json {
                return print_json(&serde_json::json!({
                    "files": db.files.len(), "nodes": db.nodes.len(), "links": db.links.len(),
                    "scip": db.scip_ran, "only_scip": only_scip.len(), "only_names": only_names.len(),
                    "counts": db.counts(),
                }));
            }
            println!(
                "{} files, {} nodes, {} links ({})",
                db.files.len(),
                db.nodes.len(),
                db.links.len(),
                if *wait && db.scip_ran {
                    "from rust-analyzer"
                } else if db.scip_ran {
                    "from rust-analyzer's last run; a new run goes on in the background"
                } else if *names_only {
                    "from names"
                } else {
                    "from names; rust-analyzer's run goes on in the background"
                }
            );
            for (kind, (n, c)) in db.counts() {
                println!("  {kind:<10} {n:>3}  {c:>3} with a contract");
            }
            if db.scip_ran {
                println!(
                    "links only rust-analyzer found: {}, only the name resolver found: {} (nodewise links)",
                    only_scip.len(),
                    only_names.len()
                );
            }
            println!("in {} ms", t0.elapsed().as_millis());
        }
        Command::Nodes { kind, missing, module, all } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let list: Vec<&db::Node> = db
                .nodes
                .iter()
                .filter(|n| kind.as_deref().is_none_or(|k| n.kind.as_str() == k))
                .filter(|n| !missing || (n.needs_more_than_shape() && n.contract.is_none()))
                .filter(|n| {
                    module.as_deref().map(|m| m.trim_start_matches("crate::")).is_none_or(|m| {
                        let full = if n.module.is_empty() {
                            n.krate.clone()
                        } else {
                            format!("{}::{}", n.krate, n.module)
                        };
                        full == m || full.starts_with(&format!("{m}::"))
                    })
                })
                .collect();
            if cli.json {
                return print_json(&list);
            }
            let cap = if *all || kind.is_some() || *missing || module.is_some() { list.len() } else { 40 };
            for n in list.iter().take(cap) {
                println!("{}", query::node_line(n));
            }
            if list.len() > cap {
                println!(
                    "... +{} more ({} nodes total; filter with --module, --kind, --missing, or --all)",
                    list.len() - cap,
                    list.len()
                );
            } else {
                println!("{} nodes (c: contract, !: parse error, -: none)", list.len());
            }
        }
        Command::Find { text } => {
            use std::fmt::Write as _;
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let mut found = query::find(&db, text);
            // Rank exact/short-name matches ahead of module-path matches so `nodewise find check` puts
            // `check` nodes first instead of drowning them in every node inside module `check`.
            let tl = text.to_lowercase();
            found.sort_by_key(|n| {
                let short = n.name.rsplit('.').next().unwrap_or(&n.name).to_lowercase();
                if short == tl || n.name.to_lowercase() == tl {
                    0
                } else if short.starts_with(&tl) {
                    1
                } else if short.contains(&tl) {
                    2
                } else {
                    3
                }
            });
            let members = query::find_members(&db, text);
            let mods = query::find_modules(&db, text);
            let doc_hits = query::grep_docs(&p, text);
            if cli.json {
                return print_json(&found);
            }
            let mut out = String::new();
            let node_cap = 20;
            for n in found.iter().take(node_cap) {
                let _ = writeln!(out, "{}", query::node_line(n));
            }
            if found.len() > node_cap {
                let _ = writeln!(out, "  ... +{} more nodes", found.len() - node_cap);
            }
            if !members.is_empty() {
                for (ty, m, mty) in members.iter().take(10) {
                    let kind = if ty.owner.as_deref() == Some("enum") { "variant" } else { "field" };
                    let suffix = if mty.is_empty() { String::new() } else { format!(": {mty}") };
                    let _ = writeln!(
                        out,
                        "- {kind:<9} {}.{}{suffix}  ({}:{})",
                        ty.name, m, ty.file, ty.span.start_line
                    );
                }
                if members.len() > 10 {
                    let _ = writeln!(out, "  ... +{} more fields/variants", members.len() - 10);
                }
            }
            if !mods.is_empty() {
                for (m, f, k) in mods.iter().take(6) {
                    let _ = writeln!(out, "- module    {m}  ({f}, {k} nodes)");
                }
            }
            // Code hits: always show when nothing matched by name, or show concise call/text hits
            // outside the matching nodes so one call finds uses like `Command::Dups` too.
            let hits = query::grep(&p.root, &db, text);
            let show_hits: Vec<&serde_json::Value> = if found.is_empty() {
                hits.iter().collect()
            } else {
                let ids: std::collections::HashSet<&str> = found.iter().map(|n| n.id.as_str()).collect();
                hits.iter().filter(|h| h["node"].as_str().is_none_or(|id| !ids.contains(id))).collect()
            };
            if !show_hits.is_empty() {
                let cap = if found.is_empty() { 25 } else { 10 };
                let _ = writeln!(out, "code ({}):", show_hits.len());
                // A hit in a node too long to read whole comes with the block around it (the
                // first three such), so it needs no slice read after.
                let mut blocks: Vec<(String, usize, usize)> = vec![];
                for h in show_hits.iter().take(cap) {
                    let node = h["node"].as_str().unwrap_or("(file)");
                    let line_txt = query::snippet_line(h["text"].as_str().unwrap_or(""), text, 110);
                    let file = h["file"].as_str().unwrap_or("");
                    let line = h["line"].as_u64().unwrap_or(0) as usize;
                    let _ = writeln!(out, "  {file}:{line}  {node}  {line_txt}");
                    if blocks.len() < 3
                        && !blocks.iter().any(|(f, a, b)| f == file && *a <= line && line <= *b)
                        && let Some((a, b, body)) = query::block_around(&p.root, &db, file, line)
                    {
                        for l in body.lines() {
                            let _ = writeln!(out, "      {l}");
                        }
                        blocks.push((file.to_string(), a, b));
                    }
                }
                if show_hits.len() > cap {
                    let _ = writeln!(out, "  ... +{} more code lines", show_hits.len() - cap);
                }
            }
            if !doc_hits.is_empty() {
                let _ = writeln!(out, "docs ({}):", doc_hits.len());
                for h in doc_hits.iter().take(6) {
                    let line_txt = query::snippet_line(h["text"].as_str().unwrap_or(""), text, 110);
                    let _ = writeln!(out, "  {}:{}  {line_txt}", h["file"].as_str().unwrap_or(""), h["line"]);
                }
                if doc_hits.len() > 6 {
                    let _ = writeln!(out, "  ... +{} more doc lines", doc_hits.len() - 6);
                }
            }
            if out.is_empty() {
                if text.split_whitespace().count() >= 2 {
                    print!("{}", semantic::search(&p, &db, text, 8));
                } else {
                    println!("nothing named like `{text}`, and no code or doc holds it");
                }
            } else {
                print!("{out}");
            }
        }
        Command::Search { query: words, limit } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let q = words.join(" ");
            print!("{}", semantic::search(&p, &db, &q, *limit));
        }
        Command::Show { nodes, body, r#match, lines, full, no_body } => {
            let _ = no_body;
            let p = project(&cli)?;
            let db = index::open(&p)?;
            // Who uses each node shown and what it uses, asked about those nodes.
            let ids: Vec<String> = nodes
                .iter()
                .filter_map(|raw| db.resolve(showing::split_node_range(raw).0).ok().map(|n| n.id.clone()))
                .collect();
            let db = index::around(&p, &db, &ids, index::Around::NEAR)?;
            let parsed_lines = lines.as_deref().and_then(showing::parse_lines_range);
            for (idx, raw) in nodes.iter().enumerate() {
                if idx > 0 && !cli.json {
                    println!();
                }
                let (node, inline_range) = showing::split_node_range(raw);
                let range = parsed_lines.or(inline_range);
                // A doc or non-code file (`nodewise.toml`, `crates/nodewise-core/help/flow.md`, `commands/removed.cmd`):
                if db.resolve(node).is_err()
                    && let Some((rel, abs)) = query::resolve_doc_file(&p, node)
                {
                    let text = showing::doc_file_text(&rel, &abs, range, r#match.as_deref())?;
                    if cli.json {
                        return print_json(&serde_json::json!({"file": rel, "text": text}));
                    }
                    print!("{text}");
                    continue;
                }
                // A struct field or enum variant (`Type.field`, `Enum.Variant`, `Enum::Variant`):
                if db.resolve(node).is_err()
                    && let Some((ty, m, mty)) = showing::resolve_member(&db, node)
                {
                    let text = showing::member_text(&p, &db, ty, &m, &mty)?;
                    if cli.json {
                        return print_json(
                            &serde_json::json!({"type": ty.id, "member": m, "member_type": mty, "text": text}),
                        );
                    }
                    print!("{text}");
                    continue;
                }
                // A Rust file path (`crates/nodewise/src/main.rs`, `crates/nodewise/src/main.rs:689`,
                // `crates/nodewise-contract/tests/parse.rs`): slices, matches, or module overview.
                if db.resolve(node).is_err()
                    && let Some(f) = showing::resolve_rs_file(&p, &db, node)
                {
                    let indexed = db.files.iter().any(|x| x.path == f);
                    if range.is_some() || r#match.is_some() || !indexed || *body {
                        let text = showing::file_slice(&p, &db, &f, range, r#match.as_deref())?;
                        if cli.json {
                            return print_json(&serde_json::json!({"file": f, "text": text}));
                        }
                        print!("{text}");
                    } else {
                        let mut v = showing::file_view(&p, &db, &f)?;
                        v["module"] =
                            serde_json::json!(modules::of_file(&p, &f).unwrap_or_else(|| f.clone()));
                        if cli.json {
                            return print_json(&v);
                        }
                        print!("{}", showing::file_text(&v));
                    }
                    continue;
                }
                // A module (no node of that name): its overview, or a line/match slice of its file.
                let as_module = if db.resolve(node).is_err() {
                    if node.contains('/') || node.ends_with(".rs") {
                        modules::parts(node)?;
                    }
                    modules::file_of(&p, node).ok().or_else(|| {
                        if ecma::is_js(&p) {
                            ecma::layout(&p).file_of(node).map(|f| f.rel.clone())
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                if let Some(f) = as_module {
                    if (range.is_some() || r#match.is_some()) && !cli.json {
                        print!("{}", showing::file_slice(&p, &db, &f, range, r#match.as_deref())?);
                        continue;
                    }
                    let mut v = showing::file_view(&p, &db, &f)?;
                    v["module"] = serde_json::json!(node.trim_start_matches("crate::"));
                    if cli.json {
                        return print_json(&v);
                    }
                    print!("{}", showing::file_text(&v));
                    continue;
                }
                let n = db.resolve(node)?;
                if (range.is_some() || r#match.is_some()) && !cli.json {
                    print!("{}", showing::node_slice(&p, n, range, r#match.as_deref())?);
                    continue;
                }
                let lines_len = n.span.end_line.saturating_sub(n.span.start_line) + 1;
                let auto_body = !*no_body && (*body || *full || lines_len <= showing::OUTLINE_THRESHOLD);
                let v = showing::node_view(&p, &db, n, auto_body)?;
                if cli.json {
                    return print_json(&v);
                }
                if *full {
                    print!("{}", showing::node_text(&v));
                } else {
                    print!("{}", showing::node_brief(&v));
                    if !auto_body && !*no_body && lines_len > showing::OUTLINE_THRESHOLD {
                        let src = std::fs::read_to_string(p.root.join(&n.file))?;
                        print!("{}", showing::node_outline(&src, n));
                    }
                }
            }
        }
        Command::Callers { node, all, lines } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            // Who uses it (and, with --all, who uses those, level by level), and who uses the methods it
            // overrides.
            let ids = db.resolve(node).map(|n| index::with_bases(&db, n)).unwrap_or_default();
            let up = if *all { index::Around::ALL } else { 1 };
            let db = index::around(&p, &db, &ids, index::Around { up, down: 0 })?;
            if db.resolve(node).is_err()
                && let Some((ty, m, _)) = showing::resolve_member(&db, node)
            {
                let usages = showing::member_usages(&p, &db, ty, &m)?;
                if cli.json {
                    return print_json(&usages);
                }
                if usages.is_empty() {
                    println!("nothing uses {}.{m}", ty.id);
                } else {
                    for (holder, file, ln, text) in &usages {
                        println!("  {file}:{ln}  {holder}  {text}");
                    }
                }
                return Ok(());
            }
            let n = db.resolve(node)?;
            if *all {
                let ids = db.callers_transitive(&n.id);
                if cli.json {
                    return print_json(&ids);
                }
                for id in ids {
                    println!("{}", db.node(&id).map(query::node_line).unwrap_or(id));
                }
            } else {
                let ls = db.callers(&n.id);
                if cli.json {
                    return print_json(&ls);
                }
                if *lines {
                    for l in query::caller_lines_with_code(&p.root, &db, n, &ls) {
                        println!("{l}");
                    }
                } else {
                    for l in query::link_lines(&db, &ls, |l| l.from.clone()) {
                        println!("{l}");
                    }
                }
                let maybe: Vec<String> = db
                    .unknown_links
                    .iter()
                    .filter(|l| l.to == n.id)
                    .map(|l| l.from.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                if ls.is_empty() && maybe.is_empty() {
                    println!("nothing calls or uses {}", n.id);
                } else if ls.is_empty() {
                    println!("no exact caller of {}", n.id);
                }
                if !maybe.is_empty() {
                    println!("may also be reached from (unknown receiver): {}", maybe.join(", "));
                }
                for l in query::reached_through(&db, n) {
                    println!("{l}");
                }
                if db.js {
                    eprintln!("({})", db.links_note);
                }
            }
        }
        Command::Callees { node } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let ids = db.resolve(node).map(|n| vec![n.id.clone()]).unwrap_or_default();
            let db = index::around(&p, &db, &ids, index::Around { up: 0, down: 1 })?;
            let n = db.resolve(node)?;
            let ls = db.callees(&n.id);
            if cli.json {
                return print_json(&ls);
            }
            for l in query::link_lines(&db, &ls, |l| l.to.clone()) {
                println!("{l}");
            }
            if ls.is_empty() {
                println!("{} calls and uses no other node", n.id);
            }
            for l in query::may_reach(&db, n) {
                println!("{l}");
            }
        }
        Command::Shape { pattern } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let found = query::by_shape(&db, pattern);
            if cli.json {
                return print_json(&found);
            }
            for n in &found {
                println!("{}   {}", query::node_line(n), n.signature);
            }
            if found.is_empty() {
                println!("no node has the shape `{pattern}`");
            }
        }
        Command::Setup { settings_dir, off, ui, app, state, root_view, title, sidecar } => {
            let root = match &cli.project {
                Some(d) => d.clone(),
                None => std::env::current_dir()?,
            };
            for l in hook::setup(&root, settings_dir.as_deref(), *off)? {
                println!("{l}");
            }
            // On the machine's list of projects with nodewise active (`nodewise web` finds it there).
            if !*off && let Ok(p) = Project::find(Some(&root)) {
                record::note_project(&p.root);
            }
            match (ui.as_deref(), app, state) {
                (None, _, _) => {
                    if !*off {
                        for l in profile::ensure(&root) {
                            println!("{l}");
                        }
                    }
                }
                (Some("nsh"), Some(app), Some(state)) => {
                    for l in nshharness::setup(&root, app, state, root_view.as_deref(), title.as_deref())? {
                        println!("{l}");
                    }
                    // The profile before the background build: it builds with it.
                    for l in profile::ensure(&root) {
                        println!("{l}");
                    }
                    if let Some(l) = warm::start(&Project::open(&root)?)? {
                        println!("{l}");
                    }
                }
                (Some("mods"), _, _) => {
                    for l in ecma::setup(&root)? {
                        println!("{l}");
                    }
                }
                (Some("nsh"), _, _) => anyhow::bail!(
                    "`--ui nsh` needs `--app <crate>` (`calc_app`) and `--state <Type>` (`Calculator`)"
                ),
                (Some(other), _, _) => anyhow::bail!(
                    "no UI harness `{other}`: nodewise ships `nsh` (Native Shell) and `mods` (JavaScript mods)"
                ),
            }
            if *sidecar {
                println!("{}", store::to_sidecar(&Project::open(&root)?)?);
            }
        }
        Command::Hook { reads } => hook::run(*reads)?,
        Command::Adopt { drop_tests, settings_dir, sidecar } => {
            let root = match &cli.project {
                Some(d) => d.clone(),
                None => std::env::current_dir()?,
            };
            let root = root.canonicalize()?;
            print!(
                "{}",
                adopt::adopt(
                    &root,
                    &adopt::Options { settings_dir: settings_dir.as_deref(), drop_tests: *drop_tests }
                )?
            );
            for l in profile::ensure(&root) {
                println!("{l}");
            }
            if *sidecar {
                println!("{}", store::to_sidecar(&Project::open(&root)?)?);
            }
        }
        Command::Convert { to, no_trace } => {
            let p = project(&cli)?;
            match to.as_str() {
                "sidecar" => println!("{}", store::to_sidecar(&p)?),
                "comments" => println!("{}", store::to_comments(&p)?),
                other => anyhow::bail!(
                    "`--to {other}`: give `sidecar` (contracts in .nodewise/, plain code in the files) or `comments`"
                ),
            }
            if *no_trace {
                println!("{}", store::no_trace(&p)?);
            }
            // The index again, in the new mode.
            index::open(&Project::open(&p.root)?)?;
        }
        Command::Target => {
            let p = project(&cli)?;
            // A build folder of its own: a build nodewise does not start (a project's script) may build the
            // app with other features, and a cdylib's library has no hash to keep the two apart.
            // Not filled from the shared folders: units taken from builds with other features and
            // environments did not hold together there (rustc refused them, E0463); it builds its
            // own, once.
            for (k, v) in p.build_env_for("outside") {
                println!("export {k}={}", shell_quote(&v));
            }
        }
        Command::Dups { json } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let d = middleware::dups(&p, &db)?;
            if *json {
                print_json(&d)?;
            } else if d.is_empty() {
                println!("dups: no example repeats a callee's example through its caller");
            } else {
                println!(
                    "dups: {} examples repeat a callee's example through their caller; each callee says it already, and one example per caller proves the wiring:",
                    d.len()
                );
                for x in &d {
                    let short = db.node(&x.node).map(|n| n.name.clone()).unwrap_or_else(|| x.node.clone());
                    println!("  {short} {}: {}", x.check, x.text.trim());
                    println!("      repeats {}({}) (kept: {})", x.callee, x.input, x.kept.trim());
                }
                println!(
                    "drop them in one script: nodewise.example_remove(\"<node>\", \"<the example's text>\") for each"
                );
            }
        }
        Command::Notes { nodes, all, rule } => {
            let p = project(&cli)?;
            let _ = all;
            print!("{}", notes::report(&p, nodes, rule.as_deref())?);
        }
        Command::TsLinks => {
            let p = project(&cli)?;
            crate::ecma::ts_answer(&p)?;
        }
        Command::Copies { name } => {
            let p = project(&cli)?;
            print!("{}", crate::ecma::copies_text(&p, name.as_deref())?);
        }
        Command::Undo => {
            let p = project(&cli)?;
            println!("{}", crate::journal::undo(&p)?);
            record::mark_undone(&p);
            index::open(&p)?;
        }
        Command::Diff { base } => {
            let p = project(&cli)?;
            print!("{}", crate::journal::git_diff(&p, base.as_deref())?);
        }
        Command::Debug { node, calls } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let r = middleware::debug(&p, &db, node)?;
            if cli.json {
                return print_json(&r);
            }
            print!("{}", middleware::text(&r, *calls));
            ui_not_run(&db, node, "debug");
        }
        Command::Time { node } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let r = middleware::time(&p, &db, node)?;
            if cli.json {
                return print_json(&r);
            }
            print!("{}", middleware::text(&r, 0));
        }
        Command::Isolate { node } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let (stood, real, results) = middleware::isolate(&p, &db, node)?;
            if cli.json {
                return print_json(&serde_json::json!({"standins": stood, "real": real, "results": results}));
            }
            println!(
                "stand-ins for: {}",
                if stood.is_empty() {
                    "nothing (it calls no node with a contract)".into()
                } else {
                    stood.iter().map(|s| s.rsplit("::").next().unwrap_or(s)).collect::<Vec<_>>().join(", ")
                }
            );
            if !real.is_empty() {
                println!("real (no contract, so no stand-in): {}", real.join(", "));
            }
            print!("{}", check::report_text(&results, false));
            ui_not_run(&db, node, "isolate");
        }
        Command::View { base, full } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let v = view::build(&p, &db, base.as_deref())?;
            if cli.json {
                return print_json(&v);
            }
            print!("{}", view::text(&v, *full));
        }
        Command::Check { nodes, all, fresh, verbose, approve, bin } => {
            let p = project(&cli)?;
            if ecma::is_js(&p) {
                ecma::check_all(&p)?;
                return Ok(());
            }
            if let Some(line) = warm::too_long(&p) {
                eprintln!("{line}");
                timing::exit(3);
            }
            // The verdict of the last changes: the background run's, when the files are as it saw them.
            let bg = std::env::var_os("NODEWISE_BG_CHECK").is_some();
            if bg && std::env::var_os("NODEWISE_KEEP_CHANGED").is_some() {
                uicheck::KEEP_CHANGED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if nodes.is_empty() && !*all && !*fresh && !*approve && !bg && !cli.json {
                if let Some((out, status)) = background::take(&p) {
                    print!("{out}");
                    background::clear_pending(&p);
                    if status != 0 {
                        timing::exit(status);
                    }
                    return Ok(());
                }
            }
            let db = index::open(&p)?;
            let (scope, results) = checking::check_scoped_with(
                &p,
                &db,
                nodes,
                *all || *approve && nodes.is_empty(),
                *approve,
                *fresh,
            )?;
            // The files changed since the last verdict: a crate no check built is compiled.
            let pending = if nodes.is_empty() { background::pending(&p) } else { vec![] };
            let mut compiled = if pending.is_empty() {
                vec![]
            } else {
                checking::compile_unbuilt(&p, &db, &pending, &crate::journal::originals(), &results)
            };
            let every = *all || *approve && nodes.is_empty();
            let ask = if *fresh && every {
                Some(own_tests::Ask::Fresh)
            } else if every {
                Some(own_tests::Ask::All)
            } else if !pending.is_empty() {
                Some(own_tests::Ask::Change(&pending))
            } else {
                None
            };
            let mut tests_line = None;
            if let Some(ask) = ask {
                let (tests, line) = own_tests::run(&p, &db, ask);
                compiled.extend(tests);
                tests_line = line;
            }
            if !bg {
                background::clear_pending(&p);
            }
            let results = {
                let mut r = results;
                r.extend(compiled.iter().cloned());
                r
            };
            if scope.nodes.is_empty() && compiled.is_empty() {
                if cli.json {
                    return print_json(&serde_json::json!({"scope": scope, "results": []}));
                }
                println!("nothing changed since the last check");
                return Ok(());
            }
            let mut results = results;
            apidoc::add_hints(&p, &mut results);
            let count = |st: check::Status| results.iter().filter(|r| r.status == st).count();
            if cli.json {
                return print_json(&serde_json::json!({"scope": scope, "results": results}));
            }
            print!("{}", check::report_text(&results, *verbose));
            print_orphans(&db);
            if let Some(l) = tests_line {
                println!("{l}");
            }
            if scope.reused > 0 {
                println!(
                    "{} of {} nodes reused their last results: nothing they reach changed",
                    scope.reused,
                    scope.nodes.len()
                );
            }
            if *fresh {
                println!("{}", checking::fresh_line());
            }
            if count(check::Status::Failed) + count(check::Status::Slow) > 0 {
                timing::exit(2);
            }
            if *bin && promote::program(&p.root).is_some() {
                let (exe, ms) = promote::build_trial(&p)?;
                let rel = exe.strip_prefix(&p.root).unwrap_or(&exe);
                println!("program: {} ({:.1} s)", rel.display(), ms / 1000.0);
            }
        }
        Command::Web { port, host, show } => web::run(host.as_deref(), *port, show.clone())?,
        Command::Links => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            let (only_scip, only_names) = db.link_diff();
            if cli.json {
                return print_json(
                    &serde_json::json!({"only_scip": only_scip, "only_names": only_names, "scip": db.scip_ran}),
                );
            }
            if !db.scip_ran {
                println!("rust-analyzer has not run: `nodewise index` runs it");
            }
            println!(
                "{} links in use; rust-analyzer {}, names {}",
                db.links.len(),
                db.scip_links.len(),
                db.name_links.len()
            );
            println!("only rust-analyzer ({}):", only_scip.len());
            for l in &only_scip {
                println!("  {} -> {}", l.from, l.to);
            }
            println!("only the name resolver ({}):", only_names.len());
            for l in &only_names {
                println!("  {} -> {}", l.from, l.to);
            }
        }
        Command::Help { topic } => print!("{}", help::text(topic.as_deref())?),
        Command::Mcp => mcp::serve()?,
        Command::RaLinks => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            lsp::require(&p)?;
            let all: Vec<usize> = (0..db.nodes.len()).collect();
            let mut dependants = std::collections::BTreeSet::new();
            let mut dependencies = std::collections::BTreeSet::new();
            for part in all.chunks(200) {
                dependants.extend(links::dependants(&p, &db, part, links::Texts::Disk)?);
                dependencies.extend(links::dependencies(&p, &db, part, links::Texts::Disk)?);
            }
            print_json(&serde_json::json!({"dependants": dependants, "dependencies": dependencies}))?;
        }
        Command::Unused => {
            let p = project(&cli)?;
            let db = index::open_exact(&p)?;
            print!("{}", timing::part("unused", || query::unused(&p.root, &db)));
            if crate::ecma::is_js(&p) {
                print!("{}", crate::ecma::unused_placements_text(&p));
            }
        }
        Command::Only { nodes } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            print!("{}", timing::part("only", || query::only_text(&p, &db, nodes))?);
        }
        Command::Map { budget } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            print!("{}", query::map(&db, *budget));
        }
        Command::Context { terms, budget, full } => {
            let p = project(&cli)?;
            let db = index::open(&p)?;
            print!("{}", timing::part("context", || query::context(&p, &db, terms, *budget, *full))?);
        }
        Command::Run { script, code, all, bin } => {
            // A change never waits behind nodewise's own background work (warm-up checks, the index).
            if let Ok(p) = project(&cli) {
                warm::yield_to_change(&p);
            }
            if *all {
                RUN_ALL.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if *bin {
                RUN_BIN.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            match (script, code) {
                (_, Some(code)) => js::eval(project(&cli)?, code, "run -e")?,
                (Some(script), None) => js::run_file(project(&cli)?, script)?,
                (None, None) => {
                    anyhow::bail!("`nodewise run <script.js>`, or `nodewise run -e '<one line of script>'`")
                }
            }
        }
        Command::Spec(SpecCmd::Add { script }) => {
            edit::SPEC.store(true, std::sync::atomic::Ordering::Relaxed);
            js::run_file(project(&cli)?, script)?
        }
        Command::Promote { back, trial } => {
            let p = project(&cli)?;
            if *trial {
                let (exe, ms) = promote::build_trial(&p)?;
                let rel = exe.strip_prefix(&p.root).unwrap_or(&exe);
                println!("trial: {} ({:.1} s)", rel.display(), ms / 1000.0);
            } else {
                println!("{}", promote::promote(&p, *back)?);
            }
        }
        Command::Warm { wait: true, .. } => {
            let p = project(&cli)?;
            warm::wait(&p);
            println!("{}", warm::status(&p));
        }
        Command::Warm { status: true, .. } => println!("{}", warm::status(&project(&cli)?)),
        Command::Warm { run: true, .. } => warm::run(&project(&cli)?)?,
        Command::Warm { .. } => match warm::start(&project(&cli)?)? {
            Some(l) => println!("{l}"),
            None => println!("{}", warm::status(&project(&cli)?)),
        },
        Command::Daemon { status: true, .. } if cli.json => {
            print_json(&lsp::status_json(&project(&cli)?))?;
        }
        Command::Daemon { status: true, .. } => println!("{}", lsp::status(&project(&cli)?)),
        Command::Daemon { stop: true, .. } => println!("{}", lsp::stop(&project(&cli)?)),
        Command::Daemon { run: true, .. } => resident::serve(&Project::find(cli.project.as_deref())?)?,
        Command::Daemon { .. } => {
            let p = project(&cli)?;
            // Asked: also for a project in a temporary folder.
            unsafe { std::env::set_var("NODEWISE_DAEMON", "1") };
            memory::forget(&p);
            lsp::ensure_running(&p);
            println!("{}", lsp::status(&p));
        }
        Command::Status => print!("{}", lsp::status_all()),
        Command::Crate { action, name, plan } => {
            let p = project(&cli)?;
            if action != "split" {
                anyhow::bail!(
                    "`nodewise crate {action}`: the one action is `split` (`nodewise crate split <crate> --plan`)"
                );
            }
            if !*plan {
                anyhow::bail!(
                    "a split is a change: `== crate_split {name} into <new-crate> plan=<n>` (or modules) in a script; `nodewise crate split {name} --plan` shows the groups; `nodewise help split`"
                );
            }
            let db = index::open_read(&p)?;
            print!("{}", timing::part("split plan", || crate::split::plan(&p, &db, name))?);
        }
        Command::Api { name: None } => print!("{}", api::dts()),
        Command::Api { name: Some(n) } => {
            // The page is long: where it is and what is in it, to grep.
            let p = project(&cli)?;
            let text = apidoc::page(&p, n)?;
            let file = p.state_dir().join("api").join(format!("{n}.md"));
            println!(
                "the page of {n} is {} ({} lines); grep it (`grep -n 'fn input\\|Input' {}`). Its sections:",
                file.display(),
                text.lines().count(),
                file.display()
            );
            for l in text.lines().filter(|l| l.starts_with("## ") || l.starts_with("# ")) {
                println!("  {l}");
            }
        }
        Command::Picture { .. } if Project::find(cli.project.as_deref()).is_ok_and(|p| ecma::is_js(&p)) => {
            anyhow::bail!(
                "pictures of JavaScript mods need the host app that loads them; nodewise ships no harness for one"
            )
        }
        Command::Picture { lines, window: true, wait, .. } => {
            let p = project(&cli)?;
            if let Some(line) = warm::too_long(&p) {
                eprintln!("{line}");
                timing::exit(3);
            }
            let exe = window::build(&p)?;
            let lines: Vec<String> = if lines.is_empty() { vec![String::new()] } else { lines.clone() };
            let dir = p.state_dir().join("pictures").join("window");
            let mut bad = 0;
            for (i, line) in lines.iter().enumerate() {
                let what = if line.trim().is_empty() { String::new() } else { format!(" ({})", line.trim()) };
                let text = format!(
                    "contract picture\nexample {} hides text(\"nodewise: nothing\")",
                    line.trim().trim_start_matches("example").trim()
                );
                let ex = nodewise_contract::parse_contract(&text)
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .and_then(|c| c.ui.into_iter().next().context("not a UI example"));
                let shot = ex.and_then(|ex| {
                    if !ex.events.is_empty() {
                        bail!("the window takes a size and a state; clicks and keys are for the component pictures (`nodewise picture` without --window)");
                    }
                    let calls: Vec<Vec<String>> = match &ex.state {
                        Some(s) => uicheck::state_calls(s)?
                            .iter()
                            .map(|c| c.as_array().map(|a| a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect()).unwrap_or_default())
                            .collect(),
                        None => vec![],
                    };
                    let size = ex.stage.map(|(w, h)| (w as u32, h as u32)).unwrap_or((760, 540));
                    // A file per call (the time in its name): two runs of the program can be compared.
                    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    let out = dir.join(format!("window-{}-{at}.png", i + 1));
                    timing::part("program run", || window::shoot(&p, &exe, &calls, size, std::time::Duration::from_secs_f64(*wait), &out))?;
                    Ok(out)
                });
                match shot {
                    Ok(path) => println!("window {}{what}: {}", i + 1, path.display()),
                    Err(e) => {
                        bad += 1;
                        println!("window {}{what}: none: {e:#}", i + 1);
                    }
                }
            }
            if bad > 0 {
                timing::exit(2);
            }
        }
        Command::Picture { lines, of, approve, .. } => {
            let p = project(&cli)?;
            if let Some(line) = warm::too_long(&p) {
                eprintln!("{line}");
                timing::exit(3);
            }
            let db = index::open(&p)?;
            let n = match of {
                Some(o) => db.resolve(o)?,
                None => uicheck::app_component(&p, &db)?,
            };
            let mut bad = 0;
            for (i, pic) in uicheck::pictures(&p, &db, n, lines)?.iter().enumerate() {
                let what = if pic.line.trim().is_empty() {
                    String::new()
                } else {
                    format!(" ({})", pic.line.trim())
                };
                match &pic.path {
                    Ok(path) => println!("picture {}{what}: {}", i + 1, path.display()),
                    Err(e) => {
                        bad += 1;
                        println!("picture {}{what}: none: {e}", i + 1);
                    }
                }
                if !pic.notes.is_empty() {
                    bad += 1;
                    println!("  layout: {}", pic.notes.join("; "));
                }
            }
            // The components' pictures: compared with the approved ones, new ones approved.
            let ids: Vec<String> = db
                .nodes
                .iter()
                .filter(|n| {
                    n.contract
                        .as_ref()
                        .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
                        .is_some_and(|c| !c.ui.is_empty())
                })
                .map(|n| n.id.clone())
                .collect();
            if !ids.is_empty() {
                let (_, results) = checking::check_scoped_with(&p, &db, &ids, false, *approve, false)?;
                let ui: Vec<check::CheckResult> = results
                    .into_iter()
                    .filter(|r| r.check.starts_with("ui ") || r.check.starts_with("picture "))
                    .collect();
                let approved: Vec<&str> =
                    ui.iter().filter_map(|r| r.message.as_deref()?.strip_prefix("approved: ")).collect();
                for a in &approved {
                    println!("approved: {a}");
                }
                let failed: Vec<check::CheckResult> =
                    ui.iter().filter(|r| r.status != check::Status::Passed).cloned().collect();
                if failed.is_empty() {
                    // Each component picture: newly approved, the same as the approved one (kept as
                    // it was), provisional (a stand-in's), or none (nothing drawn).
                    let pics: Vec<&check::CheckResult> =
                        ui.iter().filter(|r| r.check.starts_with("picture ")).collect();
                    let msg = |r: &&check::CheckResult| r.message.clone().unwrap_or_default();
                    let same = pics.iter().filter(|r| r.message.is_none()).count();
                    let provisional = pics.iter().filter(|r| msg(r).starts_with("provisional")).count();
                    let blank = pics.iter().filter(|r| msg(r).starts_with("no picture")).count();
                    println!(
                        "components: {} UI checks passed; {} pictures taken (in .nodewise/pictures): {} newly approved, {} the same as the approved ones (kept in {}), {} of stand-ins (not approved), {} blank",
                        ui.len() - pics.len(),
                        pics.len(),
                        approved.len(),
                        same,
                        p.rules.ui.pictures,
                        provisional,
                        blank
                    );
                } else {
                    bad += failed.len();
                    print!("{}", check::report_text(&failed, false));
                }
            }
            if bad > 0 {
                timing::exit(2);
            }
        }
    }
    Ok(())
}
