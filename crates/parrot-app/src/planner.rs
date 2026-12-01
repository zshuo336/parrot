//! Planner（DEV_09 §3.1 A2）：依赖 DAG 拓扑排序 + placement 过滤。
//!
//! 行为规约：
//! ① Kahn 算法确定性排序（同输入同序——入度归零批次内按组件名 BTreeSet 序出队）；
//! ② deps 缺失报 `UnknownDependency` 带组件名（validate 已报——plan 复核防御）；
//! ③ placement 无候选 → `Unplaceable` 带原因串；
//! ④ Sharded(n)/Pool(n) 生成 n 个路径（`/user/{name}-{i}`）。

use crate::limits::{add, check, AdmissionError, ApplicationLimits};
use std::collections::{BTreeMap, BTreeSet};

use crate::manifest::{
    validate_with_limits, AppManifest, ComponentSpec, InstancePolicy, ManifestError,
    PlacementConstraint,
};

/// 拓扑视图（测试替身友好——真实实现查 SWIM/Directory）。
pub trait TopologyView: Send + Sync {
    /// 约束下的候选节点集。提供方负责 realm 过滤及元数据来源；Planner 复核 role/label。
    /// 每次查询须返回唯一、非空且不含控制字符的节点身份。
    fn candidates(&self, c: &PlacementConstraint) -> Vec<CandidateNode>;
    /// 本节点是否满足角色（本地部署过滤用）。
    fn self_is(&self, role: Option<&str>) -> bool;
    /// 本机是否满足全部元数据约束；反亲和容量由部署器另行检查。
    /// 旧提供方仅能证明角色，不能默认接受未知 realm/label。
    fn self_matches(&self, c: &PlacementConstraint) -> bool {
        c.realm.is_none() && c.label.is_none() && self.self_is(c.role.as_deref())
    }
}

/// 候选节点描述。
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateNode {
    pub node_id: String,
    pub role: String,
    pub labels: Vec<String>,
    /// 负载水位 `[0,1]`（选节点时低者优先）。
    pub load: f32,
}

/// 默认本机：身份 local、角色 normal，无 realm 和 label。
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalTopology;

impl TopologyView for LocalTopology {
    fn candidates(&self, c: &PlacementConstraint) -> Vec<CandidateNode> {
        if !self.self_matches(c) {
            return Vec::new();
        }
        vec![CandidateNode {
            node_id: "local".into(),
            role: "normal".into(),
            labels: vec![],
            load: 0.0,
        }]
    }

    fn self_is(&self, role: Option<&str>) -> bool {
        role.is_none_or(|r| r == "normal")
    }
}

/// 操作方显式提供的本机元数据快照；不发现或认证远端节点。
#[derive(Debug, Clone)]
pub struct LocalNodeTopology {
    node: CandidateNode,
    realm: Option<String>,
}

impl LocalNodeTopology {
    pub fn new(node: CandidateNode, realm: Option<String>) -> Self {
        Self { node, realm }
    }

    /// 使用最终生效配置的身份和角色；配置没有声明的 realm/label 保持未知。
    pub fn from_resolved(config: &parrot_config::Resolved) -> Self {
        Self::new(
            CandidateNode {
                node_id: config
                    .remote
                    .node
                    .node_id
                    .clone()
                    .unwrap_or_else(|| "parrot-node".into()),
                role: config.remote.node.topology_role.as_str().into(),
                labels: Vec::new(),
                load: 0.0,
            },
            None,
        )
    }
}

impl TopologyView for LocalNodeTopology {
    fn candidates(&self, c: &PlacementConstraint) -> Vec<CandidateNode> {
        if self.self_matches(c) {
            vec![self.node.clone()]
        } else {
            Vec::new()
        }
    }

    fn self_is(&self, role: Option<&str>) -> bool {
        role.is_none_or(|role| role == self.node.role)
    }

