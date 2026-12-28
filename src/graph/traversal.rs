//! Graph traversal algorithms.
//!
//! Direct Rust translation of the TypeScript BFS/DFS and graph-neighborhood
//! helpers. The query layer is mutable because it owns prepared statement and
//! node-cache state.
//!
//! traversal 只关心图算法和批量取节点，业务含义尽量由调用方通过 edge/node kind
//! 过滤传入；这让 MCP explore、context 和 SDK 查询能复用同一套遍历行为。

use std::collections::{HashMap, HashSet, VecDeque};

use crate::db::queries::QueryBuilder;
use crate::db::sqlite_adapter::SqliteResult;
use crate::types::{
    Edge, EdgeKind, Node, NodeKind, Subgraph, TraversalDirection, TraversalOptions,
};

#[derive(Debug, Clone)]
struct ResolvedTraversalOptions {
    max_depth: usize,
    edge_kinds: Vec<EdgeKind>,
    node_kinds: Vec<NodeKind>,
    direction: TraversalDirection,
    limit: usize,
    include_start: bool,
}

impl From<TraversalOptions> for ResolvedTraversalOptions {
    fn from(options: TraversalOptions) -> Self {
        // 对外 options 大多是可选字段，内部先解析成确定值，避免每一层递归都处理
        // Option 分支。
        Self {
            max_depth: options
                .max_depth
                .map(|depth| depth as usize)
                .unwrap_or(usize::MAX),
            edge_kinds: options.edge_kinds.unwrap_or_default(),
            node_kinds: options.node_kinds.unwrap_or_default(),
            direction: options.direction.unwrap_or(TraversalDirection::Outgoing),
            limit: options.limit.map(|limit| limit as usize).unwrap_or(1000),
            include_start: options.include_start.unwrap_or(true),
        }
    }
}

#[derive(Debug, Clone)]
struct TraversalStep {
    node: Node,
    edge: Option<Edge>,
    depth: usize,
}

/// Pair returned by caller/callee/usages helpers.
#[derive(Debug, Clone)]
pub struct NodeEdge {
    pub node: Node,
    pub edge: Edge,
}

/// Step in a path result. The first step has no edge.
#[derive(Debug, Clone)]
pub struct PathStep {
    pub node: Node,
    pub edge: Option<Edge>,
}

/// Graph traverser for BFS and DFS traversal.
pub struct GraphTraverser<'a, 'db> {
    queries: &'a mut QueryBuilder<'db>,
}

impl<'a, 'db> GraphTraverser<'a, 'db> {
    pub fn new(queries: &'a mut QueryBuilder<'db>) -> Self {
        Self { queries }
    }

    /// Traverse the graph using breadth-first search.
    pub fn traverse_bfs(
        &mut self,
        start_id: &str,
        options: Option<TraversalOptions>,
    ) -> SqliteResult<Subgraph> {
        self.traverse(start_id, options, false)
    }

    /// Traverse the graph using depth-first search.
    pub fn traverse_dfs(
        &mut self,
        start_id: &str,
        options: Option<TraversalOptions>,
    ) -> SqliteResult<Subgraph> {
        self.traverse(start_id, options, true)
    }

