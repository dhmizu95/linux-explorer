//! Ren'Py `.rpa` archives (2.0, 3.0, 3.2): a text header pointing at a
//! zlib-compressed Python pickle that maps names to `(offset, length, prefix)`.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path};
use std::rc::Rc;

/// Upper bound on the decompressed index, so a hostile file can't exhaust memory.
const MAX_INDEX: u64 = 64 << 20;

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("Invalid RPA archive: {m}"))
}

pub(crate) fn extract(archive: &Path, dest: &Path) -> io::Result<()> {
    let mut f = BufReader::new(File::open(archive)?);
    let mut head = Vec::new();
    f.by_ref().take(256).read_until(b'\n', &mut head)?;
    let head = String::from_utf8_lossy(&head).into_owned();
    let words: Vec<&str> = head.split_whitespace().collect();
    let key_at = match words.first() {
        Some(&"RPA-2.0") => words.len(),
        Some(&"RPA-3.0") => 2,
        Some(&"RPA-3.2") => 3,
        _ => return Err(bad("unsupported version")),
    };
    let hex = |s: &str| i64::from_str_radix(s, 16).map_err(|_| bad("header"));
    let index_at = hex(words.get(1).ok_or_else(|| bad("header"))?)?;
    let mut key = 0;
    for w in words.iter().skip(key_at) {
        key ^= hex(w)?;
    }
    f.seek(SeekFrom::Start(index_at as u64))?;
    let mut index = Vec::new();
    flate2::read::ZlibDecoder::new(&mut f).take(MAX_INDEX).read_to_end(&mut index)?;

    let Val::Dict(files) = unpickle(&index)? else { return Err(bad("index")) };
    for (name, segments) in files {
        let name = match &name {
            Val::Str(s) => s.to_string(),
            Val::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
            _ => return Err(bad("file name")),
        };
        let rel = Path::new(&name);
        if name.is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(bad(&format!("unsafe path {name:?}")));
        }
        let Val::List(segments) = segments else { return Err(bad("index entry")) };
        let path = dest.join(rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut out = File::create(&path)?;
        for seg in segments {
            let Val::Tuple(seg) = seg else { return Err(bad("index entry")) };
            let (Some(Val::Int(off)), Some(Val::Int(len))) = (seg.first(), seg.get(1)) else {
                return Err(bad("index entry"));
            };
            let prefix = match seg.get(2) {
                Some(Val::Bytes(b)) => b.to_vec(),
                Some(Val::Str(s)) => latin1(s)?,
                _ => Vec::new(),
            };
            let offset = u64::try_from(off ^ key).map_err(|_| bad("offset"))?;
            let len = u64::try_from(len ^ key).ok().and_then(|l| l.checked_sub(prefix.len() as u64)).ok_or_else(|| bad("length"))?;
            out.write_all(&prefix)?;
            f.seek(SeekFrom::Start(offset))?;
            if io::copy(&mut f.by_ref().take(len), &mut out)? != len {
                return Err(bad(&format!("{name} is truncated")));
            }
        }
    }
    Ok(())
}

fn latin1(s: &str) -> io::Result<Vec<u8>> {
    s.chars().map(|c| u8::try_from(u32::from(c)).map_err(|_| bad("prefix"))).collect()
}

#[derive(Clone)]
enum Val {
    Mark,
    None,
    /// A Python callable; only ever `bytes` or `_codecs.encode`, never run.
    Global,
    Int(i64),
    Str(Rc<str>),
    Bytes(Rc<[u8]>),
    Tuple(Vec<Val>),
    List(Vec<Val>),
    Dict(Vec<(Val, Val)>),
}

impl Val {
    /// Containers may only hold lower ranks, which bounds nesting depth.
    fn rank(&self) -> u8 {
        match self {
            Val::Tuple(_) => 1,
            Val::List(_) => 2,
            Val::Dict(_) => 3,
            Val::Mark => u8::MAX,
            _ => 0,
        }
    }
}

