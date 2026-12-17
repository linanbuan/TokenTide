//! A checkpoint is advanced only at a complete JSONL line or Zstandard frame.
use crate::stats::{Agent, Entry, Usage};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use zstd::stream::raw::{Decoder, Operation};

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Record {
    pub offset: u64,
    pub entries: Vec<Entry>,
    pub skipped: usize,
    seq: u64,
    seeded_at: i64,
    model: String,
    prev: Option<Counts>,
    fork_at: Option<i64>,
    pub tail: u64,
}

impl Record {
    fn push(&mut self, entry: Option<Entry>) {
        let Some(e) = entry else {
            self.skipped += 1;
            return;
        };
        if let Some(old) = self
            .entries
            .iter_mut()
            .rev()
            .find(|v| v.day == e.day && v.model == e.model)
        {
            old.usage.add(e.usage)
        } else {
            self.entries.push(e)
        }
    }
}

#[derive(Default, Deserialize, Serialize, Copy, Clone)]
struct Counts {
    total_tokens: u64,
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
}
impl Counts {
    fn diff(self, old: Self) -> Self {
        let sub = |n: Option<u64>, b: Option<u64>| n?.checked_sub(b?);
        Self {
            total_tokens: self.total_tokens - old.total_tokens,
            input_tokens: sub(self.input_tokens, old.input_tokens),
            cached_input_tokens: sub(self.cached_input_tokens, old.cached_input_tokens),
        }
    }
}

#[derive(Deserialize)]
struct Codex {
    timestamp: String,
    #[serde(rename = "type")]
    kind: String,
    payload: Payload,
}
#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    info: Option<Info>,
    forked_from_id: Option<String>,
    timestamp: Option<String>,
}
#[derive(Deserialize)]
struct Info {
    total_token_usage: Option<Counts>,
    last_token_usage: Option<Counts>,
}
fn millis(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.timestamp_millis())
}

