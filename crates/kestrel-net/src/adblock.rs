//! Zero-allocation pre-flight ad, tracker, telemetry, fingerprinting, and cookie-nag shield.
//!
//! [`AdBlockEngine`] implements [`kestrel_types::RequestFilter`] and evaluates requests
//! **before** DNS resolution, TCP connection, or TLS handshake using:
//! - A flat-arena reversed-label **Domain Suffix Trie** indexed by `xxh3_64` label hashes
//!   with exact label verification (zero false positives, zero heap allocation).
//! - A compact single-pass **Aho-Corasick URL Pattern Automaton** that lowercases bytes on
//!   the fly in `O(len(url))` with zero heap allocation.
//! - Lock-free `AtomicU64` / `AtomicBool` counters for telemetry and runtime toggling.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kestrel_types::{BlockDecision, RequestFilter, ResourceType};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::util::{extract_url_slice, host_matches_suffix, is_same_site_hosts};

/// Privacy / bloat category assigned to a blocking rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlockCategory {
    Ads,
    Tracker,
    Analytics,
    Fingerprinting,
    CookieNag,
    Malware,
    Custom,
}

impl BlockCategory {
    /// Short lowercase label used in `BlockDecision::Block { rule }` diagnostics.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ads => "ads",
            Self::Tracker => "tracker",
            Self::Analytics => "analytics",
            Self::Fingerprinting => "fingerprinting",
            Self::CookieNag => "cookie-nag",
            Self::Malware => "malware",
            Self::Custom => "custom",
        }
    }
}

/// Compact bitmask of [`ResourceType`] values for rule filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceTypeMask(u16);

impl ResourceTypeMask {
    pub const DOCUMENT: Self = Self(1 << 0);
    pub const STYLESHEET: Self = Self(1 << 1);
    pub const SCRIPT: Self = Self(1 << 2);
    pub const IMAGE: Self = Self(1 << 3);
    pub const FONT: Self = Self(1 << 4);
    pub const XHR: Self = Self(1 << 5);
    pub const MEDIA: Self = Self(1 << 6);
    pub const OTHER: Self = Self(1 << 7);

    pub const ALL: Self = Self(0x00FF);
    pub const NON_DOCUMENT: Self = Self(0x00FE);

    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn from_resource(rt: ResourceType) -> Self {
        match rt {
            ResourceType::Document => Self::DOCUMENT,
            ResourceType::Stylesheet => Self::STYLESHEET,
            ResourceType::Script => Self::SCRIPT,
            ResourceType::Image => Self::IMAGE,
            ResourceType::Font => Self::FONT,
            ResourceType::Xhr => Self::XHR,
            ResourceType::Media => Self::MEDIA,
            ResourceType::Other => Self::OTHER,
        }
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn remove(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[inline]
    pub const fn contains(self, rt: ResourceType) -> bool {
        (self.0 & Self::from_resource(rt).0) != 0
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// First-party / third-party constraint on a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThirdPartyMode {
    Any,
    ThirdPartyOnly,
    FirstPartyOnly,
}

/// Per-category blocked request counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CategoryStats {
    pub ads: u64,
    pub tracker: u64,
    pub analytics: u64,
    pub fingerprinting: u64,
    pub cookie_nag: u64,
    pub malware: u64,
    pub custom: u64,
}

/// Snapshot of [`AdBlockEngine`] runtime telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdBlockStats {
    pub enabled: bool,
    pub total_checked: u64,
    pub blocked_count: u64,
    pub allowed_count: u64,
    pub estimated_bytes_saved: u64,
    pub by_category: CategoryStats,
    pub domain_rule_count: usize,
    pub pattern_rule_count: usize,
    pub exception_rule_count: usize,
}

/// Summary returned after loading EasyList or hosts-file rules at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoadRulesReport {
    pub domain_rules_added: usize,
    pub pattern_rules_added: usize,
    pub exception_rules_added: usize,
    pub skipped_lines: usize,
}

/// Estimated average mobile transfer bytes saved when a request of `rt` is blocked pre-flight.
#[inline]
fn estimated_bytes_for_resource(rt: ResourceType) -> u64 {
    match rt {
        ResourceType::Script => 68 * 1024,
        ResourceType::Image => 44 * 1024,
        ResourceType::Media => 256 * 1024,
        ResourceType::Stylesheet => 28 * 1024,
        ResourceType::Font => 42 * 1024,
        ResourceType::Document => 36 * 1024,
        ResourceType::Xhr => 8 * 1024,
        ResourceType::Other => 12 * 1024,
    }
}

#[derive(Debug, Clone)]
struct DomainConstraint {
    include: Vec<Box<str>>,
    exclude: Vec<Box<str>>,
}

impl DomainConstraint {
    fn matches(&self, page_host: Option<&str>) -> bool {
        let Some(ph) = page_host else {
            return self.include.is_empty();
        };
        if !self.exclude.is_empty() && self.exclude.iter().any(|d| host_matches_suffix(ph, d)) {
            return false;
        }
        if self.include.is_empty() {
            return true;
        }
        self.include.iter().any(|d| host_matches_suffix(ph, d))
    }

    fn heap_bytes(&self) -> usize {
        let inc = self.include.capacity() * std::mem::size_of::<Box<str>>()
            + self.include.iter().map(|s| s.len()).sum::<usize>();
        let exc = self.exclude.capacity() * std::mem::size_of::<Box<str>>()
            + self.exclude.iter().map(|s| s.len()).sum::<usize>();
        std::mem::size_of::<Self>() + inc + exc
    }
}

#[derive(Debug, Clone)]
struct DomainRuleMeta {
    category: BlockCategory,
    resource_mask: ResourceTypeMask,
    third_party: ThirdPartyMode,
    domains: Option<Box<DomainConstraint>>,
    rule_label: Box<str>,
}

impl DomainRuleMeta {
    #[inline]
    fn matches(
        &self,
        req_host: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> bool {
        if !self.resource_mask.contains(resource_type) {
            return false;
        }
        match self.third_party {
            ThirdPartyMode::Any => {}
            ThirdPartyMode::ThirdPartyOnly => {
                if resource_type == ResourceType::Document {
                    return false;
                }
                match page_host {
                    Some(ph) if !is_same_site_hosts(req_host, ph) => {}
                    _ => return false,
                }
            }
            ThirdPartyMode::FirstPartyOnly => match page_host {
                Some(ph) if is_same_site_hosts(req_host, ph) => {}
                _ => return false,
            },
        }
        if let Some(ref dc) = self.domains {
            if !dc.matches(page_host) {
                return false;
            }
        }
        true
    }

    fn heap_bytes(&self) -> usize {
        self.rule_label.len() + self.domains.as_ref().map_or(0, |d| d.heap_bytes())
    }
}

#[derive(Debug, Clone)]
struct TrieChild {
    hash: u64,
    label: Box<str>,
    next: u32,
}

#[derive(Debug, Default, Clone)]
struct TrieNode {
    children: Vec<TrieChild>,
    first_rule: Option<DomainRuleMeta>,
    extra_rules: Vec<DomainRuleMeta>,
}

/// Flat-arena reversed-label domain suffix trie.
///
/// Lookup walks labels from TLD leftward using `xxh3_64` binary search + exact label
/// comparison, requiring **zero heap allocations**.
#[derive(Debug, Clone)]
struct DomainSuffixTrie {
    nodes: Vec<TrieNode>,
    rule_count: usize,
}

impl Default for DomainSuffixTrie {
    fn default() -> Self {
        Self::new()
    }
}

impl DomainSuffixTrie {
    fn new() -> Self {
        Self {
            nodes: vec![TrieNode::default()],
            rule_count: 0,
        }
    }

