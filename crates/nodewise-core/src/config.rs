//! The project and its rules file (`nodewise.toml`): where the code is, what is left out, the limits.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const RULES_FILE: &str = "nodewise.toml";

/// The project's rules: one committed TOML file at the project root.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// Folders (relative to the root) that hold no nodes.
    pub exclude: Vec<String>,
    pub limits: Limits,
    pub checks: Checks,
    pub ui: Ui,
    pub rust: RustRules,
    /// JavaScript (a project of mods).
    pub js: JsRules,
    /// Where contracts are kept (`[store] contracts = "sidecar"`: beside the code, in `.nodewise/`).
    pub store: StoreRules,
    pub layout: Layout,
    pub build: Build,
    /// Notes after each change (`[notes]`).
    pub notes: NotesRules,
    /// The project's own rules (`[[rule]]`).
    #[serde(rename = "rule")]
    pub rule_defs: Vec<RuleDef>,
    /// The machine's queue, never the project's: from the machine's nodewise config, not nodewise.toml.
    #[serde(skip)]
    pub queue: Queue,
}

/// The queue every build nodewise starts goes through: a small request for a warm step (a rebuild of
/// the project's own crates), a big one for a build that compiles dependencies. A prefix such as
/// `["job-queue", "run", "--cpus", "2", "--mem", "1G", "--"]`; empty runs the command directly.
/// It belongs to the machine, not the project: `[queue]` in `~/.config/nodewise/config.toml`
/// (`$XDG_CONFIG_HOME/nodewise/config.toml`). `NODEWISE_WRAP` in the environment, when set, is used for both.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Queue {
    pub small: Vec<String>,
    pub big: Vec<String>,
    /// Exit codes of the queue that mean "too small": the step runs again with `big`.
    pub retry_big_on: Vec<i32>,
}

/// The machine's nodewise config: where it is, and what it says.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Machine {
    queue: Queue,
    web: Web,
}

/// `[web]` in the machine's nodewise config: what `nodewise web` shows besides nodewise's own data.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Web {
    /// A command printing `folder<TAB>label` lines (the owner's workspaces, such as a
    /// terminal multiplexer's sessions): a project in one of those folders is shown with its label.
    pub spaces: Option<String>,
}

impl Web {
    /// The machine's `[web]`; empty when it has none or it cannot be read.
    pub fn machine() -> Web {
        let Some(path) = machine_config().filter(|p| p.is_file()) else { return Web::default() };
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| toml::from_str::<Machine>(&t).ok())
            .map(|m| m.web)
            .unwrap_or_default()
    }
}

/// `$XDG_CONFIG_HOME/nodewise/config.toml`, else `~/.config/nodewise/config.toml`.
pub fn machine_config() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("nodewise").join("config.toml"))
}

impl Queue {
    /// The machine's queue; none (run directly) when it has no config.
    pub fn machine() -> Result<Queue> {
        let Some(path) = machine_config().filter(|p| p.is_file()) else { return Ok(Queue::default()) };
        let text = std::fs::read_to_string(&path)?;
        let m: Machine = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        Ok(m.queue)
    }
}

impl Default for Queue {
    fn default() -> Self {
        Queue { small: vec![], big: vec![], retry_big_on: vec![137, 75] }
    }
}

/// How nodewise builds: where, and with which profile and flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Build {
    /// The folder every build goes in: absolute, or relative to this checkout's nodewise.toml (each
    /// worktree then has its own). `NODEWISE_TARGET_DIR` overrides it. None: `.nodewise/`.
    pub target: Option<String>,
    /// The cargo profile of the generated checks (`cargo test --profile <it>`). The same profile as
    /// the harness's build shares its dependencies. Default: cargo's test profile.
    pub profile: Option<String>,
    /// RUSTFLAGS for every build nodewise starts; `{target}` is the target folder. Builds with other
    /// flags would rebuild every dependency, so the harness build gets the same.
    pub rustflags: Vec<String>,
    /// More environment for every build (`{target}` as above), e.g. `PKG_CONFIG_PATH`.
    pub env: std::collections::BTreeMap<String, String>,
    /// The most `.nodewise/build` may hold, in GB: past it, after a build, the profiles no longer used
    /// and then the copies' folders used longest ago are deleted (a copy takes its dependencies
    /// back from the shared folder when it next builds).
    pub keep_gb: f64,
}

