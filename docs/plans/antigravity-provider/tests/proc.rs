// Goes into src/providers/proc.rs (step 0a) as the tests for the NEW helpers. The moved helpers
// (group_gone, kill_group_with, push_tail, sum_rss_mb) keep their existing tests; move them with the code.
// ASSUMED signatures (plan section 2 names them without types):
//   parse_stat(line: &str) -> Option<StatLine>  with pub fields pid: i32, ppid: i32, pgrp: i32, state: char
//   descendants(leader: i32) -> Vec<i32>         (walks /proc/*/stat by parent pid; empty where there is no procfs)
//   descendants_in(stats: &[StatLine], leader: i32) -> Vec<i32>   (the pure walk)
//   kill_pids(pids: &[i32])
//   push_tail(tail: &mut String, line: &str, max: usize)
//   sweep_stale(pid_path: &Path, matches: fn(&[u8]) -> bool, label: &str)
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
    fn sweep_stale_uses_the_matcher_it_is_given() {
        let dir = std::env::temp_dir().join(format!("feiyi-proc-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_path = dir.join("x.pid");
        let mut bystander = std::process::Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        std::fs::write(&pid_path, format!("{}\n", bystander.id())).unwrap();
        sweep_stale(&pid_path, |_| false, "test");
        assert!(bystander.try_wait().unwrap().is_none(), "the matcher said no: left alone");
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
}