    fn self_matches(&self, c: &PlacementConstraint) -> bool {
        matches_candidate_metadata(c, &self.node)
            && c.realm
                .as_ref()
                .is_none_or(|realm| Some(realm) == self.realm.as_ref())
    }
}

// CandidateNode has no realm: that dimension must be checked by its provider.
fn matches_candidate_metadata(c: &PlacementConstraint, node: &CandidateNode) -> bool {
    c.role.as_ref().is_none_or(|role| role == &node.role)
        && c.label
            .as_ref()
            .is_none_or(|label| node.labels.contains(label))
}

/// 规划产物。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Plan {
    /// 依赖序装配序列（Kahn 确定性）。
    pub order: Vec<PlannedComponent>,
    /// 非致命告警；放置约束无法满足时返回错误，不降级为告警。
    pub warnings: Vec<String>,
}

/// 单组件规划结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct PlannedComponent {
    pub spec: ComponentSpec,
    /// Sharded/Pool 的实例路径分配（None = Singleton 单路径）。
    pub shard_plan: Option<Vec<String>>,
    /// placement选中的节点；反亲和时每实例一个不同节点，否则整个cohort共置首选节点。
    pub nodes: Vec<String>,
}

/// 规划错误。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Admission(#[from] AdmissionError),
    #[error("manifest invalid: {0:?}")]
    Manifest(Vec<ManifestError>),
    #[error("component {comp:?} unplaceable: {reason}")]
    Unplaceable { comp: String, reason: String },
}

/// 规划入口（A2 规约签名）。
pub fn plan(m: &AppManifest, topology: &dyn TopologyView) -> Result<Plan, PlanError> {
    plan_with_limits(m, topology, &ApplicationLimits::default())
}

pub fn plan_with_limits(
    m: &AppManifest,
    topology: &dyn TopologyView,
    limits: &ApplicationLimits,
) -> Result<Plan, PlanError> {
    validate_with_limits(m, limits).map_err(PlanError::Manifest)?;
    let mut expanded = 0;
    for component in &m.components {
        add(
            "expanded bytes",
            &mut expanded,
            limits.component_expanded_bytes(component)?,
            limits.max_expanded_bytes,
        )?;
    }

    let mut out = Plan::default();
    for component in dependency_order(m) {
        out.order
            .push(plan_component(component, topology, limits, &mut expanded)?);
    }
    limits.check_plan(&out)?;
    Ok(out)
}

/// Topological order of an already validated manifest.
pub(crate) fn dependency_order(m: &AppManifest) -> Vec<&ComponentSpec> {
    // Kahn：入度表 + 邻接表（确定性——BTreeMap 键序）
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for c in &m.components {
        indegree.entry(c.name.as_str()).or_insert(0);
        for d in &c.deps {
            *indegree.entry(c.name.as_str()).or_insert(0) += 1;
            dependents
                .entry(d.as_str())
                .or_default()
                .push(c.name.as_str());
        }
    }

    let by_name: BTreeMap<&str, &ComponentSpec> =
        m.components.iter().map(|c| (c.name.as_str(), c)).collect();

    // 就绪集（入度 0——BTreeSet 保名字序确定性）
    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(&k, _)| k)
        .collect();
    let mut order = Vec::with_capacity(m.components.len());

    while let Some(&name) = ready.iter().next() {
        ready.remove(&name);
        let c = by_name[name];
        order.push(c);
        for &dep in dependents.get(name).into_iter().flatten() {
            let e = indegree.get_mut(dep).expect("indegree entry exists");
            *e -= 1;
            if *e == 0 {
                ready.insert(dep);
            }
        }
    }

    // validate 已确保无环——此处为不变式防御
    debug_assert_eq!(
        order.len(),
        m.components.len(),
        "Kahn emitted all (no cycle — validate pre-checked)"
    );
    order
}

