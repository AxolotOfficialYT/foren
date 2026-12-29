//! A small JS-facing DOM arena. The page worker owns one of these, hands node ids
//! to the script runtime, and converts the mutated tree back into HTML for the
//! layout engine.

use std::collections::HashSet;

use foren_core::html::{self, Token};
use foren_core::interaction::InteractionState;

mod disclosure;

pub type NodeId = usize;

#[derive(Debug, Clone)]
pub struct DomNode {
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub kind: DomKind,
}

#[derive(Debug, Clone)]
pub enum DomKind {
    Document,
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
    },
    Text(String),
    #[allow(dead_code)]
    Comment(String),
}

/// A mutation recorded for `MutationObserver` (drained by the JS bridge).
#[derive(Debug, Clone)]
pub struct DomMutation {
    /// 0 = childList, 1 = attributes, 2 = characterData.
    pub kind: u8,
    pub target: NodeId,
    pub added: Vec<NodeId>,
    pub removed: Vec<NodeId>,
    pub attr_name: Option<String>,
    pub old_value: Option<String>,
}

pub struct Dom {
    pub nodes: Vec<DomNode>,
    pub root: NodeId,
    pub mutations: Vec<DomMutation>,
    pub interaction: InteractionState<NodeId>,
    disclosures: disclosure::Disclosures,
    // Independent of the observer queue, which scripts can drain between frames.
    render_dirty: bool,
}

const P_CLOSERS: &[&str] = &[
    "address", "article", "aside", "blockquote", "details", "dialog", "div", "dl", "fieldset",
    "figcaption", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "header",
    "hgroup", "hr", "li", "main", "menu", "nav", "ol", "p", "pre", "search", "section", "table",
    "ul",
];
const P_SCOPE_BOUNDARIES: &[&str] = &[
    "applet", "button", "html", "table", "td", "th", "template",
];
const LI_SCOPE_BOUNDARIES: &[&str] = &["ul", "ol", "menu"];
const FORMATTING_ELEMENTS: &[&str] = &[
    "a", "b", "big", "code", "em", "font", "i", "nobr", "s", "small", "strike", "strong", "tt",
    "u",
];

#[derive(Clone)]
struct ActiveFormatting {
    tag: String,
    attrs: Vec<(String, String)>,
}

impl Dom {
    pub fn from_html(input: &str) -> Self {
        let mut dom = Dom {
            nodes: vec![DomNode {
                parent: None,
                children: Vec::new(),
                kind: DomKind::Document,
            }],
            root: 0,
            mutations: Vec::new(),
            interaction: InteractionState::default(),
            disclosures: disclosure::Disclosures::default(),
            render_dirty: true,
        };
        dom.build_html_into(0, input);
        dom
    }

