//! Source SQLite handles are read-only. The local ledger is a separate database.
use crate::{
    scan::key,
    stats::{Agent, Entry, Usage},
};
use rusqlite::{Connection, OpenFlags, Result};
use std::{path::Path, time::Duration};

fn varint(data: &mut &[u8]) -> Option<u64> {
    let mut v = 0;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = data.split_first()?;
        *data = rest;
        if shift == 63 && b > 1 {
            return None;
        }
        v |= ((b & 127) as u64) << shift;
        if b < 128 {
            return Some(v);
        }
    }
    None
}

// Read just one field; never deserialize prompts, tool calls or response headers.
fn field(mut b: &[u8], id: u64, kind: u64) -> Option<&[u8]> {
    while !b.is_empty() {
        let tag = varint(&mut b)?;
        let t = tag & 7;
        let n = match t {
            0 => {
                let mut d = b;
                varint(&mut d)?;
                b.len() - d.len()
            }
            1 => 8,
            2 => usize::try_from(varint(&mut b)?).ok()?,
            5 => 4,
            _ => return None,
        };
        let (v, rest) = b.split_at_checked(n)?;
        if tag >> 3 == id && t == kind {
            return Some(v);
        }
        b = rest;
    }
    None
}
fn blob(b: &[u8], id: u64) -> Option<&[u8]> {
    field(b, id, 2)
}
fn num(b: &[u8], id: u64) -> Option<u64> {
    varint(&mut field(b, id, 0)?)
}

fn generation(b: &[u8], steps: &mut rusqlite::Statement) -> Option<(i64, Entry)> {
    // CortexStepGeneratorMetadata.chat_model -> ChatModelMetadata.usage (ModelUsageStats).
    let chat = blob(b, 1)?;
    let u = blob(chat, 4)?;
    let id = blob(u, 7)
        .or_else(|| blob(u, 11))
        .filter(|s| !s.is_empty())?;
    let i = num(u, 2).unwrap_or(0);
    let o = num(u, 3).unwrap_or(0);
    let read = num(u, 5).unwrap_or(0);
    let write = num(u, 4).unwrap_or(0);
    if i == 0 && o == 0 {
        return None;
    }
    let input = i.checked_add(read)?.checked_add(write)?;
    let usage = Usage::new(input.checked_add(o)?, Some(input), Some(read))?;
    let model = blob(chat, 19)
        .or_else(|| blob(chat, 21))
        .and_then(|s| std::str::from_utf8(s).ok())
        .unwrap_or_default();
    let idx = num(b, 2).or_else(|| varint(&mut blob(b, 2)?))?;
    let meta: Vec<u8> = steps.query_row([idx], |row| row.get(0)).ok()?;
    let time = num(blob(&meta, 1)?, 1)?.checked_mul(1000)?;
    Some((key(id), Entry::new(time.try_into().ok()?, model, usage)?))
}

fn gravity(c: &Connection, book: &Connection, from: u64) -> Result<(u64, usize)> {
    let mut step = c.prepare("SELECT metadata FROM steps WHERE idx=?1")?;
    let mut stmt = c.prepare("SELECT idx,data FROM gen_metadata WHERE idx>=?1 ORDER BY idx")?;
    let mut rows = stmt.query([from.saturating_sub(2)])?;
    let mut next = from;
    let mut skipped = 0;
    while let Some(row) = rows.next()? {
        let idx: u64 = row.get(0)?;
        let b = row.get_ref(1)?.as_blob().unwrap_or_default();
        if let Some((id, e)) = generation(b, &mut step) {
            fact(book, Agent::Gravity, id, e)?
        } else {
            skipped += 1
        }
        next = next.max(idx + 1);
    }
    Ok((next, skipped))
}

fn opencode(c: &Connection, book: &Connection, from: u64) -> Result<(u64, usize)> {
    let mut stmt=c.prepare("SELECT id,time_created,time_updated, json_extract(data,'$.modelID'),json_extract(data,'$.tokens') FROM message WHERE time_updated>=?1 AND json_valid(data) AND json_extract(data,'$.role')='assistant'")?;
    let mut rows = stmt.query([from.saturating_sub(2000)])?;
    let mut next = from;
    let mut skipped = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let at: i64 = row.get(1)?;
        next = next.max(row.get(2)?);
        let model: Option<String> = row.get(3)?;
        let text: Option<String> = row.get(4)?;
        let Some(t) = text.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) else {
            continue;
        };
        let read = t["cache"]["read"].as_u64();
        let input = t["input"]
            .as_u64()
            .and_then(|n| n.checked_add(read.unwrap_or(0)))
            .and_then(|n| n.checked_add(t["cache"]["write"].as_u64().unwrap_or(0)));
        let total = t["total"].as_u64().or_else(|| {
            input?
                .checked_add(t["output"].as_u64()?)?
                .checked_add(t["reasoning"].as_u64().unwrap_or(0))
        });
        if total == Some(0) {
            continue;
        }
        if let Some(e) = total
            .and_then(|n| Usage::new(n, input, read))
            .and_then(|u| Entry::new(at, model.as_deref().unwrap_or_default(), u))
        {
            fact(book, Agent::OpenCode, key(id.as_bytes()), e)?;
        } else {
            skipped += 1
        }
    }
    Ok((next, skipped))
}

fn fact(book: &Connection, a: Agent, id: i64, e: Entry) -> Result<()> {
    book.execute("INSERT INTO facts VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(agent,id) DO UPDATE SET day=excluded.day,model=excluded.model,total=excluded.total,read=excluded.read,measured=excluded.measured,partial=excluded.partial WHERE excluded.total>=facts.total",
        rusqlite::params![a as i32,id,e.day,e.model,e.usage.total,e.usage.read,e.usage.measured,e.usage.partial])?;
    Ok(())
}

pub fn ingest(path: &Path, agent: Agent, book: &Connection, from: u64) -> Result<(u64, usize)> {
    let mut c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_millis(120))?;
    c.execute_batch("PRAGMA trusted_schema=OFF;PRAGMA cache_size=-512;PRAGMA query_only=ON;")?;
    let tx = c.transaction()?;
    if agent == Agent::Gravity {
        gravity(&tx, book, from)
    } else {
        opencode(&tx, book, from)
    }
}
