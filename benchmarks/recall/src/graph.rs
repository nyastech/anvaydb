//! An HNSW graph over rounded vectors in memory, to compare with. The server does not use it.
//! See `docs/decisions/0016-faster-vector-search.md`.
#![allow(
    clippy::indexing_slicing,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::time::Duration;

use serde::Serialize;
use tokio::time::Instant;

use crate::Times;
use crate::data::Random;

/// Neighbours of a node. The lowest layer has twice as many.
const NEIGHBOURS: usize = 16;
/// How many candidates are looked at to find them.
const BUILD_WIDTH: usize = 200;
const WIDTHS: [usize; 4] = [100, 200, 400, 800];
/// Of the candidates, so many are compared exactly.
const EXACT: usize = 100;
const TOP: usize = 10;

#[derive(Clone, Copy, PartialEq)]
struct Scored(f32, usize);

impl Eq for Scored {}

impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0).then(self.1.cmp(&other.1))
    }
}

impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct Rounded {
    numbers: Vec<i8>,
    scale: f32,
}

impl Rounded {
    fn new(vector: &[f32]) -> Self {
        let largest = vector.iter().fold(0.0_f32, |most, number| most.max(number.abs()));
        let scale = largest / 127.0;
        Self { numbers: vector.iter().map(|n| (n / scale).round() as i8).collect(), scale }
    }

    fn similarity(&self, other: &Self) -> f32 {
        let products = self.numbers.iter().zip(&other.numbers);
        let sum: i32 = products.map(|(a, b)| i32::from(i16::from(*a) * i16::from(*b))).sum();
        sum as f32 * self.scale * other.scale
    }
}

fn similarity(left: &[f32], right: &[f32]) -> f32 {
    let mut sums = [0.0_f32; 16];
    for (left, right) in left.chunks(16).zip(right.chunks(16)) {
        for ((sum, a), b) in sums.iter_mut().zip(left).zip(right) {
            *sum += a * b;
        }
    }
    sums.iter().sum()
}

struct Graph {
    vectors: Vec<Rounded>,
    /// The neighbours of each node, by layer.
    links: Vec<Vec<Vec<usize>>>,
    entry: usize,
}

impl Graph {
    fn between(&self, left: usize, right: usize) -> f32 {
        self.vectors[left].similarity(&self.vectors[right])
    }

    /// The best `width` nodes that a walk finds, best first.
    fn walk(&self, query: &Rounded, from: &[Scored], width: usize, layer: usize) -> Vec<Scored> {
        let mut seen: HashSet<usize> = from.iter().map(|node| node.1).collect();
        let mut open: BinaryHeap<_> = from.iter().copied().collect();
        let mut best: BinaryHeap<_> = from.iter().copied().map(Reverse).collect();
        while let Some(next) = open.pop() {
            if best.len() >= width && best.peek().is_some_and(|worst| next < worst.0) {
                break;
            }
            for &node in &self.links[next.1][layer] {
                if !seen.insert(node) {
                    continue;
                }
                let scored = Scored(query.similarity(&self.vectors[node]), node);
                if best.len() < width || best.peek().is_some_and(|worst| scored > worst.0) {
                    open.push(scored);
                    best.push(Reverse(scored));
                    if best.len() > width {
                        best.pop();
                    }
                }
            }
        }
        best.into_sorted_vec().into_iter().map(|node| node.0).collect()
    }

    /// Prefers neighbours in different directions, then the nearest.
    fn choose(&self, candidates: &[Scored], count: usize) -> Vec<usize> {
        let mut chosen: Vec<usize> = Vec::with_capacity(count);
        for node in candidates {
            if chosen.len() < count
                && chosen.iter().all(|other| self.between(*other, node.1) < node.0)
            {
                chosen.push(node.1);
            }
        }
        for node in candidates {
            if chosen.len() < count && !chosen.contains(&node.1) {
                chosen.push(node.1);
            }
        }
        chosen
    }

    fn descend(&self, query: &Rounded, width: usize) -> Vec<Scored> {
        let first = Scored(query.similarity(&self.vectors[self.entry]), self.entry);
        let layers = (0..self.links[self.entry].len()).rev();
        layers.fold(vec![first], |from, layer| {
            self.walk(query, &from, if layer == 0 { width } else { 1 }, layer)
        })
    }

