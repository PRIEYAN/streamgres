//! Filter routing experiment for #93. Keep the production index private and
//! run each sample in a fresh test process so peak RSS belongs to one case.
#![allow(clippy::mutable_key_type)]

use super::{IvmStats, TableIndex, eval_condition, evaluate};
use crate::client::ast::Translated;
use crate::model::{
    ComparisonOperator::EQ, Condition, DataFrameRow, MultiTableReadQuery, RowData,
    SingleTableReadQuery, SubId, Value, Where,
};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::hint::black_box;
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

const LIMIT: u64 = 10_000;
const SUBS: usize = 8;

// Intern structurally equal subtrees. A node is owned by the intern table,
// its parents and any subscriptions rooted there. Cache only for this row.
struct Node {
    op: Op,
    cache: Cell<Option<(u64, bool)>>,
}

enum Op {
    Leaf(Condition),
    All(Vec<Rc<Node>>),
    Any(Vec<Rc<Node>>),
}

impl Node {
    fn matches(&self, row: &RowData, epoch: u64) -> bool {
        if let Some((at, result)) = self.cache.get()
            && at == epoch
        {
            return result;
        }
        let result = match &self.op {
            Op::Leaf(c) => eval_condition(c, row, &mut 0),
            Op::All(nodes) => nodes.iter().all(|node| node.matches(row, epoch)),
            Op::Any(nodes) => nodes.iter().any(|node| node.matches(row, epoch)),
        };
        self.cache.set(Some((epoch, result)));
        result
    }
}

#[derive(Default)]
struct Dag {
    nodes: HashMap<Where, Rc<Node>>,
    roots: BTreeMap<SubId, Rc<Node>>,
}

impl Dag {
    fn intern(&mut self, filter: &Where) -> Rc<Node> {
        if let Some(node) = self.nodes.get(filter) {
            return Rc::clone(node);
        }
        let op = match filter {
            Where::Condition(c) => Op::Leaf(c.clone()),
            Where::AND(children) => Op::All(children.iter().map(|c| self.intern(c)).collect()),
            Where::OR(children) => Op::Any(children.iter().map(|c| self.intern(c)).collect()),
        };
        let node = Rc::new(Node {
            op,
            cache: Cell::new(None),
        });
        self.nodes.insert(filter.clone(), Rc::clone(&node));
        node
    }