    /// Parse `input` into `root`, preserving comments, text and raw script/style
    /// content. Mirrors the subset of HTML5 tree construction used by the layout
    /// parser (void elements, implicit `p`/`li` closes, formatting reconstruction)
    /// while keeping comments in the JS-visible tree.
    fn build_html_into(&mut self, root: NodeId, input: &str) {
        let mut stack: Vec<NodeId> = vec![root];
        let mut active: Vec<ActiveFormatting> = Vec::new();
        let mut open_groups = HashSet::new();

        fn append_text(dom: &mut Dom, stack: &[NodeId], text: &str) {
            let Some(&cur) = stack.last() else { return };
            if text.is_empty() {
                return;
            }
            if let Some(&last) = dom.nodes[cur].children.last() {
                if let DomKind::Text(prev) = &mut dom.nodes[last].kind {
                    prev.push_str(text);
                    return;
                }
            }
            let id = dom.alloc(DomKind::Text(text.to_string()));
            dom.attach(cur, id);
        }

        for token in html::tokenize(input) {
            match token {
                Token::Doctype(_) => {}
                Token::Comment(c) => {
                    let parent = *stack.last().unwrap_or(&root);
                    let id = self.alloc(DomKind::Comment(c));
                    self.attach(parent, id);
                }
                Token::Text(t) => {
                    self.reconstruct_formatting(&mut stack, &active);
                    append_text(self, &stack, &t);
                }
                Token::StartTag(tag) => {
                    if P_CLOSERS.contains(&tag.name.as_str()) {
                        self.close_in_scope(&mut stack, "p", P_SCOPE_BOUNDARIES);
                    }
                    if tag.name == "li" {
                        self.close_in_scope(&mut stack, "li", LI_SCOPE_BOUNDARIES);
                    }
                    if !P_CLOSERS.contains(&tag.name.as_str()) {
                        self.reconstruct_formatting(&mut stack, &active);
                    }
                    let mut attrs: Vec<(String, String)> = tag
                        .attrs
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone().unwrap_or_default()))
                        .collect();
                    if tag.name == "details" && attrs.iter().any(|(k, _)| k == "open") {
                        // Only the first initially open member of each group wins.
                        if let Some((_, name)) = attrs.iter().find(|(k, v)| k == "name" && !v.is_empty()) {
                            self.disclosures.has_groups = true;
                            if !open_groups.insert(name.clone()) {
                                attrs.retain(|(k, _)| k != "open");
                            }
                        }
                    }
                    let is_void_el = is_void(&tag.name);
                    let is_formatting = FORMATTING_ELEMENTS.contains(&tag.name.as_str());
                    if is_formatting {
                        active
                            .retain(|e| !(e.tag == tag.name && e.attrs == attrs));
                    }
                    let id = self.alloc(DomKind::Element {
                        tag: tag.name.clone(),
                        attrs: attrs.clone(),
                    });
                    let parent = *stack.last().unwrap_or(&root);
                    self.attach(parent, id);
                    if !is_void_el && !tag.self_closing {
                        if is_formatting {
                            active.push(ActiveFormatting {
                                tag: tag.name,
                                attrs,
                            });
                        }
                        stack.push(id);
                    }
                }
                Token::EndTag(name) => {
                    if FORMATTING_ELEMENTS.contains(&name.as_str()) {
                        if let Some(aidx) = active.iter().rposition(|e| e.tag == name) {
                            let entry = active[aidx].clone();
                            if let Some(pos) = stack
                                .iter()
                                .rposition(|&id| self.node_sig_matches(id, &entry.tag, &entry.attrs))
                            {
                                stack.truncate(pos);
                            }
                            active.remove(aidx);
                        }
                        continue;
                    }
                    if let Some(pos) = stack.iter().rposition(|&id| self.tag_name(id) == name) {
                        if pos > 0 {
                            stack.truncate(pos);
                        }
                    }
                }
            }
        }
    }

    fn node_sig_matches(&self, id: NodeId, tag: &str, attrs: &[(String, String)]) -> bool {
        matches!(
            self.nodes.get(id).map(|n| &n.kind),
            Some(DomKind::Element { tag: t, attrs: a }) if t == tag && a == attrs
        )
    }

    fn close_in_scope(&mut self, stack: &mut Vec<NodeId>, target: &str, boundaries: &[&str]) {
        if let Some(pos) = stack.iter().rposition(|&id| self.tag_name(id) == target) {
            let blocked = stack[pos + 1..]
                .iter()
                .any(|&id| boundaries.contains(&self.tag_name(id).as_str()));
            if !blocked && pos > 0 {
                stack.truncate(pos);
            }
        }
    }

    fn reconstruct_formatting(&mut self, stack: &mut Vec<NodeId>, active: &[ActiveFormatting]) {
        if active.is_empty() {
            return;
        }
        let mut first_missing = active.len();
        while first_missing > 0 {
            let entry = &active[first_missing - 1];
            if stack
                .iter()
                .any(|&id| self.node_sig_matches(id, &entry.tag, &entry.attrs))
            {
                break;
            }
            first_missing -= 1;
        }
        for entry in &active[first_missing..] {
            let id = self.alloc(DomKind::Element {
                tag: entry.tag.clone(),
                attrs: entry.attrs.clone(),
            });
            let parent = *stack.last().unwrap_or(&self.root);
            self.attach(parent, id);
            stack.push(id);
        }
    }

    fn record_mutation(
        &mut self,
        kind: u8,
        target: NodeId,
        added: Vec<NodeId>,
        removed: Vec<NodeId>,
        attr_name: Option<String>,
        old_value: Option<String>,
    ) {
        self.render_dirty = true;
        if !added.is_empty() && self.disclosures.has_groups {
            self.reconcile_added_disclosures(&added);
        }
        // Framework-owned annotations must not surface to page observers.
        if let Some(name) = attr_name.as_deref() {
            if name.starts_with("data-foren-") {
                return;
            }
        }
        if self.mutations.len() >= 4096 {
            // Coalesce under heavy mutation storms rather than growing without bound.
            if self.mutations.len() >= 8192 {
                return;
            }
        }
        self.mutations.push(DomMutation { kind, target, added, removed, attr_name, old_value });
    }

    pub fn needs_render(&self) -> bool {
        self.render_dirty
    }

    pub fn mark_rendered(&mut self) {
        self.render_dirty = false;
    }

    /// Take and clear all recorded mutations.
    pub fn take_mutations(&mut self) -> Vec<DomMutation> {
        std::mem::take(&mut self.mutations)
    }

    pub fn clear_mutations(&mut self) {
        self.mutations.clear();
    }

    pub fn alloc(&mut self, kind: DomKind) -> NodeId {
        let id = self.nodes.len();
        self.nodes.push(DomNode {
            parent: None,
            children: Vec::new(),
            kind,
        });
        id
    }

    fn attach(&mut self, parent: NodeId, child: NodeId) {
        if parent == child {
            return;
        }
        if let Some(old_parent) = self.nodes[child].parent {
            self.nodes[old_parent].children.retain(|&c| c != child);
        }
        self.nodes[child].parent = Some(parent);
        self.nodes[parent].children.push(child);
        self.render_dirty = true;
    }

    fn detach(&mut self, child: NodeId) {
        if let Some(parent) = self.nodes[child].parent {
            self.nodes[parent].children.retain(|&c| c != child);
            self.nodes[child].parent = None;
        }
    }

    pub fn node_type(&self, id: NodeId) -> u32 {
        match self.nodes.get(id).map(|n| &n.kind) {
            Some(DomKind::Element { tag, .. }) if tag == "#fragment" => 11,
            Some(DomKind::Element { .. }) => 1,
            Some(DomKind::Text(_)) => 3,
            Some(DomKind::Comment(_)) => 8,
            Some(DomKind::Document) => 9,
            None => 0,
        }
    }

    pub fn tag_name(&self, id: NodeId) -> String {
        match self.nodes.get(id).map(|n| &n.kind) {
            Some(DomKind::Element { tag, .. }) => tag.clone(),
            _ => String::new(),
        }
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes.get(id).and_then(|n| n.parent)
    }

    pub fn children(&self, id: NodeId) -> Vec<NodeId> {
        self.nodes
            .get(id)
            .map(|n| n.children.clone())
            .unwrap_or_default()
    }

    /// Connected `<canvas>` elements in document order.
    pub fn canvas_ids(&self) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            if matches!(&node.kind, DomKind::Element { tag, .. } if tag == "canvas") {
                out.push(id);
            }
            for &child in node.children.iter().rev() {
                stack.push(child);
            }
        }
        out
    }

    pub fn get_attr(&self, id: NodeId, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        match self.nodes.get(id).map(|n| &n.kind) {
            Some(DomKind::Element { attrs, .. }) => attrs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.clone()),
            _ => None,
        }
    }

    pub fn set_attr(&mut self, id: NodeId, name: &str, value: &str) {
        let name = name.to_ascii_lowercase();
        let mut old: Option<String> = None;
        let mut is_element = false;
        if let Some(DomNode {
            kind: DomKind::Element { attrs, .. },
            ..
        }) = self.nodes.get_mut(id)
        {
            is_element = true;
            if let Some(slot) = attrs.iter_mut().find(|(k, _)| *k == name) {
                old = Some(slot.1.clone());
                if slot.1 != value {
                    slot.1 = value.to_string();
                } else {
                    return;
                }
            } else {
                attrs.push((name.clone(), value.to_string()));
            }
        }
        if is_element {
            let opened = name == "open" && old.is_none();
            let renamed = name == "name";
            self.record_mutation(1, id, Vec::new(), Vec::new(), Some(name), old);
            if (opened || renamed) && self.tag_name(id) == "details" {
                if opened {
                    self.queue_toggle(id, false);
                }
                self.reconcile_group(id, opened);
            }
        }
    }

    pub fn remove_attr(&mut self, id: NodeId, name: &str) {
        let name = name.to_ascii_lowercase();
        let mut old: Option<String> = None;
        let mut existed = false;
        if let Some(DomNode {
            kind: DomKind::Element { attrs, .. },
            ..
        }) = self.nodes.get_mut(id)
        {
            if let Some(slot) = attrs.iter().find(|(k, _)| *k == name) {
                old = Some(slot.1.clone());
                existed = true;
            }
            attrs.retain(|(k, _)| *k != name);
        }
        if existed {
            if name == "open" && self.tag_name(id) == "details" {
                self.queue_toggle(id, true);
            }
            self.record_mutation(1, id, Vec::new(), Vec::new(), Some(name), old);
        }
    }

    pub fn attr_names(&self, id: NodeId) -> Vec<String> {
        match self.nodes.get(id).map(|n| &n.kind) {
            Some(DomKind::Element { attrs, .. }) => attrs.iter().map(|(k, _)| k.clone()).collect(),
            _ => Vec::new(),
        }
    }

    pub fn text_content(&self, id: NodeId) -> String {
        match self.nodes.get(id).map(|n| &n.kind) {
            Some(DomKind::Text(t)) => return t.clone(),
            Some(DomKind::Comment(c)) => return c.clone(),
            _ => {}
        }
        let mut out = String::new();
        let mut stack = vec![id];
        while let Some(current) = stack.pop() {
            let Some(node) = self.nodes.get(current) else { continue };
            match &node.kind {
                DomKind::Text(t) => out.push_str(t),
                DomKind::Comment(_) => {}
                _ => stack.extend(node.children.iter().rev().copied()),
            }
        }
        out
    }

    pub fn set_text_content(&mut self, id: NodeId, text: &str) {
        if !self.nodes.get(id).is_some_and(|n| {
            matches!(n.kind, DomKind::Element { .. } | DomKind::Document)
        }) {
            // Text/comment node: replace its own content.
            let mut old_text = None;
            let mut kind_ch = 0u8;
            if let Some(node) = self.nodes.get_mut(id) {
                match &mut node.kind {
                    DomKind::Text(t) => { old_text = Some(t.clone()); *t = text.to_string(); kind_ch = 2; }
                    DomKind::Comment(c) => { old_text = Some(c.clone()); *c = text.to_string(); }
                    _ => {}
                }
            }
            if let Some(old) = old_text {
                self.record_mutation(kind_ch, id, Vec::new(), Vec::new(), None, Some(old));
            }
            return;
        }
        let old = std::mem::take(&mut self.nodes[id].children);
        for &c in &old {
            self.nodes[c].parent = None;
        }
        if !old.is_empty() {
            self.record_mutation(0, id, Vec::new(), old, None, None);
        }
        if !text.is_empty() {
            let t = self.alloc(DomKind::Text(text.to_string()));
            self.attach(id, t);
            self.record_mutation(0, id, vec![t], Vec::new(), None, None);
        }
    }

    pub fn inner_html(&self, id: NodeId) -> String {
        let Some(node) = self.nodes.get(id) else { return String::new() };
        if let DomKind::Text(t) = &node.kind {
            return t.clone();
        }
        let raw = matches!(&node.kind, DomKind::Element { tag, .. } if matches!(tag.as_str(), "script" | "style"));
        self.write_nodes(&node.children, raw)
    }

    pub fn outer_html(&self, id: NodeId) -> String {
        self.write_nodes(&[id], false)
    }

    pub fn set_inner_html(&mut self, id: NodeId, markup: &str) {
        if !self
            .nodes
            .get(id)
            .is_some_and(|n| matches!(n.kind, DomKind::Element { .. } | DomKind::Document))
        {
            return;
        }
        let old = std::mem::take(&mut self.nodes[id].children);
        for &c in &old {
            self.nodes[c].parent = None;
        }
        if !old.is_empty() {
            self.record_mutation(0, id, Vec::new(), old, None, None);
        }
        // Script/style contents are raw text, never parsed as markup.
        let tag = self.tag_name(id);
        if tag == "script" || tag == "style" {
            if !markup.is_empty() {
                let t = self.alloc(DomKind::Text(markup.to_string()));
                self.attach(id, t);
                self.record_mutation(0, id, vec![t], Vec::new(), None, None);
            }
            return;
        }
        let before: HashSet<NodeId> = self.children(id).into_iter().collect();
        self.build_html_into(id, markup);
        let added: Vec<NodeId> = self.children(id).into_iter().filter(|c| !before.contains(c)).collect();
        if !added.is_empty() {
            self.record_mutation(0, id, added, Vec::new(), None, None);
        }
    }

    pub fn set_outer_html(&mut self, id: NodeId, markup: &str) {
        if id == self.root || id == 0 {
            return;
        }
        let Some(parent) = self.parent(id) else {
            return;
        };
        let frag = self.parse_fragment(markup);
        for kid in self.children(frag) {
            self.insert_before(parent, kid, Some(id));
        }
        self.remove_node(id);
    }

    /// Parse `markup` into a detached `#fragment` node and return its id.
    pub fn parse_fragment(&mut self, markup: &str) -> NodeId {
        let frag = self.alloc(DomKind::Element {
            tag: "#fragment".to_string(),
            attrs: Vec::new(),
        });
        self.build_html_into(frag, markup);
        frag
    }

    /// Parse `markup` and move the resulting nodes to the end of `parent`.
    #[allow(dead_code)]
    pub fn append_html(&mut self, parent: NodeId, markup: &str) -> Vec<NodeId> {
        let frag = self.parse_fragment(markup);
        let kids = self.children(frag);
        for &kid in &kids {
            self.attach(parent, kid);
        }
        self.nodes[frag].children.clear();
        if !kids.is_empty() {
            self.record_mutation(0, parent, kids.clone(), Vec::new(), None, None);
        }
        kids
    }

    pub fn insert_adjacent_html(&mut self, id: NodeId, position: &str, markup: &str) {
        let pos = position.to_ascii_lowercase();
        match pos.as_str() {
            "beforebegin" | "afterend" => {
                let Some(parent) = self.parent(id) else {
                    return;
                };
                if id == self.root || id == 0 {
                    return;
                }
                let reference = if pos == "beforebegin" {
                    Some(id)
                } else {
                    let siblings = self.children(parent);
                    siblings
                        .iter()
                        .position(|&c| c == id)
                        .and_then(|i| siblings.get(i + 1).copied())
                };
                let frag = self.parse_fragment(markup);
                for kid in self.children(frag) {
                    self.insert_before(parent, kid, reference);
                }
                self.nodes[frag].children.clear();
            }
            "afterbegin" | "beforeend" => {
                if !self.nodes.get(id).is_some_and(|n| {
                    matches!(n.kind, DomKind::Element { .. } | DomKind::Document)
                }) {
                    return;
                }
                let reference = if pos == "afterbegin" {
                    self.children(id).first().copied()
                } else {
                    None
                };
                let frag = self.parse_fragment(markup);
                for kid in self.children(frag) {
                    self.insert_before(id, kid, reference);
                }
                self.nodes[frag].children.clear();
            }
            _ => {}
        }
    }

    pub fn create_element(&mut self, tag: &str) -> NodeId {
        self.alloc(DomKind::Element {
            tag: tag.to_ascii_lowercase(),
            attrs: Vec::new(),
        })
    }

    pub fn create_text(&mut self, text: &str) -> NodeId {
        self.alloc(DomKind::Text(text.to_string()))
    }

    pub fn create_comment(&mut self, text: &str) -> NodeId {
        self.alloc(DomKind::Comment(text.to_string()))
    }

    fn is_fragment(&self, id: NodeId) -> bool {
        matches!(self.nodes.get(id).map(|n| &n.kind), Some(DomKind::Element { tag, .. }) if tag == "#fragment")
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if parent == child || self.is_ancestor(child, parent) {
            return;
        }
        if self.is_fragment(child) {
            let kids = self.children(child);
            for kid in kids.clone() {
                self.attach(parent, kid);
            }
            self.nodes[child].children.clear();
            if !kids.is_empty() {
                self.record_mutation(0, parent, kids, Vec::new(), None, None);
            }
            return;
        }
        let existed = self.nodes.get(child).and_then(|n| n.parent).is_some();
        let _ = existed;
        self.attach(parent, child);
        self.record_mutation(0, parent, vec![child], Vec::new(), None, None);
    }

    pub fn insert_before(&mut self, parent: NodeId, new_child: NodeId, reference: Option<NodeId>) {
        if parent == new_child || self.is_ancestor(new_child, parent) {
            return;
        }
        if self.is_fragment(new_child) {
            let kids = self.children(new_child);
            for kid in kids {
                self.insert_before(parent, kid, reference);
            }
            self.nodes[new_child].children.clear();
            return;
        }
        self.detach(new_child);
        let ref_pos = reference.and_then(|r| {
            self.nodes
                .get(parent)
                .and_then(|n| n.children.iter().position(|&c| c == r))
        });
        match ref_pos {
            Some(pos) => {
                self.nodes[new_child].parent = Some(parent);
                self.nodes[parent].children.insert(pos, new_child);
            }
            None => self.attach(parent, new_child),
        }
        self.record_mutation(0, parent, vec![new_child], Vec::new(), None, None);
    }

    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) {
        if self.nodes.get(child).and_then(|n| n.parent) == Some(parent) {
            self.nodes[parent].children.retain(|&c| c != child);
            self.nodes[child].parent = None;
            self.record_mutation(0, parent, Vec::new(), vec![child], None, None);
        }
    }

    pub fn remove_node(&mut self, child: NodeId) {
        if child == self.root || child == 0 {
            return;
        }
        let parent = self.nodes.get(child).and_then(|n| n.parent);
        self.detach(child);
        if let Some(parent) = parent {
            self.record_mutation(0, parent, Vec::new(), vec![child], None, None);
        }
    }

    pub fn create_html_document(&mut self) -> NodeId {
        let doc = self.alloc(DomKind::Document);
        let html = self.create_element("html");
        let head = self.create_element("head");
        let body = self.create_element("body");
        self.attach(doc, html);
        self.attach(html, head);
        self.attach(html, body);
        doc
    }

    pub fn find_tag_within(&self, root: NodeId, tag: &str) -> Option<NodeId> {
        let tag = tag.to_ascii_lowercase();
        self.find_child_tag(root, &tag)
            .or_else(|| {
                self.find_descendant(root, &|n| match &n.kind {
                    DomKind::Element { tag: t, .. } => *t == tag,
                    _ => false,
                })
            })
    }

    fn find_child_tag(&self, parent: NodeId, tag: &str) -> Option<NodeId> {
        self.nodes.get(parent).and_then(|n| {
            n.children.iter().copied().find(|&c| {
                matches!(&self.nodes[c].kind, DomKind::Element { tag: t, .. } if t == tag)
            })
        })
    }

    pub fn clone_node(&mut self, id: NodeId, deep: bool) -> NodeId {
        let Some(kind) = self.nodes.get(id).map(|n| n.kind.clone()) else {
            return 0;
        };
        let new_id = self.alloc(kind);
        if deep {
            // Keep the original depth-first allocation order without recursing.
            let mut stack = vec![(id, new_id, 0)];
            while let Some((source, dest, index)) = stack.last_mut() {
                let Some(&child) = self.nodes[*source].children.get(*index) else {
                    stack.pop();
                    continue;
                };
                *index += 1;
                let cloned = self.alloc(self.nodes[child].kind.clone());
                self.attach(*dest, cloned);
                if !self.nodes[child].children.is_empty() {
                    stack.push((child, cloned, 0));
                }
            }
        }
        new_id
    }

    fn is_ancestor(&self, ancestor: NodeId, of: NodeId) -> bool {
        let mut cur = Some(of);
        while let Some(id) = cur {
            if id == ancestor {
                return true;
            }
            cur = self.nodes.get(id).and_then(|n| n.parent);
        }
        false
    }

    /// Hidden descendants should never become keyboard targets, even between
    /// a DOM mutation and the next batch of measured layout boxes.
    pub fn may_focus(&self, id: NodeId) -> bool {
        if self.node_type(id) != 1 || self.effective_disabled(id) {
            return false;
        }
        let mut current = id;
        let mut branch = None;
        while current != self.root {
            if let Some(DomKind::Element { tag, attrs }) = self.nodes.get(current).map(|n| &n.kind) {
                if attrs.iter().any(|(k, _)| k == "hidden" || k == "inert") {
                    return false;
                }
                if tag == "input" && attrs.iter().any(|(k, v)| k == "type" && v.eq_ignore_ascii_case("hidden")) {
                    return false;
                }
                if (tag == "details" || tag == "dialog") && !attrs.iter().any(|(k, _)| k == "open") {
                    if tag == "dialog" {
                        return false;
                    }
                    if let Some(child) = branch {
                        let heading = self.nodes[current].children.iter().find(|&&id| self.tag_name(id) == "summary");
                        if heading != Some(&child) {
                            return false;
                        }
                    }
                }
            }
            branch = Some(current);
            let Some(parent) = self.parent(current) else { return false };
            current = parent;
        }
        true
    }

    pub fn contains(&self, ancestor: NodeId, of: NodeId) -> bool {
        self.is_ancestor(ancestor, of)
    }

    pub fn matches(&self, id: NodeId, selector: &str) -> bool {
        if !matches!(
            self.nodes.get(id).map(|n| &n.kind),
            Some(DomKind::Element { .. })
        ) {
            return false;
        }
        let Some(list) = parse_selector_list(selector) else {
            return false;
        };
        let ctx = MatchContext { scope_root: id };
        list.iter().any(|sel| matches_complex(self, id, sel, &ctx, 0))
    }

    /// Build a core HTML element snapshot (attrs + text/option children) for
    /// constraint-validation pseudo-class matching.
    pub fn validation_element(&self, id: NodeId) -> Option<html::Element> {
        fn build(dom: &Dom, id: NodeId, depth: usize) -> Option<html::Element> {
            if depth > 128 {
                return None;
            }
            let DomKind::Element { tag, attrs } = &dom.nodes.get(id)?.kind else {
                return None;
            };
            let core_attrs: Vec<(String, Option<String>)> = attrs
                .iter()
                .map(|(k, v)| (k.clone(), Some(v.clone())))
                .collect();
            let mut children = Vec::new();
            for &c in &dom.nodes[id].children {
                match &dom.nodes[c].kind {
                    DomKind::Element { .. } => {
                        if let Some(el) = build(dom, c, depth + 1) {
                            children.push(html::Node::Element(el));
                        }
                    }
                    DomKind::Text(t) => children.push(html::Node::Text(t.clone())),
                    _ => {}
                }
            }
            Some(html::Element {
                name: tag.clone(),
                attrs: core_attrs,
                children,
            })
        }
        build(self, id, 0)
    }

    /// Effective disabled state including disabled fieldset/optgroup ancestors.
    pub fn effective_disabled(&self, id: NodeId) -> bool {
        let tag = self.tag_name(id);
        if !matches!(
            tag.as_str(),
            "button" | "input" | "select" | "textarea" | "option" | "optgroup" | "fieldset"
        ) {
            return false;
        }
        if self.get_attr(id, "disabled").is_some() {
            return true;
        }
        if tag == "option" {
            if let Some(parent) = self.parent(id) {
                if self.tag_name(parent) == "optgroup" && self.get_attr(parent, "disabled").is_some() {
                    return true;
                }
            }
        }
        let mut cur = self.parent(id);
        while let Some(parent) = cur {
            if self.tag_name(parent) == "fieldset" && self.get_attr(parent, "disabled").is_some() {
                let first_legend = self
                    .children(parent)
                    .into_iter()
                    .find(|&c| self.tag_name(c) == "legend");
                let inside_legend =
                    first_legend.map_or(false, |legend| legend == id || self.contains(legend, id));
                if !inside_legend {
                    return true;
                }
            }
            cur = self.parent(parent);
        }
        false
    }

    /// Whether a radio button with the same name is checked anywhere in the tree.
    pub fn radio_group_checked(&self, id: NodeId) -> bool {
        if self.tag_name(id) != "input" {
            return false;
        }
        let ty = self.get_attr(id, "type").unwrap_or_default().trim().to_ascii_lowercase();
        if ty != "radio" {
            return false;
        }
        let checked_here = self.get_attr(id, "checked").is_some();
        let name = self.get_attr(id, "name").unwrap_or_default();
        if name.is_empty() {
            return checked_here;
        }
        let mut root = id;
        while let Some(parent) = self.parent(root) {
            root = parent;
        }
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node != id && self.tag_name(node) == "input" {
                let nty = self.get_attr(node, "type").unwrap_or_default().trim().to_ascii_lowercase();
                if nty == "radio"
                    && self.get_attr(node, "name").unwrap_or_default() == name
                    && self.get_attr(node, "checked").is_some()
                {
                    return true;
                }
            }
            for child in self.children(node) {
                stack.push(child);
            }
        }
        checked_here
    }

    pub fn find_first_tag(&self, tag: &str) -> Option<NodeId> {
        let tag = tag.to_ascii_lowercase();
        self.find_descendant(self.root, &|n| match &n.kind {
            DomKind::Element { tag: t, .. } => *t == tag,
            _ => false,
        })
    }

    fn find_descendant(&self, root: NodeId, pred: &dyn Fn(&DomNode) -> bool) -> Option<NodeId> {
        let mut stack: Vec<NodeId> = self.children(root).into_iter().rev().collect();
        while let Some(id) = stack.pop() {
            if self.nodes.get(id).is_some_and(pred) {
                return Some(id);
            }
            if let Some(node) = self.nodes.get(id) {
                for &c in node.children.iter().rev() {
                    stack.push(c);
                }
            }
        }
        None
    }

    pub fn get_element_by_id(&self, id: &str) -> Option<NodeId> {
        self.find_descendant(self.root, &|n| match &n.kind {
            DomKind::Element { attrs, .. } => attrs
                .iter()
                .any(|(k, v)| k == "id" && v == id),
            _ => false,
        })
    }

    pub fn doc_element(&self) -> Option<NodeId> {
        self.find_first_tag("html")
    }

    pub fn body(&self) -> Option<NodeId> {
        self.find_first_tag("body")
    }

    pub fn head(&self) -> Option<NodeId> {
        self.find_first_tag("head")
    }

    pub fn ensure_html(&mut self) -> NodeId {
        if let Some(h) = self.doc_element() {
            return h;
        }
        let html = self.create_element("html");
        self.attach(self.root, html);
        html
    }

    pub fn ensure_head(&mut self) -> NodeId {
        if let Some(h) = self.head() {
            return h;
        }
        let html = self.ensure_html();
        let head = self.create_element("head");
        let first = self.children(html).first().copied();
        self.insert_before(html, head, first);
        head
    }

    pub fn ensure_body(&mut self) -> NodeId {
        if let Some(b) = self.body() {
            return b;
        }
        let html = self.ensure_html();
        let _ = self.ensure_head();
        let body = self.create_element("body");
        self.attach(html, body);
        // Move stray root children (documents parsed from fragments) into body.
        let root_kids: Vec<NodeId> = self
            .children(self.root)
            .into_iter()
            .filter(|&c| c != html)
            .collect();
        for c in root_kids {
            self.detach(c);
            self.attach(body, c);
        }
        // Move stray direct children of <html> (other than head/body) into body.
        let html_kids: Vec<NodeId> = self
            .children(html)
            .into_iter()
            .filter(|&c| {
                c != body
                    && !matches!(&self.nodes[c].kind, DomKind::Element { tag, .. } if tag == "head" || tag == "body")
            })
            .collect();
        for c in html_kids {
            self.detach(c);
            self.attach(body, c);
        }
        body
    }

    pub fn title(&self) -> Option<String> {
        let id = self.head().map_or_else(
            || self.find_first_tag("title"),
            |head| self.find_tag_within(head, "title"),
        )?;
        let text = self.text_content(id);
        let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            None
        } else {
            Some(collapsed)
        }
    }

    pub fn set_title(&mut self, title: &str) {
        let head = self.ensure_head();
        let id = self.find_tag_within(head, "title").unwrap_or_else(|| {
            let id = self.create_element("title");
            self.append_child(head, id);
            id
        });
        self.set_text_content(id, title);
    }

    /// Modify the `style` attribute: set one property, creating the attribute if needed.
    pub fn style_set(&mut self, id: NodeId, prop: &str, value: &str) {
        let prop = prop.trim().to_ascii_lowercase();
        if prop.is_empty() {
            return;
        }
        let mut decls = self.style_decls(id);
        if let Some(slot) = decls.iter_mut().find(|(k, _)| *k == prop) {
            slot.1 = value.to_string();
        } else {
            decls.push((prop, value.to_string()));
        }
        self.write_style_decls(id, &decls);
    }

    pub fn style_get(&self, id: NodeId, prop: &str) -> String {
        let prop = prop.trim().to_ascii_lowercase();
        self.style_decls(id)
            .into_iter()
            .find(|(k, _)| *k == prop)
            .map(|(_, v)| v)
            .unwrap_or_default()
    }

    pub fn style_remove(&mut self, id: NodeId, prop: &str) {
        let prop = prop.trim().to_ascii_lowercase();
        let mut decls = self.style_decls(id);
        decls.retain(|(k, _)| *k != prop);
        self.write_style_decls(id, &decls);
    }

    fn style_decls(&self, id: NodeId) -> Vec<(String, String)> {
        let style = self.get_attr(id, "style").unwrap_or_default();
        let mut out = Vec::new();
        for part in style.split(';') {
            if let Some((k, v)) = part.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_string();
                if !k.is_empty() && !v.is_empty() {
                    out.push((k, v));
                }
            }
        }
        out
    }

    fn write_style_decls(&mut self, id: NodeId, decls: &[(String, String)]) {
        if decls.is_empty() {
            self.remove_attr(id, "style");
            return;
        }
        let text = decls
            .iter()
            .map(|(k, v)| format!("{k}: {v};"))
            .collect::<Vec<_>>()
            .join(" ");
        self.set_attr(id, "style", &text);
    }

    // ------------------------------------------------------------------
    // Serialization
    // ------------------------------------------------------------------

    pub fn serialize(&self) -> String {
        self.write_nodes(&self.nodes[self.root].children, false)
    }

    /// The script DOM has no layout depth limit. Keep one iterator per open
    /// element on the heap so a deep document cannot exhaust the worker stack.
    fn write_nodes(&self, roots: &[NodeId], raw_text: bool) -> String {
        let mut out = String::new();
        let mut stack = vec![(roots.iter(), raw_text, None::<&str>)];
        while let Some((children, raw, close)) = stack.last_mut() {
            let Some(&id) = children.next() else {
                if let Some(tag) = close {
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
                stack.pop();
                continue;
            };
            let Some(node) = self.nodes.get(id) else { continue };
            match &node.kind {
                DomKind::Document => stack.push((node.children.iter(), false, None)),
                DomKind::Text(t) if *raw => out.push_str(t),
                DomKind::Text(t) => escape_text(t, &mut out),
                DomKind::Comment(c) => {
                    out.push_str("<!--");
                    out.push_str(c);
                    out.push_str("-->");
                }
                DomKind::Element { tag, attrs } => {
                    if tag == "shadow-root" {
                        stack.push((node.children.iter(), false, None));
                        continue;
                    }
                    out.push('<');
                    out.push_str(tag);
                    for (k, v) in attrs {
                        out.push(' ');
                        out.push_str(k);
                        if !v.is_empty() || !is_boolean_attr(k) {
                            out.push_str("=\"");
                            escape_attr(v, &mut out);
                            out.push('"');
                        }
                    }
                    out.push('>');
                    if !is_void(tag) {
                        let raw = matches!(tag.as_str(), "script" | "style");
                        stack.push((node.children.iter(), raw, Some(tag)));
                    }
                }
            }
        }
        out
    }

    // ------------------------------------------------------------------
    // Selector matching (CSS subset for querySelector)
    // ------------------------------------------------------------------

    pub fn query_selector(&self, root: NodeId, selector: &str) -> Option<NodeId> {
        self.query_selector_all(root, selector).into_iter().next()
    }

    pub fn query_selector_all(&self, root: NodeId, selector: &str) -> Vec<NodeId> {
        let Some(list) = parse_selector_list(selector) else {
            return Vec::new();
        };
        if list.is_empty() {
            return Vec::new();
        }
        let ctx = MatchContext { scope_root: root };
        let mut results = Vec::new();
        let mut stack: Vec<NodeId> = self.children(root).into_iter().rev().collect();
        while let Some(id) = stack.pop() {
            let is_element = matches!(self.nodes[id].kind, DomKind::Element { .. });
            if is_element
                && list
                    .iter()
                    .any(|sel| matches_complex(self, id, sel, &ctx, 0))
            {
                results.push(id);
            }
            if let Some(node) = self.nodes.get(id) {
                for &c in node.children.iter().rev() {
                    stack.push(c);
                }
            }
        }
        results
    }
}

