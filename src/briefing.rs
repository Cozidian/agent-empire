//! Missions that finished between visits to the galaxy.
use crate::proto::Mission;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::Path;

/// Missions can finish in the same second, including on opposite sides of a visit.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Checkpoint {
    finished: u64,
    missions: BTreeSet<(u32, u64)>,
}

impl Checkpoint {
    fn saw(&self, m: &Mission, finished: u64) -> bool {
        finished < self.finished || (finished == self.finished && self.missions.contains(&(m.id, m.at)))
    }

    fn record(&mut self, m: &Mission, finished: u64) {
        if finished > self.finished { self.finished = finished; self.missions.clear(); }
        if finished == self.finished { self.missions.insert((m.id, m.at)); }
    }
}

#[derive(Default)]
pub struct Briefing {
    seen: Option<Checkpoint>,
    pub rows: Vec<Mission>,
}

impl Briefing {
    /// Take the return briefing on the first fleet snapshot. Later completions count toward the next visit.
    pub fn observe(&mut self, path: &Path, missions: &[Mission]) -> io::Result<()> {
        let done = missions.iter().filter(|m| m.state == "done").filter_map(|m| Some((m, m.done_at?)));
        if !self.rows.is_empty() {
            let present: HashSet<_> = done.clone().map(|(m, _)| (m.id, m.at, m.done_at)).collect();
            self.rows.retain(|m| present.contains(&(m.id, m.at, m.done_at)));
        }
        if self.seen.as_ref().is_some_and(|seen| done.clone().all(|(m, t)| seen.saw(m, t))) { return Ok(()); }

        let mut arrivals = Vec::new();
        let first = self.seen.is_none();
        self.seen = crate::state::edit::<Option<Checkpoint>>(path, |saved| {
            if first && let Some(previous) = saved.as_ref() {
                arrivals.extend(done.clone().filter(|(m, t)| !previous.saw(m, *t)).map(|(m, _)| m.clone()));
            }
            let seen = saved.get_or_insert_with(Checkpoint::default);
            for (m, t) in done { seen.record(m, t); }
        })?;
        if first {
            arrivals.sort_by(|a, b| a.cwd.cmp(&b.cwd).then(b.done_at.cmp(&a.done_at)).then(b.id.cmp(&a.id)));
            self.rows = arrivals;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed(id: u32, cwd: &str, time: u64) -> Mission {
        Mission { id, cwd: cwd.into(), text: format!("task {id}"), state: "done".into(), at: time - 5, done_at: Some(time), ..Default::default() }
    }

    #[test]
    fn visits_share_completions_and_keep_their_own_return_briefing() {
        let dir = std::env::temp_dir().join(format!("empire-return-{}", std::process::id()));
        let path = dir.join("visit.json");
        let mut missions = vec![completed(1, "/alpha", 90)];
        let mut first = Briefing::default();
        first.observe(&path, &missions).unwrap();
        assert!(first.rows.is_empty(), "installing over existing history starts quietly");
        missions.push(completed(2, "/alpha", 100));
        first.observe(&path, &missions).unwrap();
        assert!(first.rows.is_empty(), "missions finishing live stay out of the briefing");
        missions.extend([completed(3, "/zeta", 100), completed(4, "/alpha", 115), completed(5, "/alpha", 120)]);
        missions.push(Mission { state: "active".into(), ..completed(6, "/zeta", 140) });
        missions.push(Mission { done_at: None, ..completed(7, "/zeta", 140) });
        let mut returning = Briefing::default();
        returning.observe(&path, &missions).unwrap();
        assert_eq!(returning.rows.iter().map(|m| m.id).collect::<Vec<_>>(), [5, 4, 3]);
        // a delayed window sees an older snapshot, including one more completion in that second
        first.observe(&path, &missions[..3]).unwrap();
        let mut another = Briefing::default();
        another.observe(&path, &missions).unwrap();
        assert!(another.rows.is_empty(), "an older writer must not rewind the shared checkpoint");
        missions.retain(|m| m.id != 4);
        missions.push(completed(4, "/new", 125));
        returning.observe(&path, &missions).unwrap();
        assert_eq!(returning.rows.iter().map(|m| m.id).collect::<Vec<_>>(), [5, 3], "scrubbed and reused IDs must disappear");
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains("/alpha") && !stored.contains("task"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_empty_first_fleet_establishes_a_visit() {
        let dir = std::env::temp_dir().join(format!("empire-first-visit-{}", std::process::id()));
        let path = dir.join("visit.json");
        Briefing::default().observe(&path, &[]).unwrap();
        let mut next = Briefing::default();
        next.observe(&path, &[completed(1, "/w", 10)]).unwrap();
        assert_eq!(next.rows.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