impl Default for Build {
    fn default() -> Self {
        Build { target: None, profile: None, rustflags: vec![], env: Default::default(), keep_gb: 6.0 }
    }
}

/// Timing limits, in milliseconds. Over a limit is a failed check named `slow`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub logic_test_ms: u64,
    pub render_ms: u64,
    pub harness_start_ms: u64,
    pub rebuild_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Checks {
    /// Generated values per rule.
    pub rule_cases: u32,
    /// Seed of the value generator, so a failing case can be run again.
    pub seed: u64,
    /// Run the unit tests (`#[test]` beside the code) a change reaches, as part of its verdict, and all of
    /// them in `nodewise check --all`.
    pub unit_tests: bool,
    /// The same for the integration tests (`tests/`).
    pub integration_tests: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Ui {
    /// Return types that make a function a UI component.
    pub component_returns: Vec<String>,
    /// Attributes that make a function a UI component.
    pub component_attributes: Vec<String>,
    /// The harness: a command that speaks render, picture, event, stop (one JSON per line).
    pub harness: Vec<String>,
    /// The command that builds the harness, run before it starts when its sources changed.
    pub harness_build: Vec<String>,
    /// Where approved pictures are kept (committed), relative to the root.
    pub pictures: String,
    /// The list of components nodewise writes for the harness, so a new component renders with no
    /// registry to edit by hand.
    pub registry: Option<Registry>,
    /// The app's root component, for `nodewise picture` (else the one component no other uses).
    pub app: Option<String>,
    /// `nsh`: a Native Shell app; nodewise provides the harness (no `harness`/`harness_build` to write).
    pub kind: Option<String>,
    /// How the harness lays a component out: the window, sizes, rows.
    pub stage: Stage,
}

/// `[ui.stage]`: the box a component renders in when its example names none, and how.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Stage {
    /// The app's window: every component's box unless `sizes` names its own. Default 760 x 540.
    pub window: Option<[f64; 2]>,
    /// A component's own box, by node id or name: `"calc_app::keypad::key" = [85, 51]`.
    pub sizes: std::collections::BTreeMap<String, [f64; 2]>,
    /// Components their parent lays out in a row (else a column), by node id or name.
    pub row: Vec<String>,
}

/// `[ui.registry]`: nodewise writes `.nodewise/components.rs` before each harness build, a function
/// `render(id, <args>) -> Option<<returns>>` with an arm for every component of `krate` that it can
/// call with the harness's values. The crate puts that file in itself (a build script reads the
/// path from `NODEWISE_COMPONENTS`, set for the harness build), so even its private components are
/// reachable.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Registry {
    /// The crate the list goes in (its components only): `calc_app`.
    pub krate: String,
    /// The function's parameters after `id`: `calc: crate::Calculator`.
    pub args: String,
    /// What a component gives: `nsh_core::prelude::View`.
    pub returns: String,
    /// A parameter's type (its last name) -> the value the harness gives it: `Calculator = "calc"`.
    pub values: std::collections::BTreeMap<String, String>,
    /// Code the harness runs before it renders a component, by node id (`bind_keyboard(calc)`
    /// around the calculator, as the window does).
    pub around: std::collections::BTreeMap<String, String>,
    /// A box with nothing in it, for a component that returns nothing (a key binding).
    pub empty: String,
    /// How a component that gives something else (`impl IntoElement`) is made one the list gives:
    /// `{ use nsh_core::prelude::*; view().child({}) }`. Empty: such a component is not listed.
    pub wrap: String,
    /// The same for the app's root view (`[ui] app`): filling the box, as the window fills it.
    pub wrap_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RustRules {
    /// How a contract reads a field held in a wrapper: `"Signal" = "{}.get_untracked()"`.
    pub readers: std::collections::BTreeMap<String, String>,
    /// How generated code makes a wrapper from its value: `"Signal" = "nsh_core::prelude::signal({})"`
    /// (a stand-in that builds a struct whose fields are signals).
    pub makers: std::collections::BTreeMap<String, String>,
    /// How generated code sets a field held in a wrapper: `"Signal" = "{}.set({})"` (the field,
    /// then the value; a stand-in of a method that changes its state).
    #[serde(default)]
    pub writers: std::collections::BTreeMap<String, String>,
    /// Extra lines put at the top of every generated test module (`use` lines).
    pub test_prelude: Vec<String>,
    /// Code that wraps the body of every generated test, `{}` being the test (for a runtime): one
    /// text for every package, or a table by package (`test_wrapper = { calc-app = "..." }`), as
    /// a runtime is usually a dependency of some packages only.
    pub test_wrapper: Option<Wrapper>,
    /// Cargo features to build the checks with, per crate.
    pub features: std::collections::BTreeMap<String, Vec<String>>,
    /// Whether to build checks with `--no-default-features`, per crate.
    pub no_default_features: Vec<String>,
}