    fn insert(&mut self, domain: &str, meta: DomainRuleMeta) {
        let cleaned = domain.trim().trim_matches('.');
        if cleaned.is_empty() || cleaned.len() > 253 {
            return;
        }
        let lower = cleaned.to_ascii_lowercase();
        let mut node_idx = 0usize;

        for label in lower.rsplit('.') {
            if label.is_empty() {
                continue;
            }
            let hash = xxh3_64(label.as_bytes());
            let found = self.find_child_idx(node_idx, hash, label);
            if let Some(next_node) = found {
                node_idx = next_node as usize;
            } else {
                let new_idx = self.nodes.len() as u32;
                self.nodes.push(TrieNode::default());
                let children = &mut self.nodes[node_idx].children;
                let pos = children.partition_point(|c| c.hash < hash);
                children.insert(
                    pos,
                    TrieChild {
                        hash,
                        label: label.into(),
                        next: new_idx,
                    },
                );
                node_idx = new_idx as usize;
            }
        }

        let node = &mut self.nodes[node_idx];
        if node.first_rule.is_none() {
            node.first_rule = Some(meta);
        } else {
            node.extra_rules.push(meta);
        }
        self.rule_count += 1;
    }

    fn shrink_to_fit(&mut self) {
        self.nodes.shrink_to_fit();
        for node in &mut self.nodes {
            node.children.shrink_to_fit();
            node.extra_rules.shrink_to_fit();
        }
    }

    fn estimated_memory_bytes(&self) -> usize {
        let mut bytes = self.nodes.capacity() * std::mem::size_of::<TrieNode>();
        for node in &self.nodes {
            bytes += node.children.capacity() * std::mem::size_of::<TrieChild>();
            for child in &node.children {
                bytes += child.label.len();
            }
            if let Some(ref first) = node.first_rule {
                bytes += first.heap_bytes();
            }
            bytes += node.extra_rules.capacity() * std::mem::size_of::<DomainRuleMeta>();
            for extra in &node.extra_rules {
                bytes += extra.heap_bytes();
            }
        }
        bytes
    }

    #[inline]
    fn find_child_idx(&self, node_idx: usize, hash: u64, label: &str) -> Option<u32> {
        let children = &self.nodes[node_idx].children;
        let mut pos = children.partition_point(|c| c.hash < hash);
        while pos < children.len() && children[pos].hash == hash {
            if children[pos].label.as_ref() == label {
                return Some(children[pos].next);
            }
            pos += 1;
        }
        None
    }

    /// Zero-allocation domain suffix lookup, borrowing directly when `host` is already lowercase
    /// and falling back to a stack-allocated ASCII lowercase buffer only if uppercase bytes exist.
    #[inline]
    fn lookup<'a>(
        &'a self,
        host: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> Option<&'a DomainRuleMeta> {
        if self.rule_count == 0 {
            return None;
        }
        let trimmed = host.trim_end_matches('.');
        if trimmed.is_empty() || trimmed.len() > 255 {
            return None;
        }

        let mut stack_buf = [0u8; 256];
        let host_lower: &str = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            for (dst, src) in stack_buf.iter_mut().zip(trimmed.bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            std::str::from_utf8(&stack_buf[..trimmed.len()]).ok()?
        } else {
            trimmed
        };

        let mut node_idx = 0usize;
        for label in host_lower.rsplit('.') {
            if label.is_empty() {
                continue;
            }
            let hash = xxh3_64(label.as_bytes());
            let Some(next) = self.find_child_idx(node_idx, hash, label) else {
                break;
            };
            node_idx = next as usize;
            let node = &self.nodes[node_idx];
            if let Some(ref rule) = node.first_rule {
                if rule.matches(host_lower, page_host, resource_type) {
                    return Some(rule);
                }
            }
            for rule in &node.extra_rules {
                if rule.matches(host_lower, page_host, resource_type) {
                    return Some(rule);
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone)]
struct PatternRule {
    pattern: Box<str>,
    category: BlockCategory,
    resource_mask: ResourceTypeMask,
    third_party: ThirdPartyMode,
    anchor_start: bool,
    require_separator_end: bool,
    domains: Option<Box<DomainConstraint>>,
    rule_label: Box<str>,
}

impl PatternRule {
    #[inline]
    fn matches_at(
        &self,
        haystack: &[u8],
        end_exclusive: usize,
        req_host: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> bool {
        if !self.resource_mask.contains(resource_type) {
            return false;
        }
        if self.anchor_start && end_exclusive != self.pattern.len() {
            return false;
        }
        if self.require_separator_end && end_exclusive < haystack.len() {
            let next_b = haystack[end_exclusive];
            if is_url_word_char(next_b) {
                return false;
            }
        }
        match self.third_party {
            ThirdPartyMode::Any => {}
            ThirdPartyMode::ThirdPartyOnly => {
                if resource_type == ResourceType::Document {
                    return false;
                }
                match page_host {
                    Some(ph) if !is_same_site_hosts(req_host, ph) => {}
                    _ => return false,
                }
            }
            ThirdPartyMode::FirstPartyOnly => match page_host {
                Some(ph) if is_same_site_hosts(req_host, ph) => {}
                _ => return false,
            },
        }
        if let Some(ref dc) = self.domains {
            if !dc.matches(page_host) {
                return false;
            }
        }
        true
    }

    fn heap_bytes(&self) -> usize {
        self.pattern.len()
            + self.rule_label.len()
            + self.domains.as_ref().map_or(0, |d| d.heap_bytes())
    }
}

#[inline]
fn is_url_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'%')
}

/// Compact 16-byte flat Aho-Corasick state (zero per-state heap allocations).
#[derive(Debug, Clone, Copy, Default)]
struct AcState {
    trans_start: u32,
    fail: u32,
    output_start: u32,
    trans_len: u16,
    output_len: u16,
}

/// Compact Aho-Corasick multi-pattern matcher with L1-resident ASCII root table
/// and flat contiguous transition/output arrays.
///
/// Scans URLs in a single `O(len(url))` pass while ASCII-lowercasing on the fly,
/// requiring **zero heap allocations**.
#[derive(Debug, Clone)]
struct PatternAutomaton {
    rules: Vec<PatternRule>,
    root_ascii: [u32; 128],
    states: Vec<AcState>,
    transitions: Vec<(u8, u32)>,
    outputs: Vec<u32>,
    dirty: bool,
}

impl Default for PatternAutomaton {
    fn default() -> Self {
        Self::new()
    }
}

impl PatternAutomaton {
    fn new() -> Self {
        Self {
            rules: Vec::new(),
            root_ascii: [0; 128],
            states: vec![AcState::default()],
            transitions: Vec::new(),
            outputs: Vec::new(),
            dirty: false,
        }
    }

    fn push_rule(&mut self, rule: PatternRule) {
        if rule.pattern.is_empty() {
            return;
        }
        self.rules.push(rule);
        self.dirty = true;
    }

