// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::singleton::SingletonElection;
use tokio::{
    io::{AsyncWriteExt, Lines},
    process::ChildStdout,
    time::Instant,
};

const GROUP: &str = "singleton-process";
const RESOURCE: &str = "/singletons/timer";
const WAIT: Duration = Duration::from_secs(10);

pub(super) fn transport(root: &Path, name: &str) -> Arc<RemoteActorSystem> {
    RemoteActorSystem::new(
        RemoteConfig::tcp(name, None).with_mtls(
            TlsConfig {
                cert_pem: std::fs::read(root.join(format!("{name}.pem"))).unwrap(),
                key_pem: std::fs::read(root.join(format!("{name}.key"))).unwrap(),
                ca_pem: std::fs::read(root.join("ca.pem")).unwrap(),
            },
            [],
        ),
        Arc::new(Empty),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "candidate subprocess controlled by the election contract"]
async fn candidate() {
    let root = std::env::var("ELECTION_ROOT").unwrap();
    let name = std::env::var("ELECTION_NODE").unwrap();
    let routes: Vec<NodeAddr> = std::env::var("ELECTION_ROUTES")
        .unwrap()
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    let remote = transport(Path::new(&root), &name);
    remote.start().await.unwrap();
    println!("ELECTION_READY");
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    assert_eq!(input.next_line().await.unwrap().as_deref(), Some("start"));
    let election =
        SingletonElection::start(remote.clone(), GROUP, routes.clone(), "timer").unwrap();
    let directory = OwnershipClusterClient::new(remote.clone(), GROUP, routes).unwrap();
    while let Some(line) = input.next_line().await.unwrap() {
        if let Some(stale) = line.strip_prefix("replay ") {
            let result = directory
                .replace_shard_holder("delayed-renewal", RESOURCE, stale.parse().unwrap(), WAIT)
                .await
                .unwrap();
            assert!(
                matches!(result, OwnershipStatus::Retired | OwnershipStatus::Conflict),
                "{result:?}"
            );
            println!("REPLAY_REJECTED");
        } else if line == "sample" {
            let (epoch, revision) = election.current().map_or((0, 0), |g| (g.epoch, g.revision));
            println!("SAMPLE {epoch} {revision}");
        } else {
            assert_eq!(line, "stop");
            break;
        }
    }
    drop(election);
    remote.shutdown().await.unwrap();
}

struct Probe {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}
impl Probe {
    async fn open(root: &Path, name: &str, routes: &[String]) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "singleton::candidate",
                "--ignored",
                "--nocapture",
            ])
            .env("ELECTION_ROOT", root)
            .env("ELECTION_NODE", name)
            .env("ELECTION_ROUTES", routes.join(","))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut probe = Self { child, lines };
        probe.read("ELECTION_READY").await;
        probe
    }
    async fn send(&mut self, cmd: &str) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .unwrap();
    }
    async fn read(&mut self, prefix: &str) -> String {
        tokio::time::timeout(WAIT, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("candidate exited");
                if line.starts_with(prefix) {
                    return line;
                }
            }
        })
        .await
        .expect("candidate did not respond")
    }
    async fn sample(&mut self) -> (u64, u64) {
        self.send("sample").await;
        let line = self.read("SAMPLE ").await;
        let (epoch, revision) = line["SAMPLE ".len()..].split_once(' ').unwrap();
        (epoch.parse().unwrap(), revision.parse().unwrap())
    }
}