/// `[rust] test_wrapper`: one for every package, or one per package.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Wrapper {
    All(String),
    ByPackage(std::collections::BTreeMap<String, String>),
}

impl RustRules {
    /// The wrapper of the generated tests of `package`, if any.
    pub fn wrapper(&self, package: &str) -> Option<&str> {
        match self.test_wrapper.as_ref()? {
            Wrapper::All(w) => Some(w),
            Wrapper::ByPackage(m) => m.get(package).map(String::as_str),
        }
    }
}

/// Project-wide layout rules for UI components, checked on every render.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    /// No element may be smaller than this (pixels), for buttons.
    pub min_button: Option<f64>,
    /// Every element must lie inside its component.
    pub inside_parent: bool,
    /// Buttons must not overlap.
    pub no_overlap: bool,
    /// Size (WxH) the components are rendered at when a contract does not say.
    pub window: String,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            exclude: vec!["target".into(), ".nodewise".into()],
            limits: Limits::default(),
            checks: Checks::default(),
            ui: Ui::default(),
            rust: RustRules::default(),
            js: JsRules::default(),
            store: StoreRules::default(),
            layout: Layout::default(),
            build: Build::default(),
            notes: NotesRules::default(),
            rule_defs: vec![],
            queue: Queue::default(),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits { logic_test_ms: 50, render_ms: 200, harness_start_ms: 2000, rebuild_ms: 60000 }
    }
}

impl Default for Checks {
    fn default() -> Self {
        Checks { rule_cases: 100, seed: 7, unit_tests: true, integration_tests: false }
    }
}

impl Default for Ui {
    fn default() -> Self {
        Ui {
            component_returns: vec!["View".into(), "impl IntoElement".into()],
            component_attributes: vec!["component".into()],
            harness: vec![],
            harness_build: vec![],
            pictures: "pictures".into(),
            registry: None,
            app: None,
            kind: None,
            stage: Stage::default(),
        }
    }
}

impl Default for RustRules {
    fn default() -> Self {
        RustRules {
            readers: Default::default(),
            makers: Default::default(),
            writers: Default::default(),
            test_prelude: vec![],
            test_wrapper: None,
            features: Default::default(),
            no_default_features: vec![],
        }
    }
}

impl Default for Layout {
    fn default() -> Self {
        Layout { min_button: None, inside_parent: true, no_overlap: true, window: "760x540".into() }
    }
}

/// The shortest name of a folder that several names reach (`/var/home/x` and `/home/x` on a
/// system that mounts it twice): builds key their caches on the path's text, so every run must
/// use the same one.
pub fn short_name(p: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let p = p.canonicalize().unwrap_or(p.to_path_buf());
    let Ok(m) = std::fs::metadata(&p) else { return p };
    let comps: Vec<_> = p.components().collect();
    for skip in 1..comps.len().saturating_sub(1) {
        let shorter: PathBuf =
            std::iter::once(std::path::Component::RootDir).chain(comps[skip + 1..].iter().copied()).collect();
        if let Ok(o) = std::fs::metadata(&shorter) {
            if o.dev() == m.dev() && o.ino() == m.ino() {
                return shorter;
            }
        }
    }
    p
}