/// Reads just the pickle opcodes an RPA index uses. Nothing is ever executed;
/// any other opcode is an error.
fn unpickle(data: &[u8]) -> io::Result<Val> {
    let mut r = data;
    let mut st: Vec<Val> = Vec::new();
    let mut memo: Vec<Val> = Vec::new();
    loop {
        match int(&mut r, 1)? as u8 {
            0x80 => drop(bytes(&mut r, 1)?), // PROTO
            0x95 => drop(bytes(&mut r, 8)?), // FRAME
            b'.' => return pop(&mut st),
            b'(' => st.push(Val::Mark),
            b'N' => st.push(Val::None),
            b'}' => st.push(Val::Dict(Vec::new())),
            b']' => st.push(Val::List(Vec::new())),
            b')' => st.push(Val::Tuple(Vec::new())),
            b'K' => st.push(Val::Int(int(&mut r, 1)? as i64)),
            b'M' => st.push(Val::Int(int(&mut r, 2)? as i64)),
            b'J' => st.push(Val::Int(i64::from(int(&mut r, 4)? as u32 as i32))),
            0x8a => {
                // LONG1: little-endian two's complement
                let n = int(&mut r, 1)?;
                let b = bytes(&mut r, n)?;
                if b.len() > 8 {
                    return Err(bad("number too large"));
                }
                let mut buf = [if b.last().is_some_and(|x| x & 0x80 != 0) { 0xff } else { 0 }; 8];
                buf[..b.len()].copy_from_slice(b);
                st.push(Val::Int(i64::from_le_bytes(buf)));
            }
            op @ (b'X' | 0x8c) => {
                let n = int(&mut r, if op == b'X' { 4 } else { 1 })?;
                st.push(Val::Str(String::from_utf8_lossy(bytes(&mut r, n)?).into()));
            }
            op @ (b'U' | b'C' | b'T' | b'B') => {
                let n = int(&mut r, if matches!(op, b'U' | b'C') { 1 } else { 4 })?;
                st.push(Val::Bytes(bytes(&mut r, n)?.into()));
            }
            b'c' => {
                for _ in 0..2 {
                    let n = r.iter().position(|b| *b == b'\n').ok_or_else(|| bad("index"))?;
                    r = &r[n + 1..];
                }
                st.push(Val::Global);
            }
            0x93 => {
                // STACK_GLOBAL
                pop(&mut st)?;
                pop(&mut st)?;
                st.push(Val::Global);
            }
            b'R' => {
                // Python 3 writes bytes in protocol 2 as encode(text, "latin1") or bytes().
                let (Val::Tuple(args), Val::Global) = (pop(&mut st)?, pop(&mut st)?) else { return Err(bad("index")) };
                let b = match args.first() {
                    None => Vec::new(),
                    Some(Val::Str(s)) => latin1(s)?,
                    _ => return Err(bad("index")),
                };
                st.push(Val::Bytes(b.into()));
            }
            op @ (0x85..=0x87) => {
                let at = st.len().checked_sub(usize::from(op - 0x84)).ok_or_else(|| bad("index"))?;
                let items = st.split_off(at);
                st.push(tuple(items)?);
            }
            b't' => {
                let items = to_mark(&mut st)?;
                st.push(tuple(items)?);
            }
            op @ (b'a' | b'e') => {
                let items = if op == b'a' { vec![pop(&mut st)?] } else { to_mark(&mut st)? };
                match st.last_mut() {
                    Some(Val::List(l)) if items.iter().all(|v| v.rank() < 2) => l.extend(items),
                    _ => return Err(bad("index")),
                }
            }
            op @ (b's' | b'u') => {
                let mut items = if op == b's' {
                    let v = pop(&mut st)?;
                    vec![pop(&mut st)?, v]
                } else {
                    to_mark(&mut st)?
                }
                .into_iter();
                let Some(Val::Dict(d)) = st.last_mut() else { return Err(bad("index")) };
                while let (Some(k), Some(v)) = (items.next(), items.next()) {
                    if k.rank() > 2 || v.rank() > 2 {
                        return Err(bad("index"));
                    }
                    d.push((k, v));
                }
            }
            op @ (b'q' | b'r' | 0x94) => {
                // BINPUT, LONG_BINPUT, MEMOIZE: picklers number the memo sequentially.
                let n = match op {
                    b'q' => int(&mut r, 1)?,
                    b'r' => int(&mut r, 4)?,
                    _ => memo.len(),
                };
                if n != memo.len() {
                    return Err(bad("index"));
                }
                // Containers are mutable and never shared in an index; Mark makes a lookup fail.
                let v = st.last().ok_or_else(|| bad("index"))?;
                memo.push(if v.rank() == 0 { v.clone() } else { Val::Mark });
            }
            op @ (b'h' | b'j') => {
                let n = int(&mut r, if op == b'h' { 1 } else { 4 })?;
                match memo.get(n) {
                    Some(v) if v.rank() == 0 => st.push(v.clone()),
                    _ => return Err(bad("index")),
                }
            }
            op => return Err(bad(&format!("unexpected index opcode {op:#x}"))),
        }
    }
}

