//! kind: NixConfig — parse, plan, and resolve operator Nix fragments.
//!
//! See docs/nix-config.md. Pure helpers live here; the reconciler pushes them
//! to node agents.

use crate::db::{Database, NodeRow};
use aws_lc_rs::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct NixConfigSelector {
    #[serde(default)]
    pub node_ids: Vec<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub datacenters: Vec<String>,
    #[serde(default)]
    pub all_nodes: bool,
    #[serde(default)]
    pub controllers_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct NixConfigReady {
    #[serde(default)]
    pub units: Vec<String>,
    #[serde(default)]
    pub tcp: Vec<i32>,
    #[serde(default)]
    pub timeout_seconds: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct NixConfigRollout {
    #[serde(default = "default_max_parallel")]
    pub max_parallel: i32,
}

impl Default for NixConfigRollout {
    fn default() -> Self {
        Self {
            max_parallel: default_max_parallel(),
        }
    }
}

fn default_max_parallel() -> i32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum NixParamValue {
    FromNode {
        #[serde(rename = "fromNode")]
        from_node: FromNodeRef,
    },
    FromConfig {
        #[serde(rename = "fromConfig")]
        from_config: FromConfigRef,
    },
    Literal(Value),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FromNodeRef {
    pub node: String,
    pub fact: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FromConfigRef {
    pub name: String,
    pub node: String,
    pub output: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct NixConfigSpec {
    #[serde(default)]
    pub selector: NixConfigSelector,
    #[serde(default)]
    pub nix: String,
    #[serde(default)]
    pub params: HashMap<String, NixParamValue>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub ready: NixConfigReady,
    #[serde(default)]
    pub rollout: NixConfigRollout,
    /// Basenames only; bytes travel on Apply.
    #[serde(default)]
    pub secret_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanResult {
    pub action: PlanAction,
    pub generation: u64,
    pub changed_fields: Vec<String>,
    pub refused_fields: Vec<String>,
    pub ok: bool,
    pub message: String,
    pub node_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAction {
    Created,
    Updated,
    Unchanged,
}

impl PlanAction {
    pub fn as_proto(self) -> i32 {
        match self {
            Self::Created => 1,
            Self::Updated => 2,
            Self::Unchanged => 3,
        }
    }
}

pub fn parse_spec(spec_json: &str) -> Result<NixConfigSpec, String> {
    let mut spec: NixConfigSpec =
        serde_json::from_str(spec_json).map_err(|e| format!("invalid NixConfig spec_json: {e}"))?;
    if spec.rollout.max_parallel <= 0 {
        spec.rollout.max_parallel = 1;
    }
    if spec.nix.trim().is_empty() {
        return Err("spec.nix must not be empty".into());
    }
    if spec.nix.contains("disabledModules") {
        return Err("spec.nix must not contain disabledModules".into());
    }
    let sel = &spec.selector;
    if !sel.all_nodes
        && sel.node_ids.is_empty()
        && sel.datacenters.is_empty()
        && sel.labels.is_empty()
        && !sel.controllers_only
    {
        return Err(
            "selector must set allNodes, nodeIds, datacenters, labels, or controllersOnly".into(),
        );
    }
    for name in &spec.secret_files {
        kcore_sanitize::validate_safe_segment(name)
            .map_err(|e| format!("invalid secret file name {name}: {e:?}"))?;
    }
    Ok(spec)
}

pub fn nix_sha256(nix: &str) -> String {
    let d = digest(&SHA256, nix.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn canonicalize_spec_json(spec: &NixConfigSpec) -> Result<String, String> {
    serde_json::to_string(spec).map_err(|e| format!("serializing NixConfig spec: {e}"))
}

fn node_matches_selector(
    db: &Database,
    node: &NodeRow,
    selector: &NixConfigSelector,
) -> Result<bool, String> {
    if selector.all_nodes {
        return Ok(true);
    }
    if selector.controllers_only && !node.hostname.to_ascii_lowercase().contains("controller") {
        return Ok(false);
    }
    if !selector.node_ids.is_empty() && !selector.node_ids.iter().any(|id| id == &node.id) {
        return Ok(false);
    }
    if !selector.datacenters.is_empty() {
        let dc = node.dc_id.trim();
        if dc.is_empty() || !selector.datacenters.iter().any(|d| d == dc) {
            return Ok(false);
        }
    }
    if !selector.labels.is_empty() {
        let labels = db
            .get_node_labels(&node.id)
            .map_err(|e| format!("labels for {}: {e}", node.id))?;
        for want in &selector.labels {
            if !labels.iter().any(|l| l == want) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Resolve the selector against registered nodes.
pub fn resolve_selector(
    db: &Database,
    selector: &NixConfigSelector,
) -> Result<Vec<String>, String> {
    let all_nodes = db.list_nodes().map_err(|e| format!("list nodes: {e}"))?;
    let mut matched: Vec<String> = Vec::new();
    for n in &all_nodes {
        if node_matches_selector(db, n, selector)? {
            matched.push(n.id.clone());
        }
    }
    if !selector.node_ids.is_empty() {
        let set: HashSet<_> = matched.into_iter().collect();
        return Ok(selector
            .node_ids
            .iter()
            .filter(|id| set.contains(*id))
            .cloned()
            .collect());
    }
    matched.sort();
    Ok(matched)
}

/// Plan against the stored row (if any). Does not write.
pub fn plan_against_stored(
    name: &str,
    spec: &NixConfigSpec,
    stored: Option<&str>,
    generation: u64,
    node_ids: Vec<String>,
) -> PlanResult {
    if node_ids.is_empty() {
        return PlanResult {
            action: PlanAction::Unchanged,
            generation,
            changed_fields: vec![],
            refused_fields: vec!["selector".into()],
            ok: false,
            message: format!("NixConfig {name}: selector matched no nodes"),
            node_ids,
        };
    }
    let Ok(new_json) = canonicalize_spec_json(spec) else {
        return PlanResult {
            action: PlanAction::Unchanged,
            generation,
            changed_fields: vec![],
            refused_fields: vec!["spec".into()],
            ok: false,
            message: format!("NixConfig {name}: could not canonicalize spec"),
            node_ids,
        };
    };
    match stored {
        None => PlanResult {
            action: PlanAction::Created,
            generation: 0,
            changed_fields: vec![
                "selector".into(),
                "nix".into(),
                "params".into(),
                "dependsOn".into(),
                "ready".into(),
                "rollout".into(),
                "secretFiles".into(),
            ],
            refused_fields: vec![],
            ok: true,
            message: format!("NixConfig {name} would be created"),
            node_ids,
        },
        Some(old) if old == new_json => PlanResult {
            action: PlanAction::Unchanged,
            generation,
            changed_fields: vec![],
            refused_fields: vec![],
            ok: true,
            message: format!("NixConfig {name} unchanged"),
            node_ids,
        },
        Some(old) => {
            let mut changed = Vec::new();
            let old_spec: NixConfigSpec = serde_json::from_str(old).unwrap_or_default();
            if old_spec.selector != spec.selector {
                changed.push("selector".into());
            }
            if old_spec.nix != spec.nix {
                changed.push("nix".into());
            }
            if old_spec.params != spec.params {
                changed.push("params".into());
            }
            if old_spec.depends_on != spec.depends_on {
                changed.push("dependsOn".into());
            }
            if old_spec.ready != spec.ready {
                changed.push("ready".into());
            }
            if old_spec.rollout != spec.rollout {
                changed.push("rollout".into());
            }
            if old_spec.secret_files != spec.secret_files {
                changed.push("secretFiles".into());
            }
            if changed.is_empty() {
                changed.push("spec".into());
            }
            PlanResult {
                action: PlanAction::Updated,
                generation,
                changed_fields: changed,
                refused_fields: vec![],
                ok: true,
                message: format!("NixConfig {name} would be updated"),
                node_ids,
            }
        }
    }
}

/// Dependency edges from dependsOn and fromConfig params.
pub fn dependency_edges(name: &str, spec: &NixConfigSpec) -> Vec<String> {
    let mut deps: HashSet<String> = spec.depends_on.iter().cloned().collect();
    for value in spec.params.values() {
        if let NixParamValue::FromConfig { from_config } = value {
            deps.insert(from_config.name.clone());
        }
    }
    deps.remove(name);
    let mut list: Vec<_> = deps.into_iter().collect();
    list.sort();
    list
}

/// Detect a cycle among named configs. Returns the cycle path when found.
pub fn find_dependency_cycle(roots: &[(String, Vec<String>)]) -> Option<Vec<String>> {
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    for (name, deps) in roots {
        graph.insert(name.clone(), deps.clone());
    }
    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    let mut stack = Vec::new();

    fn dfs(
        node: &str,
        graph: &HashMap<String, Vec<String>>,
        visiting: &mut HashSet<String>,
        visited: &mut HashSet<String>,
        stack: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        if visited.contains(node) {
            return None;
        }
        if !visiting.insert(node.to_string()) {
            let start = stack.iter().position(|n| n == node).unwrap_or(0);
            let mut cycle = stack[start..].to_vec();
            cycle.push(node.to_string());
            return Some(cycle);
        }
        stack.push(node.to_string());
        if let Some(deps) = graph.get(node) {
            for dep in deps {
                if let Some(cycle) = dfs(dep, graph, visiting, visited, stack) {
                    return Some(cycle);
                }
            }
        }
        stack.pop();
        visiting.remove(node);
        visited.insert(node.to_string());
        None
    }

    let mut names: Vec<_> = graph.keys().cloned().collect();
    names.sort();
    for name in names {
        if let Some(cycle) = dfs(&name, &graph, &mut visiting, &mut visited, &mut stack) {
            return Some(cycle);
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct NodeFacts {
    pub host: String,
    pub hostname: String,
    pub dc_id: String,
    pub labels: Vec<String>,
    pub interfaces: HashMap<String, Vec<String>>,
}

impl NodeFacts {
    pub fn from_node_row(node: &NodeRow, labels: Vec<String>) -> Self {
        let host = node
            .address
            .split(':')
            .next()
            .unwrap_or(&node.address)
            .to_string();
        Self {
            host,
            hostname: node.hostname.clone(),
            dc_id: node.dc_id.clone(),
            labels,
            interfaces: HashMap::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut ifaces = serde_json::Map::new();
        for (name, addrs) in &self.interfaces {
            ifaces.insert(
                name.clone(),
                Value::Object(serde_json::Map::from_iter([(
                    "addresses".into(),
                    Value::Array(addrs.iter().cloned().map(Value::String).collect()),
                )])),
            );
        }
        Value::Object(serde_json::Map::from_iter([
            ("host".into(), Value::String(self.host.clone())),
            ("hostname".into(), Value::String(self.hostname.clone())),
            ("dcId".into(), Value::String(self.dc_id.clone())),
            (
                "labels".into(),
                Value::Array(self.labels.iter().cloned().map(Value::String).collect()),
            ),
            ("interfaces".into(), Value::Object(ifaces)),
        ]))
    }

    pub fn fact(&self, path: &str) -> Result<Value, String> {
        match path {
            "host" => Ok(Value::String(self.host.clone())),
            "hostname" => Ok(Value::String(self.hostname.clone())),
            "dcId" => Ok(Value::String(self.dc_id.clone())),
            "labels" => Ok(Value::Array(
                self.labels.iter().cloned().map(Value::String).collect(),
            )),
            other if other.starts_with("interfaces.") => {
                let rest = &other["interfaces.".len()..];
                let (iface, field) = rest
                    .split_once('.')
                    .ok_or_else(|| format!("unknown fact {other}"))?;
                if field != "addresses" {
                    return Err(format!("unknown fact {other}"));
                }
                let addrs = self.interfaces.get(iface).cloned().unwrap_or_default();
                Ok(Value::Array(addrs.into_iter().map(Value::String).collect()))
            }
            other => Err(format!("unknown node fact {other}")),
        }
    }
}

/// Resolve params for one target node.
pub fn resolve_params(
    spec: &NixConfigSpec,
    self_facts: &NodeFacts,
    lookup_node: &dyn Fn(&str) -> Option<NodeFacts>,
    lookup_output: &dyn Fn(&str, &str, &str) -> Option<String>,
) -> Result<Value, String> {
    let mut map = serde_json::Map::new();
    map.insert("self".into(), self_facts.to_json());
    for (key, value) in &spec.params {
        let resolved = match value {
            NixParamValue::Literal(v) => v.clone(),
            NixParamValue::FromNode { from_node } => {
                let facts = lookup_node(&from_node.node).ok_or_else(|| {
                    format!("fromNode {} not found for param {key}", from_node.node)
                })?;
                facts.fact(&from_node.fact)?
            }
            NixParamValue::FromConfig { from_config } => {
                let out = lookup_output(&from_config.name, &from_config.node, &from_config.output)
                    .ok_or_else(|| {
                        format!(
                            "fromConfig {}.{}.{} not ready for param {key}",
                            from_config.name, from_config.node, from_config.output
                        )
                    })?;
                Value::String(out)
            }
        };
        map.insert(key.clone(), resolved);
    }
    Ok(Value::Object(map))
}

/// Whether every dependency is applied on all of its nodes.
pub fn dependencies_ready(deps: &[String], db: &Database) -> Result<(bool, String), String> {
    for dep in deps {
        let row = db
            .get_nix_config(dep)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("dependency {dep} does not exist"))?;
        let nodes = db.list_nix_config_nodes(dep).map_err(|e| e.to_string())?;
        if nodes.is_empty() {
            return Ok((false, format!("waiting for {dep}: no nodes yet")));
        }
        for n in nodes {
            if n.phase != "applied" || n.observed_generation < row.generation {
                return Ok((
                    false,
                    format!(
                        "waiting for {dep} on {}: phase={} observed={}",
                        n.node_id, n.phase, n.observed_generation
                    ),
                ));
            }
        }
    }
    Ok((true, String::new()))
}

/// Pick up to max_parallel nodes that still need work. Stops on failed/reverted.
pub fn rollout_batch(nodes: &[(String, String)], max_parallel: i32) -> Result<Vec<String>, String> {
    if nodes
        .iter()
        .any(|(_, phase)| phase == "failed" || phase == "reverted")
    {
        return Err("rollout stopped: a node failed or reverted".into());
    }
    let limit = max_parallel.max(1) as usize;
    let mut batch = Vec::new();
    let mut building = 0usize;
    for (id, phase) in nodes {
        match phase.as_str() {
            "applied" | "conflict" => {}
            "building" => {
                batch.push(id.clone());
                building += 1;
            }
            "pending" | "waiting" | "" => {
                if batch.len() < limit {
                    batch.push(id.clone());
                }
            }
            _ => {}
        }
        if batch.len() >= limit && building >= limit {
            break;
        }
    }
    batch.truncate(limit);
    Ok(batch)
}

/// Topological order of config names. Refuses cycles.
pub fn topo_order(configs: &[(String, Vec<String>)]) -> Result<Vec<String>, String> {
    if let Some(cycle) = find_dependency_cycle(configs) {
        return Err(format!("dependency cycle: {}", cycle.join(" -> ")));
    }
    let mut indegree: HashMap<String, usize> = HashMap::new();
    let mut reverse: HashMap<String, Vec<String>> = HashMap::new();
    for (name, _) in configs {
        indegree.entry(name.clone()).or_insert(0);
    }
    for (name, deps) in configs {
        for dep in deps {
            indegree.entry(dep.clone()).or_insert(0);
            *indegree.entry(name.clone()).or_insert(0) += 1;
            reverse.entry(dep.clone()).or_default().push(name.clone());
        }
    }
    let mut ready: Vec<String> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(n, _)| n.clone())
        .collect();
    ready.sort();
    let mut q: VecDeque<String> = ready.into();
    let mut out = Vec::new();
    while let Some(n) = q.pop_front() {
        out.push(n.clone());
        if let Some(dependents) = reverse.get(&n) {
            let mut next = Vec::new();
            for d in dependents {
                if let Some(v) = indegree.get_mut(d) {
                    *v = v.saturating_sub(1);
                    if *v == 0 {
                        next.push(d.clone());
                    }
                }
            }
            next.sort();
            q.extend(next);
        }
    }
    if out.len() < configs.len() {
        for (name, _) in configs {
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Database, NodeRow};

    fn make_node(id: &str, dc: &str) -> NodeRow {
        NodeRow {
            id: id.into(),
            hostname: id.into(),
            address: format!("{id}.example:9091"),
            cpu_cores: 0,
            memory_bytes: 0,
            status: "online".into(),
            last_heartbeat: String::new(),
            gateway_interface: String::new(),
            cpu_used: 0,
            memory_used: 0,
            storage_backend: "filesystem".into(),
            disable_vxlan: false,
            approval_status: "approved".into(),
            cert_expiry_days: 0,
            luks_method: String::new(),
            dc_id: dc.into(),
        }
    }

    #[test]
    fn selector_node_ids_preserve_order() {
        let db = Database::open(":memory:").unwrap();
        db.upsert_node(&make_node("b", "")).unwrap();
        db.upsert_node(&make_node("a", "")).unwrap();
        db.upsert_node(&make_node("c", "")).unwrap();
        let sel = NixConfigSelector {
            node_ids: vec!["c".into(), "a".into()],
            ..Default::default()
        };
        assert_eq!(resolve_selector(&db, &sel).unwrap(), vec!["c", "a"]);
    }

    #[test]
    fn selector_labels_and_dc() {
        let db = Database::open(":memory:").unwrap();
        db.upsert_node(&make_node("n1", "WAW1")).unwrap();
        db.upsert_node(&make_node("n2", "WAW1")).unwrap();
        db.upsert_node(&make_node("n3", "FRA1")).unwrap();
        db.upsert_node_labels("n1", &["role=db".into()]).unwrap();
        db.upsert_node_labels("n2", &["role=web".into()]).unwrap();
        db.upsert_node_labels("n3", &["role=db".into()]).unwrap();
        let sel = NixConfigSelector {
            labels: vec!["role=db".into()],
            datacenters: vec!["WAW1".into()],
            ..Default::default()
        };
        assert_eq!(resolve_selector(&db, &sel).unwrap(), vec!["n1"]);
    }

    #[test]
    fn cycle_detected() {
        let edges = vec![
            ("a".into(), vec!["b".into()]),
            ("b".into(), vec!["c".into()]),
            ("c".into(), vec!["a".into()]),
        ];
        let cycle = find_dependency_cycle(&edges).expect("cycle");
        assert!(cycle.contains(&"a".to_string()));
    }

    #[test]
    fn resolve_params_literal_and_self() {
        let spec = NixConfigSpec {
            params: HashMap::from([(
                "ntp".into(),
                NixParamValue::Literal(Value::String("1.2.3.4".into())),
            )]),
            nix: "{...}: {}".into(),
            selector: NixConfigSelector {
                node_ids: vec!["n1".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let self_facts = NodeFacts {
            host: "10.0.0.5".into(),
            hostname: "n1".into(),
            ..Default::default()
        };
        let v = resolve_params(&spec, &self_facts, &|_| None, &|_, _, _| None).unwrap();
        assert_eq!(v["ntp"], "1.2.3.4");
        assert_eq!(v["self"]["host"], "10.0.0.5");
    }

    #[test]
    fn parse_rejects_empty_nix() {
        let err = parse_spec(r#"{"selector":{"nodeIds":["n1"]},"nix":"  "}"#).unwrap_err();
        assert!(err.contains("nix"));
    }

    #[test]
    fn plan_create_update_unchanged() {
        let spec = NixConfigSpec {
            selector: NixConfigSelector {
                node_ids: vec!["n1".into()],
                ..Default::default()
            },
            nix: "{...}:{ services.chrony.enable = true; }".into(),
            ..Default::default()
        };
        let created = plan_against_stored("chrony", &spec, None, 0, vec!["n1".into()]);
        assert_eq!(created.action, PlanAction::Created);
        let json = canonicalize_spec_json(&spec).unwrap();
        let same = plan_against_stored("chrony", &spec, Some(&json), 3, vec!["n1".into()]);
        assert_eq!(same.action, PlanAction::Unchanged);
        let mut updated_spec = spec.clone();
        updated_spec.nix = "{...}:{ services.chrony.enable = false; }".into();
        let updated =
            plan_against_stored("chrony", &updated_spec, Some(&json), 3, vec!["n1".into()]);
        assert_eq!(updated.action, PlanAction::Updated);
        assert!(updated.changed_fields.contains(&"nix".to_string()));
    }

    #[test]
    fn nix_sha256_is_stable() {
        assert_eq!(
            nix_sha256("hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