    fn traverse(
        &mut self,
        start_id: &str,
        options: Option<TraversalOptions>,
        depth_first: bool,
    ) -> SqliteResult<Subgraph> {
        let opts = ResolvedTraversalOptions::from(options.unwrap_or_else(empty_traversal_options));
        if opts.limit == 0 {
            return Ok(empty_subgraph());
        }
        let Some(start) = self.queries.get_node_by_id(start_id)? else {
            return Ok(empty_subgraph());
        };
        let mut nodes = HashMap::new();
        let mut edges = Vec::new();
        let mut queue = VecDeque::from([TraversalStep {
            node: start,
            edge: None,
            depth: 0,
        }]);
        let mut depths = HashMap::new();
        // BFS discovers the minimum depth on enqueue. DFS can reach a join
        // by a shorter route later and must then expand it again.
        let mut queued = HashSet::from([start_id.to_owned()]);
        while let Some(TraversalStep { node, edge, depth }) = queue.pop_front() {
            if depths.get(&node.id).is_some_and(|prior| *prior <= depth) {
                continue;
            }
            let id = node.id.clone();
            let first = depths.insert(id.clone(), depth).is_none();
            if first && (depth > 0 || opts.include_start) {
                nodes.insert(id.clone(), node);
                if let Some(edge) = edge {
                    edges.push(edge);
                }
                if nodes.len() == opts.limit {
                    break;
                }
            }
            if depth >= opts.max_depth {
                continue;
            }
            let mut adjacent = self.get_adjacent_edges(&id, opts.direction, &opts.edge_kinds)?;
            if depth_first {
                adjacent.reverse();
            } else {
                adjacent.sort_by_key(edge_priority);
            }
            let mut candidates = adjacent.into_iter().filter_map(|edge| {
                let next = other_endpoint(&edge, &id);
                if depth_first {
                    if depths.get(&next).is_some_and(|prior| *prior <= depth + 1) {
                        return None;
                    }
                } else if !queued.insert(next.clone()) {
                    return None;
                }
                Some((next, edge))
            });
            let remaining = opts.limit.saturating_sub(nodes.len() + queue.len());
            // Avoid loading a huge fan-out for a small bounded BFS.
            let candidates: Vec<_> = if !depth_first && opts.node_kinds.is_empty() {
                candidates.by_ref().take(remaining).collect()
            } else {
                candidates.collect()
            };
            let ids: Vec<_> = candidates.iter().map(|(id, _)| id.clone()).collect();
            let neighbors = self.queries.get_nodes_by_ids(&ids)?;
            for (next, edge) in candidates {
                let Some(node) = neighbors.get(&next) else {
                    continue;
                };
                if !opts.node_kinds.is_empty() && !opts.node_kinds.contains(&node.kind) {
                    continue;
                }
                let step = TraversalStep {
                    node: node.clone(),
                    edge: Some(edge),
                    depth: depth + 1,
                };
                if depth_first {
                    queue.push_front(step);
                } else {
                    queue.push_back(step);
                }
            }
        }
        Ok(make_subgraph(nodes, edges, vec![start_id.to_string()]))
    }

    fn get_adjacent_edges(
        &mut self,
        node_id: &str,
        direction: TraversalDirection,
        edge_kinds: &[EdgeKind],
    ) -> SqliteResult<Vec<Edge>> {
        // Both 方向会合并入边和出边；调用方仍可通过 edge_kinds 限制语义范围。
        let kinds = (!edge_kinds.is_empty()).then(|| edge_kinds.to_vec());
        match direction {
            TraversalDirection::Outgoing => self.queries.get_outgoing_edges(node_id, kinds, None),
            TraversalDirection::Incoming => self.queries.get_incoming_edges(node_id, kinds),
            TraversalDirection::Both => {
                let mut outgoing = self
                    .queries
                    .get_outgoing_edges(node_id, kinds.clone(), None)?;
                outgoing.extend(self.queries.get_incoming_edges(node_id, kinds)?);
                Ok(outgoing)
            }
        }
    }

    /// Find all callers of a function/method.
    pub fn get_callers(
        &mut self,
        node_id: &str,
        max_depth: Option<usize>,
    ) -> SqliteResult<Vec<NodeEdge>> {
        self.call_neighbors(
            node_id,
            max_depth.unwrap_or(1),
            TraversalDirection::Incoming,
        )
    }

    /// Find all functions/methods called by a function.
    pub fn get_callees(
        &mut self,
        node_id: &str,
        max_depth: Option<usize>,
    ) -> SqliteResult<Vec<NodeEdge>> {
        self.call_neighbors(
            node_id,
            max_depth.unwrap_or(1),
            TraversalDirection::Outgoing,
        )
    }

    fn call_neighbors(
        &mut self,
        node_id: &str,
        depth: usize,
        direction: TraversalDirection,
    ) -> SqliteResult<Vec<NodeEdge>> {
        let mut graph = self.traverse_bfs(
            node_id,
            Some(TraversalOptions {
                max_depth: Some(depth as u64),
                direction: Some(direction),
                edge_kinds: Some(vec![
                    EdgeKind::Calls,
                    EdgeKind::References,
                    EdgeKind::Imports,
                    EdgeKind::Instantiates,
                ]),
                include_start: Some(false),
                limit: Some(u64::MAX),
                node_kinds: None,
            }),
        )?;
        Ok(graph
            .edges
            .into_iter()
            .filter_map(|edge| {
                let id = if direction == TraversalDirection::Incoming {
                    &edge.source
                } else {
                    &edge.target
                };
                graph.nodes.remove(id).map(|node| NodeEdge { node, edge })
            })
            .collect())
    }

    /// Get the call graph for a function.
    pub fn get_call_graph(
        &mut self,
        node_id: &str,
        depth: Option<usize>,
    ) -> SqliteResult<Subgraph> {
        // call graph 是 callers + callees 的并集，不做路径压缩；调用方可用 roots
        // 把焦点节点重新突出显示。
        let Some(focal_node) = self.queries.get_node_by_id(node_id)? else {
            return Ok(empty_subgraph());
        };
        let depth = depth.unwrap_or(2);

        let mut nodes = HashMap::new();
        let mut edges = Vec::new();
        nodes.insert(focal_node.id.clone(), focal_node);

        for NodeEdge { node, edge } in self.get_callers(node_id, Some(depth))? {
            nodes.insert(node.id.clone(), node);
            edges.push(edge);
        }
        for NodeEdge { node, edge } in self.get_callees(node_id, Some(depth))? {
            nodes.insert(node.id.clone(), node);
            edges.push(edge);
        }

        Ok(make_subgraph(nodes, edges, vec![node_id.to_string()]))
    }

