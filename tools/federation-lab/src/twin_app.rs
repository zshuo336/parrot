//! F4（DEV_09 §3.6）：孪生门禁 Manifest 化——`make twin-app` CI 目标。
//!
//! 输入：`AppManifest`（替代手写 TwinConfig——G2/M2 联动）。
//! 输出：App 级孪生门禁报告：
//! 1. **图门禁**：组件依赖图 DAG（planner 同源校验）+ 规模 ≤100；
//! 2. **映射门禁**：组件→引擎节点确定性映射（manifest → twin 端点
//!    空间投影——wiring 连接可解析）；
//! 3. **升级状态机**：在依赖序上执行各组件的正常升级、验证失败与节点丢失回滚。

use parrot_app::manifest::{AppManifest, UpgradePolicy};
use parrot_app::planner;
mod rollout;

/// App 孪生门禁报告。
#[derive(Debug, Clone, PartialEq)]
pub struct TwinAppReport {
    pub app: String,
    /// 组件数（门禁 ≤100）。
    pub components: usize,
    /// wiring 连接数。
    pub wires: usize,
    /// 拓扑序（DAG 校验通过即非空——确定性序）。
    pub topo_order: Vec<String>,
    /// 组件→引擎节点映射（确定性——同 manifest 同映射）。
    pub node_map: Vec<(String, String)>,
    /// 升级策略 × 组件组合（全分支混沌计划——静态枚举）。
    pub upgrade_matrix: Vec<(String, &'static str)>,
    /// Verified terminal model paths, including rollbacks.
    pub completed_rollouts: usize,
    pub completed_rollbacks: usize,
    /// 全部门禁通过。
    pub passed: bool,
    /// 失败原因（passed=false 时非空）。
    pub failures: Vec<String>,
}

/// 门禁上限（09 §11.2.4：App 图 ≤100 组件 CI 档）。
pub const MAX_COMPONENTS: usize = 100;

/// App 级孪生门禁（进程内运行状态机）。
pub fn twin_app(m: &AppManifest) -> TwinAppReport {
    let mut failures = Vec::new();

    // 1. 规模门禁
    if m.components.len() > MAX_COMPONENTS {
        failures.push(format!(
            "components {} > MAX {MAX_COMPONENTS}",
            m.components.len()
        ));
    }
    // manifest 自身校验（语义错误即门禁失败）
    if let Err(errs) = parrot_app::manifest::validate(m) {
        failures.push(format!("manifest invalid: {errs:?}"));
    }

    // 2. DAG 门禁（planner 拓扑——环/缺依赖在此暴露）
    let topo = match planner::plan(m, &planner::LocalTopology) {
        Ok(p) => p
            .order
            .iter()
            .map(|c| c.spec.name.clone())
            .collect::<Vec<_>>(),
        Err(e) => {
            failures.push(format!("plan failed: {e:?}"));
            Vec::new()
        }
    };

    // 3. 确定性节点映射（组件→引擎节点）
    let node_map = m
        .components
        .iter()
        .map(|c| (c.name.clone(), format!("{}-gw-1", c.engine.as_str())))
        .collect::<Vec<_>>();

    // 4. 升级全分支矩阵（每组件 × 其策略标签）
    let upgrade_matrix = m
        .components
        .iter()
        .map(|c| {
            let s = match &c.upgrade {
                UpgradePolicy::HotSwap { .. } => "hot-swap",
                UpgradePolicy::Rolling { .. } => "rolling",
                UpgradePolicy::Recreate { .. } => "recreate",
            };
            (c.name.clone(), s)
        })
        .collect::<Vec<_>>();

    let mut completed_rollouts = 0;
    let mut completed_rollbacks = 0;
    if failures.is_empty() {
        for name in &topo {
            let (_, node) = node_map
                .iter()
                .find(|(component, _)| component == name)
                .expect("planned components have a model node");
            match rollout::exercise(name, node) {
                Ok((completed, rolled_back)) => {
                    completed_rollouts += completed;
                    completed_rollbacks += rolled_back;
                }
                Err(error) => {
                    failures.push(error);
                    break;
                }
            }
        }
    }

    TwinAppReport {
        app: m.name.clone(),
        components: m.components.len(),
        wires: m.wiring.len(),
        topo_order: topo,
        node_map,
        upgrade_matrix,
        completed_rollouts,
        completed_rollbacks,
        passed: failures.is_empty(),
        failures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parrot_app::manifest::{ArtifactRef, ComponentSpec, EngineKind, InstancePolicy, WireSpec};

    fn spec(name: &str, engine: EngineKind) -> ComponentSpec {
        ComponentSpec {
            name: name.into(),
            engine,
            artifact: match engine {
                EngineKind::Erlang => ArtifactRef::Beam {
                    app: name.into(),
                    uri: None,
                },
                EngineKind::Ray => ArtifactRef::PyModule {
                    module: name.into(),
                    runtime_env: None,
                    uri: None,
                },
                EngineKind::Akka => ArtifactRef::Jvm {
                    main_class: format!("main.{name}"),
                    coords: None,
                    uri: None,
                },
                _ => ArtifactRef::Props {
                    factory: format!("f-{name}"),
                },
            },
            alt_artifact: None,
            instances: InstancePolicy::Singleton,
            placement: Default::default(),
            upgrade: Default::default(),
            deps: vec![],
            config: None,
            hooks: Default::default(),
        }
    }

    fn manifest(comps: Vec<ComponentSpec>, wiring: Vec<WireSpec>) -> AppManifest {
        AppManifest {
            name: "twin-app".into(),
            version: "1.0.0".into(),
            components: comps,
            wiring,
            mirrors: Vec::new(),
            config_overlay: None,
        }
    }

    #[test]
    fn simple_app_passes() {
        let m = manifest(vec![spec("a", EngineKind::Parrot)], vec![]);
        let r = twin_app(&m);
        assert!(r.passed, "{:?}", r.failures);
        assert_eq!(r.components, 1);
        assert_eq!(r.topo_order, vec!["a".to_string()]);
        assert_eq!(r.node_map[0], ("a".into(), "parrot-gw-1".into()));
    }

    #[test]
    fn mixed_engines_map_deterministically() {
        let m = manifest(
            vec![
                spec("erl-comp", EngineKind::Erlang),
                spec("py-comp", EngineKind::Ray),
                spec("jvm-comp", EngineKind::Akka),
            ],
            vec![],
        );
        let r = twin_app(&m);
        assert!(r.passed);
        let map: std::collections::BTreeMap<_, _> = r.node_map.clone().into_iter().collect();
        assert_eq!(map["erl-comp"], "erlang-gw-1");
        assert_eq!(map["py-comp"], "ray-gw-1");
        assert_eq!(map["jvm-comp"], "akka-gw-1");
        // 确定性：同输入同输出
        let r2 = twin_app(&m);
        assert_eq!(r.node_map, r2.node_map);
    }

    #[test]
    fn oversize_app_fails_gate() {
        let comps: Vec<_> = (0..MAX_COMPONENTS + 1)
            .map(|i| spec(&format!("c{i}"), EngineKind::Parrot))
            .collect();
        let m = manifest(comps, vec![]);
        let r = twin_app(&m);
        assert!(!r.passed);
        assert_eq!((r.completed_rollouts, r.completed_rollbacks), (0, 0));
        assert!(r.failures[0].contains("> MAX 100"));
    }

    #[test]
    fn full_size_app_finishes_every_component_rollout_model() {
        let comps = (0..MAX_COMPONENTS)
            .map(|i| spec(&format!("c{i}"), EngineKind::Parrot))
            .collect();
        let report = twin_app(&manifest(comps, vec![]));
        assert!(report.passed, "{:?}", report.failures);
        assert_eq!(
            (report.completed_rollouts, report.completed_rollbacks),
            (800, 700)
        );
    }

    #[test]
    fn dependency_cycle_fails() {
        let mut a = spec("a", EngineKind::Parrot);
        a.deps = vec!["b".into()];
        let mut b = spec("b", EngineKind::Parrot);
        b.deps = vec!["a".into()];
        let m = manifest(vec![a, b], vec![]);
        let r = twin_app(&m);
        assert!(!r.passed);
        assert!(r.failures.iter().any(|f| f.contains("plan failed")));
    }

    #[test]
    fn upgrade_matrix_all_strategies() {
        let mut hot = spec("hot", EngineKind::Parrot);
        hot.upgrade = UpgradePolicy::HotSwap {
            drain_timeout_ms: 1,
        };
        let mut roll = spec("roll", EngineKind::Parrot);
        roll.upgrade = UpgradePolicy::Rolling { max_surge: 1 };
        let mut rec = spec("rec", EngineKind::Parrot);
        rec.upgrade = UpgradePolicy::Recreate { state_snapshots: 2 };
        let m = manifest(vec![hot, roll, rec], vec![]);
        let r = twin_app(&m);
        assert!(r.passed);
        assert_eq!(r.upgrade_matrix.len(), 3);
        assert!(r.upgrade_matrix.contains(&("hot".into(), "hot-swap")));
        assert!(r.upgrade_matrix.contains(&("roll".into(), "rolling")));
        assert!(r.upgrade_matrix.contains(&("rec".into(), "recreate")));
    }

    #[test]
    fn wiring_counted() {
        let w = WireSpec {
            from: "a:/user/out".into(),
            to: "b:/user/in".into(),
            qos: "lan".into(),
        };
        let m = manifest(
            vec![spec("a", EngineKind::Parrot), spec("b", EngineKind::Parrot)],
            vec![w],
        );
        let r = twin_app(&m);
        assert_eq!(r.wires, 1);
    }
}
