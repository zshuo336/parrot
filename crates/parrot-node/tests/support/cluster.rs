// SPDX-License-Identifier: AGPL-3.0-only
use std::{
    net::TcpListener,
    ops::RangeInclusive,
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
};
use tokio::process::Command;

pub(crate) fn automatic_port_ranges() -> Vec<RangeInclusive<u16>> {
    #[cfg(target_os = "linux")]
    let values = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .expect("read the kernel automatic TCP port range");
    #[cfg(not(target_os = "linux"))]
    let values = {
        let output = std::process::Command::new("sysctl")
            .args([
                "-n",
                "net.inet.ip.portrange.first",
                "net.inet.ip.portrange.last",
                "net.inet.ip.portrange.hifirst",
                "net.inet.ip.portrange.hilast",
                "net.inet.ip.portrange.lowfirst",
                "net.inet.ip.portrange.lowlast",
            ])
            .output()
            .expect("query automatic TCP port ranges");
        assert!(
            output.status.success(),
            "query automatic TCP port ranges: {output:?}"
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let values: Vec<u16> = values
        .split_whitespace()
        .map(|value| value.parse().unwrap())
        .collect();
    let (pairs, remainder) = values.as_chunks::<2>();
    assert!(!pairs.is_empty() && remainder.is_empty());
    pairs
        .iter()
        .map(|pair| pair[0].min(pair[1])..=pair[0].max(pair[1]))
        .collect()
}

pub(crate) fn reserve_ports(count: usize) -> Vec<Option<TcpListener>> {
    static NEXT: AtomicU32 = AtomicU32::new(1024);
    let automatic = automatic_port_ranges();
    (0..count)
        .map(|_| {
            loop {
                let port = u16::try_from(NEXT.fetch_add(1, Ordering::Relaxed))
                    .expect("no available cluster ports outside the kernel automatic ranges");
                if automatic.iter().any(|range| range.contains(&port)) {
                    continue;
                }
                // A released :0 reservation can immediately become another connection's
                // source port. Use distinct explicit ports outside the actual OS ranges.
                match TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, 1], port))) {
                    Ok(listener) => break Some(listener),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                        ) => {}
                    Err(error) => panic!("reserve cluster TCP port: {error}"),
                }
            }
        })
        .collect()
}

pub(crate) fn launch_command(config: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_parrot-node"));
    for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("PARROT_"))
    {
        cmd.env_remove(key);
    }
    cmd.env("PARROT_CONFIG", config)
        .env("PARROT_ACTORS", "echo")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    cmd
}
