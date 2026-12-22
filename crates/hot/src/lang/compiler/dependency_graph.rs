//! Variable dependency analysis used by parallel-flow scheduling.
//!
//! Builds a per-flow dependency graph (`build_dependency_graph`),
//! orders it via Kahn's algorithm (`topological_sort`), and groups
//! mutually-independent variables into parallel-executable batches
//! (`group_by_dependency_levels`).
//!
//! Lives next to (rather than inside) `mod.rs` because it is a
//! self-contained analysis with no other compiler entanglements
//! beyond the AST it walks.

use super::Compiler;
use super::reads::{Read, free_reads};
use crate::lang::ast::{Flow, Ref, Source, Value};
use ahash::AHashMap;
use indexmap::{IndexMap, IndexSet};
use std::collections::VecDeque;

// ============================================================================
// Dependency Analysis for Parallel Execution
// ============================================================================
// These functions analyze dependencies between variables in a flow to enable
// parallel execution with proper dependency resolution.

/// Result type for dependency graph: (graph, var_sources)
/// - graph: Map from variable name to set of dependencies, in source order
///   (both the bindings and each one's dependencies, so every order derived
///   from it is the same on every compile)
/// - var_sources: Map from variable name to source location (for error reporting)
type DependencyGraphResult = (
    IndexMap<String, IndexSet<String>>,
    IndexMap<String, Option<Source>>,
);

impl Compiler {
    /// The bare names a value expression reads from around it, so not the
    /// ones its own blocks and parameters bind: a branch's local can share
    /// its name with another branch.
    fn extract_dependencies(&self, value: &Value) -> IndexSet<String> {
        let mut deps = IndexSet::new();
        free_reads(value, &mut |read| {
            if let Read::Name(name, _) = read {
                deps.insert(name.to_string());
            }
        });
        deps
    }

    /// Build a dependency graph for variables in a flow
    /// Returns (dependency_graph, var_sources) where:
    /// - dependency_graph maps each variable to its set of dependencies
    /// - var_sources maps each variable to its source location (for error reporting)
    pub fn build_dependency_graph(&self, flow: &Flow) -> Result<DependencyGraphResult, String> {
        let mut graph: IndexMap<String, IndexSet<String>> = IndexMap::new();
        let mut var_sources: IndexMap<String, Option<Source>> = IndexMap::new();
        // The functions and types the flow declares, and its other bindings.
        let mut declared: IndexSet<String> = IndexSet::new();
        let mut evaluated: Vec<String> = Vec::new();

        // Parse flow expressions to find variable assignments
        // Format: var_name value_expression
        let mut i = 0;
        while i < flow.expressions.len() {
            // Check for variable assignment pattern
            if i + 1 < flow.expressions.len()
                && let Value::Ref(Ref::Var(var_ref)) = &flow.expressions[i]
            {
                let var_name = var_ref.var.sym.to_string();
                let value_expr = &flow.expressions[i + 1];
                var_sources
                    .entry(var_name.clone())
                    .or_insert_with(|| var_ref.src.clone().or_else(|| var_ref.var.src.clone()));

                // Extract dependencies from the value expression
                let mut dependencies = self.extract_dependencies(value_expr);
                // A function calling itself, or a constructor building its
                // type, reads the name being bound, which is no reason to
                // wait for the binding.
                let declares = matches!(value_expr, Value::Fn(_) | Value::TypeDef(_));
                if declares {
                    dependencies.shift_remove(&var_name);
                } else {
                    evaluated.push(var_name.clone());
                }

                // A type declared in two parts is one binding.
                match graph.get_mut(&var_name) {
                    Some(earlier) if declares && declared.contains(&var_name) => {
                        earlier.extend(dependencies)
                    }
                    _ => {
                        graph.insert(var_name.clone(), dependencies);
                    }
                }
                if declares {
                    declared.insert(var_name);
                }
                i += 2;
                continue;
            }
            i += 1;
        }

        // A binding that is evaluated runs the functions it names: it waits
        // for the flow's declarations they reach, and so for what those
        // read. A declaration runs nothing.
        for name in evaluated {
            if declared.contains(&name) {
                continue;
            }
            let reached = self.reached_declarations(&graph[&name], &declared);
            graph[&name].extend(reached);
        }

        Ok((graph, var_sources))
    }

