//! Transactional, append-retaining ledger. No source paths, session IDs or text on disk.
use crate::{
    logs::{self, Record},
    sql,
    stats::{self, Agent, Entry, Snapshot, Usage},
};
use chrono::{Local, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub fn app_dir() -> PathBuf {
    PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default()).join("TokenTide")
}
pub fn key(data: &[u8]) -> i64 {
    // Stable across launches, including upgrades of the Rust standard library.
    data.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x100000001b3)
    }) as i64
}

pub fn roots() -> Vec<(Agent, PathBuf)> {
    let home = PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default());
    let dir = |name: &str, path: &str| {
        env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(path))
    };
    let codex = dir("CODEX_HOME", ".codex");
    let dsh = dir("DSH_HOME", ".dsh");
    let mut roots = vec![
        (Agent::Codex, codex.join("sessions")),
        (Agent::Codex, codex.join("archived_sessions")),
        (Agent::Dsh, dsh.join("sessions")),
        (Agent::Dsh, dsh.join("oh-my-dsh/sessions")),
        (
            Agent::Gravity,
            home.join(".gemini/antigravity/conversations"),
        ),
        (
            Agent::Gravity,
            home.join(".gemini/antigravity-ide/conversations"),
        ),
        (
            Agent::OpenCode,
            dir("XDG_DATA_HOME", ".local/share").join("opencode"),
        ),
    ];
    if let Ok(profiles) = fs::read_dir(dsh.join("profiles")) {
        for p in profiles.flatten() {
            roots.push((Agent::Dsh, p.path().join("sessions")))
        }
    }
    if let Some(p) = env::var_os("DSH_PROFILE_DIR") {
        roots.push((Agent::Dsh, PathBuf::from(p).join("sessions")))
    }
    roots.sort_by(|a, b| a.1.cmp(&b.1));
    roots.dedup();
    roots
}

struct SourceFile {
    path: PathBuf,
    stamp: i64,
    compressed: bool,
    size: u64,
}
type Id = (Agent, i64);
type Files = HashMap<Id, SourceFile>;

fn stamp(m: &fs::Metadata) -> u64 {
    m.last_write_time().rotate_left(27) ^ m.file_size()
}
fn collect(path: &Path, a: Agent, files: &mut Files, depth: u8) -> std::io::Result<()> {
    let entries = match fs::read_dir(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    let mut partial = false;
    for item in entries {
        let Ok(f) = item else {
            partial = true;
            continue;
        };
        let p = f.path();
        let Ok(m) = f.metadata() else {
            partial = true;
            continue;
        };
        if m.file_attributes() & 0x400 != 0 {
            continue;
        } // do not follow junctions
        if m.is_dir() {
            if depth < 6
                && matches!(a, Agent::Codex | Agent::Dsh)
                && collect(&p, a, files, depth + 1).is_err()
            {
                partial = true
            }
            continue;
        }
        let name = f.file_name().to_string_lossy().to_ascii_lowercase();
        let plain = name.trim_end_matches(".zstd").trim_end_matches(".zst");
        let compressed = plain != name;
        let id = match a {
            Agent::Codex if plain.starts_with("rollout-") && plain.ends_with(".jsonl") => {
                let stem = plain.trim_end_matches(".jsonl");
                let last = stem.get(stem.len().saturating_sub(36)..).unwrap_or(stem);
                key(if last.len() == 36 && last.matches('-').count() == 4 {
                    last
                } else {
                    stem
                }
                .as_bytes())
            }
            Agent::Dsh if plain.starts_with("session") && plain.ends_with(".jsonl") => key(path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_bytes()),
            Agent::Gravity if name.ends_with(".db") => key(name.as_bytes()),
            Agent::OpenCode if name == "opencode.db" => key(name.as_bytes()),
            _ => continue,
        };
        let mut tag = stamp(&m);
        if matches!(a, Agent::Gravity | Agent::OpenCode) {
            if let Ok(wal) = p.with_file_name(format!("{name}-wal")).metadata() {
                tag ^= stamp(&wal).rotate_left(11)
            }
        }
        if files.get(&(a, id)).is_some_and(|old| old.size >= m.len()) {
            continue;
        }
        files.insert(
            (a, id),
            SourceFile {
                path: p,
                stamp: tag as i64,
                compressed,
                size: m.len(),
            },
        );
    }
    if partial {
        Err(std::io::ErrorKind::PermissionDenied.into())
    } else {
        Ok(())
    }
}

fn tail(f: &mut File, offset: u64) -> std::io::Result<u64> {
    let mut buf = [0; 128];
    let n = offset.min(128) as usize;
    f.seek(SeekFrom::Start(offset - n as u64))?;
    f.read_exact(&mut buf[..n])?;
    Ok(key(&buf[..n]) as u64)
}

fn init(path: &Path) -> Result<Connection> {
    let c = Connection::open(path)?;
    c.execute_batch("PRAGMA cache_size=-512; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;
        CREATE TABLE IF NOT EXISTS sources(agent INTEGER,id INTEGER,stamp INTEGER,compressed INTEGER,record BLOB,PRIMARY KEY(agent,id)) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS facts(agent INTEGER,id INTEGER,day INTEGER,model TEXT,total INTEGER,read INTEGER,measured INTEGER,partial INTEGER,PRIMARY KEY(agent,id)) WITHOUT ROWID;")?;
    Ok(c)
}

fn save(c: &Connection, (a, k): Id, stamp: i64, compressed: bool, r: &Record) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO sources VALUES(?1,?2,?3,?4,?5)",
        params![a as i32, k, stamp, compressed, serde_json::to_vec(r)?],
    )?;
    Ok(())
}

