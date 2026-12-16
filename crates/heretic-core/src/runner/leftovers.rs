//! Finding and stopping what an agent leaves running.
//!
//! An agent's shell gives each command a process group of its own, so signalling
//! the agent's group misses them: a test loop can outlive the run that started it
//! and slow down the next one. Two trails lead back to them. Descendants are
//! recorded while the agent runs, before their parents exit and the link is lost;
//! and every process inherits a marker variable, which catches one that came and
//! went between looks. Neither is enough alone, since macOS hides the environment
//! of its own binaries, `bash` included.

use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Set on every agent, and inherited by whatever it starts.
pub const MARKER: &str = "HERETIC_AGENT_ID";

const LOOK_EVERY: Duration = Duration::from_secs(3);
const GRACE: Duration = Duration::from_secs(1);

/// A watch over one agent's processes. Dropping it stops them too.
pub struct Watch {
    stop: oneshot::Sender<()>,
    task: JoinHandle<usize>,
}

impl Watch {
    pub fn start(root: u32, marker: String) -> Self {
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut family = Family::new(root, marker);
            loop {
                family.look().await;
                tokio::select! {
                    _ = &mut stopped => break,
                    _ = tokio::time::sleep(LOOK_EVERY) => {}
                }
            }
            family.stop_all().await
        });
        Self { stop, task }
    }

    /// Stop whatever is still running, returning how many processes that was.
    pub async fn finish(self) -> usize {
        let _ = self.stop.send(());
        self.task.await.unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    /// Tells a process from a later one given the same number.
    started: String,
    marked: bool,
}

struct Family {
    marker: String,
    /// Heretic's own group, which is never ours to stop.
    own_group: i32,
    members: HashMap<i32, Process>,
}

impl Family {
    fn new(root: u32, marker: String) -> Self {
        let root = root as i32;
        let agent = Process {
            pid: root,
            parent: 0,
            group: root,
            started: String::new(),
            marked: true,
        };
        Self {
            marker: format!("{MARKER}={marker}"),
            // Safety: takes no arguments and cannot fail.
            own_group: unsafe { libc::getpgrp() },
            members: HashMap::from([(root, agent)]),
        }
    }

    async fn look(&mut self) {
        let listing = tokio::process::Command::new("ps")
            .args(["axeww", "-o", "pid=,ppid=,pgid=,lstart=,command="])
            .env("LC_ALL", "C")
            .env_remove(MARKER)
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        // Keep what is known if this look failed; the next may not.
        if let Ok(listing) = listing {
            let text = String::from_utf8_lossy(&listing.stdout);
            let table = text
                .lines()
                .filter_map(|line| parse(line, &self.marker))
                .collect::<Vec<_>>();
            if !table.is_empty() {
                self.update(table);
            }
        }
    }

    /// Bring the family up to date with a process table.
    fn update(&mut self, table: Vec<Process>) {
        // A group outlives its leader, so groups count even once every member
        // seen last time has gone.
        let mut groups: HashSet<i32> = self.members.values().map(|p| p.group).collect();
        let mut members: HashMap<i32, Process> = HashMap::new();
        loop {
            let before = members.len();
            for process in &table {
                if process.group == self.own_group || members.contains_key(&process.pid) {
                    continue;
                }
                let known = self
                    .members
                    .get(&process.pid)
                    .is_some_and(|p| p.started.is_empty() || p.started == process.started);
                if known
                    || process.marked
                    || groups.contains(&process.group)
                    || members.contains_key(&process.parent)
                {
                    groups.insert(process.group);
                    members.insert(process.pid, process.clone());
                }
            }
            if members.len() == before {
                break;
            }
        }
        self.members = members;
    }

    async fn stop_all(&mut self) -> usize {
        self.look().await;
        let found = self.members.len();
        if found == 0 {
            return 0;
        }
        self.signal(libc::SIGTERM);
        tokio::time::sleep(GRACE).await;
        self.look().await;
        self.signal(libc::SIGKILL);
        found
    }

    fn signal(&self, signal: i32) {
        for pid in self.members.keys().filter(|pid| **pid > 1) {
            // Safety: a plain signal; a process already gone is an ignored error.
            unsafe {
                libc::kill(*pid, signal);
            }
        }
    }
}

fn parse(line: &str, marker: &str) -> Option<Process> {
    let mut fields = line.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let started = fields.by_ref().take(5).collect::<Vec<_>>().join(" ");
    let marked = fields.any(|field| field == marker);
    Some(Process {
        pid,
        parent,
        group,
        started,
        marked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: i32, parent: i32, group: i32) -> Process {
        Process {
            pid,
            parent,
            group,
            started: "Wed Dec 16 20:51:57 2026".into(),
            marked: false,
        }
    }

    fn pids(family: &Family) -> Vec<i32> {
        let mut pids: Vec<i32> = family.members.keys().copied().collect();
        pids.sort();
        pids
    }

    #[test]
    fn a_listing_line_is_read() {
        let line =
            " 17140     1 16518 Wed Dec 16 20:51:57 2026     node x.js A=1 HERETIC_AGENT_ID=abc";
        let read = parse(line, "HERETIC_AGENT_ID=abc").unwrap();
        assert_eq!((read.pid, read.parent, read.group), (17140, 1, 16518));
        assert_eq!(read.started, "Wed Dec 16 20:51:57 2026");
        assert!(read.marked);
        assert!(!parse(line, "HERETIC_AGENT_ID=ab").unwrap().marked);
    }

    #[test]
    fn an_orphan_is_followed_after_its_shell_exits() {
        let mut family = Family::new(900_100, "x".into());
        // The agent's shell leads its own group, and starts a loop in it.
        family.update(vec![
            process(900_100, 5, 900_100),
            process(900_200, 900_100, 900_200),
            process(900_999, 1, 900_999),
        ]);
        assert_eq!(pids(&family), vec![900_100, 900_200]);

        // Agent and shell are gone; the loop now belongs to init.
        family.update(vec![
            process(900_201, 1, 900_200),
            process(900_202, 900_201, 900_202),
            process(900_999, 1, 900_999),
        ]);
        assert_eq!(pids(&family), vec![900_201, 900_202]);
    }

    #[test]
    fn a_reused_number_is_not_mistaken_for_the_agents() {
        let mut family = Family::new(900_100, "x".into());
        family.update(vec![
            process(900_100, 5, 900_100),
            process(900_200, 900_100, 900_100),
        ]);
        let mut stranger = process(900_200, 1, 900_300);
        stranger.started = "Thu Dec 17 09:00:00 2026".into();
        family.update(vec![stranger]);
        assert!(family.members.is_empty());
    }

    #[test]
    fn heretics_own_group_is_never_included() {
        let mut family = Family::new(900_100, "x".into());
        let mut own = process(900_300, 900_100, family.own_group);
        own.marked = true;
        family.update(vec![process(900_100, 5, 900_100), own]);
        assert_eq!(pids(&family), vec![900_100]);
    }
}