    /// Get the type hierarchy for a class/interface.
    pub fn get_type_hierarchy(&mut self, node_id: &str) -> SqliteResult<Subgraph> {
        // Traverse each direction independently. A single visited set would
        // mark the root on the ancestor pass and prevent all descendant lookups.
        let mut hierarchy = empty_subgraph();
        for direction in [TraversalDirection::Outgoing, TraversalDirection::Incoming] {
            let pass = self.traverse_bfs(
                node_id,
                Some(TraversalOptions {
                    direction: Some(direction),
                    edge_kinds: Some(vec![EdgeKind::Extends, EdgeKind::Implements]),
                    limit: Some(u64::MAX),
                    ..empty_traversal_options()
                }),
            )?;
            hierarchy.nodes.extend(pass.nodes);
            hierarchy.edges.extend(pass.edges);
            hierarchy.roots = pass.roots;
        }
        Ok(hierarchy)
    }

    /// Find all usages of a symbol.
    pub fn find_usages(&mut self, node_id: &str) -> SqliteResult<Vec<NodeEdge>> {
        let mut result = Vec::new();
        let incoming_edges = self.queries.get_incoming_edges(node_id, None)?;
        if incoming_edges.is_empty() {
            return Ok(result);
        }

        let source_ids: Vec<String> = incoming_edges
            .iter()
            .map(|edge| edge.source.clone())
            .collect();
        let sources = self.queries.get_nodes_by_ids(&source_ids)?;
        for edge in incoming_edges {
            if let Some(source_node) = sources.get(&edge.source).cloned() {
                result.push(NodeEdge {
                    node: source_node,
                    edge,
                });
            }
        }

        Ok(result)
    }

    /// Calculate the impact radius of a node.
    pub fn get_impact_radius(
        &mut self,
        node_id: &str,
        max_depth: Option<usize>,
    ) -> SqliteResult<Subgraph> {
        let Some(focal_node) = self.queries.get_node_by_id(node_id)? else {
            return Ok(empty_subgraph());
        };
        let max_depth = max_depth.unwrap_or(3);

        let mut nodes = HashMap::new();
        let mut edges = Vec::new();
        // A member belongs to its container at zero cost. Every dependency
        // adds one hop. Pop in nondecreasing distance so a long branch cannot
        // hide the shorter route to a shared dependent.
        let mut queue = VecDeque::from([TraversalStep {
            node: focal_node,
            edge: None,
            depth: 0,
        }]);
        let mut best = HashMap::from([(node_id.to_owned(), 0)]);
        while let Some(TraversalStep { node, edge, depth }) = queue.pop_front() {
            if nodes.contains_key(&node.id) {
                continue;
            }
            let id = node.id.clone();
            let container = is_container_kind(&node.kind);
            nodes.insert(id.clone(), node);
            if let Some(edge) = edge {
                edges.push(edge);
            }
            if depth >= max_depth {
                continue;
            }
            let mut adjacent = self.queries.get_incoming_edges(&id, None)?;
            adjacent.retain(|e| e.kind != EdgeKind::Contains);
            if container {
                adjacent.extend(self.queries.get_outgoing_edges(
                    &id,
                    Some(vec![EdgeKind::Contains]),
                    None,
                )?);
            }
            let mut next = Vec::new();
            for edge in adjacent {
                let member = edge.kind == EdgeKind::Contains;
                let other = other_endpoint(&edge, &id);
                let distance = depth + usize::from(!member);
                if best.get(&other).is_some_and(|d| *d <= distance) {
                    continue;
                }
                best.insert(other.clone(), distance);
                next.push((other, edge, distance));
            }
            let ids = next.iter().map(|(id, _, _)| id.clone()).collect::<Vec<_>>();
            let neighbors = self.queries.get_nodes_by_ids(&ids)?;
            for (other, edge, distance) in next {
                let Some(node) = neighbors.get(&other).cloned() else {
                    continue;
                };
                let step = TraversalStep {
                    node,
                    edge: Some(edge),
                    depth: distance,
                };
                if distance == depth {
                    queue.push_front(step);
                } else {
                    queue.push_back(step);
                }
            }
        }
        Ok(make_subgraph(nodes, edges, vec![node_id.to_string()]))
    }

