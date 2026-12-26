use ahash::AHashMap;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{CallHeader, DatabaseError, DatabasePool};

/// A node in the execution hierarchy tree.
///
/// Nodes intentionally carry only lightweight metadata: the potentially large
/// `args`/`return_value`/`flow` payloads are NOT embedded in the tree. The UI
/// fetches them per call on demand (`GET /data/calls/{call_id}` in hot_app),
/// which keeps the hierarchy response small and guarantees that spilled
/// BlobRef payloads never travel with the tree. `has_args`/`has_return_value`
/// tell the UI whether a detail fetch will yield anything.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HierarchyNode {
    Call {
        id: String,
        call_id: Uuid,
        name: String,
        function_name: String,
        static_scope: String,
        start_time: DateTime<Utc>,
        stop_time: Option<DateTime<Utc>>,
        duration_us: Option<i64>,
        call_depth: i32,
        runtime_path: Option<String>,
        has_args: bool,
        has_return_value: bool,
        flow: Option<serde_json::Value>,
        file: Option<String>,
        line: Option<i32>,
        children: Vec<HierarchyNode>,
    },
    Var {
        id: String,
        var_id: Uuid,
        name: String,
        var_name: String,
        namespace: String,
        start_time: DateTime<Utc>,
        stop_time: Option<DateTime<Utc>>,
        duration_us: Option<i64>,
    },
}

/// Response structure for the hierarchy API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HierarchyResponse {
    pub run_id: Uuid,
    pub total_duration_us: i64,
    pub total_calls: usize,
    pub total_vars: usize,
    pub tree: Vec<HierarchyNode>,
}

impl HierarchyNode {
    pub fn id(&self) -> &str {
        match self {
            HierarchyNode::Call { id, .. } => id,
            HierarchyNode::Var { id, .. } => id,
        }
    }

    pub fn start_time(&self) -> DateTime<Utc> {
        match self {
            HierarchyNode::Call { start_time, .. } => *start_time,
            HierarchyNode::Var { start_time, .. } => *start_time,
        }
    }

    pub fn duration_us(&self) -> Option<i64> {
        match self {
            HierarchyNode::Call { duration_us, .. } => *duration_us,
            HierarchyNode::Var { duration_us, .. } => *duration_us,
        }
    }
}

/// Keep only the small flow metadata the tree rendering needs (pills, borders,
/// branch indentation). Flow payloads can carry arbitrary values — and can
/// even be spilled to a BlobRef — so anything beyond these keys stays out of
/// the hierarchy response; the full flow comes from the per-call detail fetch.
fn slim_flow(flow: &Option<serde_json::Value>) -> Option<serde_json::Value> {
    let obj = flow.as_ref()?.as_object()?;
    let mut slim = serde_json::Map::new();
    for key in ["type", "inline", "fn", "branch"] {
        if let Some(v) = obj.get(key) {
            slim.insert(key.to_string(), v.clone());
        }
    }
    if slim.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(slim))
    }
}

/// Build a complete execution hierarchy for a run
pub async fn build_hierarchy(
    pool: &DatabasePool,
    run_id: &Uuid,
) -> Result<HierarchyResponse, DatabaseError> {
    // Fetch lightweight call headers only — no args/return_value payloads.
    let calls = CallHeader::get_by_run(pool, run_id).await?;

    // Build tree structure
    let tree = build_tree(&calls);

    // Calculate totals
    let total_duration_us = calls
        .iter()
        .filter(|c| c.parent_call_id.is_none())
        .filter_map(|c| c.duration_us)
        .sum();

    Ok(HierarchyResponse {
        run_id: *run_id,
        total_duration_us,
        total_calls: calls.len(),
        total_vars: 0, // Vars are not included in hierarchy responses yet.
        tree,
    })
}

/// Build tree structure from flat call list
fn build_tree(calls: &[CallHeader]) -> Vec<HierarchyNode> {
    // Index each call's children, in list order. Root calls have no parent; a
    // call whose parent is not in the list is never reached.
    let mut children: AHashMap<Option<Uuid>, Vec<&CallHeader>> = AHashMap::new();
    for call in calls {
        children.entry(call.parent_call_id).or_default().push(call);
    }

    build_call_nodes(None, &children)
}

/// Build the nodes of the calls made by `parent`, with their children
fn build_call_nodes(
    parent: Option<Uuid>,
    children: &AHashMap<Option<Uuid>, Vec<&CallHeader>>,
) -> Vec<HierarchyNode> {
    children
        .get(&parent)
        .into_iter()
        .flatten()
        .map(|call| build_call_node(call, children))
        .collect()
}

