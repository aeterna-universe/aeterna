//! Seeded synthetic graph generator with planted structure.
//!
//! Everything is derived from a SplitMix64 stream seeded by the caller, so
//! two calls with the same seed produce byte-identical fixtures.
//!
//! Planted structure (tenant A):
//! * chains whose answer node is exactly 2, 3 and 4 hops from the seed
//!   (intermediates only touch dead-end decoy leaves, so no shortcuts exist);
//! * hub nodes with a few hundred neighbours each; hub-noise seeds are linked
//!   to a hub in addition to the real 2-hop path to the answer;
//! * superseded facts: two `works_at` edges from one subject, the newer one
//!   carries `fact_seq = 2` and `supersedes = <old edge id>`;
//! * multi-anchor categories (tenant A only): queries with 2 or 3 seeds whose
//!   answer is the unique node within a per-seed hop budget of EVERY seed (see
//!   `add_multi_anchor`). They are generated after everything above from a
//!   separate RNG stream, so the pre-existing nodes, edges and queries are
//!   byte-identical to the fixture before these categories existed;
//! * tenant B is a smaller, structurally similar graph. Node ids are a global
//!   primary key in the store, so B uses a different id prefix (see the
//!   collision probe in the runner for what happens when ids really collide).

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Value, json};

pub const TENANT_A: &str = "eval-a";
pub const TENANT_B: &str = "eval-b";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    TwoHop,
    ThreeHop,
    FourHop,
    HubNoise,
    Superseded,
    MultiAnchor2,
    MultiAnchor3,
    MultiAnchorHub,
}

