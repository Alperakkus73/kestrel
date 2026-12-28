//! Flat Arena-allocated DOM (`ArenaDom`) with direct `html5ever::interface::TreeSink`
//! implementation (`Html5TreeSink`).
//!
//! Instead of heap-scattered `Rc<RefCell<Node>>` pointer webs, every DOM node lives
//! contiguously inside `Vec<DomNode>` indexed by compact `NodeId(u32)` handles with
//! intrusive doubly-linked tree indices (`parent`, `first_child`, `last_child`,
//! `prev_sibling`, `next_sibling`). This yields ~4x lower per-node memory footprint,
//! strong CPU cache locality, and O(1) bulk reclamation on tab navigation.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::mem::size_of;

use ahash::AHashMap;
use html5ever::interface::tree_builder::{
    ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink,
};
use html5ever::{parse_document, parse_fragment, Attribute, LocalName, Namespace, ParseOpts, QualName};
use markup5ever::{local_name, namespace_url, ns};
use tendril::{StrTendril, TendrilSink};
use url::Url;

use crate::css::{matches_selector_list, parse_selector_list};

/// Sentinel value representing an absent [`NodeId`] in intrusive arena links.
const NO_NODE: u32 = u32::MAX;

/// Bitflag: element is a MathML `annotation-xml` HTML integration point.
const FLAG_MATHML_INTEGRATION: u16 = 1 << 0;
/// Bitflag: `<script>` element already marked as started by the parser.
const FLAG_SCRIPT_ALREADY_STARTED: u16 = 1 << 1;
/// Bitflag: element has at least one JS `"click"` listener attached.
const FLAG_HAS_CLICK_LISTENER: u16 = 1 << 2;

/// Compact 32-bit handle referencing a node inside an [`ArenaDom`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    #[inline]
    const fn from_raw(raw: u32) -> Option<Self> {
        if raw == NO_NODE {
            None
        } else {
            Some(Self(raw))
        }
    }

    #[inline]
    const fn to_raw(opt: Option<Self>) -> u32 {
        match opt {
            Some(id) => id.0,
            None => NO_NODE,
        }
    }
}

/// Compact attribute pair stored inline in an element's attribute vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomAttr {
    pub name: LocalName,
    pub value: String,
}

/// Element payload stored inline inside [`NodeKind::Element`].
#[derive(Debug, Clone)]
pub struct ElementData {
    pub tag: LocalName,
    pub ns: Namespace,
    pub attrs: Vec<DomAttr>,
}

impl ElementData {
    #[inline]
    pub fn tag_name(&self) -> &str {
        self.tag.as_ref()
    }

    #[inline]
    pub fn get_attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.name.as_ref().eq_ignore_ascii_case(name))
            .map(|a| a.value.as_str())
    }

    pub fn set_attr(&mut self, name: &str, value: String) {
        let lower = name.to_ascii_lowercase();
        if let Some(existing) = self.attrs.iter_mut().find(|a| a.name.as_ref() == lower) {
            existing.value = value;
        } else {
            self.attrs.push(DomAttr {
                name: LocalName::from(lower),
                value,
            });
        }
    }

    pub fn remove_attr(&mut self, name: &str) -> bool {
        let before = self.attrs.len();
        self.attrs
            .retain(|a| !a.name.as_ref().eq_ignore_ascii_case(name));
        self.attrs.len() != before
    }

    #[inline]
    pub fn has_class(&self, class_name: &str) -> bool {
        self.get_attr("class")
            .is_some_and(|classes| classes.split_ascii_whitespace().any(|c| c == class_name))
    }

    #[inline]
    pub fn id(&self) -> Option<&str> {
        self.get_attr("id")
    }
}

/// Discriminated node payload inside [`DomNode`].
#[derive(Debug, Clone)]
pub enum NodeKind {
    Document,
    DocumentFragment,
    Doctype,
    Element(ElementData),
    Text(String),
    Comment(String),
}

/// Compact, cache-friendly DOM node stored contiguously inside [`ArenaDom`].
///
/// Intrusive 32-bit arena links avoid per-node `Vec<NodeId>` heap allocations and
/// eliminate reference-counting traffic.
#[derive(Debug, Clone)]
pub struct DomNode {
    parent: u32,
    first_child: u32,
    last_child: u32,
    prev_sibling: u32,
    next_sibling: u32,
    flags: u16,
    pub kind: NodeKind,
}

impl DomNode {
    #[inline]
    fn new(kind: NodeKind, flags: u16) -> Self {
        Self {
            parent: NO_NODE,
            first_child: NO_NODE,
            last_child: NO_NODE,
            prev_sibling: NO_NODE,
            next_sibling: NO_NODE,
            flags,
            kind,
        }
    }

    #[inline]
    pub const fn parent(&self) -> Option<NodeId> {
        NodeId::from_raw(self.parent)
    }

    #[inline]
    pub const fn first_child(&self) -> Option<NodeId> {
        NodeId::from_raw(self.first_child)
    }

