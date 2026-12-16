//! Standing admin jobs from seed.yaml's `x-schedule:` (inert for mapproxy-seed, like the other
//! `x-` keys): `<name>: {title?, weekday?: mon..sun, at: 'HH:MM' (UTC), job: <POST /_admin/jobs
//! body>, every_weeks?, clusters?: [glob], start_paused?}`. No weekday = daily. One seed.yaml
//! serves every cluster: `clusters` (matched against TOPO_CLUSTER, `*` wildcard) limits where an
//! entry runs; `start_paused` makes a new entry wait for «Gjenoppta» in the GUI instead of
//! running at its first due time. `x-schedule-blackout: [{from: 'YYYY-MM-DD', to: 'YYYY-MM-DD',
//! title?, modes?: [seed, cleanup]}]` = freeze periods (UTC days, both ends included; default
//! modes [seed]): a due time inside one is skipped, not caught up afterwards. «Kjør nå» still
//! works. Only the due-time arithmetic lives here; admin.rs runs them.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use serde_json::Value as Json;
use serde_yaml::Value as Yaml;

const DAY: u64 = 86_400;
const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

#[derive(Debug, Clone)]
pub struct Schedule {
    pub name: String,
    pub title: String,
    /// 0 = Monday; None = every day.
    pub weekday: Option<u64>,
    /// Seconds after midnight UTC.
    pub at: u64,
    /// Run only every Nth such week (needs weekday): weeks since Monday 1970-01-05, so the cycle
    /// survives restarts. 1 = every week.
    pub every_weeks: u64,
    /// The job request, as the GUI would POST it.
    pub job: Json,
    /// TOPO_CLUSTER globs this entry runs on; empty = every cluster.
    pub clusters: Vec<String>,
    /// First seen paused (state in schedule.json wins afterwards).
    pub start_paused: bool,
}

/// A freeze period from `x-schedule-blackout`.
#[derive(Debug, Clone)]
pub struct Blackout {
    pub title: String,
    /// 'YYYY-MM-DD' as written, for the GUI.
    pub from_day: String,
    pub to_day: String,
    pub from: SystemTime,
    /// Exclusive: midnight UTC after `to_day`.
    pub until: SystemTime,
    /// Job modes it stops (seed and/or cleanup).
    pub modes: Vec<String>,
}

impl Blackout {
    pub fn load(conf: &Yaml) -> Result<Vec<Blackout>> {
        let Some(list) = conf.get("x-schedule-blackout") else { return Ok(vec![]) };
        let list = list.as_sequence().ok_or_else(|| anyhow!("x-schedule-blackout must be a list"))?;
        let day = |v: Option<&Yaml>, k: &str, i: usize| -> Result<(String, SystemTime)> {
            let d = v.and_then(|d| d.as_str()).ok_or_else(|| anyhow!("x-schedule-blackout[{i}]: {k}: 'YYYY-MM-DD' missing"))?;
            let ok = d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-';
            let t = ok.then(|| crate::seed::parse_iso_time(&format!("{d}T00:00:00Z")).ok()).flatten();
            Ok((d.to_string(), t.ok_or_else(|| anyhow!("x-schedule-blackout[{i}]: bad {k} {d:?} (YYYY-MM-DD)"))?))
        };
        let mut out = vec![];
        for (i, b) in list.iter().enumerate() {
            let (from_day, from) = day(b.get("from"), "from", i)?;
            let (to_day, to) = day(b.get("to"), "to", i)?;
            if to < from {
                bail!("x-schedule-blackout[{i}]: to {to_day} is before from {from_day}");
            }
            let modes = match b.get("modes") {
                None => vec!["seed".to_string()],
                Some(Yaml::Sequence(l)) if !l.is_empty() => l
                    .iter()
                    .map(|m| m.as_str().filter(|m| matches!(*m, "seed" | "cleanup")).map(String::from).ok_or_else(|| anyhow!("x-schedule-blackout[{i}]: modes are seed/cleanup")))
                    .collect::<Result<_>>()?,
                Some(_) => bail!("x-schedule-blackout[{i}]: modes must be a non-empty list"),
            };
            let title = b.get("title").and_then(|t| t.as_str()).unwrap_or("Fryseperiode").to_string();
            out.push(Blackout { title, from_day, to_day, from, until: to + Duration::from_secs(DAY), modes });
        }
        Ok(out)
    }
}