/// A project: its root folder (where `nodewise.toml` is) and its rules.
#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub rules: Rules,
}

impl Project {
    /// The project at `dir`, or the nearest folder above the current one that holds `nodewise.toml`.
    pub fn find(dir: Option<&Path>) -> Result<Project> {
        let start = match dir {
            Some(d) => d.to_path_buf(),
            None => std::env::current_dir()?,
        };
        let start = start.canonicalize().with_context(|| format!("no folder {}", start.display()))?;
        let mut at = start.as_path();
        loop {
            if at.join(RULES_FILE).is_file() {
                return Project::open(at);
            }
            match at.parent() {
                Some(p) => at = p,
                None => break,
            }
        }
        if dir.is_some() && start.join("Cargo.toml").is_file() {
            // A Rust project without a rules file yet: the defaults apply.
            return Ok(Project { root: start, rules: Rules::default() });
        }
        bail!(
            "no {RULES_FILE} in {} or above it. Run `nodewise setup` in the project's folder, or pass --project <dir>",
            start.display()
        )
    }

    pub fn open(root: &Path) -> Result<Project> {
        let path = root.join(RULES_FILE);
        let rules = if path.is_file() {
            let text = std::fs::read_to_string(&path)?;
            toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?
        } else {
            Rules::default()
        };
        let mut rules: Rules = rules;
        if path.is_file()
            && std::fs::read_to_string(&path).is_ok_and(|t| t.lines().any(|l| l.trim() == "[queue]"))
        {
            eprintln!(
                "nodewise: [queue] in {} is not read: the queue belongs to the machine; put it in {}",
                path.display(),
                machine_config().map_or("~/.config/nodewise/config.toml".into(), |p| p.display().to_string())
            );
        }
        rules.queue = Queue::machine()?;
        defaults(&mut rules);
        Ok(Project { root: short_name(root), rules })
    }

    /// `.nodewise/` at the root: the database, the log, generated code. Never committed.
    pub fn state_dir(&self) -> PathBuf {
        self.root.join(".nodewise")
    }

    /// The build folder asked for, by `NODEWISE_TARGET_DIR` or `[build] target`. One inside the project
    /// is, or is in, a folder named `target`: what reads the project's files leaves those out.
    fn chosen_target(&self) -> Option<PathBuf> {
        let set = std::env::var("NODEWISE_TARGET_DIR")
            .ok()
            .filter(|t| !t.is_empty())
            .or_else(|| self.rules.build.target.clone().filter(|t| !t.is_empty()))?;
        let t = self.root.join(set);
        if !self.root_holds(&t) {
            // Made first: the name of a folder that is not there cannot be resolved.
            let _ = std::fs::create_dir_all(&t);
            return Some(short_name(&t));
        }
        let named =
            t.strip_prefix(&self.root).is_ok_and(|r| r.components().any(|c| c.as_os_str() == "target"));
        Some(if named { t } else { t.join("target") })
    }

    /// Where this checkout's builds go: the folder asked for (`[build] target`), else its `.nodewise`,
    /// or, for a project on a filesystem held in memory, a folder on disk under
    /// `~/.cache/nodewise/disk/` (said once).
    pub fn build_home(&self) -> PathBuf {
        if let Some(t) = self.chosen_target() {
            let home = t.join("nodewise");
            if self.root_holds(&t) {
                return home;
            }
            // Other checkouts may use the same folder: each has its own in it, as two that share
            // one can link each other's code (`crate::builddir`).
            let name = self.root.file_name().unwrap_or_default().to_string_lossy();
            return home.join(format!(
                "{name}-{}",
                &crate::db::hash_hex(self.root.to_string_lossy().as_bytes())[..8]
            ));
        }
        if !Self::in_memory(&self.root) {
            return self.state_dir();
        }
        let key = crate::db::hash_hex(self.root.to_string_lossy().as_bytes());
        let home = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
        let dir = home.join("nodewise").join("disk").join(&key[..16]);
        let said = self.state_dir().join("build-on-disk");
        if !said.exists() {
            let _ = std::fs::create_dir_all(self.state_dir());
            let _ = std::fs::write(&said, dir.to_string_lossy().as_bytes());
            eprintln!(
                "nodewise: this project lies on a filesystem held in memory: its builds go to {} on disk",
                dir.display()
            );
        }
        dir
    }