    fn compile(&mut self) {
        if !self.dirty {
            return;
        }
        self.states.clear();
        self.transitions.clear();
        self.outputs.clear();
        self.root_ascii = [0; 128];

        let mut trie_edges: Vec<Vec<(u8, u32)>> = vec![Vec::new()];
        let mut node_outputs: Vec<Vec<u32>> = vec![Vec::new()];
        let mut fails: Vec<u32> = vec![0];

        // 1. Insert all lowercase patterns into temporary trie.
        for (rule_idx, rule) in self.rules.iter().enumerate() {
            let mut cur = 0usize;
            for &b in rule.pattern.as_bytes() {
                let lb = b.to_ascii_lowercase();
                let next = match trie_edges[cur].binary_search_by_key(&lb, |&(k, _)| k) {
                    Ok(pos) => trie_edges[cur][pos].1 as usize,
                    Err(pos) => {
                        let new_id = trie_edges.len() as u32;
                        trie_edges.push(Vec::new());
                        node_outputs.push(Vec::new());
                        fails.push(0);
                        trie_edges[cur].insert(pos, (lb, new_id));
                        new_id as usize
                    }
                };
                cur = next;
            }
            node_outputs[cur].push(rule_idx as u32);
        }

        // 2. Build failure links via BFS and populate root direct ASCII dispatch table.
        let mut queue = VecDeque::new();
        for &(b, next) in &trie_edges[0] {
            if (b as usize) < 128 {
                self.root_ascii[b as usize] = next;
            }
            queue.push_back(next);
        }

        while let Some(u) = queue.pop_front() {
            let edge_count = trie_edges[u as usize].len();
            for e_idx in 0..edge_count {
                let (b, v) = trie_edges[u as usize][e_idx];
                let mut f = fails[u as usize];
                let target = loop {
                    if let Some(nxt) = find_temp_edge(&trie_edges, f, b) {
                        break nxt;
                    }
                    if f == 0 {
                        break 0;
                    }
                    f = fails[f as usize];
                };
                fails[v as usize] = target;
                if !node_outputs[target as usize].is_empty() {
                    let inherited = node_outputs[target as usize].clone();
                    node_outputs[v as usize].extend(inherited);
                }
                queue.push_back(v);
            }
        }

        // 3. Flatten states, transitions, and outputs into contiguous cache-friendly arrays.
        let total_states = trie_edges.len();
        let total_trans: usize = trie_edges.iter().map(Vec::len).sum();
        let total_outs: usize = node_outputs.iter().map(Vec::len).sum();

        self.states.reserve_exact(total_states);
        self.transitions.reserve_exact(total_trans);
        self.outputs.reserve_exact(total_outs);

        for state_idx in 0..total_states {
            let edges = &trie_edges[state_idx];
            let trans_start = self.transitions.len() as u32;
            let trans_len = edges.len() as u16;
            self.transitions.extend_from_slice(edges);

            let outs = &node_outputs[state_idx];
            let output_start = self.outputs.len() as u32;
            let output_len = outs.len().min(u16::MAX as usize) as u16;
            if output_len > 0 {
                self.outputs.extend_from_slice(&outs[..output_len as usize]);
            }

            self.states.push(AcState {
                trans_start,
                fail: fails[state_idx],
                output_start,
                trans_len,
                output_len,
            });
        }

        self.rules.shrink_to_fit();
        self.states.shrink_to_fit();
        self.transitions.shrink_to_fit();
        self.outputs.shrink_to_fit();
        self.dirty = false;
    }

    fn estimated_memory_bytes(&self) -> usize {
        let rules_bytes = self.rules.capacity() * std::mem::size_of::<PatternRule>()
            + self.rules.iter().map(PatternRule::heap_bytes).sum::<usize>();
        let states_bytes = self.states.capacity() * std::mem::size_of::<AcState>();
        let trans_bytes = self.transitions.capacity() * std::mem::size_of::<(u8, u32)>();
        let outs_bytes = self.outputs.capacity() * std::mem::size_of::<u32>();
        rules_bytes + states_bytes + trans_bytes + outs_bytes
    }

    #[inline]
    fn find_transition(&self, state: u32, byte: u8) -> Option<u32> {
        if state == 0 && (byte as usize) < 128 {
            let nxt = self.root_ascii[byte as usize];
            return if nxt != 0 { Some(nxt) } else { None };
        }
        let st = &self.states[state as usize];
        let len = st.trans_len as usize;
        if len == 0 {
            return None;
        }
        let start = st.trans_start as usize;
        let transitions = &self.transitions[start..start + len];
        // Most non-root states have 1-3 edges; linear scan beats binary search for small N.
        if len <= 8 {
            for &(k, v) in transitions {
                if k == byte {
                    return Some(v);
                }
                if k > byte {
                    return None;
                }
            }
            None
        } else {
            transitions
                .binary_search_by_key(&byte, |&(k, _)| k)
                .ok()
                .map(|pos| transitions[pos].1)
        }
    }

    /// Scans `url` in a single zero-allocation pass and returns the first matching rule.
    #[inline]
    fn find_match<'a>(
        &'a self,
        url: &str,
        req_host: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> Option<&'a PatternRule> {
        if self.rules.is_empty() {
            return None;
        }
        let bytes = url.as_bytes();
        let mut state = 0u32;

        for (i, &raw_b) in bytes.iter().enumerate() {
            let b = raw_b.to_ascii_lowercase();
            if state == 0 {
                let nxt = if (b as usize) < 128 {
                    self.root_ascii[b as usize]
                } else {
                    self.find_transition(0, b).unwrap_or(0)
                };
                if nxt == 0 {
                    continue;
                }
                state = nxt;
            } else {
                let mut cur = state;
                state = loop {
                    if let Some(nxt) = self.find_transition(cur, b) {
                        break nxt;
                    }
                    if cur == 0 {
                        break 0;
                    }
                    cur = self.states[cur as usize].fail;
                };
                if state == 0 {
                    continue;
                }
            }

            let st = &self.states[state as usize];
            if st.output_len > 0 {
                let start = st.output_start as usize;
                let end = start + st.output_len as usize;
                let end_exclusive = i + 1;
                for &rule_idx in &self.outputs[start..end] {
                    let rule = &self.rules[rule_idx as usize];
                    if rule.matches_at(bytes, end_exclusive, req_host, page_host, resource_type) {
                        return Some(rule);
                    }
                }
            }
        }
        None
    }
}

#[inline]
fn find_temp_edge(trie_edges: &[Vec<(u8, u32)>], state: u32, byte: u8) -> Option<u32> {
    let edges = &trie_edges[state as usize];
    edges
        .binary_search_by_key(&byte, |&(k, _)| k)
        .ok()
        .map(|pos| edges[pos].1)
}

#[derive(Debug, Default)]
struct CompiledRules {
    block_domains: DomainSuffixTrie,
    allow_domains: DomainSuffixTrie,
    block_patterns: PatternAutomaton,
    allow_patterns: PatternAutomaton,
}

impl CompiledRules {
    fn compile_all(&mut self) {
        self.block_domains.shrink_to_fit();
        self.allow_domains.shrink_to_fit();
        self.block_patterns.compile();
        self.allow_patterns.compile();
    }

    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.block_domains.estimated_memory_bytes()
            + self.allow_domains.estimated_memory_bytes()
            + self.block_patterns.estimated_memory_bytes()
            + self.allow_patterns.estimated_memory_bytes()
    }
}

