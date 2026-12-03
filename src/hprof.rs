use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};

#[derive(Clone)]
pub struct ArrayObj {
    pub id: u64,
    pub len: usize,
    pub values: Vec<String>,
}

fn take_u1(b: &[u8], p: &mut usize) -> Option<u8> {
    let v = *b.get(*p)?;
    *p += 1;
    Some(v)
}
fn take_u4(b: &[u8], p: &mut usize) -> Option<u32> {
    let v = u32::from_be_bytes([*b.get(*p)?, *b.get(*p + 1)?, *b.get(*p + 2)?, *b.get(*p + 3)?]);
    *p += 4;
    Some(v)
}
fn take_id(b: &[u8], p: &mut usize, id_size: usize) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..id_size {
        v = (v << 8) | *b.get(*p + i)? as u64;
    }
    *p += id_size;
    Some(v)
}

fn type_name(t: u8) -> &'static str {
    match t {
        2 => "object", 4 => "boolean", 5 => "char", 6 => "float", 7 => "double",
        8 => "byte", 9 => "short", 10 => "int", 11 => "long", _ => "unknown",
    }
}

fn elem_size(t: u8, id_size: usize) -> usize {
    match t {
        2 => id_size, 4 | 8 => 1, 5 | 9 => 2, 6 | 10 => 4, 7 | 11 => 8, _ => 1,
    }
}

fn format_values(data: &[u8], t: u8, id_size: usize, count: usize, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let es = elem_size(t, id_size);
    let n = count.min(limit);
    for i in 0..n {
        let p = i * es;
        if p + es > data.len() { break; }
        let s = match t {
            4 => (data[p] != 0).to_string(),
            8 => (data[p] as i8).to_string(),
            5 => i16::from_be_bytes([data[p], data[p + 1]]).to_string(),
            9 => i16::from_be_bytes([data[p], data[p + 1]]).to_string(),
            6 => f32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]).to_string(),
            10 => i32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]).to_string(),
            7 => f64::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3],
                                     data[p + 4], data[p + 5], data[p + 6], data[p + 7]]).to_string(),
            11 => i64::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3],
                                      data[p + 4], data[p + 5], data[p + 6], data[p + 7]]).to_string(),
            _ => format!("{:02x}", data[p]),
        };
        out.push(s);
    }
    out
}

/// 扫描 hprof，找出指定类型的原始类型数组。target_type: 10=int,8=byte 等
pub fn scan_primitive_arrays(path: &str, target_type: u8, max_objects: usize, value_limit: usize) -> Result<Vec<ArrayObj>, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut header = vec![0u8; 64];
    let n = f.read(&mut header).map_err(|e| e.to_string())?;
    let nul = header.iter().position(|&c| c == 0).unwrap_or(n);
    let id_size = if n > nul + 4 {
        u32::from_be_bytes([header[nul + 1], header[nul + 2], header[nul + 3], header[nul + 4]]) as usize
    } else { 8 };
    f.seek(SeekFrom::Start((nul + 1 + 4 + 8) as u64)).map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(f);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    loop {
        let mut tag = [0u8; 1];
        if reader.read_exact(&mut tag).is_err() { break; }
        let mut th = [0u8; 8];
        if reader.read_exact(&mut th).is_err() { break; }
        let len = u32::from_be_bytes([th[4], th[5], th[6], th[7]]) as usize;
        if len == 0 || len > 512 * 1024 * 1024 { break; }
        buf.resize(len, 0);
        if reader.read_exact(&mut buf).is_err() { break; }
        if tag[0] != 0x0c && tag[0] != 0x1c { continue; }
        for i in 0..buf.len().saturating_sub(1) {
            if buf[i] != 0x23 { continue; }
            let mut p = i + 1;
            let id = match take_id(&buf, &mut p, id_size) { Some(v) => v, None => continue };
            let _stack = match take_u4(&buf, &mut p) { Some(v) => v, None => continue };
            let count = match take_u4(&buf, &mut p) { Some(v) => v as usize, None => continue };
            let t = match take_u1(&buf, &mut p) { Some(v) => v, None => continue };
            if t != target_type || count == 0 || count > 50_000_000 { continue; }
            let es = elem_size(t, id_size);
            let need = count.saturating_mul(es);
            if p + need > buf.len() { continue; }
            let vals = format_values(&buf[p..], t, id_size, count, value_limit);
            if out.iter().any(|a: &ArrayObj| a.id == id) { continue; }
            out.push(ArrayObj { id, len: count, values: vals });
            if out.len() >= max_objects { return Ok(out); }
        }
    }
    Ok(out)
}

pub fn type_code(name: &str) -> Option<u8> {
    let n = name.trim().replace("[]", "");
    let m: HashMap<&str, u8> = [
        ("boolean", 4), ("char", 5), ("float", 6), ("double", 7),
        ("byte", 8), ("short", 9), ("int", 10), ("long", 11),
    ].into_iter().collect();
    m.get(n.as_str()).copied()
}

pub fn type_label(t: u8) -> &'static str { type_name(t) }
