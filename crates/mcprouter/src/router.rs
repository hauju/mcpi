//! Tool selection: one Jev `choice` over the candidates plus a gate noul and a compound
//! noul, then a deterministic selection rule (cumulative probability, `k` bounds,
//! flat-distribution fallback, compound extension).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use crate::Entry;
use crate::bm25::Bm25;
use crate::jev::{Choice, Jev, Noul, Question};
use crate::retrieval::{self, Embedder, PastRequest, RetrievalStats};

const NONE_OPTION: &str = "none";
/// Below this the gate noul says the request wants no tool at all. 0.5 is the neutral point.
const GATE_FLOOR: f64 = 0.5;
/// A runner-up scoring at least this fraction of the winner makes the two
/// comparable, which is what "scored alike" has to mean: a ratio against the
/// field, never an absolute floor. A winner ten times its nearest rival is a
/// clear pick however small its probability, because a crowded catalog divides
/// the mass among everything it contains.
const UNCERTAIN_MARGIN: f64 = 0.5;
/// In flat mode, candidates below this probability are not returned (never fewer than one).
const MIN_FLAT_P: f64 = 0.001;
/// Above this the compound noul says the request asks for more than one thing.
const COMPOUND_FLOOR: f64 = 0.5;
/// For a compound request, tools at or above this probability are added past the cumulative
/// cutoff. A single choice puts the second wanted tool far below the first (0.03–0.21 on the
/// golden set) but well clear of the field, which scores ~0.
const COMPOUND_MIN_P: f64 = 0.02;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no upstream tools to route over")]
    NoCandidates,
    #[error(transparent)]
    Jev(#[from] crate::jev::Error),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RouterSettings {
    /// Default number of tools returned by `find_tools` when the caller passes no `k`.
    pub k_default: usize,
    /// Hard cap on `k`.
    pub k_max: usize,
    /// Tools are added in probability order until their cumulative probability reaches this.
    pub cumulative: f64,
    /// Below this max probability the distribution counts as flat and top-k is returned anyway —
    /// unless the top tool clearly leads its runner-up, which a crowded catalog makes common.
    pub flat_threshold: f64,
    /// Shortlist size sent to Jev; `0` sends every tool. BM25 picks it, fused with embeddings
    /// and routing memory when the router has an [`Embedder`].
    pub shortlist: usize,
    /// Requests longer than this are truncated before routing (characters).
    pub max_request_chars: usize,
    /// Tool descriptions are truncated to this many characters in the routing prompt.
    pub max_description_chars: usize,
    /// Gateway tool names that are also listed directly, so clients can call them without a
    /// `find_tools` round trip. `mcpi-cli stats` recommends candidates.
    pub expose_direct: Vec<String>,
}

impl Default for RouterSettings {
    fn default() -> Self {
        Self {
            k_default: 5,
            k_max: 10,
            cumulative: 0.5,
            flat_threshold: 0.3,
            shortlist: 0,
            max_request_chars: 8000,
            max_description_chars: 200,
            expose_direct: Vec::new(),
        }
    }
}

/// What the router concluded beyond the ranking itself.
///
/// Deliberately missing: "nothing in the catalog fits". A choice distribution
/// is relative — the probabilities sum to one, so with `n` candidates something
/// always scores at least `1/n`, and a low top means the field is crowded or
/// the tools tie, never that none of them work. Reading a weak spread as "no
/// match" would claim what the answer cannot say: four equally apt tools at
/// 0.24 with `none` at 0.04 is the model insisting a tool *is* wanted. That
/// verdict needs a question of its own — one noul asking whether any listed
/// tool serves the request — which is a fixed extra cost, not one per tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The request can be answered without calling anything — what the gate
    /// nouls measure, and what `none` winning the choice means.
    NoToolNeeded,
    /// Nothing leads: either the field scored alike or none of it scored high.
    /// The list is a set of candidates, not a ranking to trust. Which of the two
    /// produced it is not worth asserting — `flat` and the per-tool `p` are in
    /// the same payload for a caller that wants to look.
    Uncertain,
    /// The ranking means what it says.
    Ranked,
    /// No decision model ranked this, because none is configured or it could not
    /// be reached: the list is keyword order, and `p` is a share of the keyword score.
    Unranked,
}