    /// Those of the functions and types `declared` in a flow that
    /// evaluating an expression reading `names` can reach: the ones a
    /// function declared in a body reads, or a type declared there holds,
    /// starting from `names`, and so on through such functions and types.
    fn reached_declarations(
        &self,
        names: &IndexSet<String>,
        declared: &IndexSet<String>,
    ) -> Vec<String> {
        use super::local_names::is_local_name;
        let mut reached = Vec::new();
        let mut seen: IndexSet<String> = IndexSet::new();
        let mut pending: Vec<String> = names
            .iter()
            .filter(|name| is_local_name(name))
            .cloned()
            .collect();
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let qualified = self.qualify_in_current_namespace(&name);
            if let Some(defs) = self.local_function_defs.get(&qualified) {
                pending.extend(
                    self.free_variables_of(defs)
                        .into_iter()
                        .filter(|read| is_local_name(read)),
                );
            }
            if let Some(held) = self.local_type_fields.get(&qualified) {
                pending.extend(held.iter().cloned());
            }
            if declared.contains(&name) {
                reached.push(name);
            }
        }
        reached
    }

    /// Perform topological sort on a dependency graph using Kahn's algorithm.
    /// Returns the flow's bindings in execution order (names from outside
    /// the flow are ready from the start, so they aren't in it), or an
    /// error if a cycle is detected. Ties keep source order.
    pub fn topological_sort(
        &self,
        graph: &IndexMap<String, IndexSet<String>>,
    ) -> Result<Vec<String>, String> {
        let mut in_degree: IndexMap<&str, usize> =
            graph.keys().map(|node| (node.as_str(), 0)).collect();
        let mut adj_list: AHashMap<&str, Vec<&str>> = AHashMap::new();
        for (node, deps) in graph {
            for dep in deps.iter().filter(|dep| graph.contains_key(*dep)) {
                adj_list
                    .entry(dep.as_str())
                    .or_default()
                    .push(node.as_str());
                in_degree[node.as_str()] += 1;
            }
        }

        // Kahn's algorithm with FIFO queue
        let mut queue: VecDeque<&str> = in_degree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(node, _)| *node)
            .collect();

        let mut result = Vec::with_capacity(graph.len());
        while let Some(node) = queue.pop_front() {
            result.push(node.to_string());
            for neighbor in adj_list.get(node).into_iter().flatten() {
                let degree = &mut in_degree[*neighbor];
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(neighbor);
                }
            }
        }

        // Check for circular dependencies
        if result.len() != in_degree.len() {
            return Err(format!(
                "Circular dependency detected in parallel flow. Variables involved: {}",
                names_in_cycle(graph).join(", ")
            ));
        }

        Ok(result)
    }

    /// Group the flow's bindings by dependency level. A binding's level is
    /// one past the deepest binding of the flow it reads (names from outside
    /// the flow don't count), so the bindings of a level can run in
    /// parallel. Each level lists its bindings in source order.
    pub fn group_by_dependency_levels(
        &self,
        graph: &IndexMap<String, IndexSet<String>>,
        execution_order: &[String],
    ) -> Vec<Vec<String>> {
        let mut level_of: AHashMap<&str, usize> = AHashMap::with_capacity(execution_order.len());
        for var_name in execution_order {
            let level = graph
                .get(var_name)
                .into_iter()
                .flatten()
                .filter_map(|dep| level_of.get(dep.as_str()))
                .map(|level| level + 1)
                .max()
                .unwrap_or(0);
            level_of.insert(var_name.as_str(), level);
        }

        let level_count = level_of.values().max().map_or(0, |max| max + 1);
        let mut dependency_levels: Vec<Vec<String>> = vec![Vec::new(); level_count];
        for var_name in graph.keys() {
            if let Some(&level) = level_of.get(var_name.as_str()) {
                dependency_levels[level].push(var_name.clone());
            }
        }
        dependency_levels
    }
}

/// The bindings of `graph` that wait on themselves, directly or through
/// others, in source order. A binding that only waits on one of those is not
/// among them.
pub(super) fn names_in_cycle(graph: &IndexMap<String, IndexSet<String>>) -> Vec<&str> {
    graph
        .keys()
        .filter(|name| {
            let mut seen: IndexSet<&str> = IndexSet::new();
            let mut pending: Vec<&str> = vec![name];
            while let Some(reader) = pending.pop() {
                for read in graph.get(reader).into_iter().flatten() {
                    if read == *name {
                        return true;
                    }
                    if graph.contains_key(read) && seen.insert(read) {
                        pending.push(read);
                    }
                }
            }
            false
        })
        .map(String::as_str)
        .collect()
}