    #[inline]
    pub const fn last_child(&self) -> Option<NodeId> {
        NodeId::from_raw(self.last_child)
    }

    #[inline]
    pub const fn prev_sibling(&self) -> Option<NodeId> {
        NodeId::from_raw(self.prev_sibling)
    }

    #[inline]
    pub const fn next_sibling(&self) -> Option<NodeId> {
        NodeId::from_raw(self.next_sibling)
    }

    #[inline]
    pub fn as_element(&self) -> Option<&ElementData> {
        match &self.kind {
            NodeKind::Element(e) => Some(e),
            _ => None,
        }
    }

    #[inline]
    pub fn as_element_mut(&mut self) -> Option<&mut ElementData> {
        match &mut self.kind {
            NodeKind::Element(e) => Some(e),
            _ => None,
        }
    }

    #[inline]
    pub fn as_text(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Text(t) => Some(t.as_str()),
            _ => None,
        }
    }

    #[inline]
    pub fn has_click_listener(&self) -> bool {
        (self.flags & FLAG_HAS_CLICK_LISTENER) != 0
    }
}

/// Extracted stylesheet entries discovered in document order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedStylesheets {
    /// Inline `<style>` text blocks in document order.
    pub inline_blocks: Vec<String>,
    /// External `<link rel="stylesheet" href="...">` URLs (raw `href` values).
    pub external_links: Vec<String>,
}

/// Extracted `<script>` entry in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractedScript {
    Inline(String),
    External {
        src: String,
        defer: bool,
        async_flag: bool,
    },
}

/// Extracted `<script>` entry annotated with whether `type="module"` was specified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedScriptEntry {
    pub script: ExtractedScript,
    pub is_module: bool,
}

/// Extracted `<img>` metadata from the DOM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedImage {
    pub node_id: NodeId,
    pub src: String,
    pub alt: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Doctype metadata captured during HTML5 parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctypeInfo {
    pub name: String,
    pub public_id: String,
    pub system_id: String,
}

/// Contiguous arena-allocated DOM tree.
#[derive(Debug, Clone)]
pub struct ArenaDom {
    nodes: Vec<DomNode>,
    id_index: AHashMap<String, NodeId>,
    template_contents: AHashMap<u32, NodeId>,
    pub doctype: Option<DoctypeInfo>,
    pub quirks_mode: QuirksMode,
    pub parse_error_count: u32,
}

impl Default for ArenaDom {
    fn default() -> Self {
        Self::new()
    }
}

impl ArenaDom {
    /// Creates an empty DOM containing only the root `Document` node (`NodeId(0)`).
    pub fn new() -> Self {
        let mut nodes = Vec::with_capacity(64);
        nodes.push(DomNode::new(NodeKind::Document, 0));
        Self {
            nodes,
            id_index: AHashMap::new(),
            template_contents: AHashMap::new(),
            doctype: None,
            quirks_mode: QuirksMode::NoQuirks,
            parse_error_count: 0,
        }
    }

    /// Parses an HTML5 document directly into a flat [`ArenaDom`] using `html5ever`,
    /// automatically shrinking arena and string capacities to eliminate 2x growth slack.
    pub fn parse_html(html: &str) -> Self {
        let sink = Html5TreeSink::new();
        let mut dom = parse_document(sink, ParseOpts::default())
            .from_utf8()
            .one(html.as_bytes());
        dom.shrink_to_fit();
        dom
    }

    /// Parses an HTML fragment in the context of `parent` and replaces `parent`'s children.
    pub fn set_inner_html(&mut self, parent: NodeId, html: &str) {
        self.clear_children(parent);
        if html.is_empty() {
            return;
        }
        let context_name = match self.get(parent).and_then(|n| n.as_element()) {
            Some(el) => QualName::new(None, el.ns.clone(), el.tag.clone()),
            None => QualName::new(None, ns!(html), local_name!("div")),
        };

        let sink = Html5TreeSink::new();
        let frag_dom = parse_fragment(sink, ParseOpts::default(), context_name, Vec::new())
            .from_utf8()
            .one(html.as_bytes());

        // `html5ever::parse_fragment` places parsed nodes under Document -> <html>.
        let root_children_parent = frag_dom
            .first_child_element_matching(frag_dom.document(), "html")
            .unwrap_or_else(|| frag_dom.document());

        let mut child = frag_dom.node(root_children_parent).first_child();
        while let Some(c) = child {
            let next = frag_dom.node(c).next_sibling();
            self.import_subtree(&frag_dom, c, parent);
            child = next;
        }
    }

