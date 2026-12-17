use chrono::{DateTime, Datelike, Local};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const AGENTS: [&str; 4] = ["Codex", "DSH", "Antigravity", "OpenCode"];
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Agent {
    Codex,
    Dsh,
    Gravity,
    OpenCode,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Deserialize, Serialize)]
pub struct Usage {
    pub total: u64,
    pub read: u64,
    // Only requests with explicit cache accounting contribute to this denominator.
    pub measured: u64,
    pub partial: bool,
}

impl Usage {
    pub fn new(total: u64, input: Option<u64>, read: Option<u64>) -> Option<Self> {
        if total == 0 || total > 1_000_000_000_000 {
            return None;
        }
        match (input, read) {
            (Some(n), Some(r)) if r <= n && n <= total => Some(Self {
                total,
                read: r,
                measured: n,
                partial: false,
            }),
            _ => Some(Self {
                total,
                partial: true,
                ..Self::default()
            }),
        }
    }
    pub fn add(&mut self, u: Self) {
        self.total += u.total;
        self.read += u.read;
        self.measured += u.measured;
        self.partial |= u.partial;
    }
    pub fn rate(&self) -> String {
        if self.measured == 0 {
            return "—".into();
        }
        format!(
            "{:.1}%{}",
            100. * self.read as f64 / self.measured as f64,
            if self.partial { "*" } else { "" }
        )
    }
    pub fn cached(&self) -> String {
        if self.measured == 0 {
            "—".into()
        } else {
            number(self.read)
        }
    }
}

pub fn number(n: u64) -> String {
    let raw = n.to_string();
    let mut s = String::new();
    for (i, c) in raw.chars().enumerate() {
        if i != 0 && (raw.len() - i) % 3 == 0 {
            s.push(',')
        }
        s.push(c);
    }
    s
}

pub fn date(dt: impl Datelike) -> i32 {
    dt.year() * 10000 + dt.month() as i32 * 100 + dt.day() as i32
}
pub fn day(ms: i64) -> Option<i32> {
    let dt = DateTime::from_timestamp_millis(ms)?.with_timezone(&Local);
    (2000..=2200).contains(&dt.year()).then(|| date(dt))
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub day: i32,
    pub model: String,
    pub usage: Usage,
}
impl Entry {
    pub fn new(ms: i64, model: &str, usage: Usage) -> Option<Self> {
        let name = model.trim();
        let model = if name.is_empty() || name.len() > 160 || name.chars().any(char::is_control) {
            "未知模型"
        } else {
            name
        };
        Some(Self {
            day: day(ms)?,
            model: model.into(),
            usage,
        })
    }
}

#[derive(Default, Clone)]
pub struct Source {
    pub files: usize,
    pub retained: usize,
    pub failed: usize,
    pub skipped: usize,
    pub usage: Usage,
}
impl Source {
    pub fn status(&self) -> String {
        if self.failed > 0 {
            format!("{} 处读取失败", self.failed)
        } else if self.skipped > 0 {
            format!("{} 条未计入", self.skipped)
        } else if self.usage.total == 0 {
            "本地无精确 Token 日志".into()
        } else if self.retained > 0 {
            format!("{} 个文件 · 留存 {} 份", self.files, self.retained)
        } else {
            format!("{} 个文件 · 已接入", self.files)
        }
    }
}

#[derive(Default)]
pub struct Snapshot {
    pub totals: [Usage; 3], // today / month / all
    pub daily: BTreeMap<i32, Usage>,
    pub agents: [BTreeMap<String, Usage>; 3],
    pub models: [BTreeMap<(String, usize), Usage>; 3],
    pub sources: [Source; 4],
    pub updated: String,
    pub volatile: bool,
}
impl Snapshot {
    pub fn include(&mut self, today: i32, agent: Agent, e: &Entry) {
        let a = agent as usize;
        self.sources[a].usage.add(e.usage);
        self.daily.entry(e.day).or_default().add(e.usage);
        for i in 0..3 {
            if (i == 0 && today != e.day) || (i == 1 && today / 100 != e.day / 100) {
                continue;
            }
            self.totals[i].add(e.usage);
            self.agents[i]
                .entry(AGENTS[a].into())
                .or_default()
                .add(e.usage);
            self.models[i]
                .entry((e.model.clone(), a))
                .or_default()
                .add(e.usage);
        }
    }
    pub fn warning(&self) -> bool {
        self.volatile || self.sources.iter().any(|s| s.failed + s.skipped > 0)
    }
}

#[test]
fn weighted_periods() {
    let mut s = Snapshot::default();
    for (day, read) in [(20251231, None), (20260101, Some(0)), (20260102, Some(70))] {
        s.include(
            20260102,
            Agent::Dsh,
            &Entry {
                day,
                model: "M".into(),
                usage: Usage::new(150, Some(if day == 20260101 { 40 } else { 100 }), read).unwrap(),
            },
        );
    }
    assert_eq!(s.totals.map(|v| v.total), [150, 300, 450]);
    assert_eq!(s.totals[2].rate(), "50.0%*");
    assert_eq!(
        s.agents[1]["DSH"],
        s.models[1][&("M".into(), Agent::Dsh as usize)]
    );
}

#[test]
fn same_model_separate_agents() {
    let mut s = Snapshot::default();
    for (agent, day, total) in [
        (Agent::Codex, 20260501, 11),
        (Agent::Dsh, 20260501, 22),
        (Agent::Dsh, 20260430, 33),
    ] {
        s.include(
            20260501,
            agent,
            &Entry {
                day,
                model: "Shared".into(),
                usage: Usage::new(total, None, None).unwrap(),
            },
        );
    }
    let total = |i: usize, a: Agent| s.models[i][&("Shared".into(), a as usize)].total;
    assert_eq!(total(0, Agent::Dsh), 22);
    assert_eq!(total(2, Agent::Dsh), 55);
    assert_eq!(total(2, Agent::Codex), 11);
    assert_eq!(s.models[0].len(), 2);
}