    /// Whether a folder lies on a filesystem held in memory (tmpfs, ramfs): the mount it is on, by
    /// the longest mount point that holds it.
    pub fn in_memory(path: &Path) -> bool {
        let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else { return false };
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        mounts
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                let (_, at, kind) = (w.next()?, w.next()?, w.next()?);
                Some((PathBuf::from(at.replace("\\040", " ")), kind.to_string()))
            })
            .filter(|(at, _)| path.starts_with(at))
            .max_by_key(|(at, _)| at.as_os_str().len())
            .is_some_and(|(_, kind)| kind == "tmpfs" || kind == "ramfs")
    }

    /// The target folder: what nodewise keeps by content (test programs, the harness), and `{target}` in
    /// the flags (see [`Build`]).
    pub fn target_dir(&self) -> PathBuf {
        if let Some(t) = self.chosen_target() {
            return t;
        }
        // In memory: on disk instead.
        if Self::in_memory(&self.root) {
            return self.build_home().join("shared-target");
        }
        self.root.join("target")
    }

    /// Whether a path is inside the project, with no `..` out of it.
    fn root_holds(&self, p: &Path) -> bool {
        p.strip_prefix(&self.root)
            .is_ok_and(|r| !r.components().any(|c| c == std::path::Component::ParentDir))
    }

    /// The same project in the nearest checkout that holds this one (a `.wt/<name>` worktree inside
    /// it), else in the repository's main checkout, else this folder.
    pub fn main_checkout_root(&self) -> PathBuf {
        let git = |args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("git").args(args).current_dir(&self.root).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let Some(top) = git(&["rev-parse", "--show-toplevel"]) else { return self.root.clone() };
        let canon = |p: &Path| short_name(p);
        let top = canon(Path::new(&top));
        let root = canon(&self.root);
        let Ok(rel) = root.strip_prefix(&top) else { return self.root.clone() };
        let mut candidates: Vec<PathBuf> =
            top.ancestors().skip(1).filter(|a| a.join(".git").exists()).map(Path::to_path_buf).collect();
        if let Some(common) = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
            if let Some(main) = Path::new(&common).parent() {
                candidates.push(canon(main));
            }
        }
        candidates
            .into_iter()
            .map(|c| c.join(rel))
            .find(|p| p.join(RULES_FILE).is_file() && *p != root)
            .unwrap_or(self.root.clone())
    }

    /// Where this checkout's final artifacts go (binaries cargo copies out of the shared folder):
    /// its own, so two worktrees never take each other's.
    pub fn final_dir(&self) -> PathBuf {
        self.build_home().join("target")
    }

    /// The environment of the project's own builds (`build_env_for("main")`).
    pub fn build_env(&self) -> Vec<(String, String)> {
        self.build_env_for("main")
    }

    /// The environment of a build in `name` (the project, or a copy): its own build folder
    /// (`crate::builddir`), this checkout's final artifacts, the flags with `{target}` the shared
    /// folder (`NODEWISE_SHARED_DIR`), the rest.
    pub fn build_env_for(&self, name: &str) -> Vec<(String, String)> {
        let target = self.target_dir();
        let t = target.to_string_lossy().to_string();
        // GTK's files are one folder for the machine: `{target}/gtk-dev` names it, so a copy of the
        // project elsewhere has the same flags and reuses the dependencies built for them.
        let gtk = self.gtk_dir().to_string_lossy().to_string();
        let sub = |v: &str| {
            v.replace("{target}/gtk-dev", &gtk)
                .replace("{target}", &t)
                .replace("{root}", &self.root.to_string_lossy())
        };
        let mut env = vec![
            ("CARGO_BUILD_BUILD_DIR".to_string(), dir(self, name).to_string_lossy().to_string()),
            ("CARGO_TARGET_DIR".to_string(), self.final_dir().to_string_lossy().to_string()),
            ("NODEWISE_SHARED_DIR".to_string(), t.clone()),
            // GTK's development files, once per machine: the same path in every project's flags, so the
            // units that link GTK are the same units everywhere (`crate::builddir::machine`).
            ("NODEWISE_GTK_DIR".to_string(), self.gtk_dir().to_string_lossy().to_string()),
        ];
        // The checks need no debugger, and its data is the greater part of what they build.
        if crate::builddir::for_checks(name) {
            let profile = match self.rules.build.profile.as_deref() {
                None | Some("dev") | Some("test") => "DEV".to_string(),
                Some(p) => p.to_uppercase().replace('-', "_"),
            };
            env.push((format!("CARGO_PROFILE_{profile}_DEBUG"), "0".into()));
        }
        if !self.rules.build.rustflags.is_empty() {
            env.push((
                "RUSTFLAGS".into(),
                self.rules.build.rustflags.iter().map(|f| sub(f)).collect::<Vec<_>>().join(" "),
            ));
        }
        for (k, v) in &self.rules.build.env {
            env.push((k.clone(), sub(v)));
        }
        env
    }

    pub fn is_excluded(&self, rel: &Path) -> bool {
        let first = rel.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned());
        let rel_s = rel.to_string_lossy();
        self.rules.exclude.iter().any(|e| {
            first.as_deref() == Some(e.as_str()) || rel_s.starts_with(&format!("{e}/")) || rel_s == e.as_str()
        }) || rel.components().any(|c| c.as_os_str() == "target" || c.as_os_str() == ".nodewise")
    }

    /// Where GTK's development files are for this project's builds: the machine's folder, unless
    /// nodewise.toml's flags or environment name their own (`{target}/gtk-dev`). Every build of a
    /// project must use the same one: GTK's `-sys` crates are named alike either way, and a build
    /// with the other folder runs their build scripts again and leaves units that disagree.
    pub fn gtk_dir(&self) -> PathBuf {
        // One for the machine, whatever the project calls it (`{target}/gtk-dev` in its flags names it
        // too): every copy of a project then has the same flags and reuses the same dependencies.
        machine_cache().join("gtk-dev")
    }
}

