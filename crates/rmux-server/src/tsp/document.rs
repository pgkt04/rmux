use super::wire::{Frame, NameSet};
use serde::ser::{SerializeMap, SerializeSeq, SerializeStruct};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const NODE_LIMIT: usize = 200_000;
pub const DEPTH_LIMIT: usize = 64;
pub const CSS_LIMIT: usize = 256 * 1024;
pub const DOCUMENT_BUDGET: usize = 64 * 1024 * 1024;
#[derive(Clone, Debug)]
struct Node {
    id: String,
    kind: String,
    props: Map<String, Value>,
    /// Compact JSON length of `props`, refreshed whenever they change.
    props_bytes: usize,
    parent: Option<String>,
    children: Vec<String>,
    ages: HashMap<String, u64>,
    created_at_ms: u64,
}
impl Node {
    fn estimated_bytes(&self) -> usize {
        self.id.len() + self.kind.len() + self.props_bytes + 128 + self.children.len() * 32
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyError {
    pub s: u64,
    pub op: usize,
    pub msg: String,
}
#[derive(Debug)]
pub struct ApplyResult {
    /// Indices into the frame's ops that applied, ascending.
    pub original_indices: Vec<usize>,
    pub errors: Vec<ApplyError>,
    pub revision: u64,
}
/// Frames arrive per keystroke and per streamed token, so everything they
/// update must cost O(change): the retention estimate and blob references are
/// maintained as nodes change rather than recomputed from the whole tree.
#[derive(Debug)]
pub struct TspDocument {
    pub surface: String,
    nodes: HashMap<String, Node>,
    /// Sum of `Node::estimated_bytes` over `nodes`.
    node_bytes: usize,
    /// Blob id -> number of references from node props.
    blob_refs: BTreeMap<String, usize>,
    pub settled: BTreeSet<String>,
    pub focus: Option<String>,
    pub suspended: bool,
    pub revision: u64,
    pub palette: Option<Value>,
    pub sheets: Vec<(String, String)>,
    /// The kinds the pane's contract offers; `None` before a contract, when
    /// any kind is taken.
    kinds: Option<NameSet>,
}
impl TspDocument {
    pub fn new(surface: impl Into<String>) -> Self {
        let surface = surface.into();
        let root = Node {
            id: surface.clone(),
            kind: "col".into(),
            props: Map::new(),
            props_bytes: json_len(&Map::new()),
            parent: None,
            children: vec![],
            ages: HashMap::new(),
            created_at_ms: 0,
        };
        Self {
            node_bytes: root.estimated_bytes(),
            nodes: HashMap::from([(surface.clone(), root)]),
            blob_refs: BTreeMap::new(),
            surface,
            settled: BTreeSet::new(),
            focus: None,
            suspended: false,
            revision: 0,
            palette: None,
            sheets: vec![],
            kinds: None,
        }
    }
    pub fn set_kinds(&mut self, kinds: NameSet) {
        self.kinds = Some(kinds);
    }
    pub fn size(&self) -> usize {
        self.nodes.len()
    }
    pub fn has(&self, id: &str) -> bool {
        self.nodes.contains_key(id)
    }
    pub(super) fn first_child(&self, id: &str) -> Option<&str> {
        self.nodes.get(id)?.children.first().map(String::as_str)
    }
    fn node(&self, id: &str) -> Result<&Node, String> {
        self.nodes.get(id).ok_or_else(|| format!("unknown id {id}"))
    }
    fn depth(&self, id: &str) -> usize {
        let mut d = 0;
        let mut at = Some(id);
        while let Some(i) = at {
            d += 1;
            at = self.nodes[i].parent.as_deref();
        }
        d
    }
    fn subtree_depth(&self, id: &str) -> usize {
        1 + self.nodes[id]
            .children
            .iter()
            .map(|c| self.subtree_depth(c))
            .max()
            .unwrap_or(0)
    }
    fn insert_node(&mut self, node: Node) {
        self.node_bytes += node.estimated_bytes();
        add_blobs(&mut self.blob_refs, &node.props);
        self.nodes.insert(node.id.clone(), node);
    }
    fn edit_children(&mut self, id: &str, edit: impl FnOnce(&mut Vec<String>)) {
        let node = self.nodes.get_mut(id).expect("edited node exists");
        let before = node.children.len();
        edit(&mut node.children);
        self.node_bytes = self.node_bytes - before * 32 + node.children.len() * 32;
    }
    fn edit_props<R>(&mut self, id: &str, edit: impl FnOnce(&mut Node) -> R) -> R {
        let node = self.nodes.get_mut(id).expect("edited node exists");
        remove_blobs(&mut self.blob_refs, &node.props);
        self.node_bytes -= node.props_bytes;
        let result = edit(node);
        node.props_bytes = json_len(&node.props);
        self.node_bytes += node.props_bytes;
        add_blobs(&mut self.blob_refs, &node.props);
        result
    }
    fn unsettle(&mut self, id: &str) {
        let mut at = Some(id.to_owned());
        while let Some(i) = at {
            self.settled.remove(&i);
            at = self.nodes.get(&i).and_then(|n| n.parent.clone());
        }
    }
    fn position(&self, parent: &str, before: &Value) -> Result<usize, String> {
        let p = self.node(parent)?;
        if before.is_null() {
            return Ok(p.children.len());
        }
        let id = before.as_str().ok_or("before must be string or null")?;
        p.children
            .iter()
            .position(|i| i == id)
            .ok_or_else(|| format!("{id} is not a child of {parent}"))
    }
    fn build(
        &self,
        v: &Value,
        parent: &str,
        depth: usize,
        out: &mut Vec<Node>,
        seen: &mut BTreeSet<String>,
        now: u64,
    ) -> Result<(), String> {
        if depth > DEPTH_LIMIT || self.size() + out.len() + 1 > NODE_LIMIT {
            return Err("node or depth limit".into());
        }
        let o = v.as_object().ok_or("node must be object")?;
        let id = o
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("node without id")?;
        let k = o
            .get("k")
            .and_then(Value::as_str)
            .ok_or("node without kind")?;
        if self.kinds.is_some_and(|kinds| !kinds.contains(k)) {
            return Err(format!("unknown kind {k}"));
        }
        if self.has(id) || !seen.insert(id.into()) {
            return Err(format!("duplicate id {id}"));
        }
        let mut props = match o.get("p") {
            None => Map::new(),
            Some(p) => p.as_object().ok_or("props must be object")?.clone(),
        };
        props.retain(|_, v| !v.is_null());
        let children = match o.get("c") {
            None => &[][..],
            Some(c) => c.as_array().ok_or("children must be array")?.as_slice(),
        };
        let mut n = Node {
            id: id.into(),
            kind: k.into(),
            props_bytes: json_len(&props),
            props,
            parent: Some(parent.into()),
            children: vec![],
            ages: HashMap::new(),
            created_at_ms: now,
        };
        refresh_ages(&mut n, now);
        for c in children {
            n.children.push(
                c.get("id")
                    .and_then(Value::as_str)
                    .ok_or("node without id")?
                    .into(),
            );
        }
        out.push(n);
        for c in children {
            self.build(c, id, depth + 1, out, seen, now)?;
        }
        Ok(())
    }
    fn remove(&mut self, id: &str) {
        if let Some(n) = self.nodes.remove(id) {
            self.node_bytes -= n.estimated_bytes();
            remove_blobs(&mut self.blob_refs, &n.props);
            for c in n.children {
                self.remove(&c);
            }
            self.settled.remove(id);
            if self.focus.as_deref() == Some(id) {
                self.focus = None;
            }
        }
    }
    pub fn close(&mut self) {
        for id in ["dock", "layer"] {
            if self.nodes.get(id).and_then(|n| n.parent.as_deref()) == Some(&self.surface) {
                let surface = self.surface.clone();
                self.edit_children(&surface, |children| children.retain(|c| c != id));
                self.remove(id);
            }
        }
        self.focus = None;
    }
    pub fn apply_frame(&mut self, frame: &Frame, now_ms: u64) -> Result<ApplyResult, String> {
        if frame.sf != self.surface {
            return Err("unknown surface".into());
        }
        let mut r = ApplyResult {
            original_indices: vec![],
            errors: vec![],
            revision: self.revision,
        };
        for (op, v) in frame.ops.iter().enumerate() {
            match self.apply(v, now_ms) {
                Ok(()) => r.original_indices.push(op),
                Err(msg) => r.errors.push(ApplyError {
                    s: frame.s,
                    op,
                    msg,
                }),
            }
        }
        self.revision += 1;
        r.revision = self.revision;
        Ok(r)
    }
    fn apply(&mut self, v: &Value, now: u64) -> Result<(), String> {
        let a = v.as_array().ok_or("op must be array")?;
        let verb = a.first().and_then(Value::as_str).ok_or("missing op")?;
        let arity = match verb {
            "add" | "splice" => 5,
            "text" | "move" => 4,
            "set" | "reveal" | "scroll" => 3,
            "del" | "settle" | "focus" => 2,
            "suspend" | "resume" => 1,
            _ => return Err(format!("unknown op {verb}")),
        };
        if a.len() != arity {
            return Err("invalid op arity".into());
        }
        if verb == "suspend" || verb == "resume" {
            self.suspended = verb == "suspend";
            return Ok(());
        }
        if verb == "focus" && a[1].is_null() {
            self.focus = None;
            return Ok(());
        }
        let id = a[1].as_str().ok_or("id must be string")?;
        if verb == "add" {
            let p = a[2].as_str().ok_or("parent must be string")?;
            let pos = self.position(p, &a[3])?;
            if a[4].get("id").and_then(Value::as_str) != Some(id) {
                return Err("add id mismatch".into());
            }
            let mut staged = vec![];
            self.build(
                &a[4],
                p,
                self.depth(p) + 1,
                &mut staged,
                &mut BTreeSet::new(),
                now,
            )?;
            self.edit_children(p, |children| children.insert(pos, id.into()));
            for n in staged {
                self.insert_node(n);
            }
            self.unsettle(p);
            return Ok(());
        }
        self.node(id)?;
        match verb {
            "set" => {
                let p = a[2].as_object().ok_or("set props must be object")?;
                self.edit_props(id, |n| {
                    let unchanged: HashMap<String, u64> = age_paths()
                        .into_iter()
                        .filter_map(|path| {
                            let key = path.split('.').next().unwrap();
                            if !p.contains_key(key) {
                                return None;
                            }
                            let mut old = n.props.get(key)?;
                            let mut new = p.get(key)?;
                            for part in path.split('.').skip(1) {
                                old = old.get(part)?;
                                new = new.get(part)?;
                            }
                            (old == new)
                                .then(|| n.ages.get(path).map(|base| (path.to_owned(), *base)))
                                .flatten()
                        })
                        .collect();
                    for (k, v) in p {
                        if v.is_null() {
                            n.props.remove(k);
                        } else {
                            n.props.insert(k.clone(), v.clone());
                        }
                        for path in age_paths() {
                            if path.split('.').next() == Some(k.as_str()) {
                                n.ages.remove(path);
                            }
                        }
                    }
                    refresh_ages(n, now);
                    n.ages.extend(unchanged);
                });
                self.unsettle(id);
            }
            "text" | "splice" => {
                let n = self.node(id)?;
                let old = n.props.get("text").and_then(Value::as_str).unwrap_or("");
                let text = a[arity - 1].as_str().ok_or("text must be string")?;
                let next = if verb == "text" {
                    match a[2].as_str() {
                        Some("append") => format!("{old}{text}"),
                        Some("replace") => text.into(),
                        _ => return Err("unknown text mode".into()),
                    }
                } else {
                    let at = a[2].as_u64().ok_or("invalid splice offset")?;
                    let del = a[3].as_u64().ok_or("invalid splice length")?;
                    let end = at.checked_add(del).ok_or("splice overflow")?;
                    let start = utf16_byte(old, at)?;
                    let end = utf16_byte(old, end)?;
                    format!("{}{text}{}", &old[..start], &old[end..])
                };
                self.edit_props(id, |n| n.props.insert("text".into(), next.into()));
                self.unsettle(id);
            }
            "move" => {
                if id == self.surface {
                    return Err("cannot move the root".into());
                }
                let p = a[2].as_str().ok_or("parent must be string")?;
                self.position(p, &a[3])?;
                if a[3].as_str() == Some(id) {
                    return Err("move before itself".into());
                }
                let mut at = Some(p);
                while let Some(i) = at {
                    if i == id {
                        return Err("move cycle".into());
                    }
                    at = self.node(i)?.parent.as_deref();
                }
                if self.depth(p) + self.subtree_depth(id) > DEPTH_LIMIT {
                    return Err("depth limit".into());
                }
                let old = self.nodes[id].parent.clone().unwrap();
                self.edit_children(&old, |children| children.retain(|c| c != id));
                let pos = self.position(p, &a[3])?;
                self.edit_children(p, |children| children.insert(pos, id.into()));
                self.nodes.get_mut(id).unwrap().parent = Some(p.into());
                self.unsettle(&old);
                self.unsettle(id);
            }
            "del" => {
                if id == self.surface {
                    return Err("cannot delete the root".into());
                }
                let p = self.nodes[id].parent.clone().unwrap();
                self.edit_children(&p, |children| children.retain(|c| c != id));
                self.remove(id);
                self.unsettle(&p);
            }
            "settle" => {
                self.settled.insert(id.into());
            }
            "focus" => self.focus = Some(id.into()),
            "reveal" => {
                if !matches!(a[2].as_str(), Some("start" | "end" | "nearest")) {
                    return Err("invalid reveal position".into());
                }
            }
            "scroll" => {
                if !matches!(
                    a[2].as_str(),
                    Some("line-up" | "line-down" | "page-up" | "page-down" | "start" | "end")
                ) {
                    return Err("invalid scroll direction".into());
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }
    pub fn snapshot(&self, now_ms: u64) -> Value {
        self.export(&self.surface, now_ms)
    }
    pub fn get(&self, id: &str, now_ms: u64) -> Option<Value> {
        self.has(id).then(|| self.export(id, now_ms))
    }
    fn export(&self, id: &str, now: u64) -> Value {
        let n = &self.nodes[id];
        let mut out = json!({"id":n.id,"k":n.kind});
        let mut props = n.props.clone();
        for (path, base) in &n.ages {
            if let Some(v) = path_mut(&mut props, path) {
                if let Some(age) = v.as_f64() {
                    *v = json!(age + now.saturating_sub(*base) as f64);
                }
            }
        }
        if !props.is_empty() {
            out["p"] = props.into();
        }
        if !n.children.is_empty() {
            out["c"] = n.children.iter().map(|c| self.export(c, now)).collect();
        }
        out
    }
    pub(crate) fn replay_frame(
        &self,
        outer: &str,
        sequence: u64,
        now_ms: u64,
        before: &[Value],
        after: &[Value],
    ) -> Vec<u8> {
        serde_json::to_vec(&ReplayFrame {
            document: self,
            outer,
            sequence,
            now_ms,
            before,
            after,
        })
        .expect("canonical replay frame is serializable")
    }

    pub(crate) fn replay_topology(
        &self,
        outer: &str,
    ) -> (HashMap<String, String>, BTreeSet<String>, usize) {
        let root = &self.nodes[&self.surface];
        let mut parents = HashMap::with_capacity(self.nodes.len().saturating_sub(1));
        for node in self.nodes.values() {
            if let Some(parent) = &node.parent {
                parents.insert(
                    node.id.clone(),
                    if parent == &self.surface {
                        outer.to_owned()
                    } else {
                        parent.clone()
                    },
                );
            }
        }
        let keys = root.props.keys().cloned().collect();
        let count = usize::from(!root.props.is_empty())
            + root.children.len()
            + self.settled.len()
            + usize::from(self.focus.is_some())
            + usize::from(self.suspended);
        (parents, keys, count)
    }
    pub fn set_palette(&mut self, palette: Value) -> Result<(), String> {
        let p = palette.as_object().ok_or("palette must be object")?;
        for key in ["dark", "light"] {
            if let Some(v) = p.get(key) {
                let o = v.as_object().ok_or("palette variant must be object")?;
                if o.values().any(|v| !v.is_string()) {
                    return Err("palette color must be string".into());
                }
            }
        }
        self.palette = Some(palette);
        Ok(())
    }
    pub fn set_sheet(&mut self, name: &str, css: Option<&Value>) -> Result<(), String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("invalid sheet name".into());
        }
        let css = match css {
            None | Some(Value::Null) => "",
            Some(v) => v.as_str().ok_or("css must be string")?,
        };
        let total: usize = self
            .sheets
            .iter()
            .filter(|(n, _)| n != name)
            .map(|(_, c)| c.len())
            .sum();
        if total + css.len() > CSS_LIMIT {
            return Err("CSS limit".into());
        }
        if css.is_empty() {
            self.sheets.retain(|(n, _)| n != name);
        } else if let Some((_, c)) = self.sheets.iter_mut().find(|(n, _)| n == name) {
            *c = css.into();
        } else {
            self.sheets.push((name.into(), css.into()));
        }
        Ok(())
    }
    pub fn estimated_bytes(&self) -> usize {
        self.node_bytes
            + self
                .sheets
                .iter()
                .map(|(n, c)| n.len() + c.len())
                .sum::<usize>()
            + self.palette.as_ref().map_or(0, json_len)
    }
    pub fn settled_main_children(&self) -> Vec<String> {
        self.nodes
            .get("main")
            .filter(|n| n.parent.as_deref() == Some(self.surface.as_str()))
            .map(|n| {
                n.children
                    .iter()
                    .filter(|id| self.settled.contains(*id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn first_settled_main_child(&self) -> Option<&str> {
        let main = self.nodes.get("main")?;
        if main.parent.as_deref() != Some(self.surface.as_str()) {
            return None;
        }
        main.children
            .iter()
            .find(|id| self.settled.contains(*id))
            .map(String::as_str)
    }
    pub fn oldest_settled_main_child(&self) -> Option<(&str, u64)> {
        let main = self.nodes.get("main")?;
        if main.parent.as_deref() != Some(self.surface.as_str()) {
            return None;
        }
        main.children
            .iter()
            .filter(|id| self.settled.contains(*id))
            .map(|id| (id.as_str(), self.nodes[id].created_at_ms))
            .min_by_key(|(_, created)| *created)
    }
    pub fn evict_settled_main_child(&mut self, id: &str) -> Option<Vec<String>> {
        if !self.settled.contains(id)
            || self.nodes.get(id)?.parent.as_deref() != Some("main")
            || self.nodes.get("main")?.parent.as_deref() != Some(self.surface.as_str())
        {
            return None;
        }
        let mut removed = Vec::new();
        let mut pending = vec![id.to_owned()];
        while let Some(at) = pending.pop() {
            pending.extend(self.nodes[&at].children.iter().rev().cloned());
            removed.push(at);
        }
        self.edit_children("main", |children| children.retain(|child| child != id));
        self.remove(id);
        self.unsettle("main");
        self.revision += 1;
        Some(removed)
    }
    pub fn blob_references(&self) -> BTreeSet<String> {
        self.blob_refs.keys().cloned().collect()
    }
}

struct ReplayFrame<'a> {
    document: &'a TspDocument,
    outer: &'a str,
    sequence: u64,
    now_ms: u64,
    before: &'a [Value],
    after: &'a [Value],
}

impl Serialize for ReplayFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut frame = serializer.serialize_struct("Frame", 3)?;
        frame.serialize_field("sf", self.outer)?;
        frame.serialize_field("s", &self.sequence)?;
        frame.serialize_field("ops", &ReplayOperations(self))?;
        frame.end()
    }
}

struct ReplayOperations<'a>(&'a ReplayFrame<'a>);

impl Serialize for ReplayOperations<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let frame = self.0;
        let document = frame.document;
        let root = &document.nodes[&document.surface];
        let mut ops = serializer.serialize_seq(None)?;
        for op in frame.before {
            ops.serialize_element(op)?;
        }
        if !root.props.is_empty() {
            ops.serialize_element(&(
                "set",
                frame.outer,
                ReplayProps {
                    node: root,
                    props: &root.props,
                    path: "",
                    now_ms: frame.now_ms,
                },
            ))?;
        }
        for id in &root.children {
            ops.serialize_element(&(
                "add",
                id,
                frame.outer,
                Option::<()>::None,
                ReplayNode {
                    document,
                    node: &document.nodes[id],
                    now_ms: frame.now_ms,
                },
            ))?;
        }
        for id in &document.settled {
            let reference = if id == &document.surface {
                frame.outer
            } else {
                id.as_str()
            };
            ops.serialize_element(&("settle", reference))?;
        }
        if let Some(id) = &document.focus {
            let reference = if id == &document.surface {
                frame.outer
            } else {
                id.as_str()
            };
            ops.serialize_element(&("focus", reference))?;
        }
        if document.suspended {
            ops.serialize_element(&["suspend"])?;
        }
        for op in frame.after {
            ops.serialize_element(op)?;
        }
        ops.end()
    }
}

struct ReplayNode<'a> {
    document: &'a TspDocument,
    node: &'a Node,
    now_ms: u64,
}

impl Serialize for ReplayNode<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut node = serializer.serialize_map(Some(
            2 + usize::from(!self.node.props.is_empty())
                + usize::from(!self.node.children.is_empty()),
        ))?;
        node.serialize_entry("id", &self.node.id)?;
        node.serialize_entry("k", &self.node.kind)?;
        if !self.node.props.is_empty() {
            node.serialize_entry(
                "p",
                &ReplayProps {
                    node: self.node,
                    props: &self.node.props,
                    path: "",
                    now_ms: self.now_ms,
                },
            )?;
        }
        if !self.node.children.is_empty() {
            node.serialize_entry("c", &ReplayChildren(self))?;
        }
        node.end()
    }
}

