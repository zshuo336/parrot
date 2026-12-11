// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use std::collections::BTreeSet;
use std::fs;

const LANES: usize = 4;
const CALLS: u32 = 8;
const WARMUP: u32 = 4;
const ROUNDS: u32 = 64;

#[derive(Debug)]
struct Resources {
    threads: usize,
    runtime_workers: usize,
    workers: usize,
    fds: usize,
    images: BTreeSet<PathBuf>,
}

impl Resources {
    fn sample() -> Self {
        let mut threads = 0;
        let mut runtime_workers = 0;
        let mut workers = 0;
        for thread in fs::read_dir("/proc/self/task").unwrap() {
            match fs::read_to_string(thread.unwrap().path().join("comm")) {
                Ok(name) => {
                    threads += 1;
                    runtime_workers += usize::from(name.trim_end() == "tokio-rt-worker");
                    // Linux comm contains at most 15 bytes of the thread name.
                    workers += usize::from(name.trim_end() == "parrot-native-a");
                }
                // A task may exit between enumeration and reading its comm.
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
                Err(e) => panic!("read task name: {e}"),
            }
        }
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        let images = maps
            .lines()
            .filter_map(|line| {
                let (_, name) = line.split_once('/')?;
                let path = PathBuf::from(format!("/{name}"));
                (name.contains("parrot-native-") && name.contains("/component.so")).then_some(path)
            })
            .collect();
        let fds = fs::read_dir("/proc/self/fd")
            .unwrap()
            .try_fold(0, |count, fd| fd.map(|_| count + 1))
            .unwrap();
        Self {
            threads,
            runtime_workers,
            workers,
            fds,
            images,
        }
    }
}

async fn cycle(setup: &Setup, probes: Vec<UnloadProbe>, round: u32) -> (Resources, Resources) {
    let paths: Vec<_> = (0..LANES).map(|i| format!("/user/cycle-{i}")).collect();
    let actors =
        futures::future::join_all(paths.iter().zip(&probes).map(|(path, probe)| async move {
            probe.release(6);
            setup
                .spawner
                .spawn_artifact(
                    &setup.artifact,
                    std::slice::from_ref(path),
                    Some(&probe.config()),
                )
                .await
                .unwrap()
                .remove(0)
        }))
        .await;
    let live = Resources::sample();
    assert_eq!(live.workers, LANES);
    assert_eq!(live.images.len(), LANES);
    assert!(live.images.iter().all(|path| path.is_file()));
    futures::future::join_all(actors.iter().enumerate().map(|(lane, actor)| async move {
        for call in 0..CALLS {
            let payload = [
                round.to_le_bytes(),
                (lane as u32).to_le_bytes(),
                call.to_le_bytes(),
            ]
            .concat();
            assert_eq!(ask(actor, "echo", &payload).await, payload);
        }
    }))
    .await;

    // Cancel an actual in-flight call and the stop observers while its native
    // worker is still inside that call. No subsequent stop drives retirement.
    let held = round as usize % LANES;
    probes[held].0[1].store(0, std::sync::atomic::Ordering::SeqCst);
    let mut call = Box::pin(ask(&actors[held], "hold", b"busy"));
    tokio::select! {
        _ = &mut call => panic!("held native request returned early"),
        () = probes[held].wait_for(9) => {}
    }
    drop(call);
    let mut stops = Box::pin(futures::future::join_all(actors.iter().map(|a| a.stop())));
    assert!(futures::poll!(&mut stops).is_pending());
    drop(stops);
    assert_eq!(probes[held].value(7), 0);
    probes[held].release(1);
    let idle = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let now = Resources::sample();
            if now.workers == 0
                && now.images.is_empty()
                && paths
                    .iter()
                    .all(|p| setup.engine.get_actor_ref(p).is_none())
                && live.images.iter().all(|p| !p.parent().unwrap().exists())
            {
                break now;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("native resources or actor paths survived retirement");
    for (lane, probe) in probes.iter().enumerate() {
        for slot in [0, 2, 3, 4, 5, 7] {
            assert_eq!(
                probe.value(slot),
                1,
                "round {round} lane {lane} phase {slot}"
            );
        }
        assert_eq!(probe.value(8), 0, "fixture watchdog released a call");
        assert_eq!(probe.value(9), if lane == held { 2 } else { 0 });
    }
    assert!(setup.spawner.pending_cleanup().is_empty());
    (live, idle)
}

// Tokio keeps blocking workers available for ten seconds. Keep the host alive
// through that interval and compare process resources at equal idle points.
async fn settled(runtime_baseline: usize) -> Resources {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let state = Resources::sample();
            if state.runtime_workers <= runtime_baseline {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("runtime workers survived the idle interval")
}

async fn repeated_loads() {
    let mut setup = Setup::new();
    let mut first = Some(UnloadProbe::new(&mut setup, false));
    let runtime_baseline = Resources::sample().runtime_workers;
    let mut fd_baseline = None;
    let mut warm = None;
    for round in 0..WARMUP + ROUNDS {
        let probes = (0..LANES)
            .map(|_| first.take().unwrap_or_else(|| UnloadProbe::state(false)))
            .collect();
        let (live, idle) = cycle(&setup, probes, round).await;
        assert_eq!(
            idle.fds,
            *fd_baseline.get_or_insert(idle.fds),
            "descriptor growth in round {round}"
        );
        println!("native-cycle pid={} round={round} live_threads={} live_workers={} live_images={} idle_threads={} idle_workers={} idle_images={} idle_fds={}",
            std::process::id(), live.threads, live.workers, live.images.len(),
            idle.threads, idle.workers, idle.images.len(), idle.fds);
        if round + 1 == WARMUP {
            warm = Some(settled(runtime_baseline).await);
        }
    }
    let warm = warm.unwrap();
    let final_state = settled(runtime_baseline).await;
    println!(
        "native-idle warm_threads={} final_threads={} warm_fds={} final_fds={}",
        warm.threads, final_state.threads, warm.fds, final_state.fds
    );
    assert_eq!(
        final_state.threads, warm.threads,
        "process threads after idle"
    );
    assert_eq!(final_state.fds, warm.fds);
    setup.engine.shutdown_internal().await.unwrap();
}

#[test]
fn native_cycles_return_process_resources_in_one_host() {
    isolated_native(
        "enabled::resource_cycles::native_cycles_return_process_resources_in_one_host",
        || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(repeated_loads());
        },
    );
}
