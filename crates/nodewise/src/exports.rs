//! A library's public interface, and re-exports (`pub use`): what each names. What is reachable
//! from a library's root can be used where nodewise does not look (other projects, examples, benches),
//! so it is never unused, whatever the project's own code says.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use nodewise_core::db::{Db, Kind, Node, Reexport};
use nodewise_core::rust::FileRead;

use crate::index::SourceFile;

/// A module: its crate, then the names down to it.
type Module = Vec<String>;

/// One `use` with a visibility: the module it is in, the name it gives (`*`: all), the path it takes.
struct Use<'a> {
    file: &'a str,
    module: Module,
    public: bool,
    name: &'a str,
    path: &'a [String],
    imports: &'a HashMap<String, Vec<String>>,
}

struct Names<'a> {
    modules: BTreeSet<Module>,
    items: HashMap<(Module, &'a str), Vec<&'a Node>>,
    uses: BTreeMap<Module, Vec<Use<'a>>>,
}

fn module_key(krate: &str, module: &str) -> Module {
    std::iter::once(krate).chain(module.split("::").filter(|s| !s.is_empty())).map(String::from).collect()
}

/// Sets the database's re-exports, and adds a library's public interface to its roots: every public item
/// reached by a public path from the library's root.
pub fn set(db: &mut Db, reads: &[(SourceFile, Arc<FileRead>)]) {
    let mut names = Names { modules: BTreeSet::new(), items: HashMap::new(), uses: BTreeMap::new() };
    let mut children: BTreeMap<Module, Vec<Module>> = BTreeMap::new();
    for (f, read) in reads {
        names.modules.insert(module_key(&f.krate, &f.module));
        for (parent, name, public) in &read.mods {
            let parent = module_key(&f.krate, parent);
            let module = [parent.clone(), vec![name.clone()]].concat();
            names.modules.insert(module.clone());
            if *public {
                children.entry(parent).or_default().push(module);
            }
        }
        for u in &read.reexports {
            let module = module_key(&f.krate, &u.module);
            names.uses.entry(module.clone()).or_default().push(Use {
                file: &f.rel,
                module,
                public: u.public,
                name: &u.name,
                path: &u.path,
                imports: &read.imports,
            });
        }
    }
    for n in db
        .nodes
        .iter()
        .filter(|n| !matches!(n.kind, Kind::Method | Kind::Test | Kind::Manifest | Kind::BuildScript))
    {
        names.items.entry((module_key(&n.krate, &n.module), n.name.as_str())).or_default().push(n);
    }

    // The modules other crates can name, from each library's root down.
    let mut todo: Vec<Module> = reads
        .iter()
        .filter(|(f, _)| f.module.is_empty() && f.rel.ends_with("src/lib.rs"))
        .map(|(f, _)| module_key(&f.krate, ""))
        .collect();
    let mut reachable: BTreeSet<Module> = BTreeSet::new();
    while let Some(m) = todo.pop() {
        if !reachable.insert(m.clone()) {
            continue;
        }
        todo.extend(children.get(&m).into_iter().flatten().cloned());
        for u in names.uses.get(&m).into_iter().flatten().filter(|u| u.public) {
            todo.extend(names.targets_of(u).1);
        }
    }

    let mut reexports = vec![];
    let mut roots: BTreeSet<String> = BTreeSet::new();
    // (An exported macro is at its crate's root, wherever it is written.)
    let is_public = |n: &Node| {
        n.public && (n.kind == Kind::Macro || reachable.contains(&module_key(&n.krate, &n.module)))
    };
    let mut interface: Vec<&Node> = db
        .nodes
        .iter()
        .filter(|n| {
            !matches!(n.kind, Kind::Method | Kind::Test | Kind::Manifest | Kind::BuildScript) && is_public(n)
        })
        .collect();
    for u in names.uses.values().flatten() {
        let public = u.public && reachable.contains(&u.module);
        let to = if u.name == "*" { vec![] } else { names.targets_of(u).0 };
        reexports.push(Reexport {
            file: u.file.to_string(),
            name: u.name.to_string(),
            public,
            to: to.iter().map(|n| n.id.clone()).collect(),
        });
        if public {
            interface.extend(to);
        }
    }
    // A type's public methods with it, and all of a trait's.
    let types: BTreeMap<(&str, &str), bool> = interface
        .iter()
        .filter(|n| n.kind == Kind::Type)
        .map(|n| ((n.krate.as_str(), n.name.as_str()), n.signature.contains("trait ")))
        .collect();
    interface.extend(db.nodes.iter().filter(|n| {
        n.kind == Kind::Method
            && n.owner.as_deref().is_some_and(|o| {
                types.get(&(n.krate.as_str(), o)).is_some_and(|is_trait| n.public || *is_trait)
            })
    }));
    roots.extend(interface.iter().map(|n| n.id.clone()));
    db.reexports = reexports;
    db.roots.extend(roots);
}