struct ReplayChildren<'a>(&'a ReplayNode<'a>);

impl Serialize for ReplayChildren<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut children = serializer.serialize_seq(Some(self.0.node.children.len()))?;
        for id in &self.0.node.children {
            children.serialize_element(&ReplayNode {
                document: self.0.document,
                node: &self.0.document.nodes[id],
                now_ms: self.0.now_ms,
            })?;
        }
        children.end()
    }
}

struct ReplayProps<'a> {
    node: &'a Node,
    props: &'a Map<String, Value>,
    path: &'static str,
    now_ms: u64,
}

impl Serialize for ReplayProps<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut props = serializer.serialize_map(Some(self.props.len()))?;
        for (key, value) in self.props {
            let path = match (self.path, key.as_str()) {
                ("", "age") => Some("age"),
                ("", "stats") => Some("stats"),
                ("", "tool") => Some("tool"),
                ("", "retry") => Some("retry"),
                ("stats", "age") => Some("stats.age"),
                ("stats", "tool") => Some("stats.tool"),
                ("tool", "age") => Some("tool.age"),
                ("retry", "age") => Some("retry.age"),
                ("stats.tool", "age") => Some("stats.tool.age"),
                _ => None,
            };
            if let Some(path) = path {
                if let (Some(base), Some(age)) = (self.node.ages.get(path), value.as_f64()) {
                    let age = age + self.now_ms.saturating_sub(*base) as f64;
                    props.serialize_entry(key, &age)?;
                    continue;
                }
                if let Some(nested) = value.as_object() {
                    props.serialize_entry(
                        key,
                        &ReplayProps {
                            node: self.node,
                            props: nested,
                            path,
                            now_ms: self.now_ms,
                        },
                    )?;
                    continue;
                }
            }
            props.serialize_entry(key, value)?;
        }
        props.end()
    }
}
/// Compact JSON length without materializing the encoding.
fn json_len<T: Serialize + ?Sized>(value: &T) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).expect("JSON value serialization");
    count.0
}
/// Every `blob`/`sha256` string at any depth of `props`, as written.
fn visit_blobs(props: &Map<String, Value>, visit: &mut impl FnMut(&str)) {
    for (key, value) in props {
        if matches!(key.as_str(), "blob" | "sha256") {
            if let Some(id) = value.as_str() {
                visit(id);
            }
        }
        visit_value_blobs(value, visit);
    }
}
fn visit_value_blobs(value: &Value, visit: &mut impl FnMut(&str)) {
    match value {
        Value::Object(o) => visit_blobs(o, visit),
        Value::Array(a) => {
            for v in a {
                visit_value_blobs(v, visit);
            }
        }
        _ => {}
    }
}
fn add_blobs(refs: &mut BTreeMap<String, usize>, props: &Map<String, Value>) {
    visit_blobs(props, &mut |id| {
        *refs.entry(id.to_ascii_lowercase()).or_default() += 1;
    });
}
fn remove_blobs(refs: &mut BTreeMap<String, usize>, props: &Map<String, Value>) {
    visit_blobs(props, &mut |id| {
        let id = id.to_ascii_lowercase();
        let Some(count) = refs.get_mut(&id) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            refs.remove(&id);
        }
    });
}
fn age_paths() -> [&'static str; 5] {
    [
        "age",
        "stats.age",
        "tool.age",
        "retry.age",
        "stats.tool.age",
    ]
}
fn path_mut<'a>(p: &'a mut Map<String, Value>, path: &str) -> Option<&'a mut Value> {
    let mut parts = path.split('.');
    let mut v = p.get_mut(parts.next()?)?;
    for part in parts {
        v = v.as_object_mut()?.get_mut(part)?;
    }
    Some(v)
}
fn refresh_ages(n: &mut Node, now: u64) {
    for path in age_paths() {
        if path_mut(&mut n.props, path).is_some_and(|v| v.is_number()) {
            n.ages.entry(path.into()).or_insert(now);
        } else {
            n.ages.remove(path);
        }
    }
}
fn utf16_byte(s: &str, offset: u64) -> Result<usize, String> {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units == offset {
            return Ok(i);
        }
        units += c.len_utf16() as u64;
        if units > offset {
            return Err("splice splits surrogate pair".into());
        }
    }
    if units == offset {
        Ok(s.len())
    } else {
        Err("splice outside text".into())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn errors(document: &mut TspDocument, s: u64, op: Value) -> Vec<String> {
        let frame = Frame {
            sf: "logical".into(),
            s,
            ops: vec![op],
        };
        let result = document.apply_frame(&frame, 0).unwrap();
        result.errors.into_iter().map(|e| e.msg).collect()
    }

    #[test]
    fn node_kinds_follow_the_contract_not_a_list() {
        let shell = json!(["add","sh","logical",null,{"id":"sh","k":"shell"}]);
        let mut document = TspDocument::new("logical");
        document.set_kinds(NameSet::from_iter(["col", "shell"]));
        assert_eq!(errors(&mut document, 1, shell.clone()), [""; 0]);
        assert!(document.has("sh"));
        let mut document = TspDocument::new("logical");
        document.set_kinds(NameSet::from_iter(["col"]));
        assert_eq!(
            errors(&mut document, 1, shell.clone()),
            ["unknown kind shell"]
        );
        assert!(!document.has("sh"));
        // No contract yet: nothing to check the kind against.
        assert_eq!(errors(&mut TspDocument::new("logical"), 1, shell), [""; 0]);
    }

    #[test]
    fn text_ops_edit_the_text_of_any_kind() {
        let mut document = TspDocument::new("logical");
        let doc = json!(["add","d","logical",null,{"id":"d","k":"doc","p":{"text":"# a"}}]);
        assert_eq!(errors(&mut document, 1, doc), [""; 0]);
        let append = json!(["text", "d", "append", "b"]);
        assert_eq!(errors(&mut document, 2, append), [""; 0]);
        assert_eq!(document.node("d").unwrap().props["text"], "# ab");
        let splice = json!(["splice", "d", 0, 1, "="]);
        assert_eq!(errors(&mut document, 3, splice), [""; 0]);
        assert_eq!(document.node("d").unwrap().props["text"], "= ab");
    }

    #[test]
    fn borrowed_replay_preserves_ages_payloads_and_replacement_state() {
        let mut document = TspDocument::new("logical");
        let initial = Frame {
            sf: "logical".into(),
            s: 1,
            ops: vec![
                json!(["set", "logical", {"title":"logical", "stats":{"age":10,"tool":{"age":20}},"age":-500}]),
                json!(["add","main","logical",null,{"id":"main","k":"col","c":[
                    {"id":"entry","k":"elapsed","p":{"text":"escaped \\\" 😀\nlogical", "age":-20,"tool":{"age":30},"retry":{"age":40},"stats":{"age":50,"tool":{"age":60},"unknown":{"age":70}},"sha256":"ABC","nested":[{"blob":"DEF"}]}}
                ]}]),
                json!(["add","dock","logical",null,{"id":"dock","k":"col","c":[{"id":"draft","k":"editor","p":{"text":"unsent"}}]}]),
                json!(["settle", "entry"]),
                json!(["settle", "logical"]),
                json!(["focus", "draft"]),
                json!(["suspend"]),
            ],
        };
        assert!(
            document
                .apply_frame(&initial, 100)
                .unwrap()
                .errors
                .is_empty()
        );
        for now in [50, 300] {
            let body = document.replay_frame("outer", 9, now, &[], &[]);
            let frame: Frame = serde_json::from_slice(&body).unwrap();
            let mut view = TspDocument::new("outer");
            assert!(view.apply_frame(&frame, now).unwrap().errors.is_empty());
            let delta = now.saturating_sub(100) as f64;
            let entry = view.get("entry", now).unwrap();
            assert_eq!(entry["p"]["age"], json!(-20.0 + delta));
            assert_eq!(entry["p"]["tool"]["age"], json!(30.0 + delta));
            assert_eq!(entry["p"]["retry"]["age"], json!(40.0 + delta));
            assert_eq!(entry["p"]["stats"]["age"], json!(50.0 + delta));
            assert_eq!(entry["p"]["stats"]["tool"]["age"], json!(60.0 + delta));
            assert_eq!(entry["p"]["stats"]["unknown"]["age"], 70);
            assert_eq!(entry["p"]["text"], initial.ops[1][4]["c"][0]["p"]["text"]);
            assert_eq!(view.snapshot(now)["p"]["title"], "logical");
            let root = view.snapshot(now);
            assert_eq!(root["p"]["age"], json!(-500.0 + delta));
            assert_eq!(root["p"]["stats"]["age"], json!(10.0 + delta));
            assert_eq!(root["p"]["stats"]["tool"]["age"], json!(20.0 + delta));
            assert_eq!(view.focus.as_deref(), Some("draft"));
            assert!(
                view.suspended && view.settled.contains("entry") && view.settled.contains("outer")
            );
        }
        assert_eq!(
            document.blob_references(),
            BTreeSet::from(["abc".into(), "def".into()])
        );
        document
            .apply_frame(
                &Frame {
                    sf: "logical".into(),
                    s: 2,
                    ops: vec![
                        json!(["del", "main"]),
                        json!(["set","draft",{"text":"edited"}]),
                        json!(["resume"]),
                        json!(["focus", "logical"]),
                    ],
                },
                400,
            )
            .unwrap();
        let reset = [
            json!(["del", "obsolete"]),
            json!(["set","outer",{"old":null}]),
        ];
        let suffix = [json!(["focus", "draft"])];
        let frame: Frame =
            serde_json::from_slice(&document.replay_frame("outer", 10, 500, &reset, &suffix))
                .unwrap();
        let mut view = TspDocument::new("outer");
        view.apply_frame(
            &Frame {
                sf: "outer".into(),
                s: 1,
                ops: vec![
                    json!(["add","obsolete","outer",null,{"id":"obsolete","k":"text"}]),
                    json!(["set","outer",{"old":true}]),
                ],
            },
            0,
        )
        .unwrap();
        assert!(view.apply_frame(&frame, 500).unwrap().errors.is_empty());
        assert!(!view.has("obsolete") && !view.has("main") && !view.suspended);
        assert_eq!(view.get("draft", 500).unwrap()["p"]["text"], "edited");
        assert!(view.snapshot(500)["p"].get("old").is_none());
        assert_eq!(view.focus.as_deref(), Some("draft"));
    }
    #[test]
    fn limits_styles_and_age_bases() {
        let mut d = TspDocument::new("s");
        let mut node = json!({"id":"leaf","k":"text"});
        for i in 0..64 {
            node = json!({"id":format!("deep{i}"),"k":"col","c":[node]});
        }
        let r = d
            .apply_frame(
                &Frame {
                    sf: "s".into(),
                    s: 1,
                    ops: vec![json!(["add", "deep63", "s", null, node])],
                },
                0,
            )
            .unwrap();
        assert_eq!(r.errors.len(), 1);
        assert_eq!(d.size(), 1);
        let f = Frame {
            sf: "s".into(),
            s: 2,
            ops: vec![
                json!(["add","timer","s",null,{"id":"timer","k":"agent","p":{"stats":{"age":10},"took":9}}]),
            ],
        };
        d.apply_frame(&f, 100).unwrap();
        d.apply_frame(
            &Frame {
                sf: "s".into(),
                s: 3,
                ops: vec![json!(["set","timer",{"stats":{"age":10,"other":true}}])],
            },
            200,
        )
        .unwrap();
        assert_eq!(d.get("timer", 300).unwrap()["p"]["stats"]["age"], 210.0);
        d.set_sheet("first", Some(&json!("a{}"))).unwrap();
        d.set_sheet("second", Some(&json!("b{}"))).unwrap();
        d.set_sheet("first", Some(&json!("c{}"))).unwrap();
        assert_eq!(d.sheets[0], ("first".into(), "c{}".into()));
        assert!(d.set_sheet("bad name", Some(&json!("x"))).is_err());
        assert!(
            d.set_sheet("big", Some(&json!("x".repeat(CSS_LIMIT))))
                .is_err()
        );
        assert_eq!(d.sheets.len(), 2);
        assert!(utf16_byte("A😀B", 2).is_err());
        assert_eq!(utf16_byte("é😀B", 3), Ok(6));
    }
    #[test]
    fn rollback_indices_and_utf16() {
        let mut d = TspDocument::new("s");
        let r = d.apply_frame(&Frame { sf: "s".into(), s: 99, ops: vec![
            json!(["add","main","s",null,{"id":"main","k":"col","c":[{"id":"t","k":"text","p":{"text":"A😀B"}}]}]),
            json!(["add","bad","s",null,{"id":"bad","k":"col","c":[{"id":"t","k":"text"}]}]),
            json!(["splice","t",2,0,"x"]),
            json!(["splice","t",1,2,"Z"]),
            json!(["move","main","t",null]),
            json!(["set","t",{"future":true,"text":null}]),
        ]}, 0).unwrap();
        assert_eq!(r.original_indices, vec![0, 3, 5]);
        assert_eq!(
            r.errors.iter().map(|e| e.op).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert!(!d.has("bad"));
        assert_eq!(d.get("t", 0).unwrap()["p"], json!({"future":true}));
    }
    #[test]
    fn props_keep_the_types_their_kind_gives_them() {
        // A list's `selected` is an item id and a picker's `title` is spans;
        // a `card`'s `selected` is a boolean. Only Tern knows which is which.
        let mut d = TspDocument::new("s");
        let r = d.apply_frame(&Frame { sf: "s".into(), s: 1, ops: vec![
            json!(["add","list","s",null,{"id":"list","k":"list","p":{"selected":"a"},"c":[
                {"id":"a","k":"item"},{"id":"b","k":"item"}]}]),
            json!(["add","pick","s",null,{"id":"pick","k":"picker","p":{"title":[{"t":"Model"}]}}]),
            json!(["add","card","s",null,{"id":"card","k":"card","p":{"selected":true}}]),
            json!(["set","list",{"selected":"b"}]),
        ]}, 0).unwrap();
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(d.get("list", 0).unwrap()["p"]["selected"], "b");
        assert_eq!(d.get("pick", 0).unwrap()["p"]["title"][0]["t"], "Model");
    }
    #[test]
    fn reference_randomized_common_ops() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let reference = "/Users/j/fun/oh-my-pi/packages/tui/src/native/apply.ts";
        if !std::path::Path::new(reference).exists()
            || Command::new("bun").arg("--version").output().is_err()
        {
            eprintln!("SKIP: bun or omp reference applier unavailable");
            return;
        }
        let mut frames = vec![Frame {
            sf: "s".into(),
            s: 1,
            ops: vec![json!(["add","main","s",null,{"id":"main","k":"col"}])],
        }];
        let mut seed = 0x12345678u64;
        for i in 0..200 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let id = format!("n{}", (seed >> 32) % 12);
            let op = match seed % 7 {
                0 => json!(["add",id,"main",null,{"id":id,"k":"text","p":{"text":"😀x"}}]),
                1 => json!(["text", id, "append", "é"]),
                2 => json!(["set",id,{"title":"test","future":null}]),
                3 => json!(["del", id]),
                4 => json!(["settle", id]),
                5 => json!(["move", id, "main", null]),
                _ => json!(["focus", id]),
            };
            frames.push(Frame {
                sf: "s".into(),
                s: i + 2,
                ops: vec![op],
            });
        }
        let mut child = Command::new("bun")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/tsp_reference.ts"
            ))
            .env("RMUX_OMP_APPLIER", reference)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&json!({"surface":"s","frames":frames})).unwrap())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "reference process failed");
        let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        let mut d = TspDocument::new("s");
        for (frame, state) in frames.iter().zip(expected) {
            let result = d.apply_frame(frame, 0).unwrap();
            assert_eq!(
                d.snapshot(0),
                state["tree"],
                "seed 0x12345678 frame {}",
                frame.s
            );
            assert_eq!(
                json!(result.errors.iter().map(|e| e.op).collect::<Vec<_>>()),
                state["errors"]
            );
            assert_eq!(json!(d.focus), state["focus"]);
            assert_eq!(json!(d.settled), state["settled"]);
        }
    }
    /// The pre-incremental full scan, kept as the reference for both totals.
    fn rescanned(d: &TspDocument) -> (usize, BTreeSet<String>) {
        fn scan(v: &Value, out: &mut BTreeSet<String>) {
            match v {
                Value::Object(o) => {
                    for (k, v) in o {
                        if matches!(k.as_str(), "blob" | "sha256") {
                            if let Some(s) = v.as_str() {
                                out.insert(s.to_ascii_lowercase());
                            }
                        }
                        scan(v, out);
                    }
                }
                Value::Array(a) => a.iter().for_each(|v| scan(v, out)),
                _ => {}
            }
        }
        let mut blobs = BTreeSet::new();
        let mut bytes = 0;
        for n in d.nodes.values() {
            bytes += n.id.len()
                + n.kind.len()
                + serde_json::to_vec(&n.props).unwrap().len()
                + 128
                + n.children.len() * 32;
            scan(&Value::Object(n.props.clone()), &mut blobs);
        }
        bytes += d
            .sheets
            .iter()
            .map(|(n, c)| n.len() + c.len())
            .sum::<usize>();
        bytes += d
            .palette
            .as_ref()
            .map_or(0, |p| serde_json::to_vec(p).unwrap().len());
        (bytes, blobs)
    }
    #[test]
    fn incremental_size_and_blob_references_match_a_full_rescan() {
        let mut d = TspDocument::new("s");
        let check = |d: &TspDocument, step: &str| {
            let (bytes, blobs) = rescanned(d);
            assert_eq!(d.estimated_bytes(), bytes, "bytes after {step}");
            assert_eq!(d.blob_references(), blobs, "blobs after {step}");
        };
        check(&d, "new");
        let ops = [
            json!(["add","main","s",null,{"id":"main","k":"col","c":[
                {"id":"e1","k":"text","p":{"text":"a\"\n😀","img":{"blob":"ABC"}}},
                {"id":"e2","k":"col","c":[{"id":"e2a","k":"text","p":{"sha256":"DEF","list":[{"blob":"abc"}]}}]}
            ]}]),
            json!(["add","dock","s",null,{"id":"dock","k":"col","c":[{"id":"draft","k":"editor","p":{"text":""}}]}]),
            json!(["add","dup","main",null,{"id":"dup","k":"col","c":[{"id":"e1","k":"text"}]}]),
            json!(["set","missing",{"blob":"FFF"}]),
            json!(["set","e1",{"img":null,"meta":{"nested":[{"sha256":"FFF"}]},"age":3}]),
            json!(["set","e2a",{"sha256":null}]),
            json!(["text", "draft", "append", "hello"]),
            json!(["splice", "draft", 1, 2, "ZZ"]),
            json!(["text", "draft", "replace", "é"]),
            json!(["move", "e2a", "main", "e1"]),
            json!(["move", "main", "e2a", null]),
            json!(["del", "e2"]),
            json!(["settle", "e1"]),
            json!(["focus", "draft"]),
        ];
        for (s, op) in ops.into_iter().enumerate() {
            let step = op.to_string();
            d.apply_frame(
                &Frame {
                    sf: "s".into(),
                    s: s as u64,
                    ops: vec![op],
                },
                7,
            )
            .unwrap();
            check(&d, &step);
        }
        assert_eq!(d.evict_settled_main_child("e1").unwrap(), ["e1"]);
        check(&d, "evict");
        d.set_palette(json!({"dark":{"fg":"#fff"}})).unwrap();
        d.set_sheet("theme", Some(&json!(".a{}"))).unwrap();
        check(&d, "metadata");
        d.close();
        assert!(!d.has("draft"));
        check(&d, "close");
    }
}