    fn link(&mut self, node: usize, layer: usize, found: &[Scored]) {
        let chosen = self.choose(found, NEIGHBOURS);
        let most = if layer == 0 { 2 * NEIGHBOURS } else { NEIGHBOURS };
        for &other in &chosen {
            self.links[other][layer].push(node);
            if self.links[other][layer].len() > most {
                let near = self.links[other][layer].iter();
                let mut near: Vec<_> =
                    near.map(|near| Scored(self.between(other, *near), *near)).collect();
                near.sort_unstable_by(|a, b| b.cmp(a));
                self.links[other][layer] = self.choose(&near, most);
            }
        }
        self.links[node][layer] = chosen;
    }

    fn build(vectors: &[&[f32]]) -> Self {
        let vectors: Vec<_> = vectors.iter().map(|vector| Rounded::new(vector)).collect();
        let mut graph = Self { vectors, links: Vec::new(), entry: 0 };
        let mut random = Random::new(5);
        for node in 0..graph.vectors.len() {
            let part = (random.below(1 << 30) + 1) as f64 / f64::from(1 << 30);
            let layers = 1 + (-part.ln() / (NEIGHBOURS as f64).ln()) as usize;
            graph.links.push(vec![Vec::new(); layers]);
            if node == 0 {
                continue;
            }
            let height = graph.links[graph.entry].len();
            let query = &graph.vectors[node];
            let mut from = vec![Scored(query.similarity(&graph.vectors[graph.entry]), graph.entry)];
            for layer in (0..height).rev() {
                let width = if layer < layers { BUILD_WIDTH } else { 1 };
                from = graph.walk(&graph.vectors[node], &from, width, layer);
                if layer < layers {
                    graph.link(node, layer, &from);
                }
            }
            if layers > height {
                graph.entry = node;
            }
        }
        graph
    }
}

/// What a search finds that looks at so many candidates.
#[derive(Serialize)]
struct Point {
    width: usize,
    recall_at_10: f64,
    search: Times,
}

#[derive(Serialize)]
pub struct Measured {
    pub shape: &'static str,
    pub vectors: usize,
    build_seconds: f64,
    points: Vec<Point>,
}

pub struct Built<'a> {
    graph: Graph,
    vectors: Vec<&'a [f32]>,
    /// While others were built at the same time.
    seconds: f64,
}

impl<'a> Built<'a> {
    pub fn new(vectors: Vec<&'a [f32]>) -> Self {
        let started = Instant::now();
        let graph = Graph::build(&vectors);
        Self { graph, vectors, seconds: started.elapsed().as_secs_f64() }
    }

    /// The nearest of these, compared exactly. It reads from memory, which is faster than what
    /// a server could do.
    fn nearest(&self, query: &[f32], among: impl Iterator<Item = usize>) -> Vec<usize> {
        let score = |node| Scored(similarity(query, self.vectors[node]), node);
        let mut all: Vec<_> = among.map(score).collect();
        all.sort_unstable_by(|a, b| b.cmp(a));
        all.into_iter().take(TOP).map(|node| node.1).collect()
    }

    pub fn measure(&self, shape: &'static str, queries: &[Vec<f32>]) -> Measured {
        let count = self.vectors.len();
        let truth: Vec<_> = queries.iter().map(|query| self.nearest(query, 0..count)).collect();
        let points = WIDTHS.map(|width| {
            let (mut times, mut hits, mut wanted): (Vec<Duration>, _, _) = (Vec::new(), 0, 0);
            for (query, truth) in queries.iter().zip(&truth) {
                let started = Instant::now();
                let found = self.graph.descend(&Rounded::new(query), width);
                let found = self.nearest(query, found.iter().take(EXACT).map(|node| node.1));
                times.push(started.elapsed());
                hits += truth.iter().filter(|node| found.contains(node)).count();
                wanted += truth.len();
            }
            Point { width, recall_at_10: hits as f64 / wanted as f64, search: Times::of(times) }
        });
        Measured { shape, vectors: count, build_seconds: self.seconds, points: points.into() }
    }
}