fn bytes<'a>(r: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    let (a, b) = r.split_at_checked(n).ok_or_else(|| bad("index is truncated"))?;
    *r = b;
    Ok(a)
}

fn int(r: &mut &[u8], n: usize) -> io::Result<usize> {
    Ok(bytes(r, n)?.iter().rev().fold(0, |a, b| (a << 8) | usize::from(*b)))
}

fn pop(st: &mut Vec<Val>) -> io::Result<Val> {
    st.pop().ok_or_else(|| bad("index"))
}

fn to_mark(st: &mut Vec<Val>) -> io::Result<Vec<Val>> {
    let at = st.iter().rposition(|v| matches!(v, Val::Mark)).ok_or_else(|| bad("index"))?;
    let items = st.split_off(at + 1);
    st.pop();
    Ok(items)
}

fn tuple(items: Vec<Val>) -> io::Result<Val> {
    if items.iter().any(|v| v.rank() > 0) {
        return Err(bad("index"));
    }
    Ok(Val::Tuple(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Written by CPython: pickle.dumps({"game/a.txt": [(34^K, 5^K, b"")],
    // "b.txt": [(39^K, 4^K, b"w\xf6")]}, protocol) with K = 0xDEADBEEF.
    const PROTO2: &[u8] = b"\x80\x02}q\x00(X\x0a\x00\x00\x00game/a.txtq\x01]q\x02\x8a\x05\xcd\xbe\xad\xde\x00\x8a\x05\xea\xbe\xad\xde\x00c__builtin__\x0abytes\x0aq\x03)Rq\x04\x87q\x05aX\x05\x00\x00\x00b.txtq\x06]q\x07\x8a\x05\xc8\xbe\xad\xde\x00\x8a\x05\xeb\xbe\xad\xde\x00c_codecs\x0aencode\x0aq\x08X\x03\x00\x00\x00w\xc3\xb6q\x09X\x06\x00\x00\x00latin1q\x0a\x86q\x0bRq\x0c\x87q\x0dau.";
    const PROTO5: &[u8] = b"\x80\x05\x95H\x00\x00\x00\x00\x00\x00\x00}\x94(\x8c\x0agame/a.txt\x94]\x94\x8a\x05\xcd\xbe\xad\xde\x00\x8a\x05\xea\xbe\xad\xde\x00C\x00\x94\x87\x94a\x8c\x05b.txt\x94]\x94\x8a\x05\xc8\xbe\xad\xde\x00\x8a\x05\xeb\xbe\xad\xde\x00C\x02w\xf6\x94\x87\x94au.";

    fn write(p: &Path, pickle: &[u8]) {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(pickle).unwrap();
        let mut out = format!("RPA-3.0 {:016x} {:08x}\n", 41, 0xDEAD_BEEFu32).into_bytes();
        out.extend(b"hellord");
        out.extend(z.finish().unwrap());
        fs::write(p, out).unwrap();
    }

    #[test]
    fn extracts_files_written_by_python() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("x.rpa");
        for (i, pickle) in [PROTO2, PROTO5].into_iter().enumerate() {
            write(&a, pickle);
            let out = t.path().join(i.to_string());
            crate::archive::extract(&a, &out).unwrap();
            assert_eq!(fs::read(out.join("game/a.txt")).unwrap(), b"hello");
            assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"w\xf6rd");
        }
    }

    #[test]
    fn rejects_escaping_paths_and_damage() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("x.rpa");
        let at = PROTO2.windows(10).position(|w| w == b"game/a.txt").unwrap();
        let mut evil = PROTO2.to_vec();
        evil[at..at + 10].copy_from_slice(b"../evil.tx");
        write(&a, &evil);
        assert!(extract(&a, &t.path().join("out")).is_err());
        assert!(!t.path().join("evil.tx").exists());
        // Every truncation of the index is an error, never a panic.
        for n in 0..PROTO2.len() {
            assert!(unpickle(&PROTO2[..n]).is_err());
        }
    }
}
