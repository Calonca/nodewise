//! The element tree of what the stage shows, read from the headless screen: each element is a kind
//! and its visible label, with its bounds in the component's points.
//!
//! Kinds: `button` (a view that takes presses), `text`, `input`, `list` (a scroll view) holding
//! `item`s, and `row` / `column` / `view` for the other views (row and column when their children
//! lie side by side or one under another).

use std::collections::HashMap;

use nsh_core::NodeId;
use nsh_core::ViewKind;
use nsh_testing::{LayoutNode, Screen};
use serde_json::{Value, json};

pub struct Tree {
    /// The component's element.
    pub root: Value,
    /// The component's measured size.
    pub size: [f64; 2],
    /// Every element with its node, in tree order.
    elements: Vec<(NodeId, String, Option<String>)>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Purpose {
    Click,
    Type,
}

struct Reader<'a> {
    screen: &'a Screen,
    nodes: HashMap<NodeId, &'a LayoutNode>,
    children: HashMap<NodeId, Vec<NodeId>>,
    origin: (f32, f32),
    elements: Vec<(NodeId, String, Option<String>)>,
}

/// The tree of the component in the view with test id `stage`.
pub fn read(screen: &Screen, stage: &str) -> Result<Tree, String> {
    let all = screen.layout_nodes();
    let stage_node = all
        .iter()
        .find(|n| n.test_id.as_deref() == Some(stage))
        .ok_or("nothing is rendered (no stage on the screen)")?;
    let mut children: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    for n in &all {
        children.entry(n.parent).or_default().push(n.id);
    }
    let component =
        *children.get(&stage_node.id).and_then(|c| c.first()).ok_or("the component rendered nothing")?;
    let mut reader = Reader {
        screen,
        nodes: all.iter().map(|n| (n.id, n)).collect(),
        children,
        origin: (stage_node.bounds.origin.x.0, stage_node.bounds.origin.y.0),
        elements: Vec::new(),
    };
    let root = reader.element(component, false).unwrap_or(Value::Null);
    let bounds = reader.nodes[&component].bounds;
    Ok(Tree {
        root,
        size: [round(bounds.size.width.0), round(bounds.size.height.0)],
        elements: reader.elements,
    })
}

fn round(v: f32) -> f64 {
    (f64::from(v) * 10.0).round() / 10.0
}

