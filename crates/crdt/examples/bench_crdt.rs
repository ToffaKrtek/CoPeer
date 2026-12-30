//! Synthetic CRDT benchmark (task 3.1): 5 nodes, 1000 local operations, full-mesh sync.
//!
//! Every library receives the same generated edit script per node (deterministic PRNG,
//! different seed per node, so the replicas genuinely diverge before the sync phase).
//!
//! Run: `cargo run -p crdt --release --example bench_crdt`

use std::str::FromStr;
use std::time::{Duration, Instant};

use automerge::transaction::Transactable;
use automerge::{ActorId, AutoCommit, ObjId, ObjType, ReadDoc, ROOT};
use diamond_types::list::{Branch, OpLog};
use loro::{ExportMode, LoroDoc};

const NODES: usize = 5;
const OPS_PER_NODE: usize = 200; // 5 nodes * 200 ops = 1000 operations total
const BASE_TEXT: &str = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do \
                        eiusmod tempor incididunt ut labore et dolore magna aliqua.";

/// xorshift64 — deterministic PRNG so every library faces the same workload.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn word(&mut self) -> String {
        const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz ";
        let len = 1 + self.below(8);
        (0..len)
            .map(|_| CHARS[self.below(CHARS.len())] as char)
            .collect()
    }
}

/// One generated edit request. Positions are hints, clamped to the real document
/// length at apply time (replicas diverge, so the same hint may land differently).
#[derive(Clone)]
struct ScriptOp {
    insert: bool,
    pos_hint: usize,
    len_hint: usize,
    text: String,
}

fn gen_script(seed: u64) -> Vec<ScriptOp> {
    let mut rng = Rng::new(seed);
    (0..OPS_PER_NODE)
        .map(|_| {
            let insert = rng.below(100) < 70; // 70% inserts, 30% deletes
            ScriptOp {
                insert,
                pos_hint: rng.below(4096),
                len_hint: 1 + rng.below(5),
                text: rng.word(),
            }
        })
        .collect()
}

fn clamp_pos(hint: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        hint % len
    }
}

#[derive(Default)]
struct BenchResult {
    local: Duration,
    export: Option<Duration>,
    sync: Duration,
    final_len: usize,
    converged: bool,
    state_bytes: Option<usize>,
    op_count: Option<usize>,
}

impl BenchResult {
    fn total(&self) -> Duration {
        self.local + self.export.unwrap_or_default() + self.sync
    }
}

fn report(name: &str, r: &BenchResult) {
    println!("{name}:");
    println!("  local ops : {:>10.2} ms", r.local.as_secs_f64() * 1e3);
    if let Some(d) = r.export {
        println!("  export    : {:>10.2} ms", d.as_secs_f64() * 1e3);
    }
    println!("  mesh sync : {:>10.2} ms", r.sync.as_secs_f64() * 1e3);
    println!("  total     : {:>10.2} ms", r.total().as_secs_f64() * 1e3);
    println!("  final len : {}", r.final_len);
    println!("  converged : {}", r.converged);
    if let Some(b) = r.state_bytes {
        println!("  state size: {} bytes", b);
    }
    if let Some(n) = r.op_count {
        println!("  oplog ops : {}", n);
    }
    println!();
}

fn bench_loro(scripts: &[Vec<ScriptOp>]) -> BenchResult {
    let mut res = BenchResult::default();
    let mut docs = Vec::with_capacity(NODES);

    let t0 = Instant::now();
    for script in scripts {
        let doc = LoroDoc::new();
        let text = doc.get_text("t");
        text.insert(0, BASE_TEXT).unwrap();
        let mut len = text.len_unicode();
        for op in script {
            let pos = clamp_pos(op.pos_hint, len);
            if op.insert {
                text.insert(pos, &op.text).unwrap();
                len += op.text.chars().count();
            } else if len > 0 {
                let end = (pos + op.len_hint).min(len);
                if end > pos {
                    text.delete(pos, end - pos).unwrap();
                    len -= end - pos;
                }
            }
        }
        docs.push(doc);
    }
    res.local = t0.elapsed();

    let t1 = Instant::now();
    let updates: Vec<Vec<u8>> = docs
        .iter()
        .map(|d| d.export(ExportMode::all_updates()).unwrap())
        .collect();
    res.export = Some(t1.elapsed());

    let t2 = Instant::now();
    for i in 0..NODES {
        for j in 0..NODES {
            if i != j {
                docs[i].import(&updates[j]).unwrap();
            }
        }
    }
    res.sync = t2.elapsed();

    let finals: Vec<String> = docs.iter().map(|d| d.get_text("t").to_string()).collect();
    res.converged = finals.windows(2).all(|w| w[0] == w[1]);
    res.final_len = finals[0].chars().count();
    res.state_bytes = Some(docs[0].export(ExportMode::Snapshot).unwrap().len());
    res
}