/// JavaScript: where a project of mods keeps the modules several mods share.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JsRules {
    /// The folder of shared modules (relative to the root): each is copied into the mods that
    /// import it, and the copies are generated (default: `shared` when the project has one).
    pub shared: Option<String>,
}

/// Where nodewise keeps what it writes for itself: contracts as comments above their nodes (the
/// default, `"comments"`), or beside the code in `.nodewise/contracts.json` (`"sidecar"`), the source
/// files then holding plain code.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StoreRules {
    pub contracts: String,
}

/// A limit of the `[notes]` table: a number, or `true` (the default limit) / `false` (off).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Limit {
    On(bool),
    At(f64),
}

impl Limit {
    /// The limit in force: `None` when off.
    pub fn get(this: &Option<Limit>, default: f64) -> Option<f64> {
        match this {
            None | Some(Limit::On(true)) => Some(default),
            Some(Limit::On(false)) => None,
            Some(Limit::At(x)) if *x <= 0.0 => None,
            Some(Limit::At(x)) => Some(*x),
        }
    }
}

/// The `[notes]` table, in the manner of clippy.toml: notes after each change on the nodes it
/// wrote (`long_function = 60`, `similar_body = 0.85`, `too_many_params = 6`, `deep_nesting = 4`,
/// `unused = true`; `false` turns one off). A node keeps one with `allow long_function: <reason>`
/// in its contract or doc.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotesRules {
    pub long_function: Option<Limit>,
    pub similar_body: Option<Limit>,
    pub too_many_params: Option<Limit>,
    pub deep_nesting: Option<Limit>,
    pub unused: Option<Limit>,
    /// A crate this big (lines) whose checks took `slow_build_seconds` or more to build gets a note
    /// on the change: splitting it would make changes faster. Both are needed for the note.
    pub large_crate_lines: Option<Limit>,
    pub slow_build_seconds: Option<Limit>,
    /// Duplicates kept on purpose, by the id each finding shows (`dup-1a2b3c4d = "reason"`); one
    /// with no reason does not count, and `nodewise notes` lists those that match nothing any more.
    #[serde(default)]
    pub ignore: std::collections::BTreeMap<String, String>,
}

