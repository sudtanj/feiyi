//! Process helpers shared by the adapters that run a child CLI in its own process group:
//! group kill, pid-file sweep, RSS sums, the stderr tail and a walk of the process tree.

use std::path::Path;
use std::time::{Duration, Instant};

/// Keep the newest `max` bytes, cut on a character boundary.
pub fn push_tail(tail: &mut String, line: &str, max: usize) {
    tail.push_str(line);
    tail.push('\n');
    if tail.len() > max {
        let mut cut = tail.len() - max;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail.drain(..cut);
    }
}

pub fn sum_rss_mb(server_kb: u64, others_kb: &[u64]) -> u64 {
    others_kb.iter().fold(server_kb,|sum, kb| sum.saturating_add(*kb)) / 1024
}

pub fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only probes for the group.
    unsafe { libc::killpg(pgid, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

async fn wait_group_gone(pgid: i32, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        if group_gone(pgid) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// SIGTERM to the group, SIGKILL when it is still there after `grace`.
pub async fn kill_group_with(pgid: i32, grace: Duration) {
    if pgid <= 1 {
        return;
    }
    // SAFETY: killpg only signals the group; pgid is the leader pid of a child this daemon spawned.
    unsafe { libc::killpg(pgid, libc::SIGTERM) };
    if !wait_group_gone(pgid, grace).await {
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        wait_group_gone(pgid, Duration::from_secs(2)).await;
    }
}

fn proc_stat(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit(") ").next()?.split_whitespace();
    let pgrp = fields.nth(2)?.parse().ok()?;
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page_kb = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64) / 1024;
    Some((pgrp, pages * page_kb))
}

/// Resident size, in kB, of the group leader and of every other member of its group.
pub fn group_rss_kb(pgid: i32) -> (u64, Vec<u64>) {
    let mut server = 0;
    let mut others = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        match proc_stat(pid) {
            Some((group, kb)) if group == pgid && pid == pgid => server = kb,
            Some((group, kb)) if group == pgid => others.push(kb),
            _ => {}
        }
    }
    (server, others)
}

/// Start time of a process in clock ticks since boot (field 22 of `/proc/<pid>/stat`).
pub fn start_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit(") ").next()?.split_whitespace().nth(19)?.parse().ok()
}

/// Kill a CLI group a crashed daemon left behind. Nothing ever attaches to it.
/// The pid file holds `<pid> <start time>`; a reused pid has another start time and is left alone.
pub fn sweep_stale(pid_path: &Path, matches: impl Fn(&[u8]) -> bool, label: &str) {
    let text = std::fs::read_to_string(pid_path).unwrap_or_default();
    let mut fields = text.split_whitespace();
    let Some(pid) = fields.next().and_then(|t| t.parse::<i32>().ok()) else { return };
    let started = fields.next().and_then(|t| t.parse::<u64>().ok());
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    if pid > 1 && started.is_some() && start_time(pid) == started && matches(&cmdline) {
        crate::log!("{label}: stopping a server left behind by an earlier daemon (pid {pid})");
        // SAFETY: the pid file names a group leader this daemon started; its start time and cmdline guard against a reused pid.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
    }
    let _ = std::fs::remove_file(pid_path);
}

/// The fields of `/proc/<pid>/stat` the process-tree walk needs.
#[derive(Clone, Debug)]
#[allow(dead_code)] // pgrp and state are read by the Antigravity adapter
pub struct StatLine {
    pub pid: i32,
    pub ppid: i32,
    pub pgrp: i32,
    pub state: char,
}

/// The command name sits in parentheses and may hold spaces and parentheses, so split at the last `)`.
pub fn parse_stat(line: &str) -> Option<StatLine> {
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    let pid = line.get(..open)?.trim().parse().ok()?;
    let mut rest = line.get(close + 1..)?.split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    let pgrp = rest.next()?.parse().ok()?;
    Some(StatLine { pid, ppid, pgrp, state })
}

/// Every process under `leader` by parent pid, including those that left its process group.
pub fn descendants_in(stats: &[StatLine], leader: i32) -> Vec<i32> {
    let mut found = vec![leader];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        next += 1;
        let children: Vec<i32> = stats.iter().filter(|s| s.ppid == parent && !found.contains(&s.pid)).map(|s| s.pid).collect();
        found.extend(children);
    }
    found.remove(0);
    found
}

