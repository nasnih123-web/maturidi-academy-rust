//! Minimal pickle codec for arq job and result payloads (ADR-190).
//!
//! arq 0.28 serialises with plain `pickle.dumps` / `pickle.loads`.
//! Jobs written by `ArqRedis.enqueue_job` (CPython's default protocol,
//! 4 or 5) or by the Rust bridge (`jobs.rs`, protocol 2) must be read
//! back; results (`serialize_result`) are written with protocol 2.
//! Only the value kinds arq jobs carry are supported: `None`, bools,
//! ints (any width), floats, str, bytes, tuples, lists, dicts, sets and
//! — for writing only — a `module.Class(*args)` instance (`REDUCE`),
//! which is how an exception result pickles. Anything else (a class
//! instance in an argument) is a deserialisation error, exactly the
//! `DeserializationError` path of arq.

#[derive(Debug, Clone, PartialEq)]
pub enum Pv {
    None,
    Bool(bool),
    Int(i64),
    /// An int that does not fit i64: little-endian two's complement.
    BigInt(Vec<u8>),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Tuple(Vec<Pv>),
    List(Vec<Pv>),
    Dict(Vec<(Pv, Pv)>),
    Set(Vec<Pv>),
    /// `module.name(*args)` — written as GLOBAL + args + REDUCE.
    Instance {
        module: String,
        name: String,
        args: Vec<Pv>,
    },
}

