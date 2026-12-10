//! Target dependency graph: validation, cycle detection and deterministic ordering.
//!
//! Edges point from a target to the targets it depends on. All traversals visit targets in
//! sorted name order, so results (including which cycle is reported) never depend on the order
//! targets were declared in. Traversals are iterative, so deep chains cannot overflow the stack.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fmt;

use crate::spec::{TargetName, TargetSpec};

/// A dependency cycle.
///
/// Members are listed in dependency order (each depends on the next, and the last depends on the
/// first), rotated so that the smallest name comes first. A self-dependency is a cycle of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cycle(Vec<TargetName>);

impl Cycle {
    fn new(mut members: Vec<TargetName>) -> Self {
        if let Some(start) = members
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.cmp(b.1))
            .map(|(i, _)| i)
        {
            members.rotate_left(start);
        }
        Self(members)
    }

    /// The targets on the cycle, in dependency order.
    pub fn members(&self) -> &[TargetName] {
        &self.0
    }
}

impl fmt::Display for Cycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for member in &self.0 {
            write!(f, "{member} -> ")?;
        }
        match self.0.first() {
            Some(first) => write!(f, "{first}"),
            None => Ok(()),
        }
    }
}

/// An invalid dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    /// Two targets have the same name.
    #[error("target {0} is defined more than once")]
    DuplicateTarget(TargetName),
    /// A target depends on a target that does not exist.
    #[error("target {target} depends on unknown target {dependency}")]
    UnknownDependency {
        /// The target declaring the dependency.
        target: TargetName,
        /// The missing dependency.
        dependency: TargetName,
    },
    /// A target lists the same dependency more than once.
    #[error("target {target} lists dependency {dependency} more than once")]
    DuplicateDependency {
        /// The target declaring the dependency.
        target: TargetName,
        /// The repeated dependency.
        dependency: TargetName,
    },
    /// The graph contains a cycle.
    #[error("dependency cycle: {0}")]
    Cycle(Cycle),
}

/// A validated, acyclic target dependency graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyGraph {
    /// Target names, sorted; a target's index is its position here.
    names: Vec<TargetName>,
    index: BTreeMap<TargetName, usize>,
    /// `deps[i]`: indices of the targets `i` depends on, sorted.
    deps: Vec<Vec<usize>>,
    /// `dependents[i]`: indices of the targets that depend on `i`, sorted.
    dependents: Vec<Vec<usize>>,
    /// Topological order: every target appears after all of its dependencies.
    order: Vec<usize>,
}

impl DependencyGraph {
    /// Builds and validates a graph from `(target, dependencies)` pairs.
    ///
    /// Rejects duplicate targets, unknown or repeated dependencies, and cycles (including
    /// self-dependencies). The result does not depend on the order of the input.
    pub fn new<'a, I, D>(targets: I) -> Result<Self, GraphError>
    where
        I: IntoIterator<Item = (&'a TargetName, D)>,
        D: IntoIterator<Item = &'a TargetName>,
    {
        let mut declared: BTreeMap<&'a TargetName, Vec<&'a TargetName>> = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        for (name, deps) in targets {
            let deps: Vec<&TargetName> = deps.into_iter().collect();
            if declared.insert(name, deps).is_some() {
                duplicates.insert(name);
            }
        }
        if let Some(dup) = duplicates.first() {
            return Err(GraphError::DuplicateTarget((*dup).clone()));
        }

        let names: Vec<TargetName> = declared.keys().map(|n| (*n).clone()).collect();
        let index: BTreeMap<TargetName, usize> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i))
            .collect();

        let mut deps = Vec::with_capacity(names.len());
        for (name, declared_deps) in &declared {
            let mut resolved = Vec::with_capacity(declared_deps.len());
            let mut sorted: Vec<&TargetName> = declared_deps.clone();
            sorted.sort();
            for pair in sorted.windows(2) {
                if pair[0] == pair[1] {
                    return Err(GraphError::DuplicateDependency {
                        target: (*name).clone(),
                        dependency: pair[0].clone(),
                    });
                }
            }
            for dep in sorted {
                let Some(&i) = index.get(dep) else {
                    return Err(GraphError::UnknownDependency {
                        target: (*name).clone(),
                        dependency: dep.clone(),
                    });
                };
                resolved.push(i);
            }
            deps.push(resolved);
        }

        if let Some(cycle) = find_cycle(&deps) {
            return Err(GraphError::Cycle(Cycle::new(
                cycle.into_iter().map(|i| names[i].clone()).collect(),
            )));
        }

        let mut dependents = vec![Vec::new(); names.len()];
        for (from, targets) in deps.iter().enumerate() {
            for &to in targets {
                dependents[to].push(from);
            }
        }
        // `from` is visited in increasing order, so each list is already sorted.

