//! BM25 工具元数据检索排序器（对齐 `pi` `tool-search/tool.ts`）。

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap};

use mizar_tools::ToolRuntimeInfo;
use serde_json::Value;

const NAME_WEIGHT: u8 = 4;
const NAMESPACE_WEIGHT: u8 = 2;

#[derive(Debug, Clone)]
pub struct ToolSearchDocument {
    pub name: String,
    pub text: String,
    pub namespace_text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSearchMatch {
    pub name: String,
    pub score: f64,
}

fn is_stop_word(term: &str) -> bool {
    matches!(
        term,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "for"
            | "from"
            | "in"
            | "is"
            | "it"
            | "of"
            | "on"
            | "or"
            | "that"
            | "the"
            | "this"
            | "to"
            | "with"
    )
}

fn stem(term: &str) -> String {
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && (term.ends_with("ches")
            || term.ends_with("shes")
            || term.ends_with("sses")
            || term.ends_with("xes")
            || term.ends_with("zes"))
    {
        return term[..term.len() - 2].to_string();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_string();
    }
    term.to_string()
}

/// 按标识符边界（`camelCase` / `snake_case` / `__`）与空白拆分英文/Unicode词元，过滤停用词并做轻量单数词干化。
pub fn tokenize(text: &str) -> Vec<String> {
    let mut raw_tokens = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower && !cur.is_empty() {
                raw_tokens.push(std::mem::take(&mut cur));
            }
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
            prev_lower = ch.is_lowercase();
        } else {
            if !cur.is_empty() {
                raw_tokens.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        raw_tokens.push(cur);
    }

    raw_tokens
        .into_iter()
        .filter(|t| !is_stop_word(t))
        .map(|t| stem(&t))
        .collect()
}

fn normalize_name(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

fn collect_schema_terms(schema: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        out.push(desc.to_string());
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (prop_name, prop_schema) in props {
            out.push(prop_name.clone());
            collect_schema_terms(prop_schema, depth + 1, out);
        }
    }
    if let Some(items) = obj.get("items") {
        collect_schema_terms(items, depth + 1, out);
    }
}

pub fn create_tool_search_document(info: &ToolRuntimeInfo) -> ToolSearchDocument {
    let mut text_parts = vec![info.description.clone()];
    collect_schema_terms(&info.parameters, 0, &mut text_parts);

    let ns_text = info
        .namespace
        .as_ref()
        .map(|ns| {
            let mut parts = vec![ns.name.clone()];
            parts.extend(ns.aliases.iter().cloned());
            if let Some(d) = &ns.description {
                parts.push(d.clone());
            }
            if let Some(inst) = &ns.instructions {
                parts.push(inst.clone());
            }
            parts.join(" ")
        })
        .unwrap_or_default();

    ToolSearchDocument {
        name: info.name.clone(),
        text: text_parts.join(" "),
        namespace_text: ns_text,
    }
}

struct IndexedDoc {
    exact_name: String,
    exact_local: String,
    local_terms: Vec<String>,
    length: usize,
}

#[derive(Default)]
struct Frequency {
    text: usize,
    field_weight: u8,
}

/// Document IDs are positions in the original catalog. Each posting occurs once per document.
#[derive(Default)]
pub struct Bm25Index {
    docs: Vec<IndexedDoc>,
    postings: HashMap<String, Vec<(usize, Frequency)>>,
}

fn local_tool_name(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("mcp__")
        && let Some((_, local)) = rest.split_once("__")
    {
        return local;
    }
    name
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchMode {
    Discover,
    Activate,
}

impl Bm25Index {
    pub fn new(documents: impl IntoIterator<Item = ToolSearchDocument>) -> Self {
        let mut index = Self::default();
        for doc in documents {
            let id = index.docs.len();
            let text = tokenize(&doc.text);
            let length = text.len();
            let mut terms = HashMap::<String, Frequency>::new();
            for term in text {
                terms.entry(term).or_default().text += 1;
            }
            for term in tokenize(&doc.name) {
                terms.entry(term).or_default().field_weight |= NAME_WEIGHT;
            }
            for term in tokenize(&doc.namespace_text) {
                terms.entry(term).or_default().field_weight |= NAMESPACE_WEIGHT;
            }
            for (term, freq) in terms {
                index.postings.entry(term).or_default().push((id, freq));
            }
            let local = local_tool_name(&doc.name);
            index.docs.push(IndexedDoc {
                exact_name: normalize_name(&doc.name),
                exact_local: normalize_name(local),
                local_terms: tokenize(local),
                length,
            });
        }
        index
    }

    pub fn rank(
        &self,
        ranker: &Bm25Ranker,
        query: &str,
        candidates: impl IntoIterator<Item = usize>,
        limit: usize,
    ) -> Vec<(usize, f64)> {
        self.rank_candidates(ranker, query, candidates, limit, SearchMode::Discover)
    }

    pub(crate) fn rank_candidates(
        &self,
        ranker: &Bm25Ranker,
        query: &str,
        candidates: impl IntoIterator<Item = usize>,
        limit: usize,
        mode: SearchMode,
    ) -> Vec<(usize, f64)> {
        let mut terms: BTreeSet<_> = tokenize(query).into_iter().collect();
        // 只有顶层检索会改变后续声明。忽略 MCP 公共前缀，要求命中过半有效词。
        let min_coverage = if mode == SearchMode::Activate {
            terms.remove("mcp");
            terms.len() / 2 + 1
        } else {
            1
        };
        if limit == 0 || terms.is_empty() {
            return Vec::new();
        }
        let mut allowed = vec![false; self.docs.len()];
        let mut count = 0;
        let mut length = 0;
        for id in candidates {
            if !allowed[id] {
                allowed[id] = true;
                count += 1;
                length += self.docs[id].length;
            }
        }
        if count == 0 {
            return Vec::new();
        }
        let avg = (length as f64 / count as f64).max(1.0);
        let mut scores = HashMap::<usize, (usize, f64)>::new();
        let mut bonus = 0.0;
        for term in &terms {
            let postings = self.postings.get(term).map_or(&[][..], Vec::as_slice);
            let df = postings.iter().filter(|(id, _)| allowed[*id]).count();
            let idf = (1.0 + ((count - df) as f64 + 0.5) / (df as f64 + 0.5)).ln();
            bonus += idf;
            for (id, freq) in postings.iter().filter(|(id, _)| allowed[*id]) {
                let mut weight = f64::from(freq.field_weight);
                if freq.text > 0 {
                    let n = freq.text as f64;
                    let norm = ranker.k1
                        * (1.0 - ranker.b + ranker.b * self.docs[*id].length as f64 / avg);
                    weight += n * (ranker.k1 + 1.0) / (n + norm);
                }
                let (covered, score) = scores.entry(*id).or_default();
                *covered += usize::from(weight > 0.0);
                *score += idf * weight;
            }
        }
        let exact = normalize_name(query);
        let mut best = BinaryHeap::new();
        for (id, (covered, mut score)) in scores {
            if covered < min_coverage || score == 0.0 {
                continue;
            }
            let doc = &self.docs[id];
            if !doc.local_terms.is_empty() && doc.local_terms.iter().all(|t| terms.contains(t)) {
                score += bonus;
            }
            let hit = Hit {
                exact: exact == doc.exact_name || exact == doc.exact_local,
                covered,
                score,
                id,
            };
            best.push(Reverse(hit));
            if best.len() > limit {
                best.pop();
            }
        }
        let ranked = best.into_sorted_vec();
        // 已点名的工具只激活精确匹配项，避免顺带加载说明中提到它的其他工具。
        let exact_only =
            mode == SearchMode::Activate && ranked.first().is_some_and(|Reverse(h)| h.exact);
        ranked
            .into_iter()
            .take_while(|Reverse(h)| !exact_only || h.exact)
            .map(|Reverse(h)| (h.id, h.score))
            .collect()
    }
}

struct Hit {
    exact: bool,
    covered: usize,
    score: f64,
    id: usize,
}
impl Ord for Hit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.exact
            .cmp(&other.exact)
            .then(self.covered.cmp(&other.covered))
            .then_with(|| self.score.total_cmp(&other.score))
            .then_with(|| other.id.cmp(&self.id))
    }
}
impl PartialOrd for Hit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Hit {}

pub struct Bm25Ranker {
    pub k1: f64,
    pub b: f64,
}

impl Default for Bm25Ranker {
    fn default() -> Self {
        Self { k1: 1.2, b: 0.75 }
    }
}

impl Bm25Ranker {
    pub fn rank(
        &self,
        query: &str,
        documents: &[ToolSearchDocument],
        limit: usize,
    ) -> Vec<ToolSearchMatch> {
        Bm25Index::new(documents.iter().cloned())
            .rank(self, query, 0..documents.len(), limit)
            .into_iter()
            .map(|(id, score)| ToolSearchMatch {
                name: documents[id].name.clone(),
                score,
            })
            .collect()
    }
}