pub(super) async fn directory_fixture(
    root: &Path,
    candidates: &[&str],
    observers: &[&str],
) -> (
    Vec<String>,
    Vec<Child>,
    Arc<RemoteActorSystem>,
    OwnershipClusterClient,
) {
    let voters = ["election-x.test", "election-y.test", "election-z.test"];
    let auditor = "election-reader.test";
    let admins = [candidates, &[auditor]].concat();
    certificates_for_clients(root, &voters, &[admins.as_slice(), observers].concat());
    let mut reserved = cluster_ports();
    let peers: Vec<_> = voters
        .iter()
        .zip(&reserved)
        .map(|(name, p)| NodeAddr::tcp(*name, p.as_ref().unwrap().local_addr().unwrap()))
        .collect();
    let routes: Vec<_> = peers
        .iter()
        .map(|p| format!("tcp://{}@{}", p.node_id, p.addr))
        .collect();
    let mut nodes = Vec::new();
    for (i, name) in voters.iter().enumerate() {
        let others: Vec<_> = routes
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, p)| p)
            .collect();
        let data = root.join(name);
        std::fs::create_dir(&data).unwrap();
        let cfg = root.join(format!("{name}.toml"));
        std::fs::write(&cfg,format!("[remote.node]\nnode_id={name:?}\nbind={:?}\ntopology_role='directory'\n[remote.security]\nmode='mtls'\nadmin_nodes={admins:?}\ncert_path={:?}\nkey_path={:?}\nca_path={:?}\n[remote.directory]\nstorage_dir={data:?}\ngroup={GROUP:?}\npeers={others:?}\nelection_ms=350\nheartbeat_ms=50\nrpc_timeout_ms=750\n",peers[i].addr.to_string(),root.join(format!("{name}.pem")),root.join(format!("{name}.key")),root.join("ca.pem"))).unwrap();
        drop(reserved[i].take());
        let mut node = start(&cfg);
        ready(&mut node).await;
        nodes.push(node);
    }
    let remote = transport(root, auditor);
    remote.start().await.unwrap();
    let directory = OwnershipClusterClient::new(remote.clone(), GROUP, peers).unwrap();
    (routes, nodes, remote, directory)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quorum_renewal_owner_kill_and_stale_replay() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let candidates = ["candidate-a.test", "candidate-b.test"];
    let (routes, mut nodes, remote, directory) = directory_fixture(root, &candidates, &[]).await;
    assert!(matches!(
        directory.observe(RESOURCE, WAIT).await.unwrap(),
        OwnershipStatus::Applied {
            outcome: OwnershipOutcome::Observed(None),
            ..
        }
    ));
    let (mut a, mut b) = tokio::join!(
        Probe::open(root, candidates[0], &routes),
        Probe::open(root, candidates[1], &routes)
    );
    tokio::join!(a.send("start"), b.send("start"));
    let (winner, epoch) = tokio::time::timeout(WAIT, async {
        loop {
            let (x, y) = tokio::join!(a.sample(), b.sample());
            match (x.0, y.0) {
                (0, 0) => tokio::time::sleep(Duration::from_millis(30)).await,
                (0, e) => break (1, e),
                (e, 0) => break (0, e),
                both => panic!("overlapping initial grants {both:?}"),
            }
        }
    })
    .await
    .unwrap();
    let (mut owner, mut standby) = if winner == 0 { (a, b) } else { (b, a) };
    let mut revisions = vec![epoch];
    tokio::time::timeout(Duration::from_secs(16), async {
        while revisions.len() < 5 {
            let (active, other) = tokio::join!(owner.sample(), standby.sample());
            assert_eq!(other, (0, 0), "standby acquired a live lease");
            assert_eq!(active.0, epoch, "live owner lost its epoch");
            if active.1 != *revisions.last().unwrap() {
                assert!(active.1 > *revisions.last().unwrap());
                revisions.push(active.1);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("four quorum renewals");
    let last = *revisions.last().unwrap();
    let before = directory.observe(RESOURCE, WAIT).await.unwrap();
    assert!(
        matches!(before,OwnershipStatus::Applied{outcome:OwnershipOutcome::Observed(Some(r)),..} if r.generation==last && r.holder.as_deref()==Some(candidates[winner]))
    );
    let killed = Instant::now();
    owner.child.kill().await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(13), async {
        loop {
            let (e, r) = standby.sample().await;
            if e != 0 {
                assert_eq!(e, r);
                break e;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("standby did not acquire within 13 seconds of SIGKILL");
    let elapsed = killed.elapsed();
    assert!(next > last && elapsed >= Duration::from_secs(9));
    let after = directory.observe(RESOURCE, WAIT).await.unwrap();
    assert!(
        matches!(after,OwnershipStatus::Applied{outcome:OwnershipOutcome::Observed(Some(r)),..} if r.generation==next && r.holder.as_deref()==Some(candidates[1-winner]))
    );
    let mut restarted = Probe::open(root, candidates[winner], &routes).await;
    restarted.send("start").await;
    restarted.send(&format!("replay {last}")).await;
    restarted.read("REPLAY_REJECTED").await;
    assert_eq!(restarted.sample().await, (0, 0));
    assert_eq!(standby.sample().await.0, next);
    for n in &mut nodes[..2] {
        n.kill().await.unwrap();
    }
    let lost = Instant::now();
    tokio::time::timeout(Duration::from_secs(6), async {
        while standby.sample().await.0 != 0 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("owner remained active after failed quorum renewal");
    assert_eq!(restarted.sample().await, (0, 0));
    eprintln!("election owner={} renewals={revisions:?} successor={} epoch={next} takeover_ms={} quorum_loss_ms={} replay=rejected",candidates[winner],candidates[1-winner],elapsed.as_millis(),lost.elapsed().as_millis());
    for probe in [&mut restarted, &mut standby] {
        probe.send("stop").await;
        assert!(tokio::time::timeout(WAIT, probe.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    nodes[2].kill().await.unwrap();
    remote.shutdown().await.unwrap();
}