        let order = topological_order(&deps, &dependents);
        Ok(Self {
            names,
            index,
            deps,
            dependents,
            order,
        })
    }

    /// Builds and validates a graph from target specifications.
    pub fn from_specs(specs: &[TargetSpec]) -> Result<Self, GraphError> {
        Self::new(specs.iter().map(|s| (&s.name, &s.deps)))
    }

    /// Number of targets.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// Whether the graph has no targets.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Whether a target with this name exists.
    pub fn contains(&self, name: &str) -> bool {
        self.index.contains_key(name)
    }

    /// All targets in name order.
    pub fn targets(&self) -> impl Iterator<Item = &TargetName> {
        self.names.iter()
    }

    /// All targets in a deterministic topological order: every target comes after all of its
    /// dependencies; among targets that are ready at the same time, the smallest name comes first.
    pub fn topological_order(&self) -> impl Iterator<Item = &TargetName> {
        self.order.iter().map(|&i| &self.names[i])
    }

    /// Direct dependencies of a target, in name order; `None` if the target does not exist.
    pub fn dependencies(&self, name: &str) -> Option<Vec<&TargetName>> {
        let &i = self.index.get(name)?;
        Some(self.deps[i].iter().map(|&j| &self.names[j]).collect())
    }

    /// Targets that directly depend on a target, in name order; `None` if it does not exist.
    pub fn dependents(&self, name: &str) -> Option<Vec<&TargetName>> {
        let &i = self.index.get(name)?;
        Some(self.dependents[i].iter().map(|&j| &self.names[j]).collect())
    }
}

/// Finds a cycle with an iterative depth-first search, starting from targets in index order and
/// following dependencies in index order. Returns the cycle's members in dependency order.
fn find_cycle(deps: &[Vec<usize>]) -> Option<Vec<usize>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Unvisited,
        OnStack,
        Done,
    }

    let mut state = vec![State::Unvisited; deps.len()];
    // Each frame is (node, index of the next dependency to visit).
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for start in 0..deps.len() {
        if state[start] != State::Unvisited {
            continue;
        }
        state[start] = State::OnStack;
        stack.push((start, 0));
        while let Some(frame) = stack.last_mut() {
            let node = frame.0;
            let Some(&next) = deps[node].get(frame.1) else {
                state[node] = State::Done;
                stack.pop();
                continue;
            };
            frame.1 += 1;
            match state[next] {
                State::Unvisited => {
                    state[next] = State::OnStack;
                    stack.push((next, 0));
                }
                State::OnStack => {
                    let pos = stack
                        .iter()
                        .position(|&(n, _)| n == next)
                        .expect("a node marked OnStack is on the stack");
                    return Some(stack[pos..].iter().map(|&(n, _)| n).collect());
                }
                State::Done => {}
            }
        }
    }
    None
}