impl Schedule {
    /// Job mode; the admin's default is seed.
    pub fn mode(&self) -> &str {
        self.job["mode"].as_str().unwrap_or("seed")
    }

    /// The freeze period `t` falls in for this entry's mode.
    pub fn blackout<'a>(&self, t: SystemTime, bs: &'a [Blackout]) -> Option<&'a Blackout> {
        bs.iter().find(|b| b.from <= t && t < b.until && b.modes.iter().any(|m| m == self.mode()))
    }

    /// The first due time after `now` outside every freeze period.
    pub fn next_run(&self, now: SystemTime, bs: &[Blackout]) -> SystemTime {
        let mut t = self.next_due(now);
        for _ in 0..1000 {
            if self.blackout(t, bs).is_none() {
                break;
            }
            t = self.next_due(t);
        }
        t
    }

    /// Entries of `x-schedule`, in file order.
    pub fn load(conf: &Yaml) -> Result<Vec<Schedule>> {
        let mut out = vec![];
        for (k, v) in conf.get("x-schedule").and_then(|s| s.as_mapping()).into_iter().flatten() {
            let name = k.as_str().ok_or_else(|| anyhow!("x-schedule: name must be a string"))?.to_string();
            if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                bail!("x-schedule: bad name {name:?}");
            }
            let weekday = match v.get("weekday").and_then(|w| w.as_str()) {
                None => None,
                Some(w) => Some(
                    WEEKDAYS
                        .iter()
                        .position(|d| w.to_ascii_lowercase().starts_with(d))
                        .ok_or_else(|| anyhow!("x-schedule.{name}: unknown weekday {w:?}"))? as u64,
                ),
            };
            let at = v.get("at").and_then(|a| a.as_str()).ok_or_else(|| anyhow!("x-schedule.{name}: at: 'HH:MM' missing"))?;
            let at = parse_hhmm(at).ok_or_else(|| anyhow!("x-schedule.{name}: bad at {at:?} (HH:MM, UTC)"))?;
            let job = serde_json::to_value(v.get("job").ok_or_else(|| anyhow!("x-schedule.{name}: job missing"))?)?;
            let title = v.get("title").and_then(|t| t.as_str()).unwrap_or(&name).to_string();
            let every_weeks = match v.get("every_weeks") {
                None => 1,
                Some(n) => n.as_u64().filter(|n| (1..=52).contains(n)).ok_or_else(|| anyhow!("x-schedule.{name}: every_weeks must be 1-52"))?,
            };
            if every_weeks > 1 && weekday.is_none() {
                bail!("x-schedule.{name}: every_weeks needs a weekday");
            }
            let clusters = match v.get("clusters") {
                None => vec![],
                Some(Yaml::Sequence(l)) if !l.is_empty() => l
                    .iter()
                    .map(|c| c.as_str().filter(|c| !c.is_empty()).map(String::from).ok_or_else(|| anyhow!("x-schedule.{name}: clusters must be strings")))
                    .collect::<Result<_>>()?,
                Some(_) => bail!("x-schedule.{name}: clusters must be a non-empty list of TOPO_CLUSTER globs"),
            };
            let start_paused = match v.get("start_paused") {
                None => false,
                Some(b) => b.as_bool().ok_or_else(|| anyhow!("x-schedule.{name}: start_paused must be true/false"))?,
            };
            out.push(Schedule { name, title, weekday, at, every_weeks, job, clusters, start_paused });
        }
        Ok(out)
    }

    /// Runs on this cluster? No `clusters` = everywhere; with them, an unknown cluster = nowhere.
    pub fn applies_to(&self, cluster: Option<&str>) -> bool {
        self.clusters.is_empty() || cluster.is_some_and(|c| self.clusters.iter().any(|g| glob_match(g, c)))
    }

    /// The latest due time at or before `now`.
    pub fn last_due(&self, now: SystemTime) -> SystemTime {
        let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let mut day = secs / DAY;
        if secs % DAY < self.at {
            day -= 1;
        }
        if let Some(w) = self.weekday {
            // 1970-01-01 was a Thursday (3 with Monday = 0).
            day -= (day + 3 + 7 - w) % 7;
            // Back to a week in the cycle; day 4 = Monday 1970-01-05.
            while self.every_weeks > 1 && !((day + 3) / 7).is_multiple_of(self.every_weeks) {
                day -= 7;
            }
        }
        UNIX_EPOCH + Duration::from_secs(day * DAY + self.at)
    }

    pub fn next_due(&self, now: SystemTime) -> SystemTime {
        self.last_due(now) + Duration::from_secs(if self.weekday.is_some() { 7 * DAY * self.every_weeks } else { DAY })
    }

    /// "søndag 01:00 UTC" / "hver dag 03:30 UTC" for the GUI.
    pub fn describe(&self) -> String {
        const NO: [&str; 7] = ["mandag", "tirsdag", "onsdag", "torsdag", "fredag", "lørdag", "søndag"];
        let hm = format!("{:02}:{:02} UTC", self.at / 3600, self.at % 3600 / 60);
        match self.weekday {
            Some(w) if self.every_weeks > 1 => format!("{}. hver {} {hm}", self.every_weeks, NO[w as usize]),
            Some(w) => format!("hver {} {hm}", NO[w as usize]),
            None => format!("hver dag {hm}"),
        }
    }
}