#[allow(dead_code)] // used by the Antigravity adapter
pub fn descendants(leader: i32) -> Vec<i32> {
    let stats: Vec<StatLine> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.parse::<i32>().is_ok()))
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter_map(|l| parse_stat(&l))
        .collect();
    descendants_in(&stats, leader)
}

/// SIGKILL each pid; pids 1 and below are never signalled (0 and negatives would hit groups).
#[allow(dead_code)] // used by the Antigravity adapter
pub fn kill_pids(pids: &[i32]) {
    for pid in pids.iter().filter(|p| **p > 1) {
        // SAFETY: a plain signal to a positive pid; a dead or reused pid is the caller's accepted race.
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    fn st(pid: i32, comm: &str, state: char, ppid: i32, pgrp: i32) -> String {
        format!("{pid} ({comm}) {state} {ppid} {pgrp} {pgrp} 0 -1 4194304 100 0 0 0 1 1 0 0 20 0 1 0 12345 1000 10 18446744073709551615")
    }

    #[test]
    fn parse_stat_handles_spaces_and_parentheses_in_the_command_name() {
        for comm in ["agy", "my prog", "a) S 1 2 3", "(weird)", "x y (z) w", ""] {
            let s = parse_stat(&st(4242, comm, 'S', 17, 99)).unwrap_or_else(|| panic!("{comm:?}"));
            assert_eq!((s.pid, s.ppid, s.pgrp, s.state), (4242, 17, 99, 'S'), "{comm:?}");
        }
    }

    #[test]
    fn parse_stat_rejects_garbage_without_panicking() {
        for bad in ["", "1", "1 (x)", "1 (x) S", "1 (x) S a b", "x (y) S 1 2", "\u{0}", ") ) ) )", "99999999999999999999 (x) S 1 2"] {
            assert!(parse_stat(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn descendants_walks_children_grandchildren_and_leavers_but_not_siblings() {
        let all: Vec<StatLine> = [
            st(100, "agy", 'S', 1, 100),
            st(101, "helper", 'S', 100, 100),
            st(102, "left the group", 'S', 100, 102),
            st(103, "grandchild of the leaver", 'S', 102, 102),
            st(104, "grandchild", 'S', 101, 100),
            st(200, "sibling", 'S', 1, 200),
            st(201, "sibling child", 'S', 200, 200),
            st(105, "zombie child", 'Z', 100, 100),
        ]
        .iter()
        .map(|l| parse_stat(l).unwrap())
        .collect();
        let mut got = descendants_in(&all, 100);
        got.sort();
        assert_eq!(got, [101, 102, 103, 104, 105], "everything under the leader, including processes that left its group");
        assert!(descendants_in(&all, 999).is_empty());
        assert!(descendants_in(&[], 100).is_empty());
    }

    #[test]
    fn descendants_survives_a_parent_loop() {
        let all: Vec<StatLine> = [st(10, "a", 'S', 11, 10), st(11, "b", 'S', 10, 10)].iter().map(|l| parse_stat(l).unwrap()).collect();
        let got = descendants_in(&all, 10);
        assert!(got.len() <= 2, "{got:?}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn descendants_of_a_live_process_finds_its_child() {
        let mut child = std::process::Command::new("sh").args(["-c", "sleep 30 & wait"]).process_group(0).spawn().unwrap();
        let leader = child.id() as i32;
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut found = descendants(leader);
        while found.is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
            found = descendants(leader);
        }
        assert!(!found.is_empty(), "the sleep under the shell");
        kill_pids(&found);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn kill_pids_ignores_dead_and_unsafe_pids() {
        kill_pids(&[]);
        kill_pids(&[i32::MAX]);
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        kill_pids(&[0, 1, -1, child.id() as i32]);
        assert!(child.wait().is_ok(), "the real child died of the signal; pids 0, 1 and negatives were not signalled");
    }

    #[test]
    fn push_tail_takes_the_limit_from_its_caller() {
        let mut tail = String::new();
        for i in 0..200 {
            push_tail(&mut tail, &format!("line {i} {}", "\u{e9}\u{65e5}\u{1f600}".repeat(3)), 512);
            assert!(tail.len() <= 512, "{}", tail.len());
        }
        assert!(tail.contains("line 199"));
        let mut small = String::new();
        push_tail(&mut small, "x", 2048);
        assert_eq!(small, "x\n");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn sweep_stale_uses_the_matcher_it_is_given() {
        let dir = std::env::temp_dir().join(format!("feiyi-proc-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_path = dir.join("x.pid");
        let mut bystander = std::process::Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let pid_line = format!("{} {}\n", bystander.id(), start_time(bystander.id() as i32).unwrap());
        std::fs::write(&pid_path, &pid_line).unwrap();
        sweep_stale(&pid_path, |_| false, "test");
        assert!(bystander.try_wait().unwrap().is_none(), "the matcher said no: left alone");
        std::fs::write(&pid_path, &pid_line).unwrap();
        sweep_stale(&pid_path, |cmd| cmd.starts_with(b"sleep"), "test");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bystander.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < end, "the matching group was not killed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        for junk in ["", "abc", "-5", "0", "1", "99999999999"] {
            std::fs::write(&pid_path, junk).unwrap();
            sweep_stale(&pid_path, |_| true, "test");
        }
        sweep_stale(&dir.join("missing.pid"), |_| true, "test");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn push_tail_clips_at_2_kib() {
        let mut tail = String::new();
        for i in 0..500 {
            push_tail(&mut tail, &format!("line {i} {}", "\u{e9}\u{65e5}\u{1f600}".repeat(5)), 2048);
            assert!(tail.len() <= 2048, "{}", tail.len());
        }
        assert!(tail.contains("line 499"), "the newest output is kept");
        let mut one = String::new();
        push_tail(&mut one, &"\u{65e5}".repeat(10_000), 2048);
        assert!(one.len() <= 2048 && one.chars().all(|c| c == '\u{65e5}' || c == '\n'));
        let mut mixed = String::new();
        let mut seed = 17u64;
        for _ in 0..300 {
            let line: String = (0..xorshift(&mut seed) % 400).map(|_| ['a', '\u{e9}', '\u{65e5}', '\u{1f600}'][(xorshift(&mut seed) % 4) as usize]).collect();
            push_tail(&mut mixed, &line, 2048);
            assert!(mixed.len() <= 2048);
        }
    }

    #[test]
    fn rss_feeds_capacity_observe() {
        assert_eq!(sum_rss_mb(300 * 1024, &[100 * 1024, 50 * 1024]), 450);
        assert_eq!(sum_rss_mb(0, &[]), 0);
        assert_eq!(sum_rss_mb(u64::MAX / 2, &[u64::MAX / 2, u64::MAX / 2]) > 0, true, "no overflow panic");
    }

    async fn run_group(script: &str) -> (tokio::process::Child, i32) {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script]).process_group(0).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let child = cmd.spawn().unwrap();
        let pgid = child.id().unwrap() as i32;
        tokio::time::sleep(Duration::from_millis(150)).await;
        (child, pgid)
    }

    async fn reap(mut child: tokio::process::Child) {
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn kill_group_takes_the_leader_and_its_grandchild() {
        let (child, pgid) = run_group("sleep 30 & wait").await;
        assert!(!group_gone(pgid));
        let waiter = tokio::spawn(reap(child));
        let started = std::time::Instant::now();
        kill_group_with(pgid, Duration::from_secs(3)).await;
        let _ = waiter.await;
        assert!(group_gone(pgid), "leader and grandchild are gone after the call");
        assert!(started.elapsed() < Duration::from_secs(2), "SIGTERM was enough");
    }

    #[tokio::test]
    async fn kill_group_escalates_to_sigkill_when_sigterm_is_ignored() {
        let (child, pgid) = run_group("trap '' TERM; sleep 30 & wait").await;
        let waiter = tokio::spawn(reap(child));
        let started = std::time::Instant::now();
        kill_group_with(pgid, Duration::from_millis(100)).await;
        let _ = waiter.await;
        assert!(group_gone(pgid));
        assert!(started.elapsed() >= Duration::from_millis(90), "it waited for the grace period first");
    }

    #[tokio::test]
    async fn kill_group_also_kills_a_grandchild_that_outlives_the_leader() {
        let (child, pgid) = run_group("(trap '' TERM; exec sleep 30) & wait").await;
        let waiter = tokio::spawn(reap(child));
        kill_group_with(pgid, Duration::from_millis(100)).await;
        let _ = waiter.await;
        assert!(group_gone(pgid), "SIGKILL again after the leader exited");
    }
}