// ----------------------------------------------------------------------
// CSS selector parsing / matching
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    Adjacent,
    General,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttrOp {
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Debug, Clone)]
struct AttrSel {
    name: String,
    op: Option<AttrOp>,
    value: String,
    case_insensitive: bool,
}

#[derive(Debug, Clone, Copy)]
struct AnPlusB {
    a: i32,
    b: i32,
}

#[derive(Debug, Clone)]
enum Pseudo {
    FirstChild,
    LastChild,
    OnlyChild,
    NthChild(AnPlusB),
    NthLastChild(AnPlusB),
    FirstOfType,
    LastOfType,
    OnlyOfType,
    NthOfType(AnPlusB),
    NthLastOfType(AnPlusB),
    Empty,
    Root,
    Checked,
    Disabled,
    Enabled,
    Required,
    Optional,
    Valid,
    Invalid,
    InRange,
    OutOfRange,
    ReadOnly,
    ReadWrite,
    Hover,
    Focus,
    FocusWithin,
    FocusVisible,
    Active,
    Target,
    Open,
    Scope,
    Not(Vec<ComplexSelector>),
    Is(Vec<ComplexSelector>),
    Unknown,
}

#[derive(Debug, Clone, Default)]
struct CompoundSel {
    tag: Option<String>,
    ids: Vec<String>,
    classes: Vec<String>,
    attrs: Vec<AttrSel>,
    pseudos: Vec<Pseudo>,
}