    fn import_subtree(&mut self, src: &ArenaDom, src_id: NodeId, dst_parent: NodeId) {
        let src_node = src.node(src_id);
        let new_id = match &src_node.kind {
            NodeKind::Element(el) => {
                let id_val = el.id().map(ToOwned::to_owned);
                let new_id = self.alloc_node(DomNode::new(NodeKind::Element(el.clone()), src_node.flags));
                if let Some(id_str) = id_val {
                    if !id_str.is_empty() {
                        self.id_index.entry(id_str).or_insert(new_id);
                    }
                }
                new_id
            }
            NodeKind::Text(t) => self.alloc_node(DomNode::new(NodeKind::Text(t.clone()), 0)),
            NodeKind::Comment(c) => self.alloc_node(DomNode::new(NodeKind::Comment(c.clone()), 0)),
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Doctype => return,
        };
        self.append_child(dst_parent, new_id);

        let mut c = src_node.first_child();
        while let Some(cid) = c {
            let next = src.node(cid).next_sibling();
            self.import_subtree(src, cid, new_id);
            c = next;
        }
    }

    #[inline]
    fn alloc_node(&mut self, node: DomNode) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(node);
        id
    }

    /// Root document handle (`NodeId(0)`).
    #[inline]
    pub const fn document(&self) -> NodeId {
        NodeId(0)
    }

    /// Total number of nodes allocated in the arena.
    #[inline]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Allocated slot capacity of the internal `Vec<DomNode>` arena.
    #[inline]
    pub fn nodes_capacity(&self) -> usize {
        self.nodes.capacity()
    }

    /// Unused spare node slots retained in the internal `Vec<DomNode>` arena.
    #[inline]
    pub fn spare_node_capacity(&self) -> usize {
        self.nodes.capacity().saturating_sub(self.nodes.len())
    }

    /// Exact byte size of a single [`DomNode`] slot in the flat arena.
    #[inline]
    pub const fn per_node_struct_bytes() -> usize {
        size_of::<DomNode>()
    }

    /// Shrinks the node arena, per-element attribute vectors, attribute/text/comment strings,
    /// ID index, template map, and doctype strings to tightly fit their current contents.
    pub fn shrink_to_fit(&mut self) {
        self.nodes.shrink_to_fit();
        for node in &mut self.nodes {
            match &mut node.kind {
                NodeKind::Element(el) => {
                    el.attrs.shrink_to_fit();
                    for attr in &mut el.attrs {
                        attr.value.shrink_to_fit();
                    }
                }
                NodeKind::Text(s) | NodeKind::Comment(s) => {
                    s.shrink_to_fit();
                }
                NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Doctype => {}
            }
        }
        self.id_index.shrink_to_fit();
        self.template_contents.shrink_to_fit();
        if let Some(ref mut dt) = self.doctype {
            dt.name.shrink_to_fit();
            dt.public_id.shrink_to_fit();
            dt.system_id.shrink_to_fit();
        }
    }

    /// Estimates total heap + inline RAM usage of this `ArenaDom` in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let mut total = size_of::<Self>() + self.nodes.capacity() * size_of::<DomNode>();
        for node in &self.nodes {
            match &node.kind {
                NodeKind::Element(el) => {
                    total += el.attrs.capacity() * size_of::<DomAttr>();
                    for attr in &el.attrs {
                        total += attr.value.capacity();
                    }
                }
                NodeKind::Text(s) | NodeKind::Comment(s) => {
                    total += s.capacity();
                }
                NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Doctype => {}
            }
        }
        total += self.id_index.capacity() * (size_of::<String>() + size_of::<NodeId>() + 8);
        for k in self.id_index.keys() {
            total += k.capacity();
        }
        total += self.template_contents.capacity() * (size_of::<u32>() + size_of::<NodeId>() + 8);
        if let Some(dt) = &self.doctype {
            total += dt.name.capacity() + dt.public_id.capacity() + dt.system_id.capacity();
        }
        total
    }

    #[inline]
    pub fn node(&self, id: NodeId) -> &DomNode {
        &self.nodes[id.index()]
    }

    #[inline]
    pub fn node_mut(&mut self, id: NodeId) -> &mut DomNode {
        &mut self.nodes[id.index()]
    }

    #[inline]
    pub fn get(&self, id: NodeId) -> Option<&DomNode> {
        self.nodes.get(id.index())
    }

    #[inline]
    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut DomNode> {
        self.nodes.get_mut(id.index())
    }

    #[inline]
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.get(id).and_then(DomNode::parent)
    }

    #[inline]
    pub fn children(&self, id: NodeId) -> ChildrenIter<'_> {
        let next = self.get(id).and_then(DomNode::first_child);
        ChildrenIter { dom: self, next }
    }

    /// Returns true if `id` is currently connected to the root `Document`.
    pub fn is_connected(&self, mut id: NodeId) -> bool {
        if id == self.document() {
            return true;
        }
        let mut hops = 0usize;
        let max_hops = self.nodes.len();
        while let Some(p) = self.parent(id) {
            if p == self.document() {
                return true;
            }
            id = p;
            hops += 1;
            if hops > max_hops {
                return false;
            }
        }
        false
    }

    /// Creates a new detached HTML element node.
    pub fn create_element(&mut self, tag: &str) -> NodeId {
        let lower = tag.trim().to_ascii_lowercase();
        let data = ElementData {
            tag: LocalName::from(lower),
            ns: ns!(html),
            attrs: Vec::new(),
        };
        self.alloc_node(DomNode::new(NodeKind::Element(data), 0))
    }

    /// Creates a new detached text node.
    pub fn create_text(&mut self, text: impl Into<String>) -> NodeId {
        self.alloc_node(DomNode::new(NodeKind::Text(text.into()), 0))
    }

    /// Marks whether a node has an active JavaScript `"click"` event listener.
    pub fn set_has_click_listener(&mut self, id: NodeId, has: bool) {
        if let Some(n) = self.get_mut(id) {
            if has {
                n.flags |= FLAG_HAS_CLICK_LISTENER;
            } else {
                n.flags &= !FLAG_HAS_CLICK_LISTENER;
            }
        }
    }

    /// Detaches `child` from its current parent in O(1).
    pub fn remove_from_parent(&mut self, child: NodeId) {
        let Some(parent) = self.parent(child) else {
            return;
        };
        let prev = self.nodes[child.index()].prev_sibling();
        let next = self.nodes[child.index()].next_sibling();

        if let Some(p) = prev {
            self.nodes[p.index()].next_sibling = NodeId::to_raw(next);
        } else {
            self.nodes[parent.index()].first_child = NodeId::to_raw(next);
        }

        if let Some(n) = next {
            self.nodes[n.index()].prev_sibling = NodeId::to_raw(prev);
        } else {
            self.nodes[parent.index()].last_child = NodeId::to_raw(prev);
        }

        let c = &mut self.nodes[child.index()];
        c.parent = NO_NODE;
        c.prev_sibling = NO_NODE;
        c.next_sibling = NO_NODE;
    }

    /// Appends `child` as the last child of `parent` (detaching from any old parent).
    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if parent == child {
            return;
        }
        self.remove_from_parent(child);

        let old_last = self.nodes[parent.index()].last_child();
        if let Some(last) = old_last {
            self.nodes[last.index()].next_sibling = child.0;
            self.nodes[child.index()].prev_sibling = last.0;
        } else {
            self.nodes[parent.index()].first_child = child.0;
        }
        self.nodes[parent.index()].last_child = child.0;
        self.nodes[child.index()].parent = parent.0;
        self.nodes[child.index()].next_sibling = NO_NODE;
    }

    /// Inserts `new_child` immediately before `sibling`.
    pub fn insert_before(&mut self, sibling: NodeId, new_child: NodeId) {
        if sibling == new_child {
            return;
        }
        let Some(parent) = self.parent(sibling) else {
            return;
        };
        self.remove_from_parent(new_child);

        let prev = self.nodes[sibling.index()].prev_sibling();
        if let Some(p) = prev {
            self.nodes[p.index()].next_sibling = new_child.0;
        } else {
            self.nodes[parent.index()].first_child = new_child.0;
        }

        self.nodes[sibling.index()].prev_sibling = new_child.0;
        let nc = &mut self.nodes[new_child.index()];
        nc.parent = parent.0;
        nc.prev_sibling = NodeId::to_raw(prev);
        nc.next_sibling = sibling.0;
    }

    /// Detaches all children of `parent`.
    pub fn clear_children(&mut self, parent: NodeId) {
        let mut cur = self.get(parent).and_then(DomNode::first_child);
        while let Some(c) = cur {
            let next = self.nodes[c.index()].next_sibling();
            let node = &mut self.nodes[c.index()];
            node.parent = NO_NODE;
            node.prev_sibling = NO_NODE;
            node.next_sibling = NO_NODE;
            cur = next;
        }
        if let Some(p) = self.get_mut(parent) {
            p.first_child = NO_NODE;
            p.last_child = NO_NODE;
        }
    }

    /// Moves all children of `from` to the end of `new_parent`.
    pub fn reparent_children(&mut self, from: NodeId, new_parent: NodeId) {
        if from == new_parent {
            return;
        }
        while let Some(first) = self.nodes[from.index()].first_child() {
            self.append_child(new_parent, first);
        }
    }

    /// Gets an element's attribute value (ASCII case-insensitive name).
    pub fn get_attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        self.get(id)?.as_element()?.get_attr(name)
    }

    /// Sets an element's attribute value and keeps the ID index coherent.
    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) {
        let is_id = name.eq_ignore_ascii_case("id");
        if let Some(el) = self.get_mut(id).and_then(DomNode::as_element_mut) {
            el.set_attr(name, value.to_owned());
        }
        if is_id && !value.is_empty() {
            self.id_index.insert(value.to_owned(), id);
        }
    }

    /// Removes an attribute from an element.
    pub fn remove_attribute(&mut self, id: NodeId, name: &str) {
        let old_id = if name.eq_ignore_ascii_case("id") {
            self.get_attribute(id, "id").map(ToOwned::to_owned)
        } else {
            None
        };
        if let Some(el) = self.get_mut(id).and_then(DomNode::as_element_mut) {
            el.remove_attr(name);
        }
        if let Some(k) = old_id {
            if self.id_index.get(&k) == Some(&id) {
                self.id_index.remove(&k);
            }
        }
    }

    /// Returns concatenated text of `node` and all of its descendants.
    pub fn text_content(&self, node: NodeId) -> String {
        let mut out = String::new();
        self.collect_text(node, &mut out);
        out
    }

    fn collect_text(&self, node: NodeId, out: &mut String) {
        let Some(n) = self.get(node) else { return };
        match &n.kind {
            NodeKind::Text(t) => out.push_str(t),
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_) => {
                let mut child = n.first_child();
                while let Some(c) = child {
                    self.collect_text(c, out);
                    child = self.nodes[c.index()].next_sibling();
                }
            }
            NodeKind::Doctype | NodeKind::Comment(_) => {}
        }
    }

    /// Replaces `node`'s children with a single text node (or updates text node directly).
    pub fn set_text_content(&mut self, node: NodeId, text: &str) {
        if let Some(NodeKind::Text(t)) = self.get_mut(node).map(|n| &mut n.kind) {
            t.clear();
            t.push_str(text);
            return;
        }
        self.clear_children(node);
        if !text.is_empty() {
            let text_id = self.create_text(text);
            self.append_child(node, text_id);
        }
    }

    /// Serializes a node's descendants to HTML markup.
    pub fn inner_html(&self, node: NodeId) -> String {
        let mut out = String::new();
        for child in self.children(node) {
            self.serialize_node(child, &mut out);
        }
        out
    }

    fn serialize_node(&self, id: NodeId, out: &mut String) {
        let Some(n) = self.get(id) else { return };
        match &n.kind {
            NodeKind::Text(t) => {
                for ch in t.chars() {
                    match ch {
                        '&' => out.push_str("&amp;"),
                        '<' => out.push_str("&lt;"),
                        '>' => out.push_str("&gt;"),
                        _ => out.push(ch),
                    }
                }
            }
            NodeKind::Comment(c) => {
                out.push_str("<!--");
                out.push_str(c);
                out.push_str("-->");
            }
            NodeKind::Element(el) => {
                out.push('<');
                out.push_str(el.tag_name());
                for attr in &el.attrs {
                    out.push(' ');
                    out.push_str(attr.name.as_ref());
                    out.push_str("=\"");
                    for ch in attr.value.chars() {
                        match ch {
                            '&' => out.push_str("&amp;"),
                            '"' => out.push_str("&quot;"),
                            _ => out.push(ch),
                        }
                    }
                    out.push('"');
                }
                out.push('>');
                if !is_void_html_element(el.tag_name()) {
                    for child in self.children(id) {
                        self.serialize_node(child, out);
                    }
                    out.push_str("</");
                    out.push_str(el.tag_name());
                    out.push('>');
                }
            }
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Doctype => {
                for child in self.children(id) {
                    self.serialize_node(child, out);
                }
            }
        }
    }

    /// Returns the `<html>` element if present.
    pub fn html_element(&self) -> Option<NodeId> {
        self.first_child_element_matching(self.document(), "html")
    }

    /// Returns the `<head>` element if present.
    pub fn head_element(&self) -> Option<NodeId> {
        let root = self.html_element().unwrap_or_else(|| self.document());
        self.first_child_element_matching(root, "head")
    }

    /// Returns the `<body>` element if present.
    pub fn body_element(&self) -> Option<NodeId> {
        let root = self.html_element().unwrap_or_else(|| self.document());
        self.first_child_element_matching(root, "body")
            .or_else(|| self.find_first_tag(self.document(), "body"))
    }

    fn first_child_element_matching(&self, parent: NodeId, tag: &str) -> Option<NodeId> {
        self.children(parent).find(|&c| {
            self.node(c)
                .as_element()
                .is_some_and(|el| el.tag_name().eq_ignore_ascii_case(tag))
        })
    }

    fn find_first_tag(&self, root: NodeId, tag: &str) -> Option<NodeId> {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if n.as_element()
                .is_some_and(|el| el.tag_name().eq_ignore_ascii_case(tag))
            {
                return Some(id);
            }
            // Push children in reverse so preorder traversal visits first child first.
            let mut cur = n.last_child();
            while let Some(c) = cur {
                stack.push(c);
                cur = self.nodes[c.index()].prev_sibling();
            }
        }
        None
    }

    /// Finds the first connected element with matching `id` attribute (O(1) indexed fast path).
    pub fn get_element_by_id(&self, id: &str) -> Option<NodeId> {
        if id.is_empty() {
            return None;
        }
        if let Some(&candidate) = self.id_index.get(id) {
            if self.is_connected(candidate) && self.get_attribute(candidate, "id") == Some(id) {
                return Some(candidate);
            }
        }
        // Fallback preorder walk if IDs were mutated or shadowed.
        let mut stack = vec![self.document()];
        while let Some(nid) = stack.pop() {
            let n = self.node(nid);
            if n.as_element().and_then(ElementData::id) == Some(id) {
                return Some(nid);
            }
            let mut cur = n.last_child();
            while let Some(c) = cur {
                stack.push(c);
                cur = self.nodes[c.index()].prev_sibling();
            }
        }
        None
    }

    /// Returns the first element in document order matching a CSS selector list.
    pub fn query_selector(&self, selector: &str) -> Option<NodeId> {
        self.query_selector_within(self.document(), selector)
    }

    /// Returns the first descendant element of `root` matching a CSS selector list.
    pub fn query_selector_within(&self, root: NodeId, selector: &str) -> Option<NodeId> {
        let selectors = parse_selector_list(selector);
        if selectors.is_empty() {
            return None;
        }
        let mut stack = Vec::new();
        let mut cur = self.get(root)?.last_child();
        while let Some(c) = cur {
            stack.push(c);
            cur = self.nodes[c.index()].prev_sibling();
        }
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if n.as_element().is_some() && matches_selector_list(self, id, &selectors) {
                return Some(id);
            }
            let mut child = n.last_child();
            while let Some(c) = child {
                stack.push(c);
                child = self.nodes[c.index()].prev_sibling();
            }
        }
        None
    }

    /// Returns all elements in document order matching a CSS selector list.
    pub fn query_selector_all(&self, selector: &str) -> Vec<NodeId> {
        self.query_selector_all_within(self.document(), selector)
    }

    /// Returns all descendant elements of `root` matching a CSS selector list.
    pub fn query_selector_all_within(&self, root: NodeId, selector: &str) -> Vec<NodeId> {
        let selectors = parse_selector_list(selector);
        if selectors.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut stack = Vec::new();
        if let Some(r) = self.get(root) {
            let mut cur = r.last_child();
            while let Some(c) = cur {
                stack.push(c);
                cur = self.nodes[c.index()].prev_sibling();
            }
        }
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if n.as_element().is_some() && matches_selector_list(self, id, &selectors) {
                results.push(id);
            }
            let mut child = n.last_child();
            while let Some(c) = child {
                stack.push(c);
                child = self.nodes[c.index()].prev_sibling();
            }
        }
        results
    }

    /// Extracts trimmed `<title>` text, or an empty string if absent.
    pub fn extract_title(&self) -> String {
        self.find_first_tag(self.document(), "title")
            .map(|id| self.text_content(id).trim().to_owned())
            .unwrap_or_default()
    }

    /// Updates or creates the document `<title>` element.
    pub fn set_title(&mut self, title: &str) {
        if let Some(title_id) = self.find_first_tag(self.document(), "title") {
            self.set_text_content(title_id, title);
            return;
        }
        let parent = self
            .head_element()
            .or_else(|| self.html_element())
            .unwrap_or_else(|| self.document());
        let title_id = self.create_element("title");
        self.set_text_content(title_id, title);
        self.append_child(parent, title_id);
    }

    /// Extracts `<base href="...">` if present.
    pub fn extract_base_href(&self) -> Option<String> {
        let id = self.find_first_tag(self.document(), "base")?;
        let href = self.get_attribute(id, "href")?.trim();
        if href.is_empty() {
            None
        } else {
            Some(href.to_owned())
        }
    }

    /// Extracts `<meta name="viewport" content="...">` if present.
    pub fn extract_viewport_meta(&self) -> Option<String> {
        let mut stack = vec![self.document()];
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if let Some(el) = n.as_element() {
                if el.tag_name() == "meta"
                    && el
                        .get_attr("name")
                        .is_some_and(|v| v.eq_ignore_ascii_case("viewport"))
                {
                    if let Some(content) = el.get_attr("content") {
                        return Some(content.trim().to_owned());
                    }
                }
            }
            let mut child = n.last_child();
            while let Some(c) = child {
                stack.push(c);
                child = self.nodes[c.index()].prev_sibling();
            }
        }
        None
    }

    /// Extracts inline `<style>` blocks and `<link rel="stylesheet" href="...">` URLs.
    pub fn extract_stylesheets(&self) -> ExtractedStylesheets {
        let mut out = ExtractedStylesheets::default();
        let mut stack = vec![self.document()];
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if let Some(el) = n.as_element() {
                match el.tag_name() {
                    "style" => {
                        let css = self.text_content(id);
                        if !css.trim().is_empty() {
                            out.inline_blocks.push(css);
                        }
                    }
                    "link" => {
                        let is_stylesheet = el.get_attr("rel").is_some_and(|r| {
                            r.split_ascii_whitespace()
                                .any(|tok| tok.eq_ignore_ascii_case("stylesheet"))
                        });
                        if is_stylesheet {
                            if let Some(href) = el.get_attr("href").map(str::trim) {
                                if !href.is_empty() {
                                    out.external_links.push(href.to_owned());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut child = n.last_child();
            while let Some(c) = child {
                stack.push(c);
                child = self.nodes[c.index()].prev_sibling();
            }
        }
        out
    }

    /// Extracts inline and external `<script>` elements in document order (skipping non-JS types).
    pub fn extract_scripts(&self) -> Vec<ExtractedScript> {
        self.extract_scripts_detailed()
            .into_iter()
            .map(|e| e.script)
            .collect()
    }

    /// Extracts `<script>` elements in document order while preserving `type="module"` metadata.
    pub fn extract_scripts_detailed(&self) -> Vec<ExtractedScriptEntry> {
        let mut out = Vec::new();
        let mut stack = vec![self.document()];
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if let Some(el) = n.as_element() {
                if el.tag_name() == "script" {
                    let type_lower = el
                        .get_attr("type")
                        .map(|t| t.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    let is_module = type_lower == "module";
                    let is_js_type = type_lower.is_empty()
                        || type_lower == "text/javascript"
                        || type_lower == "application/javascript"
                        || type_lower == "application/ecmascript"
                        || type_lower == "text/ecmascript"
                        || is_module;
                    if is_js_type {
                        if let Some(src) = el.get_attr("src").map(str::trim).filter(|s| !s.is_empty())
                        {
                            out.push(ExtractedScriptEntry {
                                script: ExtractedScript::External {
                                    src: src.to_owned(),
                                    defer: el.get_attr("defer").is_some(),
                                    async_flag: el.get_attr("async").is_some(),
                                },
                                is_module,
                            });
                        } else {
                            let code = self.text_content(id);
                            if !code.trim().is_empty() {
                                out.push(ExtractedScriptEntry {
                                    script: ExtractedScript::Inline(code),
                                    is_module,
                                });
                            }
                        }
                    }
                }
            }
            let mut child = n.last_child();
            while let Some(c) = child {
                stack.push(c);
                child = self.nodes[c.index()].prev_sibling();
            }
        }
        out
    }

    /// Extracts all `<img>` elements with `src`, `alt`, and optional integer dimensions.
    pub fn extract_images(&self) -> Vec<ExtractedImage> {
        let mut out = Vec::new();
        let mut stack = vec![self.document()];
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if let Some(el) = n.as_element() {
                if el.tag_name() == "img" {
                    let src = el.get_attr("src").unwrap_or("").trim().to_owned();
                    let alt = el.get_attr("alt").unwrap_or("").to_owned();
                    let width = el
                        .get_attr("width")
                        .and_then(|v| v.trim().trim_end_matches("px").parse::<u32>().ok());
                    let height = el
                        .get_attr("height")
                        .and_then(|v| v.trim().trim_end_matches("px").parse::<u32>().ok());
                    out.push(ExtractedImage {
                        node_id: id,
                        src,
                        alt,
                        width,
                        height,
                    });
                }
            }
            let mut child = n.last_child();
            while let Some(c) = child {
                stack.push(c);
                child = self.nodes[c.index()].prev_sibling();
            }
        }
        out
    }

    /// Computes effective base URL combining page URL and optional `<base href="...">`.
    pub fn effective_base_url(&self, page_url: &str) -> String {
        let Some(base_href) = self.extract_base_href() else {
            return page_url.to_owned();
        };
        resolve_url(page_url, &base_href)
    }
}

/// Iterator over direct children of a DOM node.
pub struct ChildrenIter<'a> {
    dom: &'a ArenaDom,
    next: Option<NodeId>,
}

impl Iterator for ChildrenIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let cur = self.next?;
        self.next = self.dom.nodes[cur.index()].next_sibling();
        Some(cur)
    }
}