impl Pv {
    pub fn str(s: impl Into<String>) -> Self {
        Pv::Str(s.into())
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Pv::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Pv::Int(n) => Some(*n),
            Pv::Bool(b) => Some(*b as i64),
            _ => None,
        }
    }
    /// `d[key]` for a str key.
    pub fn get(&self, key: &str) -> Option<&Pv> {
        match self {
            Pv::Dict(items) => items
                .iter()
                .find(|(k, _)| k.as_str() == Some(key))
                .map(|(_, v)| v),
            _ => None,
        }
    }
    /// `repr()`-ish rendering for logs (`args_to_string`).
    pub fn repr(&self) -> String {
        match self {
            Pv::None => "None".into(),
            Pv::Bool(b) => if *b { "True" } else { "False" }.into(),
            Pv::Int(n) => n.to_string(),
            Pv::BigInt(_) => "<int>".into(),
            Pv::Float(f) => crate::pyjson::float_repr(*f),
            Pv::Str(s) => format!("'{s}'"),
            Pv::Bytes(b) => format!("b<{} bytes>", b.len()),
            Pv::Tuple(v) | Pv::List(v) | Pv::Set(v) => {
                format!(
                    "[{}]",
                    v.iter().map(Pv::repr).collect::<Vec<_>>().join(", ")
                )
            }
            Pv::Dict(v) => format!(
                "{{{}}}",
                v.iter()
                    .map(|(k, v)| format!("{}: {}", k.repr(), v.repr()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Pv::Instance { module, name, .. } => format!("{module}.{name}(…)"),
        }
    }
}

// --- writer (protocol 2) ----------------------------------------------------

fn w_int(out: &mut Vec<u8>, n: i64) {
    if (0..=0xff).contains(&n) {
        out.push(b'K');
        out.push(n as u8);
    } else if (0..=0xffff).contains(&n) {
        out.push(b'M');
        out.extend_from_slice(&(n as u16).to_le_bytes());
    } else if let Ok(small) = i32::try_from(n) {
        out.push(b'J');
        out.extend_from_slice(&small.to_le_bytes());
    } else {
        let mut bytes = n.to_le_bytes().to_vec();
        while bytes.len() > 1 {
            let last = bytes[bytes.len() - 1];
            let prev_sign = bytes[bytes.len() - 2] & 0x80;
            if (last == 0x00 && prev_sign == 0) || (last == 0xff && prev_sign != 0) {
                bytes.pop();
            } else {
                break;
            }
        }
        out.push(0x8a);
        out.push(bytes.len() as u8);
        out.extend_from_slice(&bytes);
    }
}

fn w_val(out: &mut Vec<u8>, v: &Pv) {
    match v {
        Pv::None => out.push(b'N'),
        Pv::Bool(true) => out.push(0x88),
        Pv::Bool(false) => out.push(0x89),
        Pv::Int(n) => w_int(out, *n),
        Pv::BigInt(bytes) => {
            if bytes.len() < 256 {
                out.push(0x8a);
                out.push(bytes.len() as u8);
            } else {
                out.push(0x8b);
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            }
            out.extend_from_slice(bytes);
        }
        Pv::Float(f) => {
            out.push(b'G');
            out.extend_from_slice(&f.to_be_bytes());
        }
        Pv::Str(s) => {
            out.push(b'X');
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Pv::Bytes(b) => {
            // Protocol 2 has no bytes opcode; CPython writes
            // `_codecs.encode(<latin-1 str>, 'latin1')`.
            out.extend_from_slice(b"c_codecs\nencode\n");
            let latin: String = b.iter().map(|&c| c as char).collect();
            w_val(out, &Pv::Str(latin));
            w_val(out, &Pv::str("latin1"));
            out.push(0x86); // TUPLE2
            out.push(b'R');
        }
        Pv::Tuple(items) => match items.len() {
            0 => out.push(b')'),
            1..=3 => {
                for i in items {
                    w_val(out, i);
                }
                out.push([0x85, 0x86, 0x87][items.len() - 1]);
            }
            _ => {
                out.push(b'(');
                for i in items {
                    w_val(out, i);
                }
                out.push(b't');
            }
        },
        Pv::List(items) => {
            out.push(b']');
            if !items.is_empty() {
                out.push(b'(');
                for i in items {
                    w_val(out, i);
                }
                out.push(b'e');
            }
        }
        Pv::Dict(items) => {
            out.push(b'}');
            if !items.is_empty() {
                out.push(b'(');
                for (k, v) in items {
                    w_val(out, k);
                    w_val(out, v);
                }
                out.push(b'u');
            }
        }
        Pv::Set(items) => {
            // set(list) — `builtins.set` reduced over a list.
            out.extend_from_slice(b"c__builtin__\nset\n");
            w_val(out, &Pv::List(items.clone()));
            out.push(0x85);
            out.push(b'R');
        }
        Pv::Instance { module, name, args } => {
            out.push(b'c');
            out.extend_from_slice(module.as_bytes());
            out.push(b'\n');
            out.extend_from_slice(name.as_bytes());
            out.push(b'\n');
            w_val(out, &Pv::Tuple(args.clone()));
            out.push(b'R');
        }
    }
}

/// `pickle.dumps(v, protocol=2)`.
pub fn dumps(v: &Pv) -> Vec<u8> {
    let mut out = vec![0x80, 2];
    w_val(&mut out, v);
    out.push(b'.');
    out
}

// --- reader (protocols 0–5, the opcodes arq payloads use) -------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickleError(pub String);

impl std::fmt::Display for PickleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unpickling error: {}", self.0)
    }
}

enum Item {
    Mark,
    V(Pv),
    Global(String, String),
}

fn err<T>(m: &str) -> Result<T, PickleError> {
    Err(PickleError(m.to_string()))
}

fn take<'a>(s: &'a [u8], i: &mut usize, n: usize) -> Result<&'a [u8], PickleError> {
    if *i + n > s.len() {
        return err("truncated");
    }
    let out = &s[*i..*i + n];
    *i += n;
    Ok(out)
}

fn line<'a>(s: &'a [u8], i: &mut usize) -> Result<&'a [u8], PickleError> {
    let start = *i;
    while *i < s.len() && s[*i] != b'\n' {
        *i += 1;
    }
    if *i >= s.len() {
        return err("truncated line");
    }
    let out = &s[start..*i];
    *i += 1;
    Ok(out)
}

fn long_from_le(bytes: &[u8]) -> Pv {
    if bytes.is_empty() {
        return Pv::Int(0);
    }
    if bytes.len() <= 8 {
        let neg = bytes[bytes.len() - 1] & 0x80 != 0;
        let mut buf = if neg { [0xffu8; 8] } else { [0u8; 8] };
        buf[..bytes.len()].copy_from_slice(bytes);
        return Pv::Int(i64::from_le_bytes(buf));
    }
    Pv::BigInt(bytes.to_vec())
}