fn bench_automerge(scripts: &[Vec<ScriptOp>]) -> BenchResult {
    let mut res = BenchResult::default();

    // Shared base: one text object with one id. Nodes are forks with distinct actors,
    // so merges operate on the same object (per-node objects would conflict instead).
    let mut base = AutoCommit::new();
    let text_id: ObjId = base.put_object(ROOT, "text", ObjType::Text).unwrap();
    base.splice_text(&text_id, 0, 0, BASE_TEXT).unwrap();

    let mut docs: Vec<AutoCommit> = (0..NODES)
        .map(|i| {
            let mut doc = base.fork();
            doc.set_actor(ActorId::from_str(&format!("{:012x}", i + 1)).unwrap());
            doc
        })
        .collect();

    let t0 = Instant::now();
    for (doc, script) in docs.iter_mut().zip(scripts) {
        let mut len = BASE_TEXT.chars().count();
        for op in script {
            let pos = clamp_pos(op.pos_hint, len);
            if op.insert {
                doc.splice_text(&text_id, pos, 0, &op.text).unwrap();
                len += op.text.chars().count();
            } else if len > 0 {
                let end = (pos + op.len_hint).min(len);
                if end > pos {
                    doc.splice_text(&text_id, pos, (end - pos) as isize, "").unwrap();
                    len -= end - pos;
                }
            }
        }
    }
    res.local = t0.elapsed();

    let t1 = Instant::now();
    let _saved: Vec<Vec<u8>> = docs.iter_mut().map(|d| d.save()).collect();
    res.export = Some(t1.elapsed());

    let t2 = Instant::now();
    // Full mesh in lexicographic ordered pairs: converges for any CRDT merge.
    for recv in 0..NODES {
        for send in 0..NODES {
            if recv != send {
                let mut other = docs[send].clone();
                docs[recv].merge(&mut other).unwrap();
            }
        }
    }
    res.sync = t2.elapsed();

    let finals: Vec<String> = docs
        .iter()
        .map(|d| d.text(&text_id).unwrap())
        .collect();
    res.converged = finals.windows(2).all(|w| w[0] == w[1]);
    res.final_len = finals[0].chars().count();
    res.state_bytes = Some(docs[0].save().len());
    res
}

/// Merge `oplogs[send]` into `oplogs[recv]` without aliasing borrows.
fn merge_oplogs(oplogs: &mut [OpLog], recv: usize, send: usize) {
    let (lo, hi) = if recv < send { (recv, send) } else { (send, recv) };
    let (left, rest) = oplogs.split_at_mut(lo + 1);
    let (mid, _right) = rest.split_at_mut(hi - lo);
    let a = &mut left[lo];
    let b = &mut mid[hi - lo - 1];
    if recv == lo {
        a.add_missing_operations_from(b);
    } else {
        b.add_missing_operations_from(a);
    }
}

fn bench_diamond(scripts: &[Vec<ScriptOp>]) -> BenchResult {
    let mut res = BenchResult::default();
    let mut oplogs = Vec::with_capacity(NODES);
    let mut branches = Vec::with_capacity(NODES);

    let t0 = Instant::now();
    for (i, script) in scripts.iter().enumerate() {
        let mut oplog = OpLog::new();
        let agent = oplog.get_or_create_agent_id(&format!("node{i}"));
        let mut branch = Branch::new();
        branch.insert(&mut oplog, agent, 0, BASE_TEXT);
        let mut len = BASE_TEXT.chars().count();
        for op in script {
            let pos = clamp_pos(op.pos_hint, len);
            if op.insert {
                branch.insert(&mut oplog, agent, pos, &op.text);
                len += op.text.chars().count();
            } else if len > 0 {
                let end = (pos + op.len_hint).min(len);
                if end > pos {
                    branch.delete_without_content(&mut oplog, agent, pos..end);
                    len -= end - pos;
                }
            }
        }
        oplogs.push(oplog);
        branches.push(branch);
    }
    res.local = t0.elapsed();

    let t2 = Instant::now();
    for i in 0..NODES {
        for j in 0..NODES {
            if i != j {
                merge_oplogs(&mut oplogs, i, j);
            }
        }
    }
    res.sync = t2.elapsed();

    let finals: Vec<String> = oplogs
        .iter()
        .map(|o| Branch::new_at_tip(o).content().to_string())
        .collect();
    res.converged = finals.windows(2).all(|w| w[0] == w[1]);
    res.final_len = finals[0].chars().count();
    res.op_count = Some(oplogs[0].len());
    res
}

fn main() {
    println!(
        "CRDT benchmark: {} nodes, {} ops/node ({} ops total), full-mesh sync\n",
        NODES,
        OPS_PER_NODE,
        NODES * OPS_PER_NODE
    );

    let scripts: Vec<Vec<ScriptOp>> = (0..NODES).map(|i| gen_script(0xC0FFEE + i as u64)).collect();

    let loro = bench_loro(&scripts);
    report("loro 1.21", &loro);

    let automerge = bench_automerge(&scripts);
    report("automerge 0.6", &automerge);

    let diamond = bench_diamond(&scripts);
    report("diamond-types 1.0", &diamond);

    // Sanity: all libraries must converge within themselves.
    assert!(loro.converged, "loro did not converge");
    assert!(automerge.converged, "automerge did not converge");
    assert!(diamond.converged, "diamond-types did not converge");
}