#[derive(Debug, Default)]
struct AtomicCounters {
    total_checked: AtomicU64,
    blocked_count: AtomicU64,
    allowed_count: AtomicU64,
    estimated_bytes_saved: AtomicU64,
    ads: AtomicU64,
    tracker: AtomicU64,
    analytics: AtomicU64,
    fingerprinting: AtomicU64,
    cookie_nag: AtomicU64,
    malware: AtomicU64,
    custom: AtomicU64,
}

impl AtomicCounters {
    #[inline]
    fn record_allow(&self) {
        self.total_checked.fetch_add(1, Ordering::Relaxed);
        self.allowed_count.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn record_block(&self, category: BlockCategory, rt: ResourceType) {
        self.total_checked.fetch_add(1, Ordering::Relaxed);
        self.blocked_count.fetch_add(1, Ordering::Relaxed);
        self.estimated_bytes_saved
            .fetch_add(estimated_bytes_for_resource(rt), Ordering::Relaxed);
        let cat_counter = match category {
            BlockCategory::Ads => &self.ads,
            BlockCategory::Tracker => &self.tracker,
            BlockCategory::Analytics => &self.analytics,
            BlockCategory::Fingerprinting => &self.fingerprinting,
            BlockCategory::CookieNag => &self.cookie_nag,
            BlockCategory::Malware => &self.malware,
            BlockCategory::Custom => &self.custom,
        };
        cat_counter.fetch_add(1, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.total_checked.store(0, Ordering::Relaxed);
        self.blocked_count.store(0, Ordering::Relaxed);
        self.allowed_count.store(0, Ordering::Relaxed);
        self.estimated_bytes_saved.store(0, Ordering::Relaxed);
        self.ads.store(0, Ordering::Relaxed);
        self.tracker.store(0, Ordering::Relaxed);
        self.analytics.store(0, Ordering::Relaxed);
        self.fingerprinting.store(0, Ordering::Relaxed);
        self.cookie_nag.store(0, Ordering::Relaxed);
        self.malware.store(0, Ordering::Relaxed);
        self.custom.store(0, Ordering::Relaxed);
    }
}

/// High-speed, zero-allocation pre-flight ad, tracker, analytics, fingerprinting,
/// and cookie-nag blocking engine implementing [`RequestFilter`].
pub struct AdBlockEngine {
    enabled: AtomicBool,
    rules: RwLock<CompiledRules>,
    counters: AtomicCounters,
}

impl Default for AdBlockEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AdBlockEngine {
    /// Creates an [`AdBlockEngine`] pre-loaded with Kestrel's curated global ruleset.
    pub fn new() -> Self {
        let mut compiled = CompiledRules::default();
        load_builtin_rules(&mut compiled);
        compiled.compile_all();
        Self {
            enabled: AtomicBool::new(true),
            rules: RwLock::new(compiled),
            counters: AtomicCounters::default(),
        }
    }

    /// Creates an empty [`AdBlockEngine`] with no built-in rules (useful for custom filter lists).
    pub fn empty() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            rules: RwLock::new(CompiledRules::default()),
            counters: AtomicCounters::default(),
        }
    }

    /// Creates an [`AdBlockEngine`] with built-in rules plus an EasyList/hosts overlay.
    pub fn with_extra_rules(rules_text: &str) -> Self {
        let engine = Self::new();
        engine.load_rules(rules_text);
        engine
    }

    /// Enables or disables blocking at runtime without losing compiled rules or stats.
    #[inline]
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Returns whether the shield is currently active.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Returns a snapshot of atomic blocking statistics and loaded rule counts.
    pub fn stats(&self) -> AdBlockStats {
        let rules = self.rules.read();
        AdBlockStats {
            enabled: self.is_enabled(),
            total_checked: self.counters.total_checked.load(Ordering::Relaxed),
            blocked_count: self.counters.blocked_count.load(Ordering::Relaxed),
            allowed_count: self.counters.allowed_count.load(Ordering::Relaxed),
            estimated_bytes_saved: self.counters.estimated_bytes_saved.load(Ordering::Relaxed),
            by_category: CategoryStats {
                ads: self.counters.ads.load(Ordering::Relaxed),
                tracker: self.counters.tracker.load(Ordering::Relaxed),
                analytics: self.counters.analytics.load(Ordering::Relaxed),
                fingerprinting: self.counters.fingerprinting.load(Ordering::Relaxed),
                cookie_nag: self.counters.cookie_nag.load(Ordering::Relaxed),
                malware: self.counters.malware.load(Ordering::Relaxed),
                custom: self.counters.custom.load(Ordering::Relaxed),
            },
            domain_rule_count: rules.block_domains.rule_count,
            pattern_rule_count: rules.block_patterns.rules.len(),
            exception_rule_count: rules.allow_domains.rule_count + rules.allow_patterns.rules.len(),
        }
    }

    /// Resets all atomic telemetry counters to zero.
    pub fn reset_stats(&self) {
        self.counters.reset();
    }

    /// Adds a single domain (and all of its subdomains) to the block trie at runtime.
    pub fn add_block_domain(&self, domain: &str, category: BlockCategory) {
        let mut rules = self.rules.write();
        let label: Box<str> = format!("{}||{}^", category.as_str(), domain.trim()).into();
        rules.block_domains.insert(
            domain,
            DomainRuleMeta {
                category,
                resource_mask: ResourceTypeMask::ALL,
                third_party: ThirdPartyMode::Any,
                domains: None,
                rule_label: label,
            },
        );
    }

    /// Adds a domain exception (allowlist override) at runtime.
    pub fn add_allow_domain(&self, domain: &str) {
        let mut rules = self.rules.write();
        let label: Box<str> = format!("@@||{}^", domain.trim()).into();
        rules.allow_domains.insert(
            domain,
            DomainRuleMeta {
                category: BlockCategory::Custom,
                resource_mask: ResourceTypeMask::ALL,
                third_party: ThirdPartyMode::Any,
                domains: None,
                rule_label: label,
            },
        );
    }