/// `*` = any run of characters; everything else literal.
fn glob_match(glob: &str, s: &str) -> bool {
    let parts: Vec<&str> = glob.split('*').collect();
    if parts.len() == 1 {
        return glob == s;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if s.len() < first.len() + last.len() || !s.starts_with(first) || !s.ends_with(last) {
        return false;
    }
    let mut rest = &s[first.len()..s.len() - last.len()];
    for p in &parts[1..parts.len() - 1] {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    true
}

fn parse_hhmm(s: &str) -> Option<u64> {
    let (h, m) = s.split_once(':')?;
    let (h, m) = (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?);
    (h < 24 && m < 60).then_some(h * 3600 + m * 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(s)
    }

    fn sched(yaml: &str) -> Schedule {
        Schedule::load(&serde_yaml::from_str(yaml).unwrap()).unwrap().remove(0)
    }

    #[test]
    fn weekly_and_daily_due_times() {
        // 2026-11-26T10:00:00Z is a Thursday.
        let now = at(1_795_687_200);
        let w = sched("x-schedule: {s: {weekday: sun, at: '01:00', job: {mode: cleanup}}}");
        assert_eq!(crate::admin::iso(w.last_due(now)), "2026-11-22T01:00:00Z");
        assert_eq!(crate::admin::iso(w.next_due(now)), "2026-11-29T01:00:00Z");
        let thu = sched("x-schedule: {s: {weekday: Thursday, at: '10:00', job: {}}}");
        assert_eq!(crate::admin::iso(thu.last_due(now)), "2026-11-26T10:00:00Z");
        let thu_later = sched("x-schedule: {s: {weekday: thu, at: '10:01', job: {}}}");
        assert_eq!(crate::admin::iso(thu_later.last_due(now)), "2026-11-19T10:01:00Z");
        let d = sched("x-schedule: {s: {at: '03:30', job: {}}}");
        assert_eq!(crate::admin::iso(d.last_due(now)), "2026-11-26T03:30:00Z");
        assert_eq!(crate::admin::iso(d.next_due(now)), "2026-11-27T03:30:00Z");
        assert_eq!(w.describe(), "hver søndag 01:00 UTC");
    }

    #[test]
    fn rejects_bad_entries() {
        let bad = |y: &str| Schedule::load(&serde_yaml::from_str(y).unwrap()).is_err();
        assert!(bad("x-schedule: {s: {at: '25:00', job: {}}}"));
        assert!(bad("x-schedule: {s: {weekday: funday, at: '01:00', job: {}}}"));
        assert!(bad("x-schedule: {s: {at: '01:00'}}"));
        assert!(bad("x-schedule: {'a b': {at: '01:00', job: {}}}"));
        assert!(bad("x-schedule: {s: {every_weeks: 4, at: '01:00', job: {}}}"));
        assert!(bad("x-schedule: {s: {weekday: sun, every_weeks: 0, at: '01:00', job: {}}}"));
        assert!(bad("x-schedule: {s: {at: '01:00', clusters: [], job: {}}}"));
        assert!(bad("x-schedule: {s: {at: '01:00', clusters: atgcp1-prod, job: {}}}"));
        assert!(bad("x-schedule: {s: {at: '01:00', start_paused: 'yes', job: {}}}"));
    }

    /// Freeze periods: due times inside one are skipped for the listed modes, the next run is
    /// the first due time after it.
    #[test]
    fn blackout_skips_due_times() {
        let conf: Yaml = serde_yaml::from_str(
            "x-schedule-blackout: [{from: '2026-12-18', to: '2027-01-02', title: Jul}]\n\
             x-schedule:\n  sat: {weekday: sat, at: '06:00', job: {mode: seed}}\n  sun: {weekday: sun, at: '01:00', job: {mode: cleanup}}\n",
        )
        .unwrap();
        let bs = Blackout::load(&conf).unwrap();
        let (sat, sun) = { let mut l = Schedule::load(&conf).unwrap(); (l.remove(0), l.remove(0)) };
        // 2026-12-16T10:00Z (Wednesday): Sat 19 Dec, 26 Dec and 2 Jan (the last day, included) are frozen.
        let now = at(1_797_415_200);
        assert_eq!(crate::admin::iso(sat.next_due(now)), "2026-12-19T06:00:00Z");
        assert_eq!(sat.blackout(sat.next_due(now), &bs).unwrap().title, "Jul");
        assert_eq!(crate::admin::iso(sat.next_run(now, &bs)), "2027-01-09T06:00:00Z");
        // Cleanups are not frozen unless modes says so.
        assert_eq!(crate::admin::iso(sun.next_run(now, &bs)), "2026-12-20T01:00:00Z");
        let bad = |y: &str| Blackout::load(&serde_yaml::from_str(y).unwrap()).is_err();
        assert!(bad("x-schedule-blackout: [{from: '2027-01-02', to: '2026-12-18'}]"));
        assert!(bad("x-schedule-blackout: [{from: '18.12.2026', to: '2027-01-02'}]"));
        assert!(bad("x-schedule-blackout: [{from: '2026-12-18', to: '2027-01-02', modes: [render]}]"));
        assert!(!bad("x-schedule-blackout: [{from: '2026-12-18', to: '2026-12-18', modes: [seed, cleanup]}]"));
    }

    /// clusters: globs against TOPO_CLUSTER; none = every cluster; unknown cluster = none of them.
    #[test]
    fn clusters_limit_where_an_entry_runs() {
        let any = sched("x-schedule: {s: {at: '01:00', job: {}}}");
        assert!(any.applies_to(Some("atgcp1-dev")) && any.applies_to(None) && !any.start_paused);
        let prod = sched("x-schedule: {s: {at: '01:00', clusters: ['*-prod', atkv3-dev], start_paused: true, job: {}}}");
        assert!(prod.start_paused);
        assert!(prod.applies_to(Some("atgcp1-prod")) && prod.applies_to(Some("atkv3-prod")) && prod.applies_to(Some("atkv3-dev")));
        assert!(!prod.applies_to(Some("atgcp1-dev")) && !prod.applies_to(Some("prod-x")) && !prod.applies_to(None));
        assert!(glob_match("a*b*c", "aXbYc") && !glob_match("a*b*c", "aXcYb") && glob_match("*", "") && !glob_match("ab*ba", "aba"));
    }

    #[test]
    fn every_n_weeks_keeps_its_cycle() {
        // 2026-11-26T10:00:00Z, Thursday; Sunday 2026-11-22 is in week 2915 since 1970-01-05.
        let now = at(1_795_687_200);
        let s = sched("x-schedule: {s: {weekday: sun, every_weeks: 4, at: '06:00', job: {}}}");
        let last = s.last_due(now);
        let wk = |t: SystemTime| (t.duration_since(UNIX_EPOCH).unwrap().as_secs() / DAY + 3) / 7;
        assert_eq!(wk(last) % 4, 0);
        assert!(last <= now && now.duration_since(last).unwrap() < Duration::from_secs(28 * DAY));
        assert_eq!(s.next_due(now).duration_since(last).unwrap(), Duration::from_secs(28 * DAY));
        // Same answer at any moment of the cycle (restarts don't shift it).
        assert_eq!(s.last_due(now + Duration::from_secs(9 * DAY)), last);
        assert_eq!(s.describe(), "4. hver søndag 06:00 UTC");
    }
}