fn ingest(c: &Connection, id: Id, f: &SourceFile) -> Result<()> {
    let (a, k) = id;
    let prev = c
        .query_row(
            "SELECT stamp,compressed,record FROM sources WHERE agent=?1 AND id=?2",
            params![a as i32, k],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?;
    let (tag, z, mut r) = match prev {
        Some((t, z, v)) => (Some(t), z, serde_json::from_slice::<Record>(&v)?),
        None => (None, false, Record::default()),
    };
    if tag == Some(f.stamp) && z == f.compressed {
        return Ok(());
    }
    match a {
        Agent::Gravity | Agent::OpenCode => {
            let (next, skip) = sql::ingest(&f.path, a, c, r.offset)?;
            r.skipped = skip;
            r.offset = next;
        }
        _ => {
            let mut file = File::open(&f.path)?;
            let rebuild = r.offset == 0
                || z != f.compressed
                || r.offset > f.size
                || r.tail != tail(&mut file, r.offset)?;
            let mut new = if rebuild {
                Record::default()
            } else {
                r.clone()
            };
            logs::extend(&mut file, a, f.compressed, &mut new)?;
            new.tail = tail(&mut file, new.offset)?;
            // A truncated file or partial restore must never subtract already billed tokens.
            let total = |s: &Record| s.entries.iter().map(|b| b.usage.total).sum::<u64>();
            if !rebuild || total(&new) >= total(&r) {
                r = new
            }
        }
    }
    save(c, id, f.stamp, f.compressed, &r)
}

// A legacy DSH ledger is useful ONLY for sessions explicitly marked gone.
fn backfill(c: &Connection, path: &Path, active: &Files) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let doc: serde_json::Value =
        serde_json::from_reader(std::io::BufReader::new(File::open(path)?))?;
    for (id, s) in doc["sessions"].as_object().ok_or("schema")? {
        if !s["goneAt"].is_number() {
            continue;
        }
        let k = key(id.to_ascii_lowercase().as_bytes());
        if active.contains_key(&(Agent::Dsh, k))
            || c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sources WHERE agent=1 AND id=?1)",
                [k],
                |r| r.get::<_, bool>(0),
            )?
        {
            continue;
        }
        let mut r = Record::default();
        for v in s["days"].as_object().ok_or("days")?.values() {
            let Some(date) = v["date"]
                .as_str()
                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            else {
                continue;
            };
            let Some(total) = v["total"].as_u64() else {
                continue;
            };
            let input = v["output"].as_u64().and_then(|n| total.checked_sub(n));
            if let Some(usage) = Usage::new(total, input, v["cacheRead"].as_u64()) {
                r.entries.push(Entry {
                    day: stats::date(date),
                    model: "未知模型 · DSH 历史".into(),
                    usage,
                })
            }
        }
        if !r.entries.is_empty() {
            save(c, (Agent::Dsh, k), -1, false, &r)?
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct Index {
    active: HashSet<Id>,
    failed: HashSet<Id>,
    root_errors: [usize; 4],
}

impl Index {
    pub fn refresh(&mut self, changed: Option<&[(Agent, PathBuf)]>) -> Result<Snapshot> {
        fs::create_dir_all(app_dir())?;
        let db = app_dir().join("ledger.sqlite3");
        if let Some(parents) = changed {
            self.update(&db, parents, false)
        } else {
            self.update(&db, &roots(), true)
        }
    }

    // Directory notifications carry the parent of the changed file. Never walk sibling
    // session directories on appends; discovery and deletion reconciliation run separately.
    fn update(&mut self, db: &Path, dirs: &[(Agent, PathBuf)], full: bool) -> Result<Snapshot> {
        let mut c = init(db)?;
        let mut s = Snapshot::default();
        let mut files = Files::new();
        if full {
            self.active.clear();
            self.failed.clear();
            self.root_errors = [0; 4];
        }
        for (a, p) in dirs {
            if collect(p, *a, &mut files, if full { 0 } else { 6 }).is_err() {
                if full {
                    self.root_errors[*a as usize] += 1
                } else {
                    s.sources[*a as usize].failed += 1
                }
            }
        }
        let mut tx = c.transaction()?;
        for (&id, file) in &files {
            self.active.insert(id);
            let sp = tx.savepoint()?;
            if ingest(&sp, id, file).is_ok() {
                sp.commit()?;
                self.failed.remove(&id);
            } else {
                self.failed.insert(id);
            }
        }
        if full {
            for (a, root) in dirs {
                if *a == Agent::Dsh {
                    if let Some(base) = root.parent() {
                        if backfill(&tx, &base.join("usage-ledger/ledger.json"), &files).is_err() {
                            self.root_errors[1] += 1;
                        }
                    }
                }
            }
        }
        tx.commit()?;
        for (a, _) in &self.active {
            s.sources[*a as usize].files += 1;
        }
        for (a, _) in &self.failed {
            s.sources[*a as usize].failed += 1;
        }
        for (src, err) in s.sources.iter_mut().zip(self.root_errors) {
            src.failed += err;
        }
        let now = Local::now();
        let day = stats::date(now);
        let agents = [Agent::Codex, Agent::Dsh, Agent::Gravity, Agent::OpenCode];
        let mut q = c.prepare("SELECT agent,id,record FROM sources")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let a = agents[row.get::<_, usize>(0)?];
            let r: Record = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
            let src = &mut s.sources[a as usize];
            src.skipped += r.skipped;
            if !self.active.contains(&(a, row.get(1)?)) && !r.entries.is_empty() {
                src.retained += 1
            }
            for e in r.entries {
                s.include(day, a, &e)
            }
        }
        let mut q=c.prepare("SELECT agent,day,model,SUM(total),SUM(read),SUM(measured),MAX(partial) FROM facts GROUP BY agent,day,model")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let u = Usage {
                total: row.get(3)?,
                read: row.get(4)?,
                measured: row.get(5)?,
                partial: row.get(6)?,
            };
            s.include(
                day,
                agents[row.get::<_, usize>(0)?],
                &Entry {
                    day: row.get(1)?,
                    model: row.get(2)?,
                    usage: u,
                },
            );
        }
        s.updated = now.format("%H:%M:%S").to_string();
        Ok(s)
    }
}