/// Resolves a potentially relative URL against a base URL, preserving `kestrel://`,
/// `mailto:`, `javascript:`, and `#fragment` links cleanly.
pub fn resolve_url(base: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return base.to_owned();
    }
    if trimmed.starts_with("kestrel://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with("tel:")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("javascript:")
    {
        return trimmed.to_owned();
    }
    if let Ok(base_url) = Url::parse(base) {
        if let Ok(joined) = base_url.join(trimmed) {
            return joined.to_string();
        }
    }
    trimmed.to_owned()
}

fn is_void_html_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Cheaply-cloned element name returned by [`Html5TreeSink::elem_name`].
///
/// Stores two interned atoms (`Namespace` + `LocalName`), releasing the internal
/// `RefCell` borrow immediately so re-entrant `html5ever` calls never conflict.
#[derive(Clone)]
pub struct ArenaElemName {
    ns: Namespace,
    local: LocalName,
}

impl fmt::Debug for ArenaElemName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArenaElemName")
            .field("ns", &self.ns)
            .field("local", &self.local)
            .finish()
    }
}

impl ElemName for ArenaElemName {
    #[inline]
    fn ns(&self) -> &Namespace {
        &self.ns
    }

    #[inline]
    fn local_name(&self) -> &LocalName {
        &self.local
    }
}