fn pop_mark(stack: &mut Vec<Item>) -> Result<Vec<Pv>, PickleError> {
    let mut items = Vec::new();
    loop {
        match stack.pop() {
            Some(Item::Mark) => break,
            Some(Item::V(v)) => items.push(v),
            Some(Item::Global(..)) => return err("bare global in container"),
            None => return err("mark not found"),
        }
    }
    items.reverse();
    Ok(items)
}

fn pop_v(stack: &mut Vec<Item>) -> Result<Pv, PickleError> {
    match stack.pop() {
        Some(Item::V(v)) => Ok(v),
        _ => err("stack underflow"),
    }
}

/// `pickle.loads(data)`.
pub fn loads(s: &[u8]) -> Result<Pv, PickleError> {
    let mut stack: Vec<Item> = Vec::new();
    let mut memo: std::collections::HashMap<u32, Pv> = std::collections::HashMap::new();
    let mut i = 0usize;
    loop {
        let op = *take(s, &mut i, 1)?
            .first()
            .ok_or_else(|| PickleError("eof".into()))?;
        match op {
            0x80 => {
                take(s, &mut i, 1)?;
            }
            0x95 => {
                take(s, &mut i, 8)?;
            } // FRAME
            b'.' => {
                return pop_v(&mut stack);
            }
            b'(' => stack.push(Item::Mark),
            b'N' => stack.push(Item::V(Pv::None)),
            0x88 => stack.push(Item::V(Pv::Bool(true))),
            0x89 => stack.push(Item::V(Pv::Bool(false))),
            b'K' => {
                let b = take(s, &mut i, 1)?;
                stack.push(Item::V(Pv::Int(b[0] as i64)));
            }
            b'M' => {
                let b = take(s, &mut i, 2)?;
                stack.push(Item::V(Pv::Int(u16::from_le_bytes([b[0], b[1]]) as i64)));
            }
            b'J' => {
                let b = take(s, &mut i, 4)?;
                stack.push(Item::V(Pv::Int(
                    i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
                )));
            }
            0x8a => {
                let n = take(s, &mut i, 1)?[0] as usize;
                let b = take(s, &mut i, n)?;
                stack.push(Item::V(long_from_le(b)));
            }
            0x8b => {
                let b = take(s, &mut i, 4)?;
                let n = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
                let b = take(s, &mut i, n)?;
                stack.push(Item::V(long_from_le(b)));
            }
            b'I' => {
                let l =
                    std::str::from_utf8(line(s, &mut i)?).map_err(|_| PickleError("INT".into()))?;
                let v = match l {
                    "00" => Pv::Bool(false),
                    "01" => Pv::Bool(true),
                    _ => Pv::Int(l.trim().parse().map_err(|_| PickleError("INT".into()))?),
                };
                stack.push(Item::V(v));
            }
            b'G' => {
                let b = take(s, &mut i, 8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                stack.push(Item::V(Pv::Float(f64::from_be_bytes(a))));
            }
            b'X' | 0x8c | 0x8d => {
                let n = match op {
                    0x8c => take(s, &mut i, 1)?[0] as usize,
                    b'X' => {
                        let b = take(s, &mut i, 4)?;
                        u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
                    }
                    _ => {
                        let b = take(s, &mut i, 8)?;
                        let mut a = [0u8; 8];
                        a.copy_from_slice(b);
                        u64::from_le_bytes(a) as usize
                    }
                };
                let b = take(s, &mut i, n)?;
                let st = std::str::from_utf8(b).map_err(|_| PickleError("utf-8".into()))?;
                stack.push(Item::V(Pv::Str(st.to_string())));
            }
            b'C' | b'B' | 0x8e | 0x96 => {
                let n = match op {
                    b'C' => take(s, &mut i, 1)?[0] as usize,
                    b'B' => {
                        let b = take(s, &mut i, 4)?;
                        u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
                    }
                    _ => {
                        let b = take(s, &mut i, 8)?;
                        let mut a = [0u8; 8];
                        a.copy_from_slice(b);
                        u64::from_le_bytes(a) as usize
                    }
                };
                let b = take(s, &mut i, n)?;
                stack.push(Item::V(Pv::Bytes(b.to_vec())));
            }
            b')' => stack.push(Item::V(Pv::Tuple(Vec::new()))),
            b't' => {
                let items = pop_mark(&mut stack)?;
                stack.push(Item::V(Pv::Tuple(items)));
            }
            0x85..=0x87 => {
                let n = (op - 0x84) as usize;
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(pop_v(&mut stack)?);
                }
                items.reverse();
                stack.push(Item::V(Pv::Tuple(items)));
            }
            b']' => stack.push(Item::V(Pv::List(Vec::new()))),
            b'l' => {
                let items = pop_mark(&mut stack)?;
                stack.push(Item::V(Pv::List(items)));
            }
            b'a' => {
                let v = pop_v(&mut stack)?;
                match stack.last_mut() {
                    Some(Item::V(Pv::List(l))) => l.push(v),
                    _ => return err("APPEND target"),
                }
            }
            b'e' => {
                let items = pop_mark(&mut stack)?;
                match stack.last_mut() {
                    Some(Item::V(Pv::List(l))) => l.extend(items),
                    _ => return err("APPENDS target"),
                }
            }
            b'}' => stack.push(Item::V(Pv::Dict(Vec::new()))),
            b'd' => {
                let items = pop_mark(&mut stack)?;
                let mut d = Vec::new();
                let mut it = items.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    d.push((k, v));
                }
                stack.push(Item::V(Pv::Dict(d)));
            }
            b's' => {
                let v = pop_v(&mut stack)?;
                let k = pop_v(&mut stack)?;
                match stack.last_mut() {
                    Some(Item::V(Pv::Dict(d))) => dict_set(d, k, v),
                    _ => return err("SETITEM target"),
                }
            }
            b'u' => {
                let items = pop_mark(&mut stack)?;
                match stack.last_mut() {
                    Some(Item::V(Pv::Dict(d))) => {
                        let mut it = items.into_iter();
                        while let (Some(k), Some(v)) = (it.next(), it.next()) {
                            dict_set(d, k, v);
                        }
                    }
                    _ => return err("SETITEMS target"),
                }
            }
            0x8f => stack.push(Item::V(Pv::Set(Vec::new()))),
            0x90 => {
                let items = pop_mark(&mut stack)?;
                match stack.last_mut() {
                    Some(Item::V(Pv::Set(st))) => st.extend(items),
                    _ => return err("ADDITEMS target"),
                }
            }
            0x91 => {
                let items = pop_mark(&mut stack)?;
                stack.push(Item::V(Pv::Set(items)));
            }
            0x94 => {
                // MEMOIZE
                let idx = memo.len() as u32;
                match stack.last() {
                    Some(Item::V(v)) => {
                        memo.insert(idx, v.clone());
                    }
                    _ => return err("MEMOIZE target"),
                }
            }
            b'q' | b'r' => {
                let idx = if op == b'q' {
                    take(s, &mut i, 1)?[0] as u32
                } else {
                    let b = take(s, &mut i, 4)?;
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                };
                if let Some(Item::V(v)) = stack.last() {
                    memo.insert(idx, v.clone());
                }
            }
            b'h' | b'j' => {
                let idx = if op == b'h' {
                    take(s, &mut i, 1)?[0] as u32
                } else {
                    let b = take(s, &mut i, 4)?;
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                };
                let v = memo
                    .get(&idx)
                    .cloned()
                    .ok_or_else(|| PickleError("memo miss".into()))?;
                stack.push(Item::V(v));
            }
            b'c' => {
                let m = String::from_utf8_lossy(line(s, &mut i)?).to_string();
                let n = String::from_utf8_lossy(line(s, &mut i)?).to_string();
                stack.push(Item::Global(m, n));
            }
            0x93 => {
                let n = pop_v(&mut stack)?;
                let m = pop_v(&mut stack)?;
                match (m, n) {
                    (Pv::Str(m), Pv::Str(n)) => stack.push(Item::Global(m, n)),
                    _ => return err("STACK_GLOBAL"),
                }
            }
            b'R' => {
                let args = pop_v(&mut stack)?;
                let Some(Item::Global(m, n)) = stack.pop() else {
                    return err("REDUCE target");
                };
                let Pv::Tuple(args) = args else {
                    return err("REDUCE args");
                };
                let v = match (m.as_str(), n.as_str(), args.as_slice()) {
                    ("_codecs", "encode", [Pv::Str(s), _]) => {
                        Pv::Bytes(s.chars().map(|c| c as u32 as u8).collect())
                    }
                    ("builtins" | "__builtin__", "set" | "frozenset", [Pv::List(l)]) => {
                        Pv::Set(l.clone())
                    }
                    ("builtins" | "__builtin__", "bytearray", [Pv::Bytes(b)]) => {
                        Pv::Bytes(b.clone())
                    }
                    _ => Pv::Instance {
                        module: m,
                        name: n,
                        args,
                    },
                };
                stack.push(Item::V(v));
            }
            _ => return Err(PickleError(format!("unsupported opcode 0x{op:02x}"))),
        }
    }
}