impl<'a> Names<'a> {
    /// What a `use` names: items, and modules.
    fn targets_of(&self, u: &Use) -> (Vec<&'a Node>, Vec<Module>) {
        self.targets(u, 0)
    }

    fn targets(&self, u: &Use, depth: usize) -> (Vec<&'a Node>, Vec<Module>) {
        for full in full_paths(u) {
            let found = self.at(&full, depth);
            if !found.0.is_empty() || !found.1.is_empty() {
                return found;
            }
        }
        (vec![], vec![])
    }

    /// What is at a full path, through other re-exports.
    fn at(&self, full: &[String], depth: usize) -> (Vec<&'a Node>, Vec<Module>) {
        let none = (vec![], vec![]);
        if self.modules.contains(full) {
            return (vec![], vec![full.to_vec()]);
        }
        let Some((name, module)) = full.split_last() else { return none };
        // Re-exports of each other would go round for ever.
        if module.is_empty() || depth > 6 {
            return none;
        }
        if let Some((_, nodes)) = self.items.iter().find(|((m, n), _)| m == module && n == name) {
            return (nodes.clone(), vec![]);
        }
        if !self.modules.contains(module) {
            // Its module is a re-exported one.
            let real = self.at(module, depth + 1).1;
            return real
                .iter()
                .map(|m| self.at(&[m.as_slice(), std::slice::from_ref(name)].concat(), depth + 1))
                .find(|f| !f.0.is_empty() || !f.1.is_empty())
                .unwrap_or(none);
        }
        let uses = || self.uses.get(module).into_iter().flatten();
        if let Some(u) = uses().find(|u| u.name == name) {
            return self.targets(u, depth + 1);
        }
        for u in uses().filter(|u| u.name == "*") {
            for m in self.targets(u, depth + 1).1.iter().filter(|m| m.as_slice() != module) {
                let found = self.at(&[m.as_slice(), std::slice::from_ref(name)].concat(), depth + 1);
                if !found.0.is_empty() || !found.1.is_empty() {
                    return found;
                }
            }
        }
        none
    }
}