    /// Find the shortest path between two nodes.
    pub fn find_path(
        &mut self,
        from_id: &str,
        to_id: &str,
        edge_kinds: &[EdgeKind],
    ) -> SqliteResult<Option<Vec<PathStep>>> {
        // Store a single predecessor per discovered node. Copying entire
        // paths into the queue multiplies memory use on converging branches.
        if self.queries.get_node_by_id(from_id)?.is_none()
            || self.queries.get_node_by_id(to_id)?.is_none()
        {
            return Ok(None);
        }
        let mut predecessors = HashMap::new();
        let mut queue = VecDeque::from([from_id.to_owned()]);
        while let Some(id) = queue.pop_front() {
            if id == to_id {
                break;
            }
            let kinds = (!edge_kinds.is_empty()).then(|| edge_kinds.to_vec());
            for edge in self.queries.get_outgoing_edges(&id, kinds, None)? {
                if edge.target == from_id || predecessors.contains_key(&edge.target) {
                    continue;
                }
                queue.push_back(edge.target.clone());
                predecessors.insert(edge.target.clone(), edge);
            }
        }
        let mut ids = vec![to_id.to_owned()];
        let mut current = to_id;
        while current != from_id {
            let Some(edge) = predecessors.get(current) else {
                return Ok(None);
            };
            current = &edge.source;
            ids.push(current.to_owned());
        }
        let mut nodes = self.queries.get_nodes_by_ids(&ids)?;
        Ok(ids
            .into_iter()
            .rev()
            .map(|id| {
                Some(PathStep {
                    node: nodes.remove(&id)?,
                    edge: predecessors.remove(&id),
                })
            })
            .collect())
    }

    /// Get the containment hierarchy for a node, immediate parent first.
    pub fn get_ancestors(&mut self, node_id: &str) -> SqliteResult<Vec<Node>> {
        let mut ancestors = Vec::new();
        let mut visited = HashSet::new();
        let mut current_id = node_id.to_string();

        loop {
            if visited.contains(&current_id) {
                break;
            }
            visited.insert(current_id.clone());

            let containing_edges = self
                .queries
                .get_incoming_edges(&current_id, Some(vec![EdgeKind::Contains]))?;
            let Some(first_edge) = containing_edges.first() else {
                break;
            };

            if visited.contains(&first_edge.source) {
                break;
            }
            if let Some(parent_node) = self.queries.get_node_by_id(&first_edge.source)? {
                current_id = parent_node.id.clone();
                ancestors.push(parent_node);
            } else {
                break;
            }
        }

        Ok(ancestors)
    }

    /// Get immediate children of a node.
    pub fn get_children(&mut self, node_id: &str) -> SqliteResult<Vec<Node>> {
        let contains_edges =
            self.queries
                .get_outgoing_edges(node_id, Some(vec![EdgeKind::Contains]), None)?;
        if contains_edges.is_empty() {
            return Ok(Vec::new());
        }

        let child_ids = contains_edges
            .iter()
            .map(|edge| edge.target.clone())
            .collect::<Vec<_>>();
        let child_nodes = self.queries.get_nodes_by_ids(&child_ids)?;
        let mut children = Vec::new();
        for edge in contains_edges {
            if let Some(child_node) = child_nodes.get(&edge.target).cloned() {
                children.push(child_node);
            }
        }
        Ok(children)
    }
}

fn edge_priority(edge: &Edge) -> u8 {
    // 遍历邻域时先走结构边再走调用边，输出更稳定，也更符合 agent 阅读顺序。
    match edge.kind {
        EdgeKind::Contains => 0,
        EdgeKind::Calls => 1,
        _ => 2,
    }
}

fn other_endpoint(edge: &Edge, node_id: &str) -> String {
    if edge.source == node_id {
        edge.target.clone()
    } else {
        edge.source.clone()
    }
}

fn is_container_kind(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Class
            | NodeKind::Interface
            | NodeKind::Struct
            | NodeKind::Trait
            | NodeKind::Protocol
            | NodeKind::Module
            | NodeKind::Enum
    )
}

fn empty_subgraph() -> Subgraph {
    make_subgraph(HashMap::new(), Vec::new(), Vec::new())
}

fn empty_traversal_options() -> TraversalOptions {
    TraversalOptions {
        max_depth: None,
        edge_kinds: None,
        node_kinds: None,
        direction: None,
        limit: None,
        include_start: None,
    }
}

fn make_subgraph(nodes: HashMap<String, Node>, edges: Vec<Edge>, roots: Vec<String>) -> Subgraph {
    Subgraph {
        nodes,
        edges,
        roots,
        confidence: None,
    }
}