fn codex(r: &mut Record, line: &[u8]) -> Result<(), ()> {
    let v: Codex = serde_json::from_slice(line).map_err(|_| ())?;
    let p = v.payload;
    match v.kind.as_str() {
        "session_meta" if p.forked_from_id.is_some() => {
            r.fork_at = millis(p.timestamp.as_deref().unwrap_or(&v.timestamp));
        }
        "turn_context" => r.model = p.model.unwrap_or_default(),
        "event_msg" if p.kind.as_deref() == Some("token_count") => {
            let Some(info) = p.info else { return Ok(()) };
            let at = millis(&v.timestamp).ok_or(())?;
            let current = info.total_token_usage.ok_or(())?;
            let prev = r.prev.replace(current);
            if r.fork_at.is_some_and(|f| at < f) {
                return Ok(());
            }
            let delta = match prev {
                Some(b) if current.total_tokens == b.total_tokens => return Ok(()),
                Some(b) if current.total_tokens > b.total_tokens => current.diff(b),
                None if r.fork_at.is_none() => current,
                _ => info.last_token_usage.ok_or(())?,
            };
            if delta.total_tokens != 0 {
                let usage = Usage::new(
                    delta.total_tokens,
                    delta.input_tokens,
                    delta.cached_input_tokens,
                )
                .ok_or(())?;
                r.push(Entry::new(at, &r.model, usage));
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Dsh {
    #[serde(rename = "type")]
    kind: String,
    created_at: Option<i64>,
    is_seeded: Option<bool>,
    seq: Option<u64>,
    time: Option<i64>,
    data: Option<MessageData>,
}
#[derive(Deserialize)]
struct MessageData {
    message: Option<Message>,
    usage: Option<Bill>,
}
#[derive(Deserialize)]
struct Message {
    source: Option<Model>,
}
#[derive(Deserialize)]
struct Model {
    model: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bill {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

fn dsh(r: &mut Record, line: &[u8]) -> Result<(), ()> {
    let e: Dsh = serde_json::from_slice(line).map_err(|_| ())?;
    if e.kind == "session" {
        if e.is_seeded == Some(true) {
            r.seeded_at = e.created_at.ok_or(())?
        }
        return Ok(());
    }
    if e.kind != "assistant/message" {
        return Ok(());
    }
    let at = e.time.ok_or(())?;
    let seq = e.seq.ok_or(())?;
    if at < r.seeded_at || seq <= r.seq {
        return Ok(());
    }
    let d = e.data.ok_or(())?;
    let b = d.usage.ok_or(())?;
    let total = b.total_tokens.ok_or(())?;
    r.seq = seq;
    if total == 0 {
        return Ok(());
    }
    let input = match (b.input_tokens, b.output_tokens) {
        (Some(i), Some(o)) => {
            let full = i
                .checked_add(b.cache_write_tokens.unwrap_or(0))
                .and_then(|n| n.checked_add(b.cache_read_tokens.unwrap_or(0)));
            if full.and_then(|f| f.checked_add(o)) == Some(total) {
                full
            } else if i.checked_add(o) == Some(total) {
                Some(i)
            } else {
                None
            }
        }
        _ => None,
    };
    let u = Usage::new(total, input, b.cache_read_tokens).ok_or(())?;
    let model = d
        .message
        .and_then(|m| m.source)
        .and_then(|s| s.model)
        .unwrap_or_default();
    r.push(Entry::new(at, &model, u));
    Ok(())
}

struct Lines {
    buf: Vec<u8>,
    overflow: bool,
    agent: Agent,
}
impl Lines {
    fn feed(&mut self, r: &mut Record, mut data: &[u8]) {
        while !data.is_empty() {
            let end = memchr::memchr(b'\n', data);
            let k = end.unwrap_or(data.len());
            if self.buf.len() + k > 16 * 1024 * 1024 {
                self.overflow = true
            }
            if !self.overflow {
                self.buf.extend_from_slice(&data[..k]);
            }
            let Some(pos) = end else { break };
            let line = &self.buf[..];
            let head = &line[..line.len().min(256)];
            let has = |key: &[u8]| memchr::memmem::find(head, key).is_some();
            let result = match self.agent {
                Agent::Dsh if has(b"\"assistant/message\"") || has(b"\"session\"") => dsh(r, line),
                Agent::Codex
                    if has(b"\"turn_context\"")
                        || has(b"\"token_count\"")
                        || has(b"\"session_meta\"") =>
                {
                    codex(r, line)
                }
                _ => Ok(()),
            };
            if result.is_err() {
                r.skipped += 1
            }
            self.buf.clear();
            self.overflow = false;
            data = &data[pos + 1..];
        }
    }
    fn aligned(&self) -> bool {
        self.buf.is_empty() && !self.overflow
    }
}

pub fn extend(
    mut f: impl Read + Seek,
    agent: Agent,
    compressed: bool,
    r: &mut Record,
) -> io::Result<()> {
    let mut input = BufReader::with_capacity(65536, &mut f);
    input.seek(SeekFrom::Start(r.offset))?;
    let mut lines = Lines {
        buf: Vec::new(),
        overflow: false,
        agent,
    };
    if !compressed {
        let mut pos = r.offset;
        loop {
            let chunk = input.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            lines.feed(r, chunk);
            if let Some(i) = memchr::memrchr(b'\n', chunk) {
                r.offset = pos + i as u64 + 1
            }
            pos += chunk.len() as u64;
            let n = chunk.len();
            input.consume(n);
        }
        return Ok(());
    }
    let mut decoder = Decoder::new()?;
    decoder.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(25))?;
    let mut out = vec![0; 131072];
    let mut pos = r.offset;
    // Do not count any lines from an uncommitted last frame, even if they end in LF.
    let mut saved = r.clone();
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let st = decoder.run_on_buffers(chunk, &mut out)?;
        lines.feed(r, &out[..st.bytes_written]);
        input.consume(st.bytes_read);
        pos += st.bytes_read as u64;
        if st.remaining == 0 && lines.aligned() {
            r.offset = pos;
            saved.clone_from(r);
        }
        if st.bytes_read + st.bytes_written == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    *r = saved;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn partial_frame_and_seed() {
        let msg = |n: u64| {
            format!(
                r#"{{"type":"assistant/message","seq":{n},"time":170000000000{n},"data":{{"usage":{{"inputTokens":2,"outputTokens":3,"cacheReadTokens":5,"totalTokens":10}}}}}}"#
            ) + "\n"
        };
        let header = r#"{"type":"session","createdAt":1700000000002,"isSeeded":true}"#;
        let mut bytes =
            zstd::encode_all(format!("{header}\n{}{}", msg(1), msg(2)).as_bytes(), 1).unwrap();
        let mark = bytes.len();
        bytes.extend(zstd::encode_all(msg(3).as_bytes(), 1).unwrap());
        let mut r = Record::default();
        for len in [bytes.len() - 1, bytes.len(), bytes.len()] {
            extend(Cursor::new(&bytes[..len]), Agent::Dsh, true, &mut r).unwrap();
            if len != bytes.len() {
                assert_eq!(r.offset, mark as u64);
                assert_eq!(r.entries[0].usage.total, 10)
            }
        }
        assert_eq!(r.entries[0].usage.total, 20);
        assert_eq!(r.entries[0].usage.measured, 14);
    }
    #[test]
    fn codex_repeats_and_torn_record() {
        let line = |n: u64| {
            format!(
                r#"{{"type":"event_msg","timestamp":"2026-01-01T12:00:00Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"total_tokens":{n}}}}}}}}}"#
            ) + "\n"
        };
        let mut r = Record::default();
        let s = line(100) + &line(100) + &line(130);
        for n in [s.len() - 2, s.len()] {
            extend(Cursor::new(&s.as_bytes()[..n]), Agent::Codex, false, &mut r).unwrap()
        }
        assert_eq!(r.entries[0].usage.total, 130);
        assert_eq!(r.entries[0].usage.rate(), "—");
    }
}