    /// Adds a URL substring pattern rule at runtime and recompiles the Aho-Corasick automaton.
    pub fn add_block_pattern(
        &self,
        pattern: &str,
        category: BlockCategory,
        resource_mask: ResourceTypeMask,
        third_party: ThirdPartyMode,
    ) {
        let mut rules = self.rules.write();
        let clean = pattern.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return;
        }
        let label: Box<str> = format!("{}:{}", category.as_str(), clean).into();
        rules.block_patterns.push_rule(PatternRule {
            pattern: clean.into(),
            category,
            resource_mask,
            third_party,
            anchor_start: false,
            require_separator_end: false,
            domains: None,
            rule_label: label,
        });
        rules.block_patterns.compile();
    }

    /// Parses and loads EasyList, Adblock Plus, and `/etc/hosts` filter syntax at runtime.
    ///
    /// Supported syntax:
    /// - Comments (`!`, `#`, `[Adblock...]`) and cosmetic rules (`##`, `#@#`, `#?#`) are skipped.
    /// - Hosts entries: `0.0.0.0 ads.example.com` / `127.0.0.1 tracker.example.com`.
    /// - Domain anchors: `||example.com^` and exceptions `@@||example.com^`.
    /// - Path / URL patterns: `/ads/banner.js`, `|https://bad.test/pixel`, `@@/allow.js`.
    /// - Modifiers: `$third-party`, `$~third-party`, `$1p`, `$3p`, `$script`, `$image`,
    ///   `$stylesheet`, `$xmlhttprequest`, `$xhr`, `$font`, `$media`, `$document`, `$domain=...`.
    pub fn load_rules(&self, text: &str) -> LoadRulesReport {
        let mut report = LoadRulesReport::default();
        let mut rules = self.rules.write();

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty()
                || line.starts_with('!')
                || line.starts_with('#')
                || line.starts_with('[')
            {
                report.skipped_lines += 1;
                continue;
            }
            // Cosmetic / element hiding rules are out of scope for the network layer.
            if line.contains("##") || line.contains("#@#") || line.contains("#?#") {
                report.skipped_lines += 1;
                continue;
            }

            // Hosts-file syntax: `0.0.0.0 domain1 domain2 # comment`
            if let Some(rest) = strip_hosts_prefix(line) {
                let before_comment = rest.split('#').next().unwrap_or("").trim();
                let mut added_any = false;
                for host in before_comment.split_whitespace() {
                    let h = host.trim().to_ascii_lowercase();
                    if is_ignored_hosts_entry(&h) || !h.contains('.') {
                        continue;
                    }
                    let label: Box<str> = format!("hosts:{}", h).into();
                    rules.block_domains.insert(
                        &h,
                        DomainRuleMeta {
                            category: BlockCategory::Custom,
                            resource_mask: ResourceTypeMask::ALL,
                            third_party: ThirdPartyMode::Any,
                            domains: None,
                            rule_label: label,
                        },
                    );
                    report.domain_rules_added += 1;
                    added_any = true;
                }
                if !added_any {
                    report.skipped_lines += 1;
                }
                continue;
            }

            // EasyList / ABP syntax
            let (is_exception, body) = match line.strip_prefix("@@") {
                Some(rest) => (true, rest),
                None => (false, line),
            };

            let (raw_pattern, raw_opts) = split_easylist_options(body);
            let parsed_opts = match parse_easylist_options(raw_opts) {
                Some(o) => o,
                None => {
                    report.skipped_lines += 1;
                    continue;
                }
            };

            // Pure domain rule: `||example.com^` or `||example.com`
            if let Some(after_anchor) = raw_pattern.strip_prefix("||") {
                let candidate = after_anchor.strip_suffix('^').unwrap_or(after_anchor);
                if is_pure_domain_rule(candidate) {
                    let meta = DomainRuleMeta {
                        category: BlockCategory::Custom,
                        resource_mask: parsed_opts.resource_mask,
                        third_party: parsed_opts.third_party,
                        domains: parsed_opts.domains,
                        rule_label: line.into(),
                    };
                    if is_exception {
                        rules.allow_domains.insert(candidate, meta);
                        report.exception_rules_added += 1;
                    } else {
                        rules.block_domains.insert(candidate, meta);
                        report.domain_rules_added += 1;
                    }
                    continue;
                }
            }

            // URL substring pattern rule (convert `||host/path` -> `host/path`, handle `|` & `^`)
            let (anchor_start, pat_no_start) = if let Some(rest) = raw_pattern.strip_prefix("||") {
                (false, rest)
            } else if let Some(rest) = raw_pattern.strip_prefix('|') {
                (true, rest)
            } else {
                (false, raw_pattern)
            };

            let (require_separator_end, pat_clean) =
                if let Some(rest) = pat_no_start.strip_suffix('^') {
                    (true, rest)
                } else if let Some(rest) = pat_no_start.strip_suffix('|') {
                    (false, rest)
                } else {
                    (false, pat_no_start)
                };

            // Skip complex wildcard/regex rules that cannot be represented as exact substrings.
            if pat_clean.len() < 3
                || pat_clean.contains('*')
                || pat_clean.contains('^')
                || (pat_clean.starts_with('/') && pat_clean.ends_with('/') && pat_clean.len() > 2)
            {
                report.skipped_lines += 1;
                continue;
            }

            let rule = PatternRule {
                pattern: pat_clean.to_ascii_lowercase().into(),
                category: BlockCategory::Custom,
                resource_mask: parsed_opts.resource_mask,
                third_party: parsed_opts.third_party,
                anchor_start,
                require_separator_end,
                domains: parsed_opts.domains,
                rule_label: line.into(),
            };

            if is_exception {
                rules.allow_patterns.push_rule(rule);
                report.exception_rules_added += 1;
            } else {
                rules.block_patterns.push_rule(rule);
                report.pattern_rules_added += 1;
            }
        }

        rules.compile_all();
        report
    }

    /// Returns the estimated total RAM footprint (struct + compiled tries, automata, and strings)
    /// of this [`AdBlockEngine`] in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let rules = self.rules.read();
        std::mem::size_of::<Self>() + rules.estimated_memory_bytes()
    }

    /// Zero-allocation fast-path check designed for Android `WebViewClient.shouldInterceptRequest`.
    ///
    /// Accepts full URLs (or bare hostnames) for `page_url`, extracting hosts without allocating
    /// a `url::Url` struct, and evaluates domain + Aho-Corasick pattern rules in well under 1 µs.
    #[inline]
    pub fn check_url_fast(
        &self,
        url: &str,
        page_url: Option<&str>,
        resource_type: ResourceType,
    ) -> Option<BlockCategory> {
        let page_host = page_url.and_then(extract_url_slice).map(|s| s.host);
        self.check_category(url, page_host, resource_type)
    }

    /// Zero-allocation fast-path check returning `Some(BlockCategory)` if blocked or `None` if allowed.
    ///
    /// Performs **zero heap allocations** for both allowed and blocked URLs while still
    /// updating atomic statistics.
    #[inline]
    pub fn check_category(
        &self,
        url: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> Option<BlockCategory> {
        if !self.enabled.load(Ordering::Relaxed) {
            self.counters.record_allow();
            return None;
        }
        let Some(slice) = extract_url_slice(url) else {
            self.counters.record_allow();
            return None;
        };
        let rules = self.rules.read();

        if rules.allow_domains.rule_count > 0
            && rules
                .allow_domains
                .lookup(slice.host, page_host, resource_type)
                .is_some()
        {
            self.counters.record_allow();
            return None;
        }

        if let Some(rule) = rules
            .block_domains
            .lookup(slice.host, page_host, resource_type)
        {
            if !rules.allow_patterns.rules.is_empty()
                && rules
                    .allow_patterns
                    .find_match(url, slice.host, page_host, resource_type)
                    .is_some()
            {
                self.counters.record_allow();
                return None;
            }
            self.counters.record_block(rule.category, resource_type);
            return Some(rule.category);
        }

        if let Some(rule) = rules
            .block_patterns
            .find_match(url, slice.host, page_host, resource_type)
        {
            if !rules.allow_patterns.rules.is_empty()
                && rules
                    .allow_patterns
                    .find_match(url, slice.host, page_host, resource_type)
                    .is_some()
            {
                self.counters.record_allow();
                return None;
            }
            self.counters.record_block(rule.category, resource_type);
            return Some(rule.category);
        }

        self.counters.record_allow();
        None
    }
}