fn dict_set(d: &mut Vec<(Pv, Pv)>, k: Pv, v: Pv) {
    if let Some(slot) = d.iter_mut().find(|(kk, _)| *kk == k) {
        slot.1 = v;
    } else {
        d.push((k, v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `pickle.dumps({'t': None, 'f': 'task-due-soon', 'a': (), 'k': {},
    /// 'et': 1764806400123})` with CPython 3.12 (protocol 4, framed,
    /// memoized) — what a Python arq worker enqueues for a cron.
    #[test]
    fn reads_cpython_protocol_4_job() {
        let data: &[u8] = b"\x80\x04\x956\x00\x00\x00\x00\x00\x00\x00}\x94(\x8c\x01t\x94N\x8c\x01f\x94\x8c\x0dtask-due-soon\x94\x8c\x01a\x94)\x8c\x01k\x94}\x94\x8c\x02et\x94\x8a\x06{\x98\xa8\xe6\x9a\x01u.";
        let v = loads(data).unwrap();
        assert_eq!(v.get("f").and_then(Pv::as_str), Some("task-due-soon"));
        assert_eq!(v.get("t"), Some(&Pv::None));
        assert_eq!(v.get("a"), Some(&Pv::Tuple(vec![])));
        assert_eq!(v.get("et").and_then(Pv::as_i64), Some(1_764_806_400_123));
    }

    #[test]
    fn round_trips_protocol_2_and_the_rust_bridge() {
        let job = crate::jobs::serialize_job(
            "telegram_import_channel",
            &[],
            &[("channel", "c".into()), ("limit", 50_i64.into())],
            1_764_806_400_123,
        );
        let v = loads(&job).unwrap();
        assert_eq!(
            v.get("f").and_then(Pv::as_str),
            Some("telegram_import_channel")
        );
        assert_eq!(
            v.get("k"),
            Some(&Pv::Dict(vec![
                (Pv::str("channel"), Pv::str("c")),
                (Pv::str("limit"), Pv::Int(50)),
            ]))
        );
        let value = Pv::Dict(vec![
            (Pv::str("s"), Pv::Bool(false)),
            (Pv::str("n"), Pv::Int(-70_000)),
            (Pv::str("big"), Pv::Int(1 << 40)),
            (Pv::str("f"), Pv::Float(1.5)),
            (Pv::str("l"), Pv::List(vec![Pv::Int(1), Pv::None])),
            (Pv::str("b"), Pv::Bytes(vec![0, 255, 10])),
        ]);
        assert_eq!(loads(&dumps(&value)).unwrap(), value);
        let exc = Pv::Instance {
            module: "arq.jobs".into(),
            name: "JobExecutionFailed".into(),
            args: vec![Pv::str("job expired")],
        };
        assert_eq!(loads(&dumps(&exc)).unwrap(), exc);
    }
}