/// 单组件规划：placement 过滤 + 实例路径分配。
fn plan_component(
    c: &ComponentSpec,
    topology: &dyn TopologyView,
    limits: &ApplicationLimits,
    expanded: &mut u64,
) -> Result<PlannedComponent, PlanError> {
    let mut cands = topology.candidates(&c.placement);
    check(
        "topology candidates",
        cands.len() as u64,
        limits.max_candidates,
    )?;
    let mut bytes = 0;
    let mut identities = BTreeSet::new();
    for node in &cands {
        add(
            "candidate bytes",
            &mut bytes,
            std::mem::size_of::<CandidateNode>() as u64,
            limits.max_candidate_bytes,
        )?;
        for text in std::iter::once(&node.node_id)
            .chain(std::iter::once(&node.role))
            .chain(node.labels.iter())
        {
            add(
                "candidate bytes",
                &mut bytes,
                text.len() as u64 + std::mem::size_of::<String>() as u64,
                limits.max_candidate_bytes,
            )?;
        }
        if !node.load.is_finite() || !(0.0..=1.0).contains(&node.load) {
            return Err(PlanError::Unplaceable {
                comp: c.name.clone(),
                reason: "candidate load must be finite and in 0..=1".into(),
            });
        }
        if node.node_id.is_empty() || node.node_id.chars().any(char::is_control) {
            return Err(PlanError::Unplaceable {
                comp: c.name.clone(),
                reason: "invalid candidate node identity".into(),
            });
        }
        if !identities.insert(node.node_id.as_str()) {
            return Err(PlanError::Unplaceable {
                comp: c.name.clone(),
                reason: "duplicate candidate node identity".into(),
            });
        }
    }
    // Validate and account for every supplied candidate before filtering.
    cands.retain(|node| matches_candidate_metadata(&c.placement, node));
    if cands.is_empty() {
        return Err(PlanError::Unplaceable {
            comp: c.name.clone(),
            reason: format!(
                "no candidate node for constraint (role={:?}, realm={:?}, label={:?})",
                c.placement.role, c.placement.realm, c.placement.label
            ),
        });
    }
    let n = c.instances.instance_count();
    if c.placement.anti_affinity && cands.len() < n {
        return Err(PlanError::Unplaceable {
            comp: c.name.clone(),
            reason: format!(
                "anti_affinity requires {n} distinct nodes, only {} candidates available",
                cands.len()
            ),
        });
    }
    // Equal watermarks (including signed zero) use identity, not discovery order.
    cands.sort_by(|a, b| {
        if a.load == b.load {
            a.node_id.cmp(&b.node_id)
        } else {
            a.load.total_cmp(&b.load)
        }
    });
    // Admit all selected node clones before allocating paths or assignments.
    if c.placement.anti_affinity && n > 1 {
        for node in cands.iter().take(n) {
            add(
                "expanded bytes",
                expanded,
                node.node_id.len() as u64 + std::mem::size_of::<String>() as u64,
                limits.max_expanded_bytes,
            )?;
        }
    } else {
        add(
            "expanded bytes",
            expanded,
            cands[0].node_id.len() as u64 + std::mem::size_of::<String>() as u64,
            limits.max_expanded_bytes,
        )?;
    }
    let shard_plan = match c.instances {
        InstancePolicy::Sharded(_) | InstancePolicy::Pool(_) => {
            Some(c.instance_paths_with_limits(limits)?)
        }
        _ => None,
    };

    // 节点分配：anti_affinity 时每实例独占一个候选；否则首选节点
    let nodes = if c.placement.anti_affinity && n > 1 {
        cands
            .iter()
            .take(n)
            .map(|node| node.node_id.clone())
            .collect()
    } else {
        vec![cands[0].node_id.clone()]
    };

    Ok(PlannedComponent {
        spec: c.clone(),
        shard_plan,
        nodes,
    })
}