#[cfg(test)]
fn update(db: &Path, dirs: &[(Agent, PathBuf)]) -> Result<Snapshot> {
    Index::default().update(db, dirs, true)
}

#[test]
fn delete_restart_restore_and_archive() -> Result<()> {
    let dir = env::temp_dir().join(format!(
        "tide-test-{}-{}",
        std::process::id(),
        Local::now().timestamp_micros()
    ));
    fs::create_dir(&dir)?;
    let active = dir.join("sessions");
    let archive = dir.join("archived_sessions");
    let db = dir.join("test.db");
    fs::create_dir(&active)?;
    fs::create_dir(&archive)?;
    let dirs = [
        (Agent::Codex, active.clone()),
        (Agent::Codex, archive.clone()),
        (Agent::OpenCode, dir.clone()),
    ];
    let file = active.join("rollout-test.jsonl");
    let moved = archive.join("rollout-test.jsonl.zst");
    let line=r#"{"type":"event_msg","timestamp":"2025-10-10T12:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":42,"input_tokens":38,"cached_input_tokens":31}}}}"#.to_owned()+"\n";
    fs::write(&file, &line)?;
    let op = dir.join("opencode.db");
    {
        let c = Connection::open(&op)?;
        c.execute_batch(
            "CREATE TABLE message(id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT)",
        )?;
        c.execute(
            "INSERT INTO message VALUES(1,1700000000000,1700000000000,?1)",
            [r#"{"role":"assistant","tokens":{"input":1,"output":3,"cache":{"read":4}}}"#],
        )?;
    }
    let before = update(&db, &dirs)?.totals[2];
    assert_eq!(before.total, 50);
    assert_eq!(before.read, 35);
    fs::remove_file(&file)?;
    fs::remove_file(&op)?;
    let after = update(&db, &dirs)?;
    assert_eq!(after.totals[2], before);
    assert_eq!(after.sources[0].retained, 1);
    fs::write(&moved, zstd::encode_all(line.as_bytes(), 1)?)?;
    assert_eq!(update(&db, &dirs)?.totals[2], before);
    fs::write(&file, &line)?;
    assert_eq!(update(&db, &dirs)?.totals[2], before);
    fs::remove_dir_all(dir)?;
    Ok(())
}