impl Reader<'_> {
    fn kids(&self, id: NodeId) -> Vec<NodeId> {
        self.children
            .get(&id)
            .map(|c| c.iter().copied().filter(|c| !self.nodes[c].hidden).collect())
            .unwrap_or_default()
    }

    fn pressable(&self, id: NodeId) -> bool {
        self.screen.press_target(&format!("view:{id}")).ok().flatten() == Some(id)
    }

    /// The texts in `id`'s subtree, joined by a space.
    fn texts(&self, id: NodeId) -> String {
        let mut out = Vec::new();
        self.collect_texts(id, &mut out);
        out.join(" ")
    }

    fn collect_texts(&self, id: NodeId, out: &mut Vec<String>) {
        let node = self.nodes[&id];
        if let Some(text) = &node.text {
            let t = text.text.text.trim();
            if !t.is_empty() {
                out.push(t.to_owned());
            }
        }
        for c in self.kids(id) {
            self.collect_texts(c, out);
        }
    }

    fn element(&mut self, id: NodeId, item: bool) -> Option<Value> {
        let node = self.nodes[&id];
        if node.hidden {
            return None;
        }
        let (kind, label, kids): (&str, Option<String>, Vec<NodeId>) = if item {
            ("item", Some(self.texts(id)), self.kids(id))
        } else {
            match node.kind {
                ViewKind::Text => (
                    "text",
                    Some(node.text.as_ref().map(|t| t.text.text.clone()).unwrap_or_default()),
                    Vec::new(),
                ),
                ViewKind::Input => {
                    let value = self.screen.input_text(&format!("view:{id}")).ok().flatten().unwrap_or("");
                    ("input", Some(value.to_owned()), Vec::new())
                }
                ViewKind::Scroll => ("list", None, Vec::new()),
                _ if self.pressable(id) => ("button", Some(self.texts(id)), self.kids(id)),
                _ => {
                    let kids = self.kids(id);
                    (self.arrangement(&kids), None, kids)
                }
            }
        };
        let b = node.bounds;
        let bounds = [
            round(b.origin.x.0 - self.origin.0),
            round(b.origin.y.0 - self.origin.1),
            round(b.size.width.0),
            round(b.size.height.0),
        ];
        self.elements.push((id, kind.to_owned(), label.clone()));
        let children: Vec<Value> = if kind == "list" {
            // A list's items are the views in its content (the scroll view's one child).
            let mut items = self.kids(id);
            if let [content] = items[..]
                && self.nodes[&content].kind == ViewKind::View
                && !self.pressable(content)
            {
                items = self.kids(content);
            }
            items.into_iter().filter_map(|c| self.element(c, true)).collect()
        } else {
            kids.into_iter().filter_map(|c| self.element(c, false)).collect()
        };
        let mut out = json!({"kind": kind, "label": label, "bounds": bounds, "children": children});
        if kind == "list" {
            out["items"] = json!(out["children"].as_array().map_or(0, Vec::len));
        }
        Some(out)
    }

    /// `row` when the views lie side by side, `column` when one under another, else `view`.
    fn arrangement(&self, kids: &[NodeId]) -> &'static str {
        if kids.len() < 2 {
            return "view";
        }
        let boxes: Vec<_> = kids.iter().map(|k| self.nodes[k].bounds).collect();
        let pairs = || boxes.windows(2);
        let row = pairs().all(|p| p[1].origin.x.0 >= p[0].origin.x.0 + p[0].size.width.0 - 0.5);
        let column = pairs().all(|p| p[1].origin.y.0 >= p[0].origin.y.0 + p[0].size.height.0 - 0.5);
        match (row, column) {
            (true, false) => "row",
            (false, true) => "column",
            _ => "view",
        }
    }
}

impl Tree {
    /// The node of the element `target` (`{"kind": .., "label": ..}`) names; `nth` picks one of
    /// several matches. The error lists what could have been meant.
    pub fn find(&self, target: &Value, nth: Option<u64>, purpose: Purpose) -> Result<NodeId, String> {
        let kind = target["kind"].as_str().ok_or("the event's `target` needs a `kind`")?;
        let label = target["label"].as_str();
        let matches: Vec<NodeId> = self
            .elements
            .iter()
            .filter(|(_, k, l)| {
                k == kind && label.is_none_or(|want| l.as_deref().map(str::trim) == Some(want.trim()))
            })
            .map(|(id, _, _)| *id)
            .collect();
        let wanted = || match label {
            Some(l) => format!("{kind}({l:?})"),
            None => kind.to_owned(),
        };
        match (matches.len(), nth) {
            (0, _) => Err(format!("no element matches {}; {}", wanted(), self.choices(purpose))),
            (_, Some(n)) => matches.get(n as usize).copied().ok_or_else(|| {
                format!("{} matches {} elements, there is no nth={n}", wanted(), matches.len())
            }),
            (1, None) => Ok(matches[0]),
            (n, None) => Err(format!("{} matches {n} elements: give `nth` (0 is the first)", wanted())),
        }
    }

    fn choices(&self, purpose: Purpose) -> String {
        let kinds: &[&str] = match purpose {
            Purpose::Click => &["button", "item"],
            Purpose::Type => &["input"],
        };
        let found: Vec<String> = self
            .elements
            .iter()
            .filter(|(_, k, _)| kinds.contains(&k.as_str()))
            .map(|(_, k, l)| format!("{k}({:?})", l.as_deref().unwrap_or("")))
            .collect();
        let what = if purpose == Purpose::Click { "clickable" } else { "typable" };
        if found.is_empty() {
            format!("nothing here is {what}")
        } else {
            format!("the {what} ones: {}", found.join(", "))
        }
    }
}