// ============================================================================
// 测试（§5.1 Planner 15+）
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ArtifactRef, ComponentHooks, EngineKind, UpgradePolicy, WireSpec};

    fn comp(name: &str, deps: &[&str]) -> ComponentSpec {
        ComponentSpec {
            name: name.into(),
            engine: EngineKind::Parrot,
            artifact: ArtifactRef::Props {
                factory: format!("app.{name}"),
            },
            alt_artifact: None,
            instances: InstancePolicy::Singleton,
            placement: PlacementConstraint::default(),
            upgrade: UpgradePolicy::default(),
            deps: deps.iter().map(|s| s.to_string()).collect(),
            config: None,
            hooks: ComponentHooks::default(),
        }
    }

    fn manifest(comps: Vec<ComponentSpec>) -> AppManifest {
        AppManifest {
            name: "t".into(),
            version: "1.0.0".into(),
            components: comps,
            wiring: vec![],
            mirrors: Vec::new(),
            config_overlay: None,
        }
    }

    /// 固定拓扑替身：给定候选集（可控 placement 匹配）。
    struct FixedTopology(Vec<CandidateNode>);
    impl TopologyView for FixedTopology {
        fn candidates(&self, c: &PlacementConstraint) -> Vec<CandidateNode> {
            self.0
                .iter()
                .filter(|n| c.role.as_deref().is_none_or(|r| n.role == r))
                .filter(|_n| c.realm.is_none()) // 替身：realm 无映射即不匹配
                .filter(|n| {
                    c.label
                        .as_deref()
                        .is_none_or(|l| n.labels.iter().any(|x| x == l))
                })
                .cloned()
                .collect()
        }
        fn self_is(&self, role: Option<&str>) -> bool {
            role.is_none_or(|r| self.0.iter().any(|n| n.role == r))
        }
    }

    #[test]
    fn plan_linear_chain() {
        let m = manifest(vec![comp("c", &["b"]), comp("a", &[]), comp("b", &["a"])]);
        let p = plan(&m, &LocalTopology).unwrap();
        let names: Vec<&str> = p.order.iter().map(|c| c.spec.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
    }

    #[test]
    fn plan_diamond_deps() {
        let m = manifest(vec![
            comp("d", &["b", "c"]),
            comp("b", &["a"]),
            comp("c", &["a"]),
            comp("a", &[]),
        ]);
        let p = plan(&m, &LocalTopology).unwrap();
        let names: Vec<&str> = p.order.iter().map(|c| c.spec.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn plan_deterministic_same_input_same_order() {
        // 构造同层多就绪节点：b/c/d 均只依赖 a——出队序必须是名字序
        let m = manifest(vec![
            comp("d", &["a"]),
            comp("c", &["a"]),
            comp("b", &["a"]),
            comp("a", &[]),
            comp("e", &["b", "c", "d"]),
        ]);
        let p1 = plan(&m, &LocalTopology).unwrap();
        let p2 = plan(&m, &LocalTopology).unwrap();
        let names: Vec<&str> = p1.order.iter().map(|c| c.spec.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c", "d", "e"], "BTreeSet 名字序锁定");
        let names2: Vec<&str> = p2.order.iter().map(|c| c.spec.name.as_str()).collect();
        assert_eq!(names, names2);
    }

    #[test]
    fn plan_independent_components_name_order() {
        let m = manifest(vec![comp("z", &[]), comp("m", &[]), comp("a", &[])]);
        let p = plan(&m, &LocalTopology).unwrap();
        let names: Vec<&str> = p.order.iter().map(|c| c.spec.name.as_str()).collect();
        assert_eq!(names, vec!["a", "m", "z"]);
    }

    #[test]
    fn plan_rejects_invalid_manifest() {
        let mut m = manifest(vec![comp("a", &["ghost"])]);
        m.version = "bad".into();
        let err = plan(&m, &LocalTopology).unwrap_err();
        match err {
            PlanError::Manifest(errs) => assert!(errs.len() >= 2),
            other => panic!("expected manifest error, got {other:?}"),
        }
    }

    #[test]
    fn plan_unknown_dependency_reported_via_manifest() {
        let m = manifest(vec![comp("a", &["missing"])]);
        let err = plan(&m, &LocalTopology).unwrap_err();
        match err {
            PlanError::Manifest(errs) => {
                assert!(
                    matches!(&errs[0], ManifestError::UnknownDependency { comp, dep } if comp == &"a".to_string() && dep == &"missing".to_string())
                );
            }
            other => panic!("expected manifest error, got {other:?}"),
        }
    }

    #[test]
    fn plan_unplaceable_no_candidates() {
        let mut m = manifest(vec![comp("a", &[])]);
        m.components[0].placement.role = Some("hub".into());
        let err = plan(&m, &FixedTopology(vec![])).unwrap_err();
        match err {
            PlanError::Unplaceable { comp, reason } => {
                assert_eq!(comp, "a");
                assert!(reason.contains("no candidate node"), "{reason}");
                assert!(reason.contains("hub"), "{reason}");
            }
            other => panic!("expected unplaceable, got {other:?}"),
        }
    }

    #[test]
    fn plan_placement_role_filter() {
        let topo = FixedTopology(vec![
            CandidateNode {
                node_id: "n1".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.9,
            },
            CandidateNode {
                node_id: "n2".into(),
                role: "hub".into(),
                labels: vec![],
                load: 0.1,
            },
        ]);
        let mut m = manifest(vec![comp("a", &[])]);
        m.components[0].placement.role = Some("hub".into());
        let p = plan(&m, &topo).unwrap();
        assert_eq!(p.order[0].nodes, vec!["n2"]);
    }

    #[test]
    fn plan_placement_label_filter() {
        let topo = FixedTopology(vec![
            CandidateNode {
                node_id: "edge-1".into(),
                role: "normal".into(),
                labels: vec!["edge".into()],
                load: 0.5,
            },
            CandidateNode {
                node_id: "core-1".into(),
                role: "normal".into(),
                labels: vec!["core".into()],
                load: 0.1,
            },
        ]);
        let mut m = manifest(vec![comp("a", &[])]);
        m.components[0].placement.label = Some("edge".into());
        let p = plan(&m, &topo).unwrap();
        assert_eq!(p.order[0].nodes, vec!["edge-1"]);
    }

    #[test]
    fn plan_load_balanced_pick_lowest() {
        let topo = FixedTopology(vec![
            CandidateNode {
                node_id: "busy".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.95,
            },
            CandidateNode {
                node_id: "idle".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.05,
            },
        ]);
        let m = manifest(vec![comp("a", &[])]);
        let p = plan(&m, &topo).unwrap();
        assert_eq!(p.order[0].nodes, vec!["idle"]);
    }

    #[test]
    fn plan_sharded_paths() {
        let mut m = manifest(vec![comp("a", &[])]);
        m.components[0].instances = InstancePolicy::Sharded(4);
        let p = plan(&m, &LocalTopology).unwrap();
        assert_eq!(
            p.order[0].shard_plan.as_deref().unwrap(),
            &["/user/a-0", "/user/a-1", "/user/a-2", "/user/a-3"][..]
        );
    }

    #[test]
    fn plan_pool_paths() {
        let mut m = manifest(vec![comp("w", &[])]);
        m.components[0].instances = InstancePolicy::Pool(3);
        let p = plan(&m, &LocalTopology).unwrap();
        assert_eq!(p.order[0].shard_plan.as_deref().unwrap().len(), 3);
    }

    #[test]
    fn plan_singleton_no_shard_plan() {
        let m = manifest(vec![comp("a", &[])]);
        let p = plan(&m, &LocalTopology).unwrap();
        assert!(p.order[0].shard_plan.is_none());
    }

    #[test]
    fn plan_anti_affinity_rejects_insufficient_nodes() {
        let topo = FixedTopology(vec![
            CandidateNode {
                node_id: "n1".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.1,
            },
            CandidateNode {
                node_id: "n2".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.2,
            },
        ]);
        let mut m = manifest(vec![comp("a", &[])]);
        m.components[0].instances = InstancePolicy::Sharded(4);
        m.components[0].placement.anti_affinity = true;
        let error = plan(&m, &topo).unwrap_err();
        assert!(matches!(error, PlanError::Unplaceable { comp, reason }
            if comp == "a" && reason.contains("anti_affinity") && reason.contains('4') && reason.contains('2')));
    }

    #[test]
    fn plan_anti_affinity_enough_nodes_no_warning() {
        let topo = FixedTopology(vec![
            CandidateNode {
                node_id: "n1".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.1,
            },
            CandidateNode {
                node_id: "n2".into(),
                role: "normal".into(),
                labels: vec![],
                load: 0.2,
            },
        ]);
        let mut m = manifest(vec![comp("a", &[])]);
        m.components[0].instances = InstancePolicy::Pool(2);
        m.components[0].placement.anti_affinity = true;
        let p = plan(&m, &topo).unwrap();
        assert_eq!(p.order[0].nodes, vec!["n1", "n2"]);
        assert!(p.warnings.is_empty());
    }

    #[test]
    fn valid_wiring_preserves_dependency_order() {
        let m = AppManifest {
            name: "w".into(),
            version: "1.0.0".into(),
            components: vec![comp("a", &[]), comp("b", &["a"])],
            wiring: vec![WireSpec {
                from: "a:/user/out".into(),
                to: "b:/user/b/in".into(),
                qos: "lan".into(),
            }],
            mirrors: Vec::new(),
            config_overlay: None,
        };
        let p = plan(&m, &LocalTopology).unwrap();
        assert_eq!(
            p.order
                .iter()
                .map(|c| c.spec.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn invalid_wiring_is_rejected_before_topology_queries() {
        struct Untouched;
        impl TopologyView for Untouched {
            fn candidates(&self, _: &PlacementConstraint) -> Vec<CandidateNode> {
                panic!("invalid manifest reached topology");
            }
            fn self_is(&self, _: Option<&str>) -> bool {
                panic!("invalid manifest reached topology");
            }
        }
        let mut m = manifest(vec![comp("a", &[]), comp("b", &["a"])]);
        m.wiring.push(WireSpec {
            from: "a:/user/out".into(),
            to: "b:/user/other".into(),
            qos: "lan".into(),
        });
        assert!(matches!(plan(&m, &Untouched), Err(PlanError::Manifest(_))));
    }

    #[test]
    fn plan_deep_chain_100() {
        let comps: Vec<ComponentSpec> = (0..100)
            .map(|i| {
                let deps = if i == 0 {
                    vec![]
                } else {
                    vec![format!("c{:03}", i - 1)]
                };
                comp(
                    &format!("c{i:03}"),
                    &deps.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                )
            })
            .collect();
        let p = plan(&manifest(comps), &LocalTopology).unwrap();
        assert_eq!(p.order.len(), 100);
        assert_eq!(p.order[99].spec.name, "c099");
    }

    #[test]
    fn excessive_instance_request_is_rejected_before_topology_or_expansion() {
        struct Untouched;
        impl TopologyView for Untouched {
            fn candidates(&self, _: &PlacementConstraint) -> Vec<CandidateNode> {
                panic!("unbounded instance request reached topology before admission");
            }
            fn self_is(&self, _: Option<&str>) -> bool {
                panic!("unbounded instance request reached topology before admission");
            }
        }
        let mut m = manifest(vec![comp("huge", &[])]);
        m.components[0].instances = InstancePolicy::Pool(u32::MAX as usize);
        assert!(plan(&m, &Untouched).is_err());
    }

    #[test]
    fn local_topology_self_is() {
        assert!(LocalTopology.self_is(None));
        assert!(LocalTopology.self_is(Some("normal")));
        assert!(!LocalTopology.self_is(Some("hub")));
    }
}