impl Verdict {
    /// One line for the model reading the result. `None` when the ranking stands
    /// on its own and needs no explaining.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Verdict::NoToolNeeded => Some(
                "This request looks answerable without a tool call; the tools below are only the \
                 closest matches.",
            ),
            Verdict::Uncertain => Some(
                "No tool stands out here — read the schemas and pick on the merits, or ask again \
                 more specifically. This does not mean none of them fit.",
            ),
            Verdict::Ranked => None,
            Verdict::Unranked => Some(
                "These are keyword matches, not a ranking: read the descriptions and pick on the \
                 merits. If none fits, search again with other words a tool's name or \
                 description would use.",
            ),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Scored {
    pub key: String,
    pub p: f64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Routing {
    /// Every candidate considered, sorted by descending probability.
    pub candidates: Vec<Scored>,
    /// Indices into `candidates` that `find_tools` returns.
    pub selected: Vec<usize>,
    /// No tool clearly led (or `none` won): top-k returned anyway.
    pub flat: bool,
    pub p_none: f64,
    /// Mean of the "does this request need a tool at all" nouls.
    pub gate: f64,
    /// What the gate and the distribution together say about the list.
    pub verdict: Verdict,
    pub input_tokens: u64,
    pub latency_ms: u64,
    /// Which sources built the shortlist, when embeddings took part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval: Option<RetrievalStats>,
}

pub struct Router {
    /// `None` routes by keywords alone and sends nothing anywhere.
    jev: Option<Jev>,
    settings: RouterSettings,
    bm25: Option<Bm25>,
    onelines: Vec<String>,
    /// Only kept when there is a shortlist to build.
    embedder: Option<Arc<dyn Embedder>>,
    /// One per entry, positional like `onelines`. `None` when embedding the catalog failed.
    tool_vecs: Option<Vec<Vec<f32>>>,
    /// Past requests whose tool is in this catalog, as (entry index, request embedding).
    memory: Vec<(usize, Vec<f32>)>,
}

impl Router {
    /// Build a router over `entries`. Without a `jev`, tools are matched by keyword and no
    /// request leaves the process.
    ///
    /// With an `embedder`, a catalog larger than `settings.shortlist` is embedded here, once,
    /// and the shortlist fuses BM25 with embedding similarity and `memory`. Without one —
    /// or with a catalog small enough to send whole — `memory` is unused and routing is plain
    /// BM25 (or no shortlist at all).
    pub async fn new(
        jev: impl Into<Option<Jev>>,
        settings: RouterSettings,
        entries: &[Entry],
        embedder: Option<Arc<dyn Embedder>>,
        memory: Vec<PastRequest>,
    ) -> Self {
        let jev = jev.into();
        let onelines: Vec<String> = entries
            .iter()
            .map(|e| e.oneline(settings.max_description_chars))
            .collect();
        let bm25 = (settings.shortlist > 0 && entries.len() > settings.shortlist)
            .then(|| Bm25::new(onelines.iter().map(String::as_str)));
        let embedder = embedder.filter(|_| bm25.is_some());
        let mut tool_vecs = None;
        let mut memory_idx = Vec::new();
        if let Some(embedder) = &embedder {
            match embedder.embed(&onelines).await {
                Ok(v) if v.len() == onelines.len() => tool_vecs = Some(v),
                Ok(v) => tracing::warn!(
                    got = v.len(),
                    want = onelines.len(),
                    "embedder returned the wrong number of tool vectors; no embedding ranking"
                ),
                Err(e) => {
                    tracing::warn!(error = %e, "could not embed the catalog; no embedding ranking")
                }
            }
            let index: HashMap<&str, usize> = entries
                .iter()
                .enumerate()
                .map(|(i, e)| (e.key.as_str(), i))
                .collect();
            memory_idx = memory
                .into_iter()
                .filter_map(|m| Some((*index.get(m.tool_key.as_str())?, m.embedding)))
                .collect();
        }
        Self {
            jev,
            settings,
            bm25,
            onelines,
            embedder,
            tool_vecs,
            memory: memory_idx,
        }
    }

    /// Whether tools are matched by keyword because no decision model is configured.
    pub fn keyword_only(&self) -> bool {
        self.jev.is_none()
    }

    pub fn settings(&self) -> &RouterSettings {
        &self.settings
    }

    /// Rank `entries` (the same slice `new` was built from) for `request`.
    pub async fn route(
        &self,
        entries: &[Entry],
        request: &str,
        k: Option<usize>,
    ) -> Result<Routing, Error> {
        // `onelines` and the BM25 index are positional over the construction slice; a
        // different slice would route over the wrong descriptions without failing.
        assert_eq!(
            entries.len(),
            self.onelines.len(),
            "Router::route called with a different catalog than Router::new"
        );
        let k = k
            .unwrap_or(self.settings.k_default)
            .clamp(1, self.settings.k_max);
        let request = truncate_chars(request, self.settings.max_request_chars);
        let (candidates, retrieval) = self.shortlist(entries.len(), &request).await;
        if candidates.is_empty() {
            return Err(Error::NoCandidates);
        }
        let Some(jev) = &self.jev else {
            return Ok(self.keyword_order(entries, &request, &candidates, k, retrieval));
        };

        let mut criteria: BTreeMap<String, String> = candidates
            .iter()
            .map(|&i| (entries[i].key.clone(), self.onelines[i].clone()))
            .collect();
        criteria.insert(
            NONE_OPTION.into(),
            "No tool is needed; the request can be answered directly.".into(),
        );
        let questions: BTreeMap<String, Question> = [
            (
                "pick",
                Question::Choice(Choice {
                    instructions: "Which of these tools, if any, is the right one to call to fulfil the user's request in `request`?".into(),
                    criteria,
                }),
            ),
            (
                "acts",
                Question::Noul(Noul {
                    instructions: "Does `request` ask the assistant to act on the user's systems, accounts or data, rather than merely explain something?".into(),
                }),
            ),
            (
                "compound",
                Question::Noul(Noul {
                    instructions: "Does `request` ask for two or more separate things that would each need its own tool call?".into(),
                }),
            ),
        ]
        .into_iter()
        .map(|(k, q)| (k.to_string(), q))
        .collect();

        let started = Instant::now();
        // A decision-model outage must not take discovery down with it: fall back to the
        // keyword order the shortlist already has, and say that it is not a ranking.
        let answers = match jev
            .system_one(&serde_json::json!({ "request": request }), &questions)
            .await
        {
            Ok(a) if a.choices.contains_key("pick") => a,
            Ok(_) => {
                tracing::warn!("Jev returned no pick; returning keyword order");
                return Ok(self.keyword_order(entries, &request, &candidates, k, retrieval));
            }
            Err(e) => {
                tracing::warn!(error = %e, "Jev unavailable; returning keyword order");
                return Ok(self.keyword_order(entries, &request, &candidates, k, retrieval));
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;

        let pick = answers
            .choices
            .get("pick")
            .ok_or_else(|| crate::jev::Error::MissingAnswer("pick".into()))?;
        // A missing answer reads as 0.5, which quietly switches the gate or the compound
        // extension off. Say so, rather than route on a guess nobody can see.
        let noul = |name: &str| {
            answers.nouls.get(name).copied().unwrap_or_else(|| {
                tracing::warn!(question = name, "Jev returned no answer; reading it as 0.5");
                0.5
            })
        };
        // One noul, not three: the decision-model APIs cap a request at three questions
        // (pick, acts, compound), and "answerable with prose alone" only repeated the
        // choice's own `none` option.
        let gate = noul("acts");
        let p_none = pick.probabilities.get(NONE_OPTION).copied().unwrap_or(0.0);

        let mut scored: Vec<Scored> = candidates
            .iter()
            .map(|&i| Scored {
                key: entries[i].key.clone(),
                p: pick
                    .probabilities
                    .get(&entries[i].key)
                    .copied()
                    .unwrap_or(0.0),
            })
            .collect();
        // An absent key reads as 0, so a response keyed differently than the criteria
        // would silently collapse the ranking to flat. Say so when most are missing.
        let missing = candidates
            .iter()
            .filter(|&&i| !pick.probabilities.contains_key(&entries[i].key))
            .count();
        if missing * 2 > candidates.len() {
            tracing::warn!(
                missing,
                candidates = candidates.len(),
                "Jev returned no probability for most candidates"
            );
        }
        scored.sort_by(|a, b| b.p.total_cmp(&a.p).then_with(|| a.key.cmp(&b.key)));

        let compound = noul("compound") > COMPOUND_FLOOR;
        let (selected, flat) = select(&scored, p_none, k, compound, &self.settings);
        let top = scored.first().map_or(0.0, |x| x.p);
        let runner_up = scored.get(1).map_or(0.0, |x| x.p);
        let verdict = verdict(flat, top, runner_up, p_none, gate);
        Ok(Routing {
            candidates: scored,
            selected,
            flat,
            p_none,
            gate,
            verdict,
            input_tokens: answers.input_tokens,
            latency_ms,
            retrieval,
        })
    }

    /// `candidates` (shortlist order) as a routing without Jev: the top `k` in keyword
    /// order. A catalog small enough to skip the shortlist arrives in catalog order, so it
    /// is sorted by BM25 here; a shortlist keeps its own order, which may carry embedding
    /// and memory votes BM25 alone would lose.
    ///
    /// When keywords are all there is, a tool sharing no word with the request is filler in
    /// catalog order, so it is not selected, and nothing may be.
    fn keyword_order(
        &self,
        entries: &[Entry],
        request: &str,
        candidates: &[usize],
        k: usize,
        retrieval: Option<RetrievalStats>,
    ) -> Routing {
        let fresh;
        let index = match &self.bm25 {
            Some(index) => index,
            None => {
                fresh = Bm25::new(self.onelines.iter().map(String::as_str));
                &fresh
            }
        };
        let score: HashMap<usize, f64> = index.ranked(request).into_iter().collect();
        let of = |i: &usize| score.get(i).copied().unwrap_or(0.0).max(0.0);
        let mut order = candidates.to_vec();
        if self.bm25.is_none() {
            order.sort_by(|a, b| of(b).total_cmp(&of(a)).then_with(|| a.cmp(b)));
        }
        let total: f64 = order.iter().map(of).sum();
        let candidates: Vec<Scored> = order
            .iter()
            .map(|i| Scored {
                key: entries[*i].key.clone(),
                p: if total > 0.0 { of(i) / total } else { 0.0 },
            })
            .collect();
        let matches = if self.keyword_only() && retrieval.is_none() {
            candidates.iter().filter(|c| c.p > 0.0).count()
        } else {
            candidates.len()
        };
        Routing {
            selected: (0..k.min(matches)).collect(),
            candidates,
            flat: true,
            p_none: 0.0,
            gate: 0.5,
            verdict: Verdict::Unranked,
            input_tokens: 0,
            latency_ms: 0,
            retrieval,
        }
    }

    /// The catalog indices Jev ranks for `request`: every tool when the catalog fits, else the
    /// top `shortlist` by BM25 — fused with embeddings and memory when there is an embedder.
    async fn shortlist(
        &self,
        n_entries: usize,
        request: &str,
    ) -> (Vec<usize>, Option<RetrievalStats>) {
        let Some(index) = &self.bm25 else {
            return ((0..n_entries).collect(), None);
        };
        let n = self.settings.shortlist;
        let Some(embedder) = &self.embedder else {
            return (index.top(request, n), None);
        };

        let started = Instant::now();
        let query = match embedder.embed(&[request.to_string()]).await {
            Ok(mut v) if v.len() == 1 => v.pop(),
            Ok(v) => {
                tracing::warn!(
                    got = v.len(),
                    "embedder returned the wrong number of vectors"
                );
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not embed the request; shortlisting by BM25");
                None
            }
        };
        let embed_ms = query.as_ref().map(|_| started.elapsed().as_millis() as u64);

        // Each source votes with its own top `n` only. Fused over full rankings, a tool that
        // one source ranks first and the other not at all loses to any tool both rank
        // middling — exactly the paraphrase this exists to catch. Every document in BM25
        // order is kept for padding: the zero-score tail is filler, not a vote.
        let ranked = index.ranked(request);
        let lexical: Vec<usize> = ranked
            .iter()
            .take_while(|(_, s)| *s > 0.0)
            .take(n)
            .map(|(i, _)| *i)
            .collect();
        let dense: Vec<usize> = match (&query, &self.tool_vecs) {
            (Some(q), Some(tools)) => retrieval::rank_by_cosine(q, tools)
                .into_iter()
                .take(n)
                .collect(),
            _ => Vec::new(),
        };
        let remembered: Vec<usize> = query
            .as_ref()
            .map(|q| retrieval::rank_by_memory(q, &self.memory))
            .unwrap_or_default();

        let mut out: Vec<usize> = retrieval::rrf(&[&lexical, &dense, &remembered]);
        out.truncate(n);
        for (i, _) in &ranked {
            if out.len() >= n {
                break;
            }
            if !out.contains(i) {
                out.push(*i);
            }
        }

        let count = |list: &[usize]| out.iter().filter(|i| list.contains(i)).count();
        let bm25_top: Vec<usize> = ranked.iter().take(n).map(|(i, _)| *i).collect();
        let stats = RetrievalStats {
            bm25: count(&lexical),
            embedding: count(&dense),
            memory: count(&remembered),
            beyond_bm25: out.iter().filter(|i| !bm25_top.contains(i)).count(),
            embed_ms,
        };
        (out, Some(stats))
    }
}

/// Read the gate and the distribution together.
///
/// Takes `select`'s own `flat` rather than recomputing a variant of it, so the
/// two fields in one payload cannot contradict each other: a flat ranking is
/// never `Ranked`, and `Ranked` always means a clear winner.
///
/// The gate answers "does this need a tool at all". It decides only where the
/// choice has no strong opinion of its own — a generic noul must not
/// overrule a distribution built over the actual catalog, which would steer a
/// model away from a tool the router rated 0.85. See [`Verdict`] for the
/// verdict this deliberately cannot reach.
fn verdict(flat: bool, top: f64, runner_up: f64, p_none: f64, gate: f64) -> Verdict {
    // Strictly greater: a tie is the model having no opinion, which `flat`
    // already carries, not a positive claim that no tool is wanted.
    if p_none > top || (gate < GATE_FLOOR && flat) {
        return Verdict::NoToolNeeded;
    }
    if flat || runner_up >= top * UNCERTAIN_MARGIN {
        return Verdict::Uncertain;
    }
    Verdict::Ranked
}

/// Deterministic selection over a descending-sorted distribution.
/// Adds tools until cumulative probability reaches `cumulative`, capped at `k`, never empty.
/// A `compound` request keeps adding past that point while tools score `COMPOUND_MIN_P`: one
/// choice cannot put mass on two answers, so the second tool a request needs trails far behind.
/// If `none` beats the top tool, or the top tool is below `flat_threshold` without clearly
/// leading its runner-up (see [`UNCERTAIN_MARGIN`]), the distribution is flat and the top `k`
/// (minus zero-mass padding) are returned instead.
fn select(
    sorted: &[Scored],
    p_none: f64,
    k: usize,
    compound: bool,
    s: &RouterSettings,
) -> (Vec<usize>, bool) {
    let top = sorted.first().map_or(0.0, |x| x.p);
    let runner_up = sorted.get(1).map_or(0.0, |x| x.p);
    let flat = p_none >= top || (top < s.flat_threshold && runner_up >= top * UNCERTAIN_MARGIN);
    if flat {
        let n = sorted
            .iter()
            .take(k)
            .filter(|x| x.p >= MIN_FLAT_P)
            .count()
            .max(1)
            .min(sorted.len());
        return ((0..n).collect(), true);
    }
    let mut out = Vec::new();
    let mut cum = 0.0;
    for (i, x) in sorted.iter().enumerate().take(k) {
        if cum >= s.cumulative && !(compound && x.p >= COMPOUND_MIN_P) {
            break;
        }
        out.push(i);
        cum += x.p;
    }
    (out, false)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;
    use crate::retrieval::EmbedError;
    use rmcp::model::{JsonObject, Tool};

    fn entry(key: &str, desc: &str) -> Entry {
        Entry {
            key: key.into(),
            server: "s".into(),
            tool: Tool::new(
                key.to_string(),
                desc.to_string(),
                Arc::new(JsonObject::new()),
            ),
        }
    }

    /// Words that mean the same thing share a dimension; every other word is invisible. So a
    /// paraphrase lands next to its tool without sharing a single token with it.
    struct Concepts;

    const CONCEPTS: &[&[&str]] = &[
        &["email", "mail", "note", "message"],
        &["send", "dispatch", "deliver"],
        &["widgets", "gadgets"],
        &["inbox", "mailbox"],
    ];

    fn concepts(text: &str) -> Vec<f32> {
        let mut v = vec![0.0; CONCEPTS.len()];
        for term in crate::bm25::tokenize(text) {
            for (dim, words) in CONCEPTS.iter().enumerate() {
                if words.contains(&term.as_str()) {
                    v[dim] += 1.0;
                }
            }
        }
        v
    }

    impl Embedder for Concepts {
        fn embed<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedError>> {
            Box::pin(async move { Ok(texts.iter().map(|t| concepts(t)).collect()) })
        }
    }

    struct Broken;

    impl Embedder for Broken {
        fn embed<'a>(
            &'a self,
            _texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedError>> {
            Box::pin(async { Err(EmbedError("model unavailable".into())) })
        }
    }

    const SHORTLIST: usize = 5;

    /// Sixty fillers that share "my" and "to" with the requests below, so BM25 fills its
    /// shortlist with them, plus two tools no request shares a word with.
    fn catalog() -> Vec<Entry> {
        let mut entries: Vec<Entry> = (0..60)
            .map(|i| {
                entry(
                    &format!("tool_{i}"),
                    &format!("lists my widgets to page {i}"),
                )
            })
            .collect();
        entries.push(entry("send_email", "send an email via gmail"));
        entries.push(entry("archive_thread", "archive old conversations"));
        entries
    }

    fn settings() -> RouterSettings {
        RouterSettings {
            shortlist: SHORTLIST,
            ..RouterSettings::default()
        }
    }

    async fn router(
        entries: &[Entry],
        embedder: Option<Arc<dyn Embedder>>,
        memory: Vec<PastRequest>,
    ) -> Router {
        let jev = Jev::new("test-key", crate::jev::DEFAULT_MODEL).unwrap();
        Router::new(jev, settings(), entries, embedder, memory).await
    }

    fn keys<'a>(entries: &'a [Entry], idx: &[usize]) -> Vec<&'a str> {
        idx.iter().map(|&i| entries[i].key.as_str()).collect()
    }

    const PARAPHRASE: &str = "dispatch a note to my boss";

    #[tokio::test]
    async fn a_paraphrase_with_no_shared_word_still_reaches_jev() {
        let entries = catalog();
        let plain = router(&entries, None, Vec::new()).await;
        let (bm25, stats) = plain.shortlist(entries.len(), PARAPHRASE).await;
        assert!(stats.is_none());
        assert!(
            !keys(&entries, &bm25).contains(&"send_email"),
            "the premise: BM25 alone drops it"
        );

        let hybrid = router(&entries, Some(Arc::new(Concepts)), Vec::new()).await;
        let (fused, stats) = hybrid.shortlist(entries.len(), PARAPHRASE).await;
        assert_eq!(fused.len(), SHORTLIST);
        assert!(keys(&entries, &fused).contains(&"send_email"));
        let stats = stats.expect("embeddings took part");
        assert_eq!((stats.embedding, stats.beyond_bm25), (1, 1));
        assert!(stats.embed_ms.is_some());
    }

    #[tokio::test]
    async fn a_memory_vote_alone_pulls_a_tool_in() {
        let entries = catalog();
        let request = "clean up my mailbox";
        // "archive old conversations" has no concept the stub knows: only memory can vote.
        let forgetful = router(&entries, Some(Arc::new(Concepts)), Vec::new()).await;
        let (without, _) = forgetful.shortlist(entries.len(), request).await;
        assert!(!keys(&entries, &without).contains(&"archive_thread"));

        let memory = vec![
            PastRequest {
                tool_key: "archive_thread".into(),
                embedding: concepts("tidy the inbox"),
            },
            // A tool that left the catalog is ignored, not an error.
            PastRequest {
                tool_key: "gone".into(),
                embedding: concepts("inbox"),
            },
        ];
        let remembering = router(&entries, Some(Arc::new(Concepts)), memory).await;
        let (with, stats) = remembering.shortlist(entries.len(), request).await;
        assert!(keys(&entries, &with).contains(&"archive_thread"));
        assert_eq!(stats.unwrap().memory, 1);
    }

    #[tokio::test]
    async fn no_embedder_is_todays_bm25_shortlist_exactly() {
        let entries = catalog();
        let onelines: Vec<String> = entries
            .iter()
            .map(|e| e.oneline(settings().max_description_chars))
            .collect();
        let today = Bm25::new(onelines.iter().map(String::as_str));
        let memory = vec![PastRequest {
            tool_key: "send_email".into(),
            embedding: vec![1.0, 0.0, 0.0, 0.0],
        }];
        let r = router(&entries, None, memory).await;
        for request in [PARAPHRASE, "widgets page 7", "nothing matches"] {
            let (got, stats) = r.shortlist(entries.len(), request).await;
            assert_eq!(got, today.top(request, SHORTLIST), "{request}");
            assert!(stats.is_none());
        }
    }

    #[tokio::test]
    async fn a_failing_embedder_falls_back_to_bm25() {
        let entries = catalog();
        let plain = router(&entries, None, Vec::new()).await;
        let broken = router(&entries, Some(Arc::new(Broken)), Vec::new()).await;
        for request in [PARAPHRASE, "widgets page 7"] {
            let (want, _) = plain.shortlist(entries.len(), request).await;
            let (got, stats) = broken.shortlist(entries.len(), request).await;
            assert_eq!(got, want, "{request}");
            let stats = stats.expect("an embedder was configured");
            assert_eq!(
                (stats.embedding, stats.memory, stats.embed_ms),
                (0, 0, None)
            );
        }
    }

    #[tokio::test]
    async fn without_a_model_only_tools_sharing_a_word_are_returned() {
        let mut entries = catalog();
        entries.push(entry("draft_email", "write an email without sending it"));
        for shortlist in [0, SHORTLIST] {
            let settings = RouterSettings {
                shortlist,
                ..RouterSettings::default()
            };
            let r = Router::new(None::<Jev>, settings, &entries, None, Vec::new()).await;
            let names = |routing: &Routing| -> Vec<String> {
                routing
                    .selected
                    .iter()
                    .map(|&i| routing.candidates[i].key.clone())
                    .collect()
            };

            let found = r.route(&entries, "send email", None).await.unwrap();
            assert_eq!(names(&found), ["send_email", "draft_email"], "{shortlist}");
            assert_eq!(found.verdict, Verdict::Unranked);
            assert_eq!(found.input_tokens, 0);

            let nothing = r.route(&entries, "refund invoice", None).await.unwrap();
            assert!(names(&nothing).is_empty(), "{shortlist}");
            assert_eq!(nothing.verdict, Verdict::Unranked);
        }
    }

    /// A Jev that answers every request with `status` and `body`.
    async fn jev_answering(status: &'static str, body: &'static str) -> Jev {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0; 16384];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        Jev::new("k", "m").unwrap().with_base_url(base)
    }

    /// A refused request (non-retryable) and an answer without `pick` both fall back to
    /// keyword order; a small catalog is sorted by BM25, not left in catalog order.
    #[tokio::test]
    async fn a_jev_failure_returns_keyword_order_not_an_error() {
        let entries: Vec<Entry> = catalog().into_iter().rev().take(SHORTLIST).collect();
        for jev in [
            jev_answering("400 Bad Request", r#"{"error":"nope"}"#).await,
            jev_answering("200 OK", r#"{"answers":{}}"#).await,
        ] {
            let r = Router::new(jev, settings(), &entries, None, Vec::new()).await;
            let routing = r.route(&entries, "send an email", Some(2)).await.unwrap();
            assert_eq!(routing.verdict, Verdict::Unranked);
            assert_eq!(routing.selected, vec![0, 1]);
            assert_eq!(routing.candidates[0].key, "send_email");
            let sum: f64 = routing.candidates.iter().map(|c| c.p).sum();
            assert!((sum - 1.0).abs() < 1e-9, "{sum}");
        }
    }

    /// With a shortlist, the fallback keeps the shortlist's order: it may carry
    /// embedding votes that BM25 alone would lose.
    #[tokio::test]
    async fn the_fallback_keeps_the_shortlist_order() {
        let entries = catalog();
        let jev = jev_answering("400 Bad Request", "{}").await;
        let r = Router::new(
            jev,
            settings(),
            &entries,
            Some(Arc::new(Concepts)),
            Vec::new(),
        )
        .await;
        let (shortlist, _) = r.shortlist(entries.len(), PARAPHRASE).await;
        let routing = r
            .route(&entries, PARAPHRASE, Some(SHORTLIST))
            .await
            .unwrap();
        let got: Vec<&str> = routing.candidates.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(got, keys(&entries, &shortlist));
        assert!(got.contains(&"send_email"));
    }

    #[tokio::test]
    async fn a_catalog_that_fits_goes_to_jev_whole() {
        let entries: Vec<Entry> = catalog().into_iter().take(SHORTLIST).collect();
        let r = router(&entries, Some(Arc::new(Broken)), Vec::new()).await;
        let (got, stats) = r.shortlist(entries.len(), PARAPHRASE).await;
        assert_eq!(got, (0..SHORTLIST).collect::<Vec<_>>());
        assert!(stats.is_none());
    }

    fn s(keys: &[(&str, f64)]) -> Vec<Scored> {
        keys.iter()
            .map(|(k, p)| Scored {
                key: k.to_string(),
                p: *p,
            })
            .collect()
    }

    /// A flat ranking is read against the gate: the nouls decide only where the
    /// choice itself has no opinion.
    #[test]
    fn a_weak_spread_is_read_against_the_gate() {
        assert_eq!(verdict(true, 0.2, 0.15, 0.05, 0.9), Verdict::Uncertain);
        assert_eq!(verdict(true, 0.2, 0.15, 0.05, 0.2), Verdict::NoToolNeeded);
    }

    /// Four equally apt tools split the vote; `none` at 0.04 says a tool *is*
    /// wanted. The verdict may not read that as a catalog that cannot serve the
    /// request, and the note may not imply one.
    #[test]
    fn tools_that_tie_are_uncertain_never_a_verdict_on_the_catalog() {
        assert_eq!(verdict(true, 0.24, 0.24, 0.04, 0.9), Verdict::Uncertain);
        assert!(
            Verdict::Uncertain
                .note()
                .is_some_and(|n| n.contains("does not mean none of them fit")),
            "the note must not imply a missing capability"
        );
    }

    /// A crowded catalog divides the probability mass, so the winner's absolute
    /// value says nothing on its own. Ten times the runner-up is a clear pick at
    /// 0.29 exactly as it would be at 0.9.
    #[test]
    fn a_clear_winner_stays_clear_however_crowded_the_field() {
        assert_eq!(verdict(false, 0.29, 0.03, 0.02, 0.9), Verdict::Ranked);
        // Halve the margin and the two become comparable.
        assert_eq!(verdict(false, 0.29, 0.15, 0.02, 0.9), Verdict::Uncertain);
    }

    /// The gate is generic; the choice is built over the real catalog. A
    /// confident pick must survive nouls that read the request as conversational.
    #[test]
    fn the_gate_does_not_overrule_a_confident_choice() {
        assert_eq!(verdict(false, 0.85, 0.05, 0.01, 0.433), Verdict::Ranked);
    }

    /// `flat` and `verdict` come out of the same numbers and must never
    /// disagree: an unreliable ranking cannot also be one that means what it says.
    #[test]
    fn a_flat_ranking_is_never_ranked() {
        for (top, runner_up, p_none, gate) in [
            (0.40, 0.05, 0.40, 0.9),
            (0.29, 0.03, 0.02, 0.9),
            (0.20, 0.19, 0.01, 0.9),
        ] {
            assert_ne!(
                verdict(true, top, runner_up, p_none, gate),
                Verdict::Ranked,
                "flat ranking reported as trustworthy: {top} / {runner_up}"
            );
        }
    }

    #[test]
    fn none_winning_the_choice_reads_as_no_tool_needed() {
        // Even a confident top tool loses to a `none` the model rates higher.
        assert_eq!(verdict(false, 0.4, 0.1, 0.45, 0.9), Verdict::NoToolNeeded);
        assert_eq!(verdict(false, 0.4, 0.1, 0.05, 0.9), Verdict::Ranked);
    }

    /// Every verdict but `Ranked` has to say something, or the field tells the
    /// model nothing it can act on.
    #[test]
    fn only_a_plain_ranking_goes_unexplained() {
        assert!(Verdict::Ranked.note().is_none());
        assert!(Verdict::Uncertain.note().is_some());
        assert!(Verdict::NoToolNeeded.note().is_some());
    }

    /// `select` and `verdict` together: a winner ten times its runner-up in a
    /// crowded catalog is not flat, so it reaches `Ranked` as the margin promises.
    #[test]
    fn a_crowded_clear_winner_is_ranked_end_to_end() {
        let st = RouterSettings::default();
        let sorted = s(&[("a", 0.25), ("b", 0.025), ("c", 0.02)]);
        let (selected, flat) = select(&sorted, 0.01, 5, false, &st);
        assert!(!flat, "a clear lead below flat_threshold is not flat");
        assert_eq!(selected[0], 0);
        assert_eq!(verdict(flat, 0.25, 0.025, 0.01, 0.9), Verdict::Ranked);
    }

    #[test]
    fn cumulative_rule_stops_at_half() {
        let st = RouterSettings::default();
        let sorted = s(&[("a", 0.4), ("b", 0.2), ("c", 0.1)]);
        assert_eq!(select(&sorted, 0.05, 5, false, &st), (vec![0, 1], false));
    }

    #[test]
    fn confident_top_returns_one() {
        let st = RouterSettings::default();
        assert_eq!(
            select(&s(&[("a", 0.9), ("b", 0.05)]), 0.01, 5, false, &st),
            (vec![0], false)
        );
    }

    #[test]
    fn compound_extends_past_the_cutoff() {
        let st = RouterSettings::default();
        let sorted = s(&[("a", 0.8), ("b", 0.15), ("c", 0.03), ("d", 0.01)]);
        assert_eq!(select(&sorted, 0.01, 5, false, &st), (vec![0], false));
        assert_eq!(select(&sorted, 0.01, 5, true, &st), (vec![0, 1, 2], false));
        assert_eq!(select(&sorted, 0.01, 2, true, &st), (vec![0, 1], false));
    }

    #[test]
    fn k_caps_selection() {
        let st = RouterSettings::default();
        let sorted = s(&[("a", 0.31), ("b", 0.1), ("c", 0.05), ("d", 0.04)]);
        assert_eq!(select(&sorted, 0.0, 2, false, &st), (vec![0, 1], false));
    }

    #[test]
    fn flat_returns_top_k_without_zero_padding() {
        let st = RouterSettings::default();
        let sorted = s(&[("a", 0.2), ("b", 0.15), ("c", 0.1), ("d", 0.05)]);
        assert_eq!(select(&sorted, 0.1, 3, false, &st), (vec![0, 1, 2], true));
        assert_eq!(
            select(&s(&[("a", 0.4), ("b", 0.1)]), 0.45, 5, false, &st),
            (vec![0, 1], true)
        );
        assert_eq!(
            select(
                &s(&[("a", 0.25), ("b", 0.0), ("c", 0.0)]),
                0.7,
                5,
                false,
                &st
            ),
            (vec![0], true)
        );
    }
}