#[derive(Debug, Clone)]
struct ComplexSelector {
    parts: Vec<CompoundSel>,
    combinators: Vec<Combinator>,
}

struct MatchContext {
    scope_root: NodeId,
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '-' || (ch as u32) >= 0x80
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || (ch as u32) >= 0x80
}

struct SelParser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl SelParser {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
            depth: 0,
        }
    }

    fn parse_nested_list(&self, text: &str) -> Option<Vec<ComplexSelector>> {
        if self.depth >= 32 {
            return None;
        }
        let mut parser = SelParser {
            chars: text.chars().collect(),
            pos: 0,
            depth: self.depth + 1,
        };
        let list = parser.parse_selector_list()?;
        parser.skip_ws();
        if !parser.eof() {
            return None;
        }
        Some(list)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn eof(&self) -> bool {
        self.pos >= self.chars.len()
    }

    fn skip_ws(&mut self) -> bool {
        let mut any = false;
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += 1;
                any = true;
            } else {
                break;
            }
        }
        any
    }

    fn parse_ident(&mut self) -> Option<String> {
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            if ch == '\\' {
                self.pos += 1;
                match self.bump() {
                    Some(esc) => out.push(esc),
                    None => return None,
                }
            } else if is_ident_char(ch) {
                out.push(ch);
                self.pos += 1;
            } else {
                break;
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    fn parse_selector_list(&mut self) -> Option<Vec<ComplexSelector>> {
        let mut list = Vec::new();
        self.skip_ws();
        if self.eof() {
            return None;
        }
        loop {
            let complex = self.parse_complex()?;
            list.push(complex);
            self.skip_ws();
            match self.peek() {
                None => break,
                Some(',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.eof() {
                        return None;
                    }
                }
                Some(_) => return None,
            }
        }
        if list.is_empty() {
            None
        } else {
            Some(list)
        }
    }

    fn parse_complex(&mut self) -> Option<ComplexSelector> {
        let first = self.parse_compound()?;
        let mut parts = vec![first];
        let mut combinators = Vec::new();
        loop {
            let had_ws = self.skip_ws();
            if self.eof() || matches!(self.peek(), Some(',') | Some(')')) {
                break;
            }
            let comb = match self.peek() {
                Some('>') => {
                    self.pos += 1;
                    Combinator::Child
                }
                Some('+') => {
                    self.pos += 1;
                    Combinator::Adjacent
                }
                Some('~') => {
                    self.pos += 1;
                    Combinator::General
                }
                _ => {
                    if had_ws {
                        Combinator::Descendant
                    } else {
                        return None;
                    }
                }
            };
            self.skip_ws();
            let next = self.parse_compound()?;
            combinators.push(comb);
            parts.push(next);
        }
        Some(ComplexSelector { parts, combinators })
    }

    fn parse_compound(&mut self) -> Option<CompoundSel> {
        let mut compound = CompoundSel::default();
        let mut any = false;
        if let Some(ch) = self.peek() {
            if ch == '*' {
                self.pos += 1;
                compound.tag = Some("*".to_string());
                any = true;
            } else if is_ident_start(ch) {
                let tag = self.parse_ident()?;
                compound.tag = Some(tag.to_ascii_lowercase());
                any = true;
            }
        }
        loop {
            match self.peek() {
                Some('#') => {
                    self.pos += 1;
                    let id = self.parse_ident()?;
                    compound.ids.push(id);
                    any = true;
                }
                Some('.') => {
                    self.pos += 1;
                    let class = self.parse_ident()?;
                    compound.classes.push(class);
                    any = true;
                }
                Some('[') => {
                    self.pos += 1;
                    let attr = self.parse_attr()?;
                    compound.attrs.push(attr);
                    any = true;
                }
                Some(':') => {
                    self.pos += 1;
                    let pseudo = self.parse_pseudo()?;
                    compound.pseudos.push(pseudo);
                    any = true;
                }
                _ => break,
            }
        }
        if !any {
            return None;
        }
        Some(compound)
    }

    fn parse_attr(&mut self) -> Option<AttrSel> {
        self.skip_ws();
        let name = self.parse_ident()?.to_ascii_lowercase();
        self.skip_ws();
        let op = match self.peek() {
            Some(']') => {
                self.pos += 1;
                return Some(AttrSel {
                    name,
                    op: None,
                    value: String::new(),
                    case_insensitive: false,
                });
            }
            Some('=') => {
                self.pos += 1;
                AttrOp::Equals
            }
            Some('~') | Some('|') | Some('^') | Some('$') | Some('*') => {
                let ch = self.bump()?;
                if self.bump() != Some('=') {
                    return None;
                }
                match ch {
                    '~' => AttrOp::Includes,
                    '|' => AttrOp::DashMatch,
                    '^' => AttrOp::Prefix,
                    '$' => AttrOp::Suffix,
                    '*' => AttrOp::Substring,
                    _ => return None,
                }
            }
            _ => return None,
        };
        self.skip_ws();
        let value = self.parse_attr_value()?;
        self.skip_ws();
        let mut case_insensitive = false;
        if let Some(ch) = self.peek() {
            if is_ident_start(ch) {
                let flag = self.parse_ident()?;
                if flag.eq_ignore_ascii_case("i") {
                    case_insensitive = true;
                } else if flag.eq_ignore_ascii_case("s") {
                    case_insensitive = false;
                } else {
                    return None;
                }
                self.skip_ws();
            }
        }
        if self.peek() != Some(']') {
            return None;
        }
        self.pos += 1;
        Some(AttrSel {
            name,
            op: Some(op),
            value,
            case_insensitive,
        })
    }

    fn parse_attr_value(&mut self) -> Option<String> {
        match self.peek() {
            Some(q @ ('"' | '\'')) => {
                self.pos += 1;
                let mut out = String::new();
                loop {
                    let ch = self.bump()?;
                    if ch == q {
                        break;
                    }
                    if ch == '\\' {
                        let esc = self.bump()?;
                        match esc {
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'r' => out.push('\r'),
                            other => out.push(other),
                        }
                    } else {
                        out.push(ch);
                    }
                }
                Some(out)
            }
            _ => {
                let mut out = String::new();
                while let Some(ch) = self.peek() {
                    if ch.is_whitespace() || ch == ']' {
                        break;
                    }
                    if ch == '\\' {
                        self.pos += 1;
                        out.push(self.bump()?);
                    } else {
                        out.push(ch);
                        self.pos += 1;
                    }
                }
                if out.is_empty() || out.starts_with('=') {
                    None
                } else {
                    Some(out)
                }
            }
        }
    }

    fn parse_paren_contents(&mut self) -> Option<String> {
        if self.peek() != Some('(') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        let mut depth = 1usize;
        let mut quote: Option<char> = None;
        while let Some(ch) = self.bump() {
            if let Some(q) = quote {
                out.push(ch);
                if ch == '\\' {
                    if let Some(next) = self.bump() {
                        out.push(next);
                    }
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '\\' => {
                    out.push(ch);
                    if let Some(next) = self.bump() {
                        out.push(next);
                    }
                }
                '"' | '\'' => {
                    quote = Some(ch);
                    out.push(ch);
                }
                '(' => {
                    depth += 1;
                    out.push(ch);
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(out);
                    }
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        None
    }

    fn parse_pseudo(&mut self) -> Option<Pseudo> {
        let double_colon = if self.peek() == Some(':') {
            self.pos += 1;
            true
        } else {
            false
        };
        let name = self.parse_ident()?.to_ascii_lowercase();
        let args = if self.peek() == Some('(') {
            Some(self.parse_paren_contents()?)
        } else {
            None
        };
        if double_colon {
            return Some(Pseudo::Unknown);
        }
        if args.is_some()
            && matches!(
                name.as_str(),
                "first-child"
                    | "last-child"
                    | "only-child"
                    | "first-of-type"
                    | "last-of-type"
                    | "only-of-type"
                    | "empty"
                    | "root"
                    | "checked"
                    | "disabled"
                    | "enabled"
                    | "scope"
                    | "hover"
                    | "focus"
                    | "active"
                    | "visited"
                    | "focus-within"
                    | "focus-visible"
            )
        {
            return None;
        }
        match name.as_str() {
            "first-child" => Some(Pseudo::FirstChild),
            "last-child" => Some(Pseudo::LastChild),
            "only-child" => Some(Pseudo::OnlyChild),
            "nth-child" => {
                let arg = args?;
                Some(Pseudo::NthChild(parse_an_plus_b(&arg)?))
            }
            "nth-last-child" => {
                let arg = args?;
                Some(Pseudo::NthLastChild(parse_an_plus_b(&arg)?))
            }
            "first-of-type" => Some(Pseudo::FirstOfType),
            "last-of-type" => Some(Pseudo::LastOfType),
            "only-of-type" => Some(Pseudo::OnlyOfType),
            "nth-of-type" => {
                let arg = args?;
                Some(Pseudo::NthOfType(parse_an_plus_b(&arg)?))
            }
            "nth-last-of-type" => {
                let arg = args?;
                Some(Pseudo::NthLastOfType(parse_an_plus_b(&arg)?))
            }
            "empty" => Some(Pseudo::Empty),
            "root" => Some(Pseudo::Root),
            "checked" if args.is_none() => Some(Pseudo::Checked),
            "disabled" if args.is_none() => Some(Pseudo::Disabled),
            "enabled" if args.is_none() => Some(Pseudo::Enabled),
            "required" if args.is_none() => Some(Pseudo::Required),
            "optional" if args.is_none() => Some(Pseudo::Optional),
            "valid" if args.is_none() => Some(Pseudo::Valid),
            "invalid" if args.is_none() => Some(Pseudo::Invalid),
            "in-range" if args.is_none() => Some(Pseudo::InRange),
            "out-of-range" if args.is_none() => Some(Pseudo::OutOfRange),
            "read-only" if args.is_none() => Some(Pseudo::ReadOnly),
            "read-write" if args.is_none() => Some(Pseudo::ReadWrite),
            "scope" if args.is_none() => Some(Pseudo::Scope),
            "not" => {
                let arg = args?;
                Some(Pseudo::Not(self.parse_nested_list(&arg)?))
            }
            "is" | "where" | "matches" | "any" => {
                let arg = args?;
                Some(Pseudo::Is(self.parse_nested_list(&arg)?))
            }
            "hover" if args.is_none() => Some(Pseudo::Hover),
            "focus" if args.is_none() => Some(Pseudo::Focus),
            "focus-within" if args.is_none() => Some(Pseudo::FocusWithin),
            "focus-visible" if args.is_none() => Some(Pseudo::FocusVisible),
            "active" if args.is_none() => Some(Pseudo::Active),
            "target" if args.is_none() => Some(Pseudo::Target),
            "open" if args.is_none() => Some(Pseudo::Open),
            _ => Some(Pseudo::Unknown),
        }
    }
}

fn parse_selector_list(text: &str) -> Option<Vec<ComplexSelector>> {
    let mut parser = SelParser::new(text);
    let list = parser.parse_selector_list()?;
    parser.skip_ws();
    if !parser.eof() {
        return None;
    }
    Some(list)
}

fn parse_signed_int(s: &str) -> Option<i32> {
    if let Some(rest) = s.strip_prefix('+') {
        rest.parse::<i32>().ok()
    } else {
        s.parse::<i32>().ok()
    }
}

fn parse_an_plus_b(input: &str) -> Option<AnPlusB> {
    let s: String = input
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s == "odd" {
        return Some(AnPlusB { a: 2, b: 1 });
    }
    if s == "even" {
        return Some(AnPlusB { a: 2, b: 0 });
    }
    if let Some(npos) = s.find('n') {
        if s[npos + 1..].contains('n') {
            return None;
        }
        let a_part = &s[..npos];
        let a = match a_part {
            "" | "+" => 1,
            "-" => -1,
            _ => parse_signed_int(a_part)?,
        };
        let rest = &s[npos + 1..];
        let b = if rest.is_empty() {
            0
        } else {
            if !rest.starts_with('+') && !rest.starts_with('-') {
                return None;
            }
            parse_signed_int(rest)?
        };
        Some(AnPlusB { a, b })
    } else {
        let b = parse_signed_int(&s)?;
        Some(AnPlusB { a: 0, b })
    }
}

fn an_plus_b_matches(formula: AnPlusB, index: usize) -> bool {
    let idx = index as i64;
    let a = formula.a as i64;
    let b = formula.b as i64;
    if a == 0 {
        idx == b
    } else {
        let diff = idx - b;
        diff % a == 0 && diff / a >= 0
    }
}

fn attr_matches(dom: &Dom, id: NodeId, sel: &AttrSel) -> bool {
    let Some(actual) = dom.get_attr(id, &sel.name) else {
        return false;
    };
    let Some(op) = sel.op else {
        return true;
    };
    let (actual, expected) = if sel.case_insensitive {
        (actual.to_ascii_lowercase(), sel.value.to_ascii_lowercase())
    } else {
        (actual, sel.value.clone())
    };
    match op {
        AttrOp::Equals => actual == expected,
        AttrOp::Includes => {
            !expected.is_empty()
                && !expected.chars().any(char::is_whitespace)
                && actual.split_whitespace().any(|word| word == expected)
        }
        AttrOp::DashMatch => {
            actual == expected
                || (actual.starts_with(&expected)
                    && actual.as_bytes().get(expected.len()) == Some(&b'-'))
        }
        AttrOp::Prefix => !expected.is_empty() && actual.starts_with(&expected),
        AttrOp::Suffix => !expected.is_empty() && actual.ends_with(&expected),
        AttrOp::Substring => !expected.is_empty() && actual.contains(&expected),
    }
}

fn element_siblings_info(dom: &Dom, id: NodeId) -> (usize, usize) {
    let Some(parent) = dom.parent(id) else {
        return (1, 1);
    };
    let Some(node) = dom.nodes.get(parent) else {
        return (1, 1);
    };
    let mut index = 0usize;
    let mut total = 0usize;
    for &child in &node.children {
        if matches!(
            dom.nodes.get(child).map(|n| &n.kind),
            Some(DomKind::Element { .. })
        ) {
            total += 1;
            if child == id {
                index = total;
            }
        }
    }
    if index == 0 {
        index = 1;
    }
    (index, total)
}

fn element_of_type_info(dom: &Dom, id: NodeId) -> (usize, usize) {
    let tag = dom.tag_name(id);
    let Some(parent) = dom.parent(id) else {
        return (1, 1);
    };
    let Some(node) = dom.nodes.get(parent) else {
        return (1, 1);
    };
    let mut index = 0usize;
    let mut total = 0usize;
    for &child in &node.children {
        if matches!(
            dom.nodes.get(child).map(|n| &n.kind),
            Some(DomKind::Element { tag: t, .. }) if *t == tag
        ) {
            total += 1;
            if child == id {
                index = total;
            }
        }
    }
    if index == 0 {
        index = 1;
    }
    (index, total)
}

/// All preceding element siblings of `id`, in document order. Scanning once
/// keeps adjacent/general sibling combinators linear per candidate instead of
/// rescanning the parent list for every hop.
fn prev_element_siblings(dom: &Dom, id: NodeId) -> Vec<NodeId> {
    let Some(parent) = dom.parent(id) else {
        return Vec::new();
    };
    let Some(node) = dom.nodes.get(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &child in &node.children {
        if child == id {
            return out;
        }
        if matches!(
            dom.nodes.get(child).map(|n| &n.kind),
            Some(DomKind::Element { .. })
        ) {
            out.push(child);
        }
    }
    Vec::new()
}

fn dom_is_read_write(dom: &Dom, id: NodeId) -> bool {
    let tag = dom.tag_name(id);
    let disabled = dom.effective_disabled(id);
    match tag.as_str() {
        "input" => {
            if disabled || dom.get_attr(id, "readonly").is_some() {
                return false;
            }
            let ty = dom.get_attr(id, "type").unwrap_or_default().trim().to_ascii_lowercase();
            matches!(
                ty.as_str(),
                "" | "text"
                    | "search"
                    | "url"
                    | "tel"
                    | "email"
                    | "password"
                    | "number"
                    | "date"
                    | "time"
                    | "datetime-local"
                    | "month"
                    | "week"
            )
        }
        "textarea" => !disabled && dom.get_attr(id, "readonly").is_none(),
        _ => {
            let mut cur = Some(id);
            let mut guard = 0;
            while let Some(node) = cur {
                guard += 1;
                if guard > 2048 {
                    break;
                }
                if let Some(v) = dom.get_attr(node, "contenteditable") {
                    let t = v.trim();
                    return t.is_empty()
                        || t.eq_ignore_ascii_case("true")
                        || t.eq_ignore_ascii_case("plaintext-only");
                }
                cur = dom.parent(node);
            }
            false
        }
    }
}

fn is_form_control(tag: &str) -> bool {
    matches!(
        tag,
        "button" | "input" | "select" | "textarea" | "optgroup" | "option" | "fieldset"
            | "meter" | "progress"
    )
}

fn pseudo_matches(dom: &Dom, id: NodeId, pseudo: &Pseudo, ctx: &MatchContext, depth: usize) -> bool {
    match pseudo {
        Pseudo::Hover => dom.interaction.hovered.is_some_and(|node| dom.contains(id, node)),
        Pseudo::Focus => dom.interaction.focused == Some(id),
        Pseudo::FocusWithin => dom.interaction.focused.is_some_and(|node| dom.contains(id, node)),
        Pseudo::FocusVisible => dom.interaction.focused == Some(id)
            && (!dom.interaction.pointer_focus || foren_core::interaction::accepts_text(
                &dom.tag_name(id), dom.get_attr(id, "type").as_deref())),
        Pseudo::Active => dom.interaction.active.is_some_and(|node| dom.contains(id, node)),
        Pseudo::Target => dom.interaction.target == Some(id),
        Pseudo::Open => matches!(dom.tag_name(id).as_str(), "details" | "dialog")
            && dom.get_attr(id, "open").is_some(),
        Pseudo::FirstChild => element_siblings_info(dom, id).0 == 1,
        Pseudo::LastChild => {
            let (index, total) = element_siblings_info(dom, id);
            index == total
        }
        Pseudo::OnlyChild => element_siblings_info(dom, id).1 == 1,
        Pseudo::NthChild(f) => an_plus_b_matches(*f, element_siblings_info(dom, id).0),
        Pseudo::NthLastChild(f) => {
            let (index, total) = element_siblings_info(dom, id);
            an_plus_b_matches(*f, total.saturating_sub(index) + 1)
        }
        Pseudo::FirstOfType => element_of_type_info(dom, id).0 == 1,
        Pseudo::LastOfType => {
            let (index, total) = element_of_type_info(dom, id);
            index == total
        }
        Pseudo::OnlyOfType => element_of_type_info(dom, id).1 == 1,
        Pseudo::NthOfType(f) => an_plus_b_matches(*f, element_of_type_info(dom, id).0),
        Pseudo::NthLastOfType(f) => {
            let (index, total) = element_of_type_info(dom, id);
            an_plus_b_matches(*f, total.saturating_sub(index) + 1)
        }
        Pseudo::Empty => {
            let Some(node) = dom.nodes.get(id) else {
                return false;
            };
            node.children.iter().all(|&c| match dom.nodes.get(c).map(|n| &n.kind) {
                Some(DomKind::Element { .. }) => false,
                Some(DomKind::Text(t)) => t.is_empty(),
                Some(DomKind::Comment(_)) => true,
                Some(DomKind::Document) | None => false,
            })
        }
        Pseudo::Root => match dom.parent(id) {
            None => true,
            Some(p) => dom.node_type(p) == 9,
        },
        Pseudo::Checked => {
            (dom.tag_name(id) == "input" && dom.get_attr(id, "checked").is_some())
                || (dom.tag_name(id) == "option" && dom.get_attr(id, "selected").is_some())
        }
        Pseudo::Disabled => is_form_control(&dom.tag_name(id)) && dom.effective_disabled(id),
        Pseudo::Enabled => is_form_control(&dom.tag_name(id)) && !dom.effective_disabled(id),
        Pseudo::ReadOnly => !dom_is_read_write(dom, id),
        Pseudo::ReadWrite => dom_is_read_write(dom, id),
        Pseudo::Required | Pseudo::Optional => {
            let Some(el) = dom.validation_element(id) else {
                return false;
            };
            let applicable = foren_core::validation::required_applicable(&el);
            let required = dom.get_attr(id, "required").is_some();
            match pseudo {
                Pseudo::Required => applicable && required,
                _ => applicable && !required,
            }
        }
        Pseudo::Valid | Pseudo::Invalid => {
            let Some(el) = dom.validation_element(id) else {
                return false;
            };
            let vctx = foren_core::validation::ValidationContext {
                disabled: dom.effective_disabled(id),
                radio_group_checked: dom.radio_group_checked(id),
                custom_error: false,
            };
            let result = foren_core::validation::validate_element(&el, &vctx);
            if !result.will_validate {
                false
            } else if matches!(pseudo, Pseudo::Valid) {
                result.validity.valid()
            } else {
                !result.validity.valid()
            }
        }
        Pseudo::InRange | Pseudo::OutOfRange => {
            let Some(el) = dom.validation_element(id) else {
                return false;
            };
            let state = foren_core::validation::range_state(&el);
            if !state.has_limits {
                false
            } else if matches!(pseudo, Pseudo::InRange) {
                state.in_range
            } else {
                state.out_of_range
            }
        }
        Pseudo::Scope => id == ctx.scope_root,
        Pseudo::Not(list) => !list
            .iter()
            .any(|sel| matches_complex(dom, id, sel, ctx, depth + 1)),
        Pseudo::Is(list) => list
            .iter()
            .any(|sel| matches_complex(dom, id, sel, ctx, depth + 1)),
        Pseudo::Unknown => false,
    }
}

fn compound_matches(dom: &Dom, id: NodeId, compound: &CompoundSel, ctx: &MatchContext, depth: usize) -> bool {
    let Some(node) = dom.nodes.get(id) else {
        return false;
    };
    let DomKind::Element { tag, attrs } = &node.kind else {
        return false;
    };
    if let Some(want_tag) = &compound.tag {
        if want_tag != "*" && tag != want_tag {
            return false;
        }
    }
    if !compound.ids.is_empty() {
        let actual = attrs
            .iter()
            .find(|(k, _)| k == "id")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        for want_id in &compound.ids {
            if actual != want_id {
                return false;
            }
        }
    }
    if !compound.classes.is_empty() {
        let classes = attrs
            .iter()
            .find(|(k, _)| k == "class")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        let words: Vec<&str> = classes.split_whitespace().collect();
        for wanted in &compound.classes {
            if !words.iter().any(|c| c == wanted) {
                return false;
            }
        }
    }
    for attr in &compound.attrs {
        if !attr_matches(dom, id, attr) {
            return false;
        }
    }
    for pseudo in &compound.pseudos {
        if !pseudo_matches(dom, id, pseudo, ctx, depth) {
            return false;
        }
    }
    true
}

fn matches_complex(
    dom: &Dom,
    el: NodeId,
    selector: &ComplexSelector,
    ctx: &MatchContext,
    depth: usize,
) -> bool {
    if depth > 128 || selector.parts.is_empty() {
        return false;
    }
    matches_complex_at(dom, el, selector, selector.parts.len() - 1, ctx, depth)
}

fn matches_complex_at(
    dom: &Dom,
    el: NodeId,
    selector: &ComplexSelector,
    idx: usize,
    ctx: &MatchContext,
    depth: usize,
) -> bool {
    if depth > 128 {
        return false;
    }
    if !compound_matches(dom, el, &selector.parts[idx], ctx, depth) {
        return false;
    }
    if idx == 0 {
        return true;
    }
    let comb = selector.combinators[idx - 1];
    match comb {
        Combinator::Child => {
            if let Some(parent) = dom.parent(el) {
                matches_complex_at(dom, parent, selector, idx - 1, ctx, depth + 1)
            } else {
                false
            }
        }
        Combinator::Descendant => {
            let mut cur = dom.parent(el);
            let mut guard = 0usize;
            while let Some(parent) = cur {
                if matches_complex_at(dom, parent, selector, idx - 1, ctx, depth + 1) {
                    return true;
                }
                guard += 1;
                if guard > 4096 {
                    break;
                }
                cur = dom.parent(parent);
            }
            false
        }
        Combinator::Adjacent => {
            let prevs = prev_element_siblings(dom, el);
            match prevs.last() {
                Some(&prev) => matches_complex_at(dom, prev, selector, idx - 1, ctx, depth + 1),
                None => false,
            }
        }
        Combinator::General => {
            let prevs = prev_element_siblings(dom, el);
            prevs
                .iter()
                .rev()
                .any(|&prev| matches_complex_at(dom, prev, selector, idx - 1, ctx, depth + 1))
        }
    }
}

fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta"
            | "param" | "source" | "track" | "wbr"
    )
}

fn is_boolean_attr(name: &str) -> bool {
    matches!(
        name,
        "hidden" | "disabled" | "checked" | "selected" | "readonly" | "multiple" | "async" | "defer"
    )
}

fn escape_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_disclosures_can_be_read_cloned_and_serialized_on_the_worker_stack() {
        let markup = format!(
            "<details><summary>Test</summary>{}A&amp;B<!--omitted--><br>\
             <script>1 < 2 && 2 > 1</script>{}Tail</details>",
            "<span>".repeat(12000), "</span>".repeat(12000)
        );
        let mut dom = Dom::from_html(&markup);
        let id = dom.find_first_tag("details").unwrap();
        let copy = dom.clone_node(id, true);
        assert_eq!(dom.parent(copy), None);
        assert_eq!(dom.text_content(copy), "TestA&B1 < 2 && 2 > 1Tail");
        assert_eq!(dom.outer_html(copy), markup);
        assert_eq!(dom.serialize(), markup);
        assert_eq!(dom.inner_html(id), dom.inner_html(copy));
    }

    #[test]
    fn title_assignment_creates_missing_head_title_and_preserves_svg_title() {
        let mut dom = Dom::from_html("<html><body><svg><title>Icon</title></svg></body></html>");
        dom.set_title("First");
        dom.set_title("Second");
        assert_eq!(dom.title().as_deref(), Some("Second"));
        assert!(dom
            .serialize()
            .contains("<head><title>Second</title></head>"));
        assert!(dom.serialize().contains("<svg><title>Icon</title></svg>"));
    }

    #[test]
    fn render_state_survives_observer_drains_and_skips_noop_updates() {
        let mut dom = Dom::from_html("<input value='a'>");
        let input = dom.find_first_tag("input").unwrap();
        assert!(dom.needs_render());
        dom.mark_rendered();
        dom.set_attr(input, "value", "a");
        assert!(!dom.needs_render());
        dom.set_attr(input, "value", "b");
        assert!(!dom.take_mutations().is_empty());
        assert!(dom.needs_render());
        dom.mark_rendered();
        dom.set_inner_html(0, "<p>changed</p>");
        dom.clear_mutations();
        assert!(dom.needs_render());
    }

    #[test]
    fn builds_mutates_and_serializes_dom() {
        let mut dom = Dom::from_html(
            "<html><head><title>Old</title></head><body><div id='status' class='status'><span class='dot'></span><span class='label'>connecting</span></div></body></html>",
        );
        let label = dom.query_selector(0, ".status .label").expect("label");
        assert_eq!(dom.text_content(label), "connecting");
        dom.set_text_content(label, "up");
        let status = dom.get_element_by_id("status").unwrap();
        let dot = dom.query_selector(status, ".dot").unwrap();
        dom.set_attr(dot, "class", "dot down");
        assert!(dom.query_selector(status, ".dot.down").is_some());
        let p = dom.create_element("p");
        dom.set_inner_html(p, "Hello <b>world</b>");
        let body = dom.body().unwrap();
        dom.append_child(body, p);
        let html = dom.serialize();
        assert!(html.contains("<span class=\"dot down\"></span>"));
        assert!(html.contains("<span class=\"label\">up</span>"));
        assert!(html.contains("<p>Hello <b>world</b></p>"));
        dom.set_title("New Title");
        assert_eq!(dom.title().as_deref(), Some("New Title"));
    }

    #[test]
    fn style_attribute_edits() {
        let mut dom = Dom::from_html("<div id='box' style='color: red; width: 10px'>x</div>");
        let id = dom.get_element_by_id("box").unwrap();
        dom.style_set(id, "width", "20px");
        dom.style_set(id, "opacity", "0.5");
        assert_eq!(dom.style_get(id, "width"), "20px");
        assert_eq!(
            dom.get_attr(id, "style").as_deref(),
            Some("color: red; width: 20px; opacity: 0.5;")
        );
        dom.style_remove(id, "color");
        assert_eq!(
            dom.get_attr(id, "style").as_deref(),
            Some("width: 20px; opacity: 0.5;")
        );
    }

    #[test]
    fn query_selector_supports_ids_classes_and_descendants() {
        let dom = Dom::from_html(
            "<body><div class='clock secondary'><div class='unit'><span id='n1' class='num'>1</span></div><div class='unit'><span id='n2' class='num'>2</span></div></div></body>",
        );
        let units = dom.query_selector_all(0, ".clock.secondary .unit");
        assert_eq!(units.len(), 2);
        let secondary_nums = dom.query_selector_all(0, ".clock.secondary .num");
        assert_eq!(secondary_nums.len(), 2);
        let n2 = dom.query_selector(0, "#n2").unwrap();
        assert_eq!(dom.text_content(n2), "2");
        assert!(dom.query_selector(0, "div.missing").is_none());
    }

    #[test]
    fn text_and_innerhtml_setters() {
        let mut dom = Dom::from_html(
            "<body><div id='a'>old <em>stuff</em></div><div id='b'></div></body>",
        );
        let a = dom.get_element_by_id("a").unwrap();
        dom.set_text_content(a, "plain");
        assert_eq!(dom.inner_html(a), "plain");
        assert_eq!(dom.text_content(a), "plain");
        let b = dom.get_element_by_id("b").unwrap();
        dom.set_inner_html(b, "<span>x</span> tail");
        assert_eq!(dom.text_content(b), "x tail");
        let span = dom.query_selector(b, "span").unwrap();
        dom.remove_node(span);
        assert_eq!(dom.text_content(b), " tail");
    }

    #[test]
    fn preserves_comments_and_uppercase_tags() {
        let dom = Dom::from_html(
            "<DIV ID='X' CLASS='A'>Hi<!-- note --><BR>There<IMG SRC='/a.png'>after</DIV>",
        );
        let div = dom.get_element_by_id("X").expect("uppercase attrs");
        assert_eq!(dom.tag_name(div), "div");
        assert_eq!(dom.text_content(div), "HiThereafter");
        let html = dom.serialize();
        assert!(html.contains("<!-- note -->"), "{html}");
        // Void elements must not swallow the following sibling / text.
        assert!(html.contains("<br>There<img src=\"/a.png\">after"), "{html}");
        let kinds: Vec<u32> = dom.children(div).iter().map(|&id| dom.node_type(id)).collect();
        assert!(kinds.contains(&8), "comment node retained: {kinds:?}");
    }

    #[test]
    fn void_elements_and_escaping_roundtrip() {
        let dom = Dom::from_html(
            "<p id='p'>a &amp; b &lt; c &nbsp; \"q\"<br><input disabled></p><hr>",
        );
        let p = dom.get_element_by_id("p").unwrap();
        assert_eq!(dom.text_content(p), "a & b < c \u{a0} \"q\"");
        let html = dom.serialize();
        assert!(html.contains("a &amp; b &lt; c &nbsp; \"q\""), "{html}");
        assert!(html.contains("<br><input disabled></p><hr>"), "{html}");
        assert!(!html.contains("</br>") && !html.contains("</input>") && !html.contains("</hr>"));
        assert!(html.ends_with("</p><hr>"), "{html}");
    }

    #[test]
    fn script_and_style_raw_serialization() {
        let mut dom = Dom::from_html("<script id='s'>if (a < b) { x = '<div>'; }</script><style id='st'>a > b { content: '<&'; }</style>");
        let s = dom.get_element_by_id("s").unwrap();
        assert_eq!(dom.text_content(s), "if (a < b) { x = '<div>'; }");
        let html = dom.serialize();
        assert!(html.contains("if (a < b) { x = '<div>'; }"), "{html}");
        assert!(html.contains("a > b { content: '<&'; }"), "{html}");
        assert!(!html.contains("&lt;div"), "{html}");
        // innerHTML getter on script returns raw-ish text (no escaping inside script).
        dom.set_inner_html(s, "var q = '<b>' + 1;");
        assert_eq!(dom.text_content(s), "var q = '<b>' + 1;");
        assert_eq!(dom.inner_html(s), "var q = '<b>' + 1;");
        assert!(dom.serialize().contains("var q = '<b>' + 1;"));
    }

    #[test]
    fn outer_html_and_insert_adjacent() {
        let mut dom = Dom::from_html("<div id='a'><b>1</b></div>");
        let a = dom.get_element_by_id("a").unwrap();
        assert_eq!(dom.outer_html(a), "<div id=\"a\"><b>1</b></div>");
        dom.insert_adjacent_html(a, "afterbegin", "<i>x</i>");
        dom.insert_adjacent_html(a, "beforeend", "<u>y</u>");
        dom.insert_adjacent_html(a, "beforebegin", "<p>pre</p>");
        dom.insert_adjacent_html(a, "afterend", "<p>post</p>");
        let html = dom.serialize();
        assert_eq!(
            html,
            "<p>pre</p><div id=\"a\"><i>x</i><b>1</b><u>y</u></div><p>post</p>"
        );
        dom.set_outer_html(a, "<section id='b'>new</section>");
        let html = dom.serialize();
        assert!(html.contains("<section id=\"b\">new</section>"), "{html}");
        assert!(!html.contains("id=\"a\""), "{html}");
    }

    #[test]
    fn fragment_and_move_semantics() {
        let mut dom = Dom::from_html("<div id='p'></div><div id='q'><span id='s'>x</span></div>");
        let p = dom.get_element_by_id("p").unwrap();
        let q = dom.get_element_by_id("q").unwrap();
        let frag = dom.parse_fragment("<b>a</b><i>b</i>");
        assert_eq!(dom.node_type(frag), 11);
        dom.append_child(p, frag);
        assert!(dom.children(frag).is_empty(), "fragment emptied");
        assert_eq!(dom.inner_html(p), "<b>a</b><i>b</i>");
        // Moving an already-attached node must not duplicate it.
        let s = dom.get_element_by_id("s").unwrap();
        dom.append_child(p, s);
        assert_eq!(dom.children(q).len(), 0);
        assert_eq!(dom.children(p).len(), 3);
        assert_eq!(dom.serialize().matches("id=\"s\"").count(), 1);
        // Deep clone copies attributes and children; shallow does not.
        let deep = dom.clone_node(p, true);
        assert!(dom.inner_html(deep).contains("<b>a</b>"));
        let shallow = dom.clone_node(p, false);
        assert_eq!(dom.children(shallow).len(), 0);
        assert_eq!(dom.get_attr(shallow, "id").as_deref(), Some("p"));
        // Missing removeChild is graceful.
        dom.remove_child(p, 9999);
        dom.remove_child(p, q);
        assert_eq!(dom.children(p).len(), 3);
    }

    #[test]
    fn ensure_body_wraps_fragment_document() {
        let mut dom = Dom::from_html("<div id='x'>hello</div>");
        assert!(dom.body().is_none());
        let body = dom.ensure_body();
        assert_eq!(dom.tag_name(body), "body");
        assert!(dom.head().is_some());
        assert!(dom.doc_element().is_some());
        let html = dom.serialize();
        assert!(html.contains("<head></head><body><div id=\"x\">hello</div></body>"), "{html}");
        let body2 = dom.ensure_body();
        assert_eq!(body, body2, "ensure_body is idempotent");
    }

    #[test]
    fn matches_helper_works_on_detached_nodes() {
        let mut dom = Dom::from_html("<body><div id='outer' class='a b'><span id='inner'>x</span></div></body>");
        let outer = dom.get_element_by_id("outer").unwrap();
        let inner = dom.get_element_by_id("inner").unwrap();
        assert!(dom.matches(outer, "div.a.b"));
        assert!(dom.matches(inner, ".a span"));
        assert!(!dom.matches(inner, "div"));
        dom.remove_node(outer);
        assert!(dom.matches(inner, "span"));
        assert!(dom.contains(outer, inner));
        assert!(!dom.contains(inner, outer));
    }

    fn ids_for(dom: &Dom, selector: &str) -> Vec<String> {
        dom.query_selector_all(0, selector)
            .into_iter()
            .filter_map(|id| dom.get_attr(id, "id"))
            .collect()
    }

    #[test]
    fn selector_compounds_and_attribute_ops() {
        let dom = Dom::from_html(
            r#"<div id="main" class="box active" data-role="dialog">
                <a id="a1" class="btn" href="https://example.com/Path" title="Hello World" lang="en-US" data-tags="one two" data-code="abc123">One</a>
                <a id="a2" class="btn primary" href="/local" title="hello" lang="en" data-tags="two">Two</a>
                <a id="a3" href="/plain">Three</a>
                <a id="a4" class="btn" data-q='say "hi"' data-list="a,b">Four</a>
                <input id="i1" type="text" disabled>
                <input id="i2" type="checkbox" checked>
                <input id="i3" type="hidden">
                <button id="b1" disabled>B1</button>
                <button id="b2">B2</button>
                <span id="s1" class="a b"></span>
                <select id="sel"><option id="o1" value="1">1</option><option id="o2" value="2" selected>2</option></select>
            </div>"#,
        );
        let expect = |selector: &str, want: &[&str]| {
            let got = ids_for(&dom, selector);
            let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            assert_eq!(got, want, "selector: {selector}");
        };
        // attribute presence / operators / quoting / flags
        expect("[href]", &["a1", "a2", "a3"]);
        expect(r#"a[href="https://example.com/Path"]"#, &["a1"]);
        expect(r#"[ href = "/local" ]"#, &["a2"]);
        expect("#main > a:FIRST-CHILD", &["a1"]);
        expect("[title='Hello World']", &["a1"]);
        expect("[type=text]", &["i1"]);
        expect("[title=hello]", &["a2"]);
        expect("[title=hello i]", &["a2"]);
        expect("[title^=hello i]", &["a1", "a2"]);
        expect(r#"[title="Hello World" s]"#, &["a1"]);
        expect("[HREF^='/']", &["a2", "a3"]);
        expect("[lang|=en]", &["a1", "a2"]);
        expect("[data-tags~=two]", &["a1", "a2"]);
        expect("[data-tags~=on]", &[]);
        expect(r#"[href^="https://"]"#, &["a1"]);
        expect(r#"[href$=".com/Path"]"#, &["a1"]);
        expect(r#"[href*="example"]"#, &["a1"]);
        expect(r#"[data-code^="abc"]"#, &["a1"]);
        expect(r#"[data-code$="123"]"#, &["a1"]);
        expect(r#"[data-code*="c1"]"#, &["a1"]);
        expect(r#"[data-q="say \"hi\""]"#, &["a4"]);
        expect(r#"[data-list="a,b"]"#, &["a4"]);
        // compound selectors in any order; tag/id/class case sensitivity
        expect("a.btn[href][data-tags~=two]", &["a1", "a2"]);
        expect("a#a2.btn.primary", &["a2"]);
        expect(".btn#a4[data-list]", &["a4"]);
        expect("A.btn", &["a1", "a2", "a4"]);
        expect("A.BTN", &[]);
        expect("#A1", &[]);
        expect(".BTN", &[]);
        expect("#main.box.active[data-role=dialog] > span.a.b", &["s1"]);
        expect(r#"input[type="checkbox"]:checked"#, &["i2"]);
        expect("option:checked", &["o2"]);
        expect("a:not(.btn)", &["a3"]);
        expect("a:not(.btn, .primary)", &["a3"]);
        expect(r#"input:not([type="hidden"])"#, &["i1", "i2"]);
        // pseudo classes
        expect("input:disabled", &["i1"]);
        expect("button:disabled", &["b1"]);
        expect("input:enabled", &["i2", "i3"]);
        expect("button:enabled", &["b2"]);
        expect("div:enabled", &[]);
        expect("#main a:is(.btn, #a3)", &["a1", "a2", "a3", "a4"]);
        expect("#main :where(button, input)", &["i1", "i2", "i3", "b1", "b2"]);
        expect("input:is([type=checkbox], button[disabled])", &["i2"]);
        expect("a:hover", &[]);
        expect("a:focus", &[]);
        expect("a:active", &[]);
        expect("a:made-up-pseudo", &[]);
        expect("a:made-up-pseudo(foo)", &[]);
        expect("a:hover, a#a3", &["a3"]);
    }

    #[test]
    fn selector_combinators_and_lists() {
        let dom = Dom::from_html(
            r#"<html><body>
                <div id="nav"><ul class="menu">
                    <li id="li1" class="item">A<span id="one">1</span></li>
                    <li id="li2" class="item active">B</li>
                    <li id="li3" class="item">C</li>
                </ul></div>
                <div id="after">
                    <span id="x">X</span><p id="p1">P1</p><p id="p2">P2</p><span id="y">Y</span>
                </div>
                <div id="outer"><div id="inner"><p id="deep">D</p></div></div>
            </body></html>"#,
        );
        let expect = |selector: &str, want: &[&str]| {
            let got = ids_for(&dom, selector);
            let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            assert_eq!(got, want, "selector: {selector}");
        };
        expect(".menu .item", &["li1", "li2", "li3"]);
        expect(".menu > li", &["li1", "li2", "li3"]);
        expect(".menu > span", &[]);
        expect("li > span", &["one"]);
        expect("li + li", &["li2", "li3"]);
        expect(".menu > li + li + li", &["li3"]);
        expect("li.active + li", &["li3"]);
        expect("span ~ p", &["p1", "p2"]);
        expect("p ~ span", &["y"]);
        expect("#x + p", &["p1"]);
        expect("#x + #y", &[]);
        expect("p, span", &["one", "x", "p1", "p2", "y", "deep"]);
        expect("div>ul>li", &["li1", "li2", "li3"]);
        expect("div  >  ul\t> li", &["li1", "li2", "li3"]);
        expect("ul.menu > li.item:nth-child(2)", &["li2"]);
        expect("#nav > ul > li:nth-child(2n+1)", &["li1", "li3"]);
        expect("#outer div > p", &["deep"]);
        expect("#outer > div > p", &["deep"]);
        expect("#outer > p", &[]);
        expect("#nav > ul > li:not(.active) + li.active", &["li2"]);
        expect("li:not(.active) + li", &["li2"]);
        expect("ul.menu > li:nth-child(odd):not(.active)", &["li1", "li3"]);
        expect("li:not(.menu > li.active)", &["li1", "li3"]);
        expect("#after :is(p, span):first-of-type", &["x", "p1"]);
        expect("#after :where(span, p[id=p2])", &["x", "p2", "y"]);
    }

    #[test]
    fn selector_structural_pseudos() {
        let dom = Dom::from_html(
            r#"<html><body>
                <ul id="list">
                    <li id="l1">1</li><li id="l2">2</li><li id="l3">3</li><li id="l4">4</li><li id="l5">5</li>
                </ul>
                <div id="mix"><h1 id="h1">H</h1><p id="p1">P</p><p id="p2">P</p><span id="sp1">S</span><p id="p3">P</p></div>
                <div id="single"><b id="only">x</b></div>
                <div id="empty1"></div><div id="empty2"> </div><div id="empty3"><!-- c --></div><div id="empty4"><span></span></div>
            </body></html>"#,
        );
        let expect = |selector: &str, want: &[&str]| {
            let got = ids_for(&dom, selector);
            let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            assert_eq!(got, want, "selector: {selector}");
        };
        expect("#list > li:first-child", &["l1"]);
        expect("#list > li:last-child", &["l5"]);
        expect("#list > li:only-child", &[]);
        expect("#single > b:only-child", &["only"]);
        expect("#list > li:nth-child(odd)", &["l1", "l3", "l5"]);
        expect("#list > li:nth-child(even)", &["l2", "l4"]);
        expect("#list > li:nth-child(2n+1)", &["l1", "l3", "l5"]);
        expect("#list > li:nth-child( 2n + 1 )", &["l1", "l3", "l5"]);
        expect("#list > li:nth-child(2n-1)", &["l1", "l3", "l5"]);
        expect("#list > li:nth-child(3n)", &["l3"]);
        expect("#list > li:nth-child(n+3)", &["l3", "l4", "l5"]);
        expect("#list > li:nth-child(-n+2)", &["l1", "l2"]);
        expect("#list > li:nth-child(n)", &["l1", "l2", "l3", "l4", "l5"]);
        expect("#list > li:nth-child(0n+2)", &["l2"]);
        expect("#list > li:nth-child(3)", &["l3"]);
        expect("#list > li:nth-child(0)", &[]);
        expect("#list > li:nth-child(+2n+1)", &["l1", "l3", "l5"]);
        expect("#list > li:nth-last-child(1)", &["l5"]);
        expect("#list > li:nth-last-child(2n)", &["l2", "l4"]);
        expect("#list > li:nth-last-child(odd)", &["l1", "l3", "l5"]);
        // of-type
        expect("#mix > :first-of-type", &["h1", "p1", "sp1"]);
        expect("#mix > p:first-of-type", &["p1"]);
        expect("#mix > p:last-of-type", &["p3"]);
        expect("#mix > p:nth-of-type(2)", &["p2"]);
        expect("#mix > p:nth-last-of-type(2)", &["p2"]);
        expect("#mix > :only-of-type", &["h1", "sp1"]);
        expect("#mix > p:only-of-type", &[]);
        expect("#single > b:only-of-type", &["only"]);
        // empty / root
        expect("div:empty", &["empty1", "empty3"]);
        let root = dom.query_selector(0, ":root").unwrap();
        assert_eq!(dom.tag_name(root), "html");
        assert_eq!(dom.query_selector(0, "html:root"), Some(root));
        assert!(dom.query_selector(0, "body:root").is_none());
        assert!(dom.matches(root, "html:root"));
        assert!(dom.query_selector(0, ":root > body").is_some());
        // misses / unknown
        expect(":hover", &[]);
        expect("div:not(:first-child)", &["mix", "single", "empty1", "empty2", "empty3", "empty4"]);
        assert!(dom.query_selector_all(0, "div:first-child").is_empty());
    }

    #[test]
    fn selector_malformed_and_scoping() {
        let dom = Dom::from_html(
            r##"<body><div id="main"><div id="inner"><span id="s1" class="x">a</span></div><a id="a1" href="#">b</a></div></body>"##,
        );
        let malformed = [
            "", "   ", ",", "div,", ",div", "div >", "> div", "div +", "div ~", "div > > span",
            "[attr", "[attr=]", "[attr='unterminated]", "[attr=value extra]", "[=foo]",
            "div::", "div..x", "##", "div*", ":not(", ":not()", ":not(.x", ":nth-child()",
            ":nth-child(foo)", ":nth-child(2n+)", ":first-child()", "a:not(.x", "a >> b",
            ":not(.a,)", ":foo(", "a:is()", "div[attr=\"x", "a[href==x]", "div:first-child(2)",
        ];
        for sel in malformed {
            assert!(dom.query_selector(0, sel).is_none(), "malformed matched: {sel:?}");
            assert!(dom.query_selector_all(0, sel).is_empty(), "malformed matched: {sel:?}");
            assert!(!dom.matches(dom.get_element_by_id("main").unwrap(), sel), "malformed matches: {sel:?}");
        }
        // root scoping: root itself excluded, descendants included
        let main = dom.get_element_by_id("main").unwrap();
        let scoped = dom.query_selector_all(main, "div");
        assert_eq!(scoped, vec![dom.get_element_by_id("inner").unwrap()]);
        assert!(dom.query_selector_all(main, "#main").is_empty());
        let scope_children: Vec<String> = dom
            .query_selector_all(main, ":scope > *")
            .into_iter()
            .filter_map(|id| dom.get_attr(id, "id"))
            .collect();
        assert_eq!(scope_children, vec!["inner".to_string(), "a1".to_string()]);
        assert!(dom.matches(main, ":scope"));
        assert_eq!(dom.query_selector(0, "div#main > div#inner > span.x").unwrap(), dom.get_element_by_id("s1").unwrap());
        // document order across comma list
        let list: Vec<String> = dom
            .query_selector_all(0, "#a1, #s1, #inner")
            .into_iter()
            .filter_map(|id| dom.get_attr(id, "id"))
            .collect();
        assert_eq!(list, vec!["inner".to_string(), "s1".to_string(), "a1".to_string()]);
    }
}