/// Build a call node with its children
fn build_call_node(
    call: &CallHeader,
    children_by_parent: &AHashMap<Option<Uuid>, Vec<&CallHeader>>,
) -> HierarchyNode {
    // Build children recursively
    let mut children = build_call_nodes(Some(call.call_id), children_by_parent);

    // Sort children by start time
    children.sort_by_key(|a| a.start_time());

    HierarchyNode::Call {
        id: format!("call-{}", call.call_id),
        call_id: call.call_id,
        name: call.function_name.clone(),
        function_name: call.function_name.clone(),
        static_scope: call.static_scope.clone(),
        start_time: call.start_time,
        stop_time: call.stop_time,
        duration_us: call.duration_us,
        call_depth: call.call_depth,
        runtime_path: call.runtime_path.clone(),
        has_args: call.has_args,
        has_return_value: call.has_return_value,
        flow: slim_flow(&call.flow),
        file: call.file.clone(),
        line: call.line,
        children,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slim_flow_keeps_only_metadata_keys() {
        let flow = Some(serde_json::json!({
            "type": "cond",
            "inline": true,
            "branch": "b1",
            "predicate_result": "x".repeat(100_000),
        }));
        let slim = slim_flow(&flow).expect("slim flow");
        let obj = slim.as_object().unwrap();
        assert_eq!(obj.get("type"), Some(&serde_json::json!("cond")));
        assert_eq!(obj.get("inline"), Some(&serde_json::json!(true)));
        assert_eq!(obj.get("branch"), Some(&serde_json::json!("b1")));
        assert!(!obj.contains_key("predicate_result"));
    }

    #[test]
    fn test_slim_flow_drops_blob_ref_maps() {
        // A spilled flow is a BlobRef typed map with none of the metadata
        // keys — slimming must not leak it into the tree.
        let flow = Some(serde_json::json!({
            "$type": "::hot::blob/BlobRef",
            "$val": {"id": "abc", "size": 12345},
        }));
        assert_eq!(slim_flow(&flow), None);
    }

    fn call(id: u128, parent: Option<u128>, started_ms: i64) -> CallHeader {
        CallHeader {
            call_id: Uuid::from_u128(id),
            run_id: Uuid::nil(),
            function_name: format!("f{id}"),
            static_scope: String::new(),
            parent_call_id: parent.map(Uuid::from_u128),
            call_depth: 0,
            start_time: DateTime::from_timestamp_millis(started_ms).unwrap(),
            stop_time: None,
            duration_us: None,
            runtime_path: None,
            has_args: false,
            has_return_value: false,
            flow: None,
            file: None,
            line: None,
            column: None,
            position: None,
        }
    }

    /// Each node as `name(children)`.
    fn outline(nodes: &[HierarchyNode]) -> String {
        let nodes: Vec<String> = nodes
            .iter()
            .map(|node| match node {
                HierarchyNode::Call { name, children, .. } if children.is_empty() => name.clone(),
                HierarchyNode::Call { name, children, .. } => {
                    format!("{name}({})", outline(children))
                }
                HierarchyNode::Var { name, .. } => name.clone(),
            })
            .collect();
        nodes.join(" ")
    }

    #[test]
    fn tree_nests_calls_in_start_order_and_drops_orphans() {
        assert_eq!(outline(&build_tree(&[])), "");
        // Listed by start time, where a child can come before its parent and
        // calls that start together keep their listed order.
        let calls = [
            call(5, Some(2), 1),
            call(1, None, 2),
            call(2, Some(1), 3),
            call(4, Some(1), 3),
            call(3, Some(1), 3),
            call(8, Some(99), 4),
            call(9, Some(8), 5),
            call(6, None, 6),
            call(7, Some(2), 7),
            call(10, Some(10), 8),
        ];
        assert_eq!(outline(&build_tree(&calls)), "f1(f2(f5 f7) f4 f3) f6");
        // Children are put in start order; roots stay as listed.
        let calls = [
            call(1, None, 9),
            call(2, None, 1),
            call(3, Some(1), 8),
            call(4, Some(1), 7),
        ];
        assert_eq!(outline(&build_tree(&calls)), "f1(f4 f3) f2");
    }

    #[test]
    fn test_slim_flow_none() {
        assert_eq!(slim_flow(&None), None);
    }
}