impl Category {
    pub const ALL: [Category; 8] = [
        Category::TwoHop,
        Category::ThreeHop,
        Category::FourHop,
        Category::HubNoise,
        Category::Superseded,
        Category::MultiAnchor2,
        Category::MultiAnchor3,
        Category::MultiAnchorHub,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Category::TwoHop => "2-hop",
            Category::ThreeHop => "3-hop",
            Category::FourHop => "4-hop",
            Category::HubNoise => "hub-noise",
            Category::Superseded => "superseded",
            Category::MultiAnchor2 => "multi-anchor-2",
            Category::MultiAnchor3 => "multi-anchor-3",
            Category::MultiAnchorHub => "multi-anchor-hub",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FxNode {
    pub id: String,
    pub label: String,
    pub properties: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FxEdge {
    pub id: String,
    pub source_id: String,
    pub target_id: String,
    pub relation: String,
    pub properties: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub id: String,
    pub category: Category,
    pub seeds: Vec<String>,
    /// Multi-anchor queries only (empty otherwise): the planted shortest-path
    /// distance from `seeds[i]` to the answer, which is also the hop budget
    /// of seed `i`: the answer is the only non-seed, non-hub node within
    /// `seed_hops[i]` hops of seed `i` for every `i`.
    pub seed_hops: Vec<usize>,
    /// Node ids that are correct answers.
    pub relevant: HashSet<String>,
    /// Node ids that are superseded (stale) answers for this query.
    pub stale: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TenantGraph {
    pub tenant_id: String,
    pub nodes: Vec<FxNode>,
    pub edges: Vec<FxEdge>,
    pub queries: Vec<Query>,
}

impl TenantGraph {
    pub fn node_ids(&self) -> HashSet<String> {
        self.nodes.iter().map(|n| n.id.clone()).collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fixture {
    pub seed: u64,
    pub a: TenantGraph,
    pub b: TenantGraph,
}

/// Sizing knobs for one tenant graph.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub background_nodes: usize,
    pub hubs: usize,
    pub hub_degree: usize,
    pub background_edges: usize,
    pub per_category: usize,
    /// Queries per multi-anchor category (0 = none).
    pub multi_anchor: usize,
}

impl Shape {
    pub const A: Shape = Shape {
        background_nodes: 1450,
        hubs: 6,
        hub_degree: 250,
        background_edges: 5500,
        per_category: 20,
        multi_anchor: 20,
    };
    pub const B: Shape = Shape {
        background_nodes: 300,
        hubs: 2,
        hub_degree: 100,
        background_edges: 900,
        per_category: 4,
        multi_anchor: 0,
    };
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

struct Builder {
    prefix: &'static str,
    salt: u64,
    nodes: Vec<FxNode>,
    edges: Vec<FxEdge>,
}

impl Builder {
    /// Ids are opaque hashes so lexicographic order carries no structure
    /// (the baseline breaks ties by id; this keeps that tie-break fair).
    fn node(&mut self, label: &str, properties: Value) -> String {
        let idx = self.nodes.len() as u64;
        let mut mix = SplitMix64(self.salt ^ idx.wrapping_mul(0xD6E8_FEB8_6659_FD93));
        let id = format!("{}{:016x}", self.prefix, mix.next_u64());
        self.nodes.push(FxNode {
            id: id.clone(),
            label: label.to_string(),
            properties,
        });
        id
    }

    fn edge(&mut self, src: &str, dst: &str, relation: &str, properties: Value) -> String {
        let id = format!("{}e{:06}", self.prefix, self.edges.len());
        self.edges.push(FxEdge {
            id: id.clone(),
            source_id: src.to_string(),
            target_id: dst.to_string(),
            relation: relation.to_string(),
            properties,
        });
        id
    }
}

const BG_RELATIONS: [&str; 4] = ["related_to", "part_of", "uses", "mentions"];

fn build_tenant(tenant_id: &str, prefix: &'static str, seed: u64, shape: Shape) -> TenantGraph {
    let mut rng = SplitMix64(seed);
    let mut b = Builder {
        prefix,
        salt: rng.next_u64(),
        nodes: Vec::new(),
        edges: Vec::new(),
    };
    let mut queries = Vec::new();

    let bg: Vec<String> = (0..shape.background_nodes)
        .map(|i| b.node("Entity", json!({ "name": format!("entity-{i}") })))
        .collect();
    let hubs: Vec<String> = (0..shape.hubs)
        .map(|i| b.node("Hub", json!({ "name": format!("hub-{i}") })))
        .collect();

    for hub in &hubs {
        let mut seen = HashSet::new();
        while seen.len() < shape.hub_degree.min(bg.len()) {
            seen.insert(rng.below(bg.len()));
        }
        let mut picked: Vec<usize> = seen.into_iter().collect();
        picked.sort_unstable();
        for i in picked {
            b.edge(hub, &bg[i], "mentions", json!({ "kind": "hub" }));
        }
    }

    for _ in 0..shape.background_edges {
        let x = rng.below(bg.len());
        let mut y = rng.below(bg.len());
        if x == y {
            y = (y + 1) % bg.len();
        }
        let rel = BG_RELATIONS[rng.below(BG_RELATIONS.len())];
        b.edge(&bg[x], &bg[y], rel, json!({ "kind": "background" }));
    }

    // Seed noise: a few ordinary background neighbours.
    let seed_noise = |b: &mut Builder, rng: &mut SplitMix64, seed_id: &str, n: usize| {
        for _ in 0..n {
            let t = rng.below(bg.len());
            b.edge(seed_id, &bg[t], "related_to", json!({ "kind": "noise" }));
        }
    };

    // (a) Multi-hop chains. Intermediates only touch dead-end decoy leaves.
    for (cat, hops) in [
        (Category::TwoHop, 2usize),
        (Category::ThreeHop, 3),
        (Category::FourHop, 4),
    ] {
        for q in 0..shape.per_category {
            let seed_id = b.node("Seed", json!({ "query": format!("{}-{q}", cat.as_str()) }));
            seed_noise(&mut b, &mut rng, &seed_id, 4);
            let mut prev = seed_id.clone();
            let mut answer = String::new();
            for step in 1..=hops {
                let last = step == hops;
                let label = if last { "Answer" } else { "Chain" };
                let node = b.node(label, json!({ "step": step }));
                b.edge(&prev, &node, "step", json!({ "chain": q, "step": step }));
                if !last {
                    for _ in 0..2 {
                        let leaf = b.node("Decoy", json!({}));
                        b.edge(&node, &leaf, "related_to", json!({ "kind": "decoy" }));
                    }
                }
                prev = node.clone();
                answer = node;
            }
            queries.push(Query {
                id: format!("{}-{q}", cat.as_str()),
                category: cat,
                seeds: vec![seed_id],
                seed_hops: Vec::new(),
                relevant: HashSet::from([answer]),
                stale: HashSet::new(),
            });
        }
    }

    // (b) Hub noise: the real answer is 2 hops away; the seed also touches a hub.
    for q in 0..shape.per_category {
        let seed_id = b.node("Seed", json!({ "query": format!("hub-noise-{q}") }));
        seed_noise(&mut b, &mut rng, &seed_id, 3);
        let hub = hubs[rng.below(hubs.len())].clone();
        b.edge(&seed_id, &hub, "mentions", json!({ "kind": "hub-link" }));
        let mid = b.node("Chain", json!({ "step": 1 }));
        let ans = b.node("Answer", json!({ "step": 2 }));
        b.edge(&seed_id, &mid, "step", json!({ "chain": q, "step": 1 }));
        b.edge(&mid, &ans, "step", json!({ "chain": q, "step": 2 }));
        for _ in 0..2 {
            let leaf = b.node("Decoy", json!({}));
            b.edge(&mid, &leaf, "related_to", json!({ "kind": "decoy" }));
        }
        queries.push(Query {
            id: format!("hub-noise-{q}"),
            category: Category::HubNoise,
            seeds: vec![seed_id],
            seed_hops: Vec::new(),
            relevant: HashSet::from([ans]),
            stale: HashSet::new(),
        });
    }

    // (c) Superseded facts. Recency lives in `fact_seq` because the schema has
    // no validity columns yet.
    for q in 0..shape.per_category {
        let subject = b.node("Subject", json!({ "query": format!("superseded-{q}") }));
        seed_noise(&mut b, &mut rng, &subject, 4);
        let old_org = b.node("Org", json!({ "name": format!("old-org-{q}") }));
        let new_org = b.node("Org", json!({ "name": format!("new-org-{q}") }));
        let old_edge = b.edge(
            &subject,
            &old_org,
            "works_at",
            json!({ "fact": "works_at", "fact_seq": 1 }),
        );
        b.edge(
            &subject,
            &new_org,
            "works_at",
            json!({ "fact": "works_at", "fact_seq": 2, "supersedes": old_edge }),
        );
        queries.push(Query {
            id: format!("superseded-{q}"),
            category: Category::Superseded,
            seeds: vec![subject],
            seed_hops: Vec::new(),
            relevant: HashSet::from([new_org]),
            stale: HashSet::from([old_org]),
        });
    }

    if shape.multi_anchor > 0 {
        add_multi_anchor(&mut b, &bg, &hubs, seed, shape.multi_anchor, &mut queries);
    }

    TenantGraph {
        tenant_id: tenant_id.to_string(),
        nodes: b.nodes,
        edges: b.edges,
        queries,
    }
}

/// Distinct RNG stream for the multi-anchor structures.
const MULTI_ANCHOR_STREAM: u64 = 0x4D55_4C54_4941_4E43;

/// Hop budgets for `multi-anchor-3`, rotated per query (mixed distances 1-3).
const BUDGETS_3: [[usize; 3]; 6] = [
    [1, 2, 3],
    [2, 3, 1],
    [3, 1, 2],
    [1, 3, 2],
    [3, 2, 1],
    [2, 1, 3],
];

/// Path of `len` edges from `from` to `to` through `len - 1` private chain
/// nodes, each with one dead-end decoy leaf (so intermediates are not bare).
fn connect(b: &mut Builder, from: &str, to: &str, len: usize, tag: usize) {
    let mut prev = from.to_string();
    for step in 1..len {
        let mid = b.node("Chain", json!({ "step": step }));
        b.edge(&prev, &mid, "step", json!({ "chain": tag, "step": step }));
        let leaf = b.node("Decoy", json!({}));
        b.edge(&mid, &leaf, "related_to", json!({ "kind": "decoy" }));
        prev = mid;
    }
    b.edge(&prev, to, "step", json!({ "chain": tag, "step": len }));
}

/// Multi-anchor queries. Per query: one Seed node per anchor; 4 private bg
/// noise neighbours per seed; paths of the planted length from every seed to
/// one Answer node; decoys reachable from only a subset of the seeds.
///
/// Uniqueness of the answer is enforced here by rejection sampling of the bg
/// noise (the planted paths and decoys are private, so only background
/// neighbourhoods can create an accidental second node inside every seed's
/// budget); the fast tests re-verify it with an independent BFS. Hub nodes are
/// never part of the ground truth: they are skipped as intermediates and as
/// answers, since the hubs are what the `multi-anchor-hub` noise is made of.
fn add_multi_anchor(
    b: &mut Builder,
    bg: &[String],
    hubs: &[String],
    seed: u64,
    per_cat: usize,
    queries: &mut Vec<Query>,
) {
    let mut rng = SplitMix64(seed ^ MULTI_ANCHOR_STREAM);
    let hub_set: HashSet<&str> = hubs.iter().map(String::as_str).collect();
    // Adjacency over every non-hub node (earlier structures included), rebuilt
    // per query. Hub edges are dropped: hubs are not traversable.
    let build_adj = |b: &Builder| -> (HashMap<String, usize>, Vec<Vec<usize>>) {
        let index: HashMap<String, usize> = b
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); b.nodes.len()];
        for e in &b.edges {
            if hub_set.contains(e.source_id.as_str()) || hub_set.contains(e.target_id.as_str()) {
                continue;
            }
            let (x, y) = (index[&e.source_id], index[&e.target_id]);
            adj[x].push(y);
            adj[y].push(x);
        }
        (index, adj)
    };
    let ball = |adj: &[Vec<usize>], roots: &[usize], radius: usize| -> HashSet<usize> {
        let mut seen: HashSet<usize> = roots.iter().copied().collect();
        let mut frontier: Vec<usize> = roots.to_vec();
        for _ in 0..radius {
            let mut next = Vec::new();
            for &n in &frontier {
                for &m in &adj[n] {
                    if seen.insert(m) {
                        next.push(m);
                    }
                }
            }
            frontier = next;
        }
        seen
    };

    for (cat, anchors) in [
        (Category::MultiAnchor2, 2usize),
        (Category::MultiAnchor3, 3),
        (Category::MultiAnchorHub, 2),
    ] {
        for q in 0..per_cat {
            let budgets: Vec<usize> = if anchors == 3 {
                BUDGETS_3[q % BUDGETS_3.len()].to_vec()
            } else {
                vec![2, 2]
            };
            // Noise: 4 distinct bg neighbours per seed; reject if some node is
            // inside every seed's budget ball.
            let (index, adj) = build_adj(b);
            let noise: Vec<Vec<usize>> = loop {
                let cand: Vec<Vec<usize>> = (0..anchors)
                    .map(|_| {
                        let mut v = Vec::new();
                        while v.len() < 4 {
                            let x = rng.below(bg.len());
                            if !v.contains(&x) {
                                v.push(x);
                            }
                        }
                        v
                    })
                    .collect();
                let mut common: Option<HashSet<usize>> = None;
                for (n, &bud) in cand.iter().zip(&budgets) {
                    let roots: Vec<usize> = n.iter().map(|&x| index[&bg[x]]).collect();
                    let bl = ball(&adj, &roots, bud - 1);
                    common = Some(match common {
                        None => bl,
                        Some(c) => c.intersection(&bl).copied().collect(),
                    });
                }
                if common.is_some_and(|c| c.is_empty()) {
                    break cand;
                }
            };

            let seeds: Vec<String> = (0..anchors)
                .map(|i| {
                    b.node(
                        "Seed",
                        json!({ "query": format!("{}-{q}", cat.as_str()), "anchor": i }),
                    )
                })
                .collect();
            for (s, n) in seeds.iter().zip(&noise) {
                for &x in n {
                    b.edge(s, &bg[x], "related_to", json!({ "kind": "noise" }));
                }
            }
            if cat == Category::MultiAnchorHub {
                let hub = hubs[rng.below(hubs.len())].clone();
                for s in &seeds {
                    b.edge(s, &hub, "mentions", json!({ "kind": "hub-link" }));
                }
            }

            let answer = b.node(
                "Answer",
                json!({ "query": format!("{}-{q}", cat.as_str()) }),
            );
            for (i, (s, &d)) in seeds.iter().zip(&budgets).enumerate() {
                connect(b, s, &answer, d, i);
            }
            // Decoys reachable from exactly one seed (2 hops, two leaves).
            for (i, s) in seeds.iter().enumerate() {
                let mid = b.node("Chain", json!({ "step": 1 }));
                b.edge(s, &mid, "step", json!({ "chain": 10 + i, "step": 1 }));
                for _ in 0..2 {
                    let leaf = b.node("Decoy", json!({}));
                    b.edge(&mid, &leaf, "related_to", json!({ "kind": "decoy" }));
                }
            }
            // Three seeds: a decoy for every pair, within both budgets.
            if anchors == 3 {
                for (i, j) in [(0usize, 1usize), (0, 2), (1, 2)] {
                    let d = b.node("Decoy", json!({ "pair": [i, j] }));
                    connect(b, &seeds[i], &d, budgets[i], 20 + i);
                    connect(b, &seeds[j], &d, budgets[j], 20 + j);
                }
            }
            queries.push(Query {
                id: format!("{}-{q}", cat.as_str()),
                category: cat,
                seeds,
                seed_hops: budgets,
                relevant: HashSet::from([answer]),
                stale: HashSet::new(),
            });
        }
    }
}

impl Fixture {
    pub fn generate(seed: u64) -> Fixture {
        Fixture {
            seed,
            a: build_tenant(TENANT_A, "n", seed, Shape::A),
            b: build_tenant(TENANT_B, "m", seed ^ 0xA5A5_5A5A_1234_5678, Shape::B),
        }
    }
}

/// Undirected shortest-path distance over a fixture edge list (ground-truth
/// check for the planted hop counts; independent of the store).
pub fn bfs_distance(edges: &[FxEdge], from: &str, to: &str) -> Option<usize> {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in edges {
        adj.entry(&e.source_id).or_default().push(&e.target_id);
        adj.entry(&e.target_id).or_default().push(&e.source_id);
    }
    let mut dist: HashMap<&str, usize> = HashMap::from([(from, 0)]);
    let mut queue = VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        if cur == to {
            return dist.get(cur).copied();
        }
        let d = dist[cur];
        for &n in adj.get(cur).map(Vec::as_slice).unwrap_or(&[]) {
            if !dist.contains_key(n) {
                dist.insert(n, d + 1);
                queue.push_back(n);
            }
        }
    }
    None
}

/// Undirected BFS distances from `from` that never enter or leave a node in
/// `blocked` (used to keep hub nodes out of the multi-anchor ground truth).
pub fn bfs_distances_avoiding(
    edges: &[FxEdge],
    from: &str,
    blocked: &HashSet<String>,
) -> HashMap<String, usize> {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in edges {
        if blocked.contains(&e.source_id) || blocked.contains(&e.target_id) {
            continue;
        }
        adj.entry(&e.source_id).or_default().push(&e.target_id);
        adj.entry(&e.target_id).or_default().push(&e.source_id);
    }
    let mut dist: HashMap<&str, usize> = HashMap::from([(from, 0)]);
    let mut queue = VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        let d = dist[cur];
        for &n in adj.get(cur).map(Vec::as_slice).unwrap_or(&[]) {
            if !dist.contains_key(n) {
                dist.insert(n, d + 1);
                queue.push_back(n);
            }
        }
    }
    dist.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}