/// The full paths a `use`'s path can stand for: in its crate, in its module, through a plain `use` of
/// its first name, in another crate.
fn full_paths(u: &Use) -> Vec<Vec<String>> {
    let from = |path: &[String]| -> Vec<Vec<String>> {
        let Some((first, rest)) = path.split_first() else { return vec![] };
        match first.as_str() {
            "crate" => vec![[&u.module[..1], rest].concat()],
            "self" => vec![[u.module.as_slice(), rest].concat()],
            "super" => {
                let up = path.iter().take_while(|s| *s == "super").count();
                vec![[&u.module[..u.module.len().saturating_sub(up).max(1)], &path[up..]].concat()]
            }
            _ => vec![[u.module.as_slice(), path].concat(), path.to_vec()],
        }
    };
    let mut out = from(u.path);
    if let Some((first, rest)) = u.path.split_first()
        && let Some(p) = u.imports.get(first).filter(|p| p.as_slice() != u.path)
    {
        out.extend(from(p).into_iter().map(|b| [b.as_slice(), rest].concat()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nodewise_core::config::Rules;

    /// The database of these files: (path, crate, module, text).
    fn db(files: &[(&str, &str, &str, &str)]) -> Db {
        let reads: Vec<(SourceFile, Arc<FileRead>)> = files
            .iter()
            .map(|(rel, krate, module, src)| {
                let f =
                    SourceFile { rel: rel.to_string(), krate: krate.to_string(), module: module.to_string() };
                (f, Arc::new(nodewise_core::rust::read_file(src, rel, krate, module, &Rules::default())))
            })
            .collect();
        let nodes: Vec<Node> = reads.iter().flat_map(|(_, r)| r.nodes.clone()).collect();
        let mut db = Db { nodes: Arc::new(nodes), ..Default::default() };
        set(&mut db, &reads);
        db
    }

    fn public(db: &Db, file: &str) -> Vec<(String, bool)> {
        let mut v: Vec<_> =
            db.reexports.iter().filter(|r| r.file == file).map(|r| (r.name.clone(), r.public)).collect();
        v.sort();
        v
    }

    #[test]
    fn what_a_library_shows_is_used() {
        let db = db(&[
            (
                "lib/src/lib.rs",
                "lib",
                "",
                "mod inner;\npub mod open;\nmod shut;\npub struct Root;\nimpl Root {\n    pub fn method(&self) {}\n    fn own(&self) {}\n}\npub(crate) fn inside() {}\npub use inner::*;\npub use crate::shut::{deep as shallow, Kept};\n",
            ),
            (
                "lib/src/inner.rs",
                "lib",
                "inner",
                "pub use crate::shut::through;\npub fn globbed() {}\nfn private() {}\n",
            ),
            (
                "lib/src/open.rs",
                "lib",
                "open",
                "pub use super::shut::opened;\npub fn direct() {}\nfn hidden() {}\npub trait Speak {\n    fn say(&self);\n}\n",
            ),
            (
                "lib/src/shut.rs",
                "lib",
                "shut",
                "mod under;\npub use under::nowhere;\npub fn through() {}\npub fn deep() {}\npub fn opened() {}\npub fn never() {}\npub struct Kept;\nimpl Kept {\n    pub fn method(&self) {}\n    fn own(&self) {}\n}\n",
            ),
            ("lib/src/shut/under.rs", "lib", "shut::under", "pub fn nowhere() {}\n"),
        ]);
        let mut roots: Vec<&str> = db.roots.iter().map(String::as_str).collect();
        roots.sort();
        assert_eq!(
            roots,
            [
                "lib::Root",
                "lib::Root.method",
                "lib::inner::globbed",
                "lib::open::Speak",
                "lib::open::Speak.say",
                "lib::open::direct",
                "lib::shut::Kept",
                "lib::shut::Kept.method",
                "lib::shut::deep",
                "lib::shut::opened",
                "lib::shut::through"
            ]
        );
        // In a module that no path from the root makes public.
        assert_eq!(public(&db, "lib/src/shut.rs"), [("nowhere".to_string(), false)]);
        assert_eq!(public(&db, "lib/src/inner.rs"), [("through".to_string(), true)]);
    }

    #[test]
    fn what_a_program_re_exports_is_judged_by_its_users() {
        let db = db(&[
            ("app/src/main.rs", "app", "", "mod inner;\npub use inner::thing;\nfn main() {}\n"),
            ("app/src/inner.rs", "app", "inner", "pub fn thing() {}\n"),
        ]);
        assert_eq!(public(&db, "app/src/main.rs"), [("thing".to_string(), false)]);
        assert!(db.roots.is_empty());
    }
}