/// A rule the project sets (`[[rule]]` in nodewise.toml), checked on the nodes each change writes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleDef {
    pub name: String,
    /// What to tell the one who broke it.
    pub say: String,
    /// A crate, path, function or macro a node may not use (`anyhow`, `anyhow::Result`, `unwrap`,
    /// `println!`).
    pub forbid_use: Option<String>,
    /// Text a body may not hold (plain text, not a pattern).
    pub forbid_text: Option<String>,
    pub max_lines: Option<usize>,
    pub max_params: Option<usize>,
    pub max_depth: Option<usize>,
    /// Names in the language's style (Rust: snake_case functions, CamelCase types; JavaScript:
    /// camelCase functions, PascalCase classes).
    pub name_style: Option<bool>,
    /// Where it holds: a crate, module, mod or folder (none: everywhere).
    #[serde(rename = "in")]
    pub within: Option<String>,
    /// `rust` or `js` (none: both).
    pub lang: Option<String>,
    /// `note` (the default) prints; `refuse` fails the change's verdict.
    pub level: String,
}

impl Default for StoreRules {
    fn default() -> Self {
        StoreRules { contracts: "comments".to_string() }
    }
}

/// This checkout's build folder for `name` (`main` for the project itself, else a copy's name).
pub fn dir(project: &Project, name: &str) -> PathBuf {
    project.build_home().join("build").join(name)
}

/// The machine's cache folder for nodewise (`$XDG_CACHE_HOME/nodewise`, else `~/.cache/nodewise`).
pub fn machine_cache() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("nodewise")
}

/// A generated test of the app's crate runs inside a Native Shell runtime and reactive root.
pub const RUNTIME: &str = "let __rt = nsh_core::element::Runtime::default(); let __entered = __rt.enter(); let (__owner, _) = nsh_core::element::create_root(|| { {} }); __owner.dispose();";

/// The rules a Native Shell app need not write: the harness, its build, what components return.
pub fn defaults(rules: &mut Rules) {
    if rules.ui.kind.as_deref() != Some("nsh") {
        return;
    }
    if rules.ui.harness.is_empty() {
        rules.ui.harness = vec![".nodewise/bin/nodewise-harness".into()];
    }
    if rules.ui.harness_build.is_empty() {
        rules.ui.harness_build = vec![".nodewise/harness/build.sh".into()];
    }
    // A Native Shell state's fields are signals: read without subscribing, made, written.
    let r = &mut rules.rust;
    for (k, v) in [("Signal", "{}.get_untracked()"), ("ReadSignal", "{}.get_untracked()")] {
        r.readers.entry(k.into()).or_insert_with(|| v.into());
    }
    r.makers.entry("Signal".into()).or_insert_with(|| "nsh_core::prelude::signal({})".into());
    r.writers.entry("Signal".into()).or_insert_with(|| "{}.set({})".into());
    if let Some(reg) = rules.ui.registry.as_ref() {
        // The app's checks run inside a reactive runtime, and without its window (its default
        // features bring the desktop platform).
        let package = reg.krate.replace('_', "-");
        if r.test_wrapper.is_none() {
            r.test_wrapper = Some(crate::config::Wrapper::ByPackage(
                [(package.clone(), RUNTIME.to_string())].into_iter().collect(),
            ));
        }
        if r.no_default_features.is_empty() {
            r.no_default_features.push(package);
        }
    }
    if let Some(reg) = rules.ui.registry.as_mut() {
        if reg.returns.is_empty() {
            reg.returns = "nsh_core::prelude::View".into();
        }
        if reg.empty.is_empty() {
            reg.empty = "nsh_core::prelude::view()".into();
        }
        if reg.wrap_root.is_empty() {
            reg.wrap_root =
                "{ use nsh_core::prelude::*; nsh_core::prelude::view().size_full().child({}) }".into();
        }
        if reg.wrap.is_empty() {
            reg.wrap = "{ use nsh_core::prelude::*; nsh_core::prelude::view().child({}) }".into();
        }
    }
}