/// Direct `html5ever::interface::TreeSink` populating an [`ArenaDom`] without `Rc<RefCell<...>>`.
pub struct Html5TreeSink {
    dom: RefCell<ArenaDom>,
}

impl Default for Html5TreeSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Html5TreeSink {
    pub fn new() -> Self {
        Self {
            dom: RefCell::new(ArenaDom::new()),
        }
    }
}

impl TreeSink for Html5TreeSink {
    type Handle = NodeId;
    type Output = ArenaDom;
    type ElemName<'a> = ArenaElemName;

    fn finish(self) -> Self::Output {
        self.dom.into_inner()
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {
        let mut dom = self.dom.borrow_mut();
        dom.parse_error_count = dom.parse_error_count.saturating_add(1);
    }

    fn get_document(&self) -> Self::Handle {
        NodeId(0)
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let dom = self.dom.borrow();
        match &dom.node(*target).kind {
            NodeKind::Element(el) => ArenaElemName {
                ns: el.ns.clone(),
                local: el.tag.clone(),
            },
            other => panic!("elem_name called on non-element node {:?}: {:?}", target, other),
        }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let mut dom = self.dom.borrow_mut();
        let mut node_flags = 0u16;
        if flags.mathml_annotation_xml_integration_point {
            node_flags |= FLAG_MATHML_INTEGRATION;
        }
        let mut id_attr: Option<String> = None;
        let dom_attrs: Vec<DomAttr> = attrs
            .into_iter()
            .map(|a| {
                let value = a.value.to_string();
                if a.name.local == local_name!("id") && !value.is_empty() && id_attr.is_none() {
                    id_attr = Some(value.clone());
                }
                DomAttr {
                    name: a.name.local,
                    value,
                }
            })
            .collect();

        let elem_id = dom.alloc_node(DomNode::new(
            NodeKind::Element(ElementData {
                tag: name.local,
                ns: name.ns,
                attrs: dom_attrs,
            }),
            node_flags,
        ));

        if let Some(id_val) = id_attr {
            dom.id_index.entry(id_val).or_insert(elem_id);
        }

        if flags.template {
            let frag_id = dom.alloc_node(DomNode::new(NodeKind::DocumentFragment, 0));
            dom.template_contents.insert(elem_id.0, frag_id);
        }

        elem_id
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        self.dom
            .borrow_mut()
            .alloc_node(DomNode::new(NodeKind::Comment(text.to_string()), 0))
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> Self::Handle {
        let combined = format!("?{} {}?", target, data);
        self.dom
            .borrow_mut()
            .alloc_node(DomNode::new(NodeKind::Comment(combined), 0))
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut dom = self.dom.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(last) = dom.node(*parent).last_child() {
                    if let NodeKind::Text(ref mut existing) = dom.node_mut(last).kind {
                        existing.push_str(&text);
                        return;
                    }
                }
                let text_id = dom.alloc_node(DomNode::new(NodeKind::Text(text.to_string()), 0));
                dom.append_child(*parent, text_id);
            }
            NodeOrText::AppendNode(node_id) => {
                dom.append_child(*parent, node_id);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.dom.borrow().parent(*element).is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        let mut dom = self.dom.borrow_mut();
        dom.doctype = Some(DoctypeInfo {
            name: name.to_string(),
            public_id: public_id.to_string(),
            system_id: system_id.to_string(),
        });
        let doc = dom.document();
        let dt_id = dom.alloc_node(DomNode::new(NodeKind::Doctype, 0));
        dom.append_child(doc, dt_id);
    }

    fn mark_script_already_started(&self, node: &Self::Handle) {
        self.dom.borrow_mut().node_mut(*node).flags |= FLAG_SCRIPT_ALREADY_STARTED;
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        self.dom
            .borrow()
            .template_contents
            .get(&target.0)
            .copied()
            .expect("get_template_contents called on non-template element")
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.dom.borrow_mut().quirks_mode = mode;
    }

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let mut dom = self.dom.borrow_mut();
        if dom.parent(*sibling).is_none() {
            return;
        }
        match new_node {
            NodeOrText::AppendText(text) => {
                if let Some(prev) = dom.node(*sibling).prev_sibling() {
                    if let NodeKind::Text(ref mut existing) = dom.node_mut(prev).kind {
                        existing.push_str(&text);
                        return;
                    }
                }
                let text_id = dom.alloc_node(DomNode::new(NodeKind::Text(text.to_string()), 0));
                dom.insert_before(*sibling, text_id);
            }
            NodeOrText::AppendNode(node_id) => {
                dom.insert_before(*sibling, node_id);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut dom = self.dom.borrow_mut();
        let mut added_id: Option<String> = None;
        if let Some(el) = dom.node_mut(*target).as_element_mut() {
            for attr in attrs {
                let exists = el.attrs.iter().any(|a| a.name == attr.name.local);
                if !exists {
                    let val = attr.value.to_string();
                    if attr.name.local == local_name!("id") && !val.is_empty() {
                        added_id = Some(val.clone());
                    }
                    el.attrs.push(DomAttr {
                        name: attr.name.local,
                        value: val,
                    });
                }
            }
        }
        if let Some(id_val) = added_id {
            dom.id_index.entry(id_val).or_insert(*target);
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        self.dom.borrow_mut().remove_from_parent(*target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        self.dom.borrow_mut().reparent_children(*node, *new_parent);
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &Self::Handle) -> bool {
        (self.dom.borrow().node(*handle).flags & FLAG_MATHML_INTEGRATION) != 0
    }
}