impl RequestFilter for AdBlockEngine {
    fn check(
        &self,
        url: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> BlockDecision {
        if !self.enabled.load(Ordering::Relaxed) {
            self.counters.record_allow();
            return BlockDecision::Allow;
        }
        let Some(slice) = extract_url_slice(url) else {
            self.counters.record_allow();
            return BlockDecision::Allow;
        };

        let rules = self.rules.read();

        if rules.allow_domains.rule_count > 0
            && rules
                .allow_domains
                .lookup(slice.host, page_host, resource_type)
                .is_some()
        {
            self.counters.record_allow();
            return BlockDecision::Allow;
        }

        if let Some(rule) = rules
            .block_domains
            .lookup(slice.host, page_host, resource_type)
        {
            if !rules.allow_patterns.rules.is_empty()
                && rules
                    .allow_patterns
                    .find_match(url, slice.host, page_host, resource_type)
                    .is_some()
            {
                self.counters.record_allow();
                return BlockDecision::Allow;
            }
            self.counters.record_block(rule.category, resource_type);
            return BlockDecision::Block {
                rule: rule.rule_label.to_string(),
            };
        }

        if let Some(rule) = rules
            .block_patterns
            .find_match(url, slice.host, page_host, resource_type)
        {
            if !rules.allow_patterns.rules.is_empty()
                && rules
                    .allow_patterns
                    .find_match(url, slice.host, page_host, resource_type)
                    .is_some()
            {
                self.counters.record_allow();
                return BlockDecision::Allow;
            }
            self.counters.record_block(rule.category, resource_type);
            return BlockDecision::Block {
                rule: rule.rule_label.to_string(),
            };
        }

        self.counters.record_allow();
        BlockDecision::Allow
    }
}

fn strip_hosts_prefix(line: &str) -> Option<&str> {
    for prefix in ["0.0.0.0 ", "0.0.0.0\t", "127.0.0.1 ", "127.0.0.1\t", "::1 ", "::1\t"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
}

fn is_ignored_hosts_entry(host: &str) -> bool {
    matches!(
        host,
        "" | "localhost"
            | "localhost.localdomain"
            | "local"
            | "broadcasthost"
            | "ip6-localhost"
            | "ip6-loopback"
            | "ip6-localnet"
            | "ip6-mcastprefix"
            | "ip6-allnodes"
            | "ip6-allrouters"
            | "ip6-allhosts"
            | "0.0.0.0"
    )
}

fn split_easylist_options(body: &str) -> (&str, Option<&str>) {
    // Find `$` only when it introduces filter options (not part of query params before a path).
    if let Some(idx) = body.rfind('$') {
        let after = &body[idx + 1..];
        if !after.is_empty() && !after.contains('/') {
            return (&body[..idx], Some(after));
        }
    }
    (body, None)
}

struct ParsedOptions {
    resource_mask: ResourceTypeMask,
    third_party: ThirdPartyMode,
    domains: Option<Box<DomainConstraint>>,
}

fn parse_easylist_options(raw_opts: Option<&str>) -> Option<ParsedOptions> {
    let Some(opts_str) = raw_opts else {
        return Some(ParsedOptions {
            resource_mask: ResourceTypeMask::ALL,
            third_party: ThirdPartyMode::Any,
            domains: None,
        });
    };

    let mut include_mask = ResourceTypeMask::empty();
    let mut exclude_mask = ResourceTypeMask::empty();
    let mut third_party = ThirdPartyMode::Any;
    let mut domains: Option<DomainConstraint> = None;

    for raw_opt in opts_str.split(',') {
        let opt = raw_opt.trim();
        if opt.is_empty() {
            continue;
        }
        if let Some(dom_list) = opt.strip_prefix("domain=") {
            let mut inc = Vec::new();
            let mut exc = Vec::new();
            for d in dom_list.split('|') {
                let dt = d.trim().to_ascii_lowercase();
                if let Some(neg) = dt.strip_prefix('~') {
                    if !neg.is_empty() {
                        exc.push(neg.into());
                    }
                } else if !dt.is_empty() {
                    inc.push(dt.into());
                }
            }
            domains = Some(DomainConstraint {
                include: inc,
                exclude: exc,
            });
            continue;
        }

        let (negated, name) = match opt.strip_prefix('~') {
            Some(rest) => (true, rest),
            None => (false, opt),
        };

        match name {
            "third-party" | "3p" => {
                third_party = if negated {
                    ThirdPartyMode::FirstPartyOnly
                } else {
                    ThirdPartyMode::ThirdPartyOnly
                };
            }
            "first-party" | "1p" => {
                third_party = if negated {
                    ThirdPartyMode::ThirdPartyOnly
                } else {
                    ThirdPartyMode::FirstPartyOnly
                };
            }
            "script" => apply_rt_flag(negated, ResourceTypeMask::SCRIPT, &mut include_mask, &mut exclude_mask),
            "image" => apply_rt_flag(negated, ResourceTypeMask::IMAGE, &mut include_mask, &mut exclude_mask),
            "stylesheet" | "css" => apply_rt_flag(negated, ResourceTypeMask::STYLESHEET, &mut include_mask, &mut exclude_mask),
            "xmlhttprequest" | "xhr" | "fetch" | "ping" | "beacon" => {
                apply_rt_flag(negated, ResourceTypeMask::XHR, &mut include_mask, &mut exclude_mask)
            }
            "font" => apply_rt_flag(negated, ResourceTypeMask::FONT, &mut include_mask, &mut exclude_mask),
            "media" => apply_rt_flag(negated, ResourceTypeMask::MEDIA, &mut include_mask, &mut exclude_mask),
            "document" | "doc" => {
                apply_rt_flag(negated, ResourceTypeMask::DOCUMENT, &mut include_mask, &mut exclude_mask)
            }
            "subdocument" | "frame" | "other" | "object" | "websocket" => {
                apply_rt_flag(negated, ResourceTypeMask::OTHER, &mut include_mask, &mut exclude_mask)
            }
            "important" | "match-case" | "all" => {}
            // Ignore redirect/csp/removeparam rules we don't mutate responses for.
            other if other.starts_with("redirect=") || other.starts_with("csp=") || other.starts_with("removeparam=") => {
                return None;
            }
            _ => {}
        }
    }

    let resource_mask = if !include_mask.is_empty() {
        include_mask.remove(exclude_mask)
    } else {
        ResourceTypeMask::ALL.remove(exclude_mask)
    };

    Some(ParsedOptions {
        resource_mask,
        third_party,
        domains: domains.map(Box::new),
    })
}

fn apply_rt_flag(
    negated: bool,
    flag: ResourceTypeMask,
    include: &mut ResourceTypeMask,
    exclude: &mut ResourceTypeMask,
) {
    if negated {
        *exclude = exclude.union(flag);
    } else {
        *include = include.union(flag);
    }
}

fn is_pure_domain_rule(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate.contains('.')
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && !candidate.starts_with('.')
        && !candidate.ends_with('.')
}

/// Curated, high-impact global ruleset covering YouTube, Reddit, major global & Turkish ad networks,
/// trackers, analytics/telemetry, browser fingerprinting scripts, cookie-nag overlays, and cryptominers.
///
/// Explicitly avoids blocking functional media, API, auth, or CDN domains (`youtube.com`,
/// `googlevideo.com`, `ytimg.com`, `yt3.ggpht.com`, `accounts.google.com`, `gstatic.com`,
/// `reddit.com`, `i.redd.it`, `v.redd.it`, `preview.redd.it`, `external-preview.redd.it`,
/// `styles.redditmedia.com`, `www.redditstatic.com`, `oauth.reddit.com`, `gateway.reddit.com`).
fn load_builtin_rules(compiled: &mut CompiledRules) {
    const AD_DOMAINS: &[&str] = &[
        // Google / YouTube ad serving (never blocks youtube.com, googlevideo.com, ytimg.com, gstatic.com)
        "doubleclick.net",
        "googlesyndication.com",
        "googleadservices.com",
        "adservice.google.com",
        "adservice.google.com.tr",
        "adservice.google.co.uk",
        "adservice.google.de",
        "adservice.google.fr",
        "2mdn.net",
        "ads.youtube.com",
        "ad.youtube.com",
        "imasdk.googleapis.com",
        // Reddit ad serving (never blocks reddit.com, redd.it, redditstatic.com, styles.redditmedia.com)
        "ads.reddit.com",
        "ad-delivery.net",
        // Major global programmatic ad exchanges & native ad networks
        "adnxs.com",
        "adsrvr.org",
        "advertising.com",
        "amazon-adsystem.com",
        "adsystem.com",
        "criteo.com",
        "criteo.net",
        "pubmatic.com",
        "rubiconproject.com",
        "openx.net",
        "casalemedia.com",
        "indexww.com",
        "33across.com",
        "triplelift.com",
        "sharethrough.com",
        "sovrn.com",
        "lijit.com",
        "smartadserver.com",
        "adform.net",
        "bidswitch.net",
        "contextweb.com",
        "yieldmo.com",
        "gumgum.com",
        "teads.tv",
        "outbrain.com",
        "outbrainimg.com",
        "taboola.com",
        "taboolasyndication.com",
        "revcontent.com",
        "mgid.com",
        "zergnet.com",
        "media.net",
        "mediavine.com",
        "adthrive.com",
        "raptive.com",
        "ezoic.net",
        "propellerads.com",
        "popads.net",
        "popcash.net",
        "exoclick.com",
        "trafficjunky.net",
        "juicyads.com",
        "adsterra.com",
        "monetag.com",
        "syndication.realsrv.com",
        "syndication.exdynsrv.com",
        "unityads.unity3d.com",
        "applovin.com",
        "vungle.com",
        "ironsrc.com",
        "inmobi.com",
        "mopub.com",
        "chartboost.com",
        "adcolony.com",
        "flurry.com",
        "tapjoy.com",
        "ads.yahoo.com",
        "gemini.yahoo.com",
        "ads.linkedin.com",
        "ads.twitter.com",
        "ads-twitter.com",
        "ads-api.twitter.com",
        "ads.tiktok.com",
        "ads.pinterest.com",
        "ads.snapchat.com",
        "bat.bing.com",
        "moatads.com",
        "doubleverify.com",
        "adsafeprotected.com",
        "serving-sys.com",
        "sizmek.com",
        "flashtalking.com",
        "innovid.com",
        "spotxchange.com",
        "springserve.com",
        "freewheel.tv",
        "an.yandex.ru",
        "ad.mail.ru",
        "cpro.baidu.com",
        "pos.baidu.com",
        "eclick.baidu.com",
        "ads.vk.com",
        "adroll.com",
        "perfectaudience.com",
        "steelhousemedia.com",
        "rtbhouse.com",
        "zemanta.com",
        // Turkish ad networks & publisher ad hosts
        "reklamstore.com",
        "reklamz.com",
        "admatic.com.tr",
        "pixad.com.tr",
        "wordego.com",
        "adhood.com",
        "reklamup.com",
        "adtarget.com.tr",
        "admost.com",
        "virgul.com",
        "medyanet.com.tr",
        "ad.donanimhaber.com",
        "reklam.haberler.com",
        "ads.hepsiburada.com",
        "ad.n11.com",
    ];

    const TRACKER_DOMAINS: &[&str] = &[
        // Meta / Social / TikTok / Reddit tracking pixels & beacons
        "connect.facebook.net",
        "pixel.facebook.com",
        "an.facebook.com",
        "tr.snapchat.com",
        "sc-static.net",
        "analytics.tiktok.com",
        "analytics-sg.tiktok.com",
        "business-api.tiktok.com",
        "mon.tiktokv.com",
        "log-va.tiktokv.com",
        "telemetry.tiktok.com",
        "px.ads.linkedin.com",
        "snap.licdn.com",
        "analytics.twitter.com",
        "ct.pinterest.com",
        // Reddit telemetry / click / pixel endpoints (never blocks reddit.com or styles.redditmedia.com)
        "alb.reddit.com",
        "events.reddit.com",
        "events.redditmedia.com",
        "e.reddit.com",
        "out.reddit.com",
        "d.reddit.com",
        "pixel.redditmedia.com",
        // Global cross-site trackers, DMPs & mobile attribution
        "quantserve.com",
        "scorecardresearch.com",
        "bluekai.com",
        "bkrtx.com",
        "krxd.net",
        "demdex.net",
        "omtrdc.net",
        "2o7.net",
        "everesttech.net",
        "rlcdn.com",
        "pippio.com",
        "liveramp.com",
        "tapad.com",
        "crwdcntrl.net",
        "exelator.com",
        "eyeota.net",
        "agkn.com",
        "mathtag.com",
        "mookie1.com",
        "rfihub.com",
        "turn.com",
        "w55c.net",
        "narrative.io",
        "id5-sync.com",
        "sharedid.org",
        "branch.io",
        "app.adjust.com",
        "appsflyer.com",
        "kochava.com",
        "singular.net",
        "mc.yandex.ru",
        "fls-na.amazon.com",
        "fls-eu.amazon.com",
        "unagi.amazon.com",
        // Turkish / EMEA measurement & marketing trackers
        "gemius.pl",
        "gemius.com.tr",
        "useinsider.com",
        "cdn.segmentify.com",
        "sayyac.com",
    ];

    const ANALYTICS_DOMAINS: &[&str] = &[
        "google-analytics.com",
        "googletagmanager.com",
        "googletagservices.com",
        "analytics.google.com",
        "hotjar.com",
        "hotjar.io",
        "fullstory.com",
        "mouseflow.com",
        "crazyegg.com",
        "luckyorange.com",
        "clarity.ms",
        "mixpanel.com",
        "mxpnl.com",
        "segment.io",
        "cdn.segment.com",
        "api.segment.com",
        "api.segment.io",
        "amplitude.com",
        "heapanalytics.com",
        "pendo.io",
        "logrocket.com",
        "lr-ingest.io",
        "smartlook.com",
        "inspectlet.com",
        "clicktale.net",
        "contentsquare.net",
        // Error / RUM telemetry ingestion (keeps sentry.io dashboard accessible)
        "ingest.sentry.io",
        "ingest.us.sentry.io",
        "ingest.de.sentry.io",
        "sentry-cdn.com",
        "notify.bugsnag.com",
        "sessions.bugsnag.com",
        "bam.nr-data.net",
        "js-agent.newrelic.com",
        "browser-intake-datadoghq.com",
        "datadoghq-browser-agent.com",
        // Reddit & publisher telemetry
        "w3-reporting.reddit.com",
        "error-tracking.reddit.com",
        "analytics.trendyol.com",
        "chartbeat.com",
        "parsely.com",
        "kissmetrics.com",
        "optimizely.com",
        "visualwebsiteoptimizer.com",
        "abtasty.com",
        "events.launchdarkly.com",
        "app-measurement.com",
        "firebaselogging-pa.googleapis.com",
        "browser.events.data.microsoft.com",
        "vortex.data.microsoft.com",
        "telemetry.mozilla.org",
        "metrics.icloud.com",
    ];

    const FINGERPRINTING_DOMAINS: &[&str] = &[
        "fpjs.io",
        "fpcdn.io",
        "fingerprintjs.com",
        "openfpcdn.io",
        "fingerprint.com",
        "iovation.com",
        "iesnare.com",
        "online-metrix.net",
        "threatmetrix.com",
        "device.maxmind.com",
        "client.perimeterx.net",
        "cdn.siftscience.com",
        "js.datadome.co",
    ];

    const COOKIE_NAG_DOMAINS: &[&str] = &[
        "fundingchoicesmessages.google.com",
        "cookielaw.org",
        "geolocation.onetrust.com",
        "consent.onetrust.com",
        "cdn-ukwest.onetrust.com",
        "cdn-apac.onetrust.com",
        "optanon.blob.core.windows.net",
        "consent.cookiebot.com",
        "consentcdn.cookiebot.com",
        "cmp.quantcast.com",
        "quantcast.mgr.consensu.org",
        "choice.inmobi.com",
        "consent.trustarc.com",
        "sdk.privacy-center.org",
        "cdn.didomi.io",
        "cdn.privacy-mgmt.com",
        "cdn.sourcepoint.com",
        "sp-prod.net",
        "app.usercentrics.eu",
        "web.cmp.usercentrics.eu",
        "cmp.osano.com",
        "cmp.uniconsent.com",
        "cdn-cookieyes.com",
        "cs.iubenda.com",
        "consentmanager.net",
        "transcend-cdn.com",
        "ketchcdn.com",
        "cookie-script.com",
        "app.termly.io",
        "cookiehub.net",
        "cc.cdn.civiccomputing.com",
    ];

    const MALWARE_MINER_DOMAINS: &[&str] = &[
        "coinhive.com",
        "coin-hive.com",
        "authedmine.com",
        "cryptoloot.pro",
        "crypto-loot.com",
        "jsecoin.com",
        "minero.cc",
        "webminepool.com",
        "webminerpool.com",
        "monerominer.rocks",
        "coinimp.com",
        "deepminer.net",
        "minemytraffic.com",
        "crypto-webminer.com",
        "2giga.link",
        "ppoi.org",
    ];

    let groups: &[(&[&str], BlockCategory)] = &[
        (AD_DOMAINS, BlockCategory::Ads),
        (TRACKER_DOMAINS, BlockCategory::Tracker),
        (ANALYTICS_DOMAINS, BlockCategory::Analytics),
        (FINGERPRINTING_DOMAINS, BlockCategory::Fingerprinting),
        (COOKIE_NAG_DOMAINS, BlockCategory::CookieNag),
        (MALWARE_MINER_DOMAINS, BlockCategory::Malware),
    ];

    for &(domains, category) in groups {
        for &d in domains {
            let label: Box<str> = format!("{}||{}^", category.as_str(), d).into();
            compiled.block_domains.insert(
                d,
                DomainRuleMeta {
                    category,
                    resource_mask: ResourceTypeMask::ALL,
                    third_party: ThirdPartyMode::Any,
                    domains: None,
                    rule_label: label,
                },
            );
        }
    }

    // High-signal URL path / script patterns: (pattern, category, resource_mask, third_party, require_separator_end)
    // Scoped tightly so YouTube video playback/API (`youtubei/v1/player`, `next`, `browse`, `videoplayback`),
    // Reddit pages/media/OAuth, and normal site paths are NEVER falsely matched.
    const URL_PATTERNS: &[(&str, BlockCategory, ResourceTypeMask, ThirdPartyMode, bool)] = &[
        // YouTube ad & telemetry paths (zero breakage on watch/player/next/browse/videoplayback)
        ("/pagead/", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/api/stats/ads", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        ("/api/stats/qoe?adformat=", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/ptracking", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        ("/get_midroll_info", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        ("/youtubei/v1/log_event", BlockCategory::Analytics, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        ("/generate_204?", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        // Reddit Shreddit event telemetry path
        ("/svc/shreddit/events", BlockCategory::Analytics, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        // Meta & X/Twitter conversion pixels on first-party domains
        ("facebook.com/tr?", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("facebook.com/tr/?", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("twitter.com/i/adsct", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        ("t.co/i/adsct", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, true),
        // Global ad scripts & paths
        ("/adsbygoogle.js", BlockCategory::Ads, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/adserver/", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/adservice/", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/doubleclick/", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/prebid.js", BlockCategory::Ads, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/prebid.min.js", BlockCategory::Ads, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/pubads_impl", BlockCategory::Ads, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/gpt.js", BlockCategory::Ads, ResourceTypeMask::SCRIPT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/sponsored-ads/", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/ad-banner/", BlockCategory::Ads, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/popunder.js", BlockCategory::Ads, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        // Analytics & beacons
        ("/gtag/js", BlockCategory::Analytics, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/gtm.js", BlockCategory::Analytics, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/analytics.js", BlockCategory::Analytics, ResourceTypeMask::SCRIPT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/ga.js", BlockCategory::Analytics, ResourceTypeMask::SCRIPT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/collect?v=", BlockCategory::Analytics, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/g/collect?", BlockCategory::Analytics, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        ("/beacon.min.js", BlockCategory::Analytics, ResourceTypeMask::SCRIPT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/telemetry/", BlockCategory::Analytics, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::ThirdPartyOnly, false),
        // Tracking pixels & tags
        ("/fbevents.js", BlockCategory::Tracker, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/uwt.js", BlockCategory::Tracker, ResourceTypeMask::SCRIPT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/bat.js", BlockCategory::Tracker, ResourceTypeMask::SCRIPT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/quant.js", BlockCategory::Tracker, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/pixel.gif", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/1x1.gif", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::ThirdPartyOnly, false),
        ("/tracking-pixel", BlockCategory::Tracker, ResourceTypeMask::NON_DOCUMENT, ThirdPartyMode::Any, false),
        // Fingerprinting scripts
        ("/fingerprint.js", BlockCategory::Fingerprinting, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/fingerprint2.js", BlockCategory::Fingerprinting, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/fp.min.js", BlockCategory::Fingerprinting, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        // Cookie-nag scripts
        ("/cookie-consent.js", BlockCategory::CookieNag, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/cookiebanner.js", BlockCategory::CookieNag, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/cookie-banner.js", BlockCategory::CookieNag, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/otbannersdk.js", BlockCategory::CookieNag, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
        ("/otsdkstub.js", BlockCategory::CookieNag, ResourceTypeMask::SCRIPT, ThirdPartyMode::Any, false),
    ];

    for &(pattern, category, resource_mask, third_party, require_separator_end) in URL_PATTERNS {
        let label: Box<str> = format!("{}:{}", category.as_str(), pattern).into();
        compiled.block_patterns.push_rule(PatternRule {
            pattern: pattern.into(),
            category,
            resource_mask,
            third_party,
            anchor_start: false,
            require_separator_end,
            domains: None,
            rule_label: label,
        });
    }
}