/// Kahn's algorithm with a min-heap, so ties are broken by smallest name (= smallest index).
/// Must only be called on an acyclic graph.
fn topological_order(deps: &[Vec<usize>], dependents: &[Vec<usize>]) -> Vec<usize> {
    let mut remaining: Vec<usize> = deps.iter().map(Vec::len).collect();
    let mut ready: BinaryHeap<Reverse<usize>> = remaining
        .iter()
        .enumerate()
        .filter(|&(_, &n)| n == 0)
        .map(|(i, _)| Reverse(i))
        .collect();
    let mut order = Vec::with_capacity(deps.len());
    while let Some(Reverse(node)) = ready.pop() {
        order.push(node);
        for &dependent in &dependents[node] {
            remaining[dependent] -= 1;
            if remaining[dependent] == 0 {
                ready.push(Reverse(dependent));
            }
        }
    }
    debug_assert_eq!(order.len(), deps.len(), "graph must be acyclic");
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> TargetName {
        TargetName::parse(s).unwrap()
    }

    fn build(edges: &[(&str, &[&str])]) -> Result<DependencyGraph, GraphError> {
        let owned: Vec<(TargetName, Vec<TargetName>)> = edges
            .iter()
            .map(|(t, ds)| (n(t), ds.iter().map(|d| n(d)).collect()))
            .collect();
        DependencyGraph::new(owned.iter().map(|(t, ds)| (t, ds)))
    }

    fn order(g: &DependencyGraph) -> Vec<&str> {
        g.topological_order().map(TargetName::as_str).collect()
    }

    fn cycle_of(result: Result<DependencyGraph, GraphError>) -> String {
        match result {
            Err(GraphError::Cycle(c)) => c.to_string(),
            other => panic!("expected a cycle, got {other:?}"),
        }
    }

    #[test]
    fn empty_graph() {
        let g = build(&[]).unwrap();
        assert!(g.is_empty());
        assert_eq!(order(&g), Vec::<&str>::new());
    }

    #[test]
    fn orders_dependencies_first() {
        let g = build(&[("app", &["lib"]), ("lib", &["util"]), ("util", &[])]).unwrap();
        assert_eq!(order(&g), ["util", "lib", "app"]);
    }

    #[test]
    fn diamond_is_not_a_cycle() {
        let g = build(&[
            ("top", &["left", "right"]),
            ("left", &["base"]),
            ("right", &["base"]),
            ("base", &[]),
        ])
        .unwrap();
        assert_eq!(order(&g), ["base", "left", "right", "top"]);
        assert_eq!(g.dependents("base").unwrap(), [&n("left"), &n("right")],);
        assert_eq!(g.dependencies("top").unwrap(), [&n("left"), &n("right")]);
        assert!(g.dependencies("nope").is_none());
    }

    #[test]
    fn order_is_independent_of_declaration_order() {
        let a = build(&[("c", &["a"]), ("b", &["a"]), ("a", &[]), ("d", &[])]).unwrap();
        let b = build(&[("d", &[]), ("a", &[]), ("b", &["a"]), ("c", &["a"])]).unwrap();
        assert_eq!(order(&a), order(&b));
        assert_eq!(order(&a), ["a", "b", "c", "d"]);
        assert_eq!(a, b);
    }

    #[test]
    fn detects_self_dependency() {
        assert_eq!(cycle_of(build(&[("a", &["a"])])), "a -> a");
    }

    #[test]
    fn detects_two_cycle() {
        assert_eq!(
            cycle_of(build(&[("a", &["b"]), ("b", &["a"])])),
            "a -> b -> a"
        );
    }

    #[test]
    fn detects_long_cycle_and_reports_it_canonically() {
        // z -> x -> y -> z, declared in an arbitrary order.
        let result = build(&[("y", &["z"]), ("z", &["x"]), ("x", &["y"])]);
        assert_eq!(cycle_of(result), "x -> y -> z -> x");
    }

    #[test]
    fn detects_cycle_hidden_behind_acyclic_part() {
        let result = build(&[
            ("app", &["lib"]),
            ("lib", &["core"]),
            ("core", &["io"]),
            ("io", &["core"]),
            ("tool", &[]),
        ]);
        assert_eq!(cycle_of(result), "core -> io -> core");
    }

    #[test]
    fn rejects_unknown_duplicate_and_repeated() {
        assert_eq!(
            build(&[("a", &["ghost"])]),
            Err(GraphError::UnknownDependency {
                target: n("a"),
                dependency: n("ghost")
            })
        );
        assert_eq!(
            build(&[("a", &[]), ("a", &[])]),
            Err(GraphError::DuplicateTarget(n("a")))
        );
        assert_eq!(
            build(&[("a", &["b", "b"]), ("b", &[])]),
            Err(GraphError::DuplicateDependency {
                target: n("a"),
                dependency: n("b")
            })
        );
    }

    #[test]
    fn deep_chain_does_not_overflow_the_stack() {
        const N: usize = 50_000;
        let names: Vec<TargetName> = (0..N).map(|i| n(&format!("t{i:06}"))).collect();
        let deps: Vec<Vec<TargetName>> = (0..N)
            .map(|i| {
                if i == 0 {
                    vec![]
                } else {
                    vec![names[i - 1].clone()]
                }
            })
            .collect();
        let g = DependencyGraph::new(names.iter().zip(&deps)).unwrap();
        assert_eq!(g.topological_order().next(), Some(&names[0]));
        assert_eq!(g.topological_order().last(), Some(&names[N - 1]));

        // Close the chain into one long cycle.
        let mut cyclic = deps.clone();
        cyclic[0] = vec![names[N - 1].clone()];
        match DependencyGraph::new(names.iter().zip(&cyclic)) {
            Err(GraphError::Cycle(c)) => assert_eq!(c.members().len(), N),
            other => panic!("expected cycle, got {other:?}"),
        }
    }

    /// Small deterministic PRNG so the randomized test needs no extra dependency.
    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn random_dags_are_ordered_and_back_edges_are_cycles() {
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        for round in 0..200 {
            let size = 2 + rng.below(30);
            let names: Vec<TargetName> = (0..size).map(|i| n(&format!("n{i:02}"))).collect();
            // Edges only from higher to lower index: acyclic by construction.
            let mut deps: Vec<Vec<TargetName>> = vec![Vec::new(); size];
            for (i, list) in deps.iter_mut().enumerate().skip(1) {
                for name in &names[..i] {
                    if rng.below(4) == 0 {
                        list.push(name.clone());
                    }
                }
            }
            let g = DependencyGraph::new(names.iter().zip(&deps)).unwrap();
            let position: BTreeMap<&TargetName, usize> = g
                .topological_order()
                .enumerate()
                .map(|(i, t)| (t, i))
                .collect();
            assert_eq!(position.len(), size);
            for (i, list) in deps.iter().enumerate() {
                for d in list {
                    assert!(position[d] < position[&names[i]], "round {round}");
                }
            }

            // Add an edge from a node to one of its transitive dependents: always a cycle.
            if let Some((i, d)) = deps
                .iter()
                .enumerate()
                .find_map(|(i, list)| list.first().map(|d| (i, d.clone())))
            {
                let d_index = names.iter().position(|x| *x == d).unwrap();
                let mut cyclic = deps.clone();
                cyclic[d_index].push(names[i].clone());
                assert!(
                    matches!(
                        DependencyGraph::new(names.iter().zip(&cyclic)),
                        Err(GraphError::Cycle(_))
                    ),
                    "round {round}"
                );
            }
        }
    }
}