    // Drop the parent first. A child still referenced by a live parent or
    // subscription must stay interned for subsequent registrations.
    fn release(&mut self, filter: &Where) {
        if self
            .nodes
            .get(filter)
            .is_some_and(|n| Rc::strong_count(n) == 1)
        {
            self.nodes.remove(filter);
            if let Where::AND(children) | Where::OR(children) = filter {
                for child in children {
                    self.release(child);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Method {
    Dnf,
    Limited,
    Tree,
    Dag,
}

const METHODS: [Method; 4] = [Method::Dnf, Method::Limited, Method::Tree, Method::Dag];

// The two fallback cases force all filters down the fallback path. This
// isolates their costs even below the threshold where within() uses DNF.
#[derive(Default)]
struct Router {
    index: TableIndex,
    stats: IvmStats,
    trees: BTreeMap<SubId, Where>,
    dag: Dag,
    epoch: u64,
}

impl Router {
    fn add(&mut self, method: Method, sub: SubId, filter: &Where) -> bool {
        match method {
            Method::Dnf => self.index.register(sub, filter.to_dnf(), &mut self.stats),
            Method::Limited => {
                let query = SingleTableReadQuery::new("tickets", filter.clone(), vec![], u32::MAX);
                let translated = Translated {
                    query: MultiTableReadQuery::single(query),
                    hidden: Default::default(),
                    uncursored: None,
                };
                let Ok(allowed) = translated.within(LIMIT) else {
                    return false;
                };
                let dnf = allowed.query.main_table.filter.to_dnf();
                self.index.register(sub, dnf, &mut self.stats);
            }
            Method::Tree => {
                self.trees.insert(sub, filter.clone());
            }
            Method::Dag => {
                let root = self.dag.intern(filter);
                self.dag.roots.insert(sub, root);
            }
        }
        true
    }

    fn route(&mut self, method: Method, row: &RowData) -> Vec<SubId> {
        self.epoch += 1;
        match method {
            Method::Dnf | Method::Limited => {
                self.index.matched(row, self.epoch, &[], &mut self.stats)
            }
            Method::Tree => self
                .trees
                .iter()
                .filter_map(|(&id, tree)| evaluate(tree, row, &mut 0).then_some(id))
                .collect(),
            Method::Dag => self
                .dag
                .roots
                .iter()
                .filter_map(|(&id, node)| node.matches(row, self.epoch).then_some(id))
                .collect(),
        }
    }

    fn remove(&mut self, method: Method, sub: SubId, filter: &Where) {
        match method {
            Method::Dnf | Method::Limited => self.index.unregister(sub),
            Method::Tree => {
                self.trees.remove(&sub);
            }
            Method::Dag => {
                self.dag.roots.remove(&sub);
                self.dag.release(filter);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Case {
    cross: bool,
    subs: usize,
    groups: usize,
    shared: usize,
}

impl Case {
    fn filter(self, sub: usize) -> Where {
        let mut groups = Vec::new();
        for i in 0..self.groups {
            let col = format!("a{i}");
            let other = if self.cross {
                format!("b{i}")
            } else {
                col.clone()
            };
            let token = if i < self.shared { 1 } else { sub as i32 + 2 };
            groups.push(Where::OR(vec![
                Where::condition(col, EQ, 0),
                Where::condition(other, EQ, token),
            ]));
        }
        Where::AND(groups)
    }

    // An early miss, a late miss, a match for everyone and a second-arm
    // match targeting one subscription (everyone at full overlap).
    fn rows(self) -> Vec<DataFrameRow> {
        (0..4 * self.subs)
            .map(|k| {
                let mut fields = Vec::new();
                for i in 0..self.groups {
                    let value = match k % 4 {
                        0 if i == 0 => -1,
                        1 if i == self.groups - 1 => -1,
                        3 if i < self.shared => 1,
                        3 => (k / 4) as i32 + 2,
                        _ => 0,
                    };
                    let first = if self.cross && k % 4 == 3 { -1 } else { value };
                    fields.push((format!("a{i}"), Value::from(first)));
                    if self.cross {
                        let second = if k % 4 == 3 { value } else { -1 };
                        fields.push((format!("b{i}"), Value::from(second)));
                    }
                }
                DataFrameRow::new(fields)
            })
            .collect()
    }
}

fn verify(
    router: &mut Router,
    method: Method,
    filters: &[Where],
    rows: &[DataFrameRow],
    removed: usize,
) {
    for row in rows {
        let expected: Vec<_> = filters
            .iter()
            .enumerate()
            .skip(removed)
            .filter_map(|(i, filter)| {
                evaluate(filter, &row.data, &mut 0).then_some(SubId(i as u64))
            })
            .collect();
        assert_eq!(
            router.route(method, &row.data),
            expected,
            "{method:?}, {removed} removed"
        );
    }
}

#[test]
fn routing_agrees_after_removing_shared_filters() {
    for cross in [false, true] {
        for shared in [0, 2, 4] {
            let case = Case {
                cross,
                subs: SUBS,
                groups: 4,
                shared,
            };
            let mut rows = case.rows();
            rows.push(DataFrameRow::new([("a0", Value::Null)]));
            let mut filters: Vec<_> = (0..SUBS).map(|id| case.filter(id)).collect();
            filters.extend([Where::AND(vec![]), Where::OR(vec![]), filters[0].clone()]);
            for method in METHODS {
                let mut router = Router::default();
                for (i, filter) in filters.iter().enumerate() {
                    assert!(router.add(method, SubId(i as u64), filter));
                }
                verify(&mut router, method, &filters, &rows, 0);
                for (i, filter) in filters.iter().enumerate() {
                    router.remove(method, SubId(i as u64), filter);
                    verify(&mut router, method, &filters, &rows, i + 1);
                }
                assert!(router.dag.nodes.is_empty());
            }
        }
    }
}

#[test]
fn cost_guard_rewrites_only_the_same_column_case_above_the_cap() {
    for groups in [8, 10, 12] {
        for cross in [false, true] {
            let case = Case {
                cross,
                groups,
                shared: 0,
                subs: SUBS,
            };
            let filter = case.filter(0);
            let mut router = Router::default();
            let accepted = router.add(Method::Limited, SubId(0), &filter);
            assert_eq!(accepted, !cross || groups == 8);
            if accepted {
                verify(&mut router, Method::Limited, &[filter], &case.rows(), 0);
                assert_eq!(
                    router.stats.disjuncts_registered,
                    if groups == 8 { 256 } else { 1 }
                );
            } else {
                assert!(router.index.is_empty());
            }
        }
    }
}

fn peak_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("Linux /proc required");
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_whitespace().next()?.parse().ok())
        .unwrap()
}

fn sample(method: Method, case: Case) -> [u64; 5] {
    let filters: Vec<_> = (0..case.subs).map(|id| case.filter(id)).collect();
    let rows = case.rows();
    let mut router = Router::default();
    let start = Instant::now();
    let mut accepted = 0;
    for (i, filter) in filters.iter().enumerate() {
        if router.add(method, SubId(i as u64), filter) {
            accepted += 1;
        }
    }
    let registration = start.elapsed().as_nanos() as u64 / case.subs as u64;
    assert!(accepted == case.subs || accepted == 0);
    if accepted == 0 {
        assert!(matches!(method, Method::Limited) && case.cross && case.groups >= 10);
        return [0, registration, peak_kib(), 0, 0];
    }
    verify(&mut router, method, &filters, &rows, 0);
    let start = Instant::now();
    let mut writes = 0;
    while start.elapsed() < Duration::from_millis(20) {
        for row in &rows {
            black_box(router.route(method, black_box(&row.data)));
            writes += 1;
        }
    }
    let routing = start.elapsed().as_nanos() as u64 / writes;
    let mut removal = Duration::ZERO;
    for (id, filter) in filters.iter().enumerate() {
        let start = Instant::now();
        router.remove(method, SubId(id as u64), filter);
        removal += start.elapsed();
        if id + 1 == case.subs / 2 {
            verify(&mut router, method, &filters, &rows, id + 1);
        }
    }
    assert!(router.index.is_empty() && router.trees.is_empty() && router.dag.nodes.is_empty());
    verify(&mut router, method, &filters, &rows, case.subs);
    [
        accepted as u64,
        registration,
        peak_kib(),
        routing,
        removal.as_nanos() as u64 / accepted as u64,
    ]
}

#[test]
#[ignore = "Linux release benchmark, run explicitly with --ignored --nocapture"]
fn filter_routing() {
    const CHILD: &str = "STREAMGRES_FILTER_BENCH_CASE";
    if let Ok(args) = std::env::var(CHILD) {
        let parts: Vec<usize> = args.split(',').map(|s| s.parse().unwrap()).collect();
        let case = Case {
            cross: parts[0] == 1,
            subs: parts[4],
            groups: parts[1],
            shared: parts[2],
        };
        println!("\nSAMPLE {:?}", sample(METHODS[parts[3]], case));
        return;
    }
    let exe = std::env::current_exe().unwrap();
    println!(
        "\nshape,groups,shared_groups,subscriptions,method,accepted,register_ns,peak_kib,route_ns,remove_ns"
    );
    for cross in [false, true] {
        let mut cases = [
            (2, 1),
            (6, 3),
            (8, 4),
            (10, 5),
            (12, 6),
            (10, 0),
            (10, 2),
            (10, 8),
            (10, 10),
        ]
        .into_iter()
        .map(|(g, s)| (g, s, SUBS))
        .collect::<Vec<_>>();
        if cross {
            // Scale the fallbacks where the guard refuses every filter.
            // Bound raw DNF separately: removal is already costly at eight.
            cases.extend([0, 6, 12].map(|shared| (12, shared, 256)));
        }
        for (groups, shared, subs) in cases {
            for (index, method) in METHODS.iter().enumerate() {
                if subs > SUBS && matches!(method, Method::Dnf) {
                    continue;
                }
                let mut samples = Vec::new();
                for _ in 0..3 {
                    let output = Command::new(&exe)
                        .args([
                            "--exact",
                            "ivm::filter_bench::filter_routing",
                            "--ignored",
                            "--nocapture",
                        ])
                        .env(
                            CHILD,
                            format!("{},{groups},{shared},{index},{subs}", u8::from(cross)),
                        )
                        .output()
                        .unwrap();
                    assert!(output.status.success(), "{output:?}");
                    let stdout = String::from_utf8(output.stdout).unwrap();
                    let line = stdout
                        .lines()
                        .find_map(|line| line.strip_prefix("SAMPLE "))
                        .unwrap();
                    let values: Vec<u64> = serde_json::from_str(line).unwrap();
                    samples.push(values);
                }
                let [accepted, registration, peak, route, removal] = std::array::from_fn(|i| {
                    samples.sort_by_key(|s| s[i]);
                    samples[1][i]
                });
                let shape = if cross { "cross" } else { "same" };
                let result = if accepted == 0 {
                    "-,-".to_owned()
                } else {
                    format!("{route},{removal}")
                };
                println!(
                    "{shape},{groups},{shared},{subs},{method:?},{accepted},{registration},{peak},{result}"
                );
            }
        }
    }
}
