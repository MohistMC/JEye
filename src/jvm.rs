use std::process::Command;
use std::collections::HashMap;

#[derive(Clone)]
pub struct Proc {
    pub pid: String,
    pub name: String,
    pub xmx: String,
    pub args: String,
}

pub struct Sample {
    pub heap_used: f64, pub heap_cap: f64,
    pub old_used: f64, pub old_cap: f64,
    pub meta_used: f64, pub meta_cap: f64,
    pub ygc: u64, pub fgc: u64, pub ygct: f64, pub fgct: f64, pub gct: f64,
}

#[derive(Clone)]
pub struct ThreadInfo {
    pub name: String,
    pub state: String,
    pub cpu_ms: f64,
    pub top: String,
    pub nid: String,
}

fn run(args: &[&str]) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new(args[0]);
        c.args(&args[1..]);
        c.creation_flags(0x08000000);
        match c.output() {
            Ok(o) => {
                let mut bytes = o.stdout;
                if bytes.is_empty() { bytes = o.stderr; }
                decode(&bytes)
            }
            Err(_) => String::new(),
        }
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new(args[0]);
        c.args(&args[1..]);
        match c.output() {
            Ok(o) => decode(&o.stdout),
            Err(_) => String::new(),
        }
    }
}

fn decode(bytes: &[u8]) -> String {
    for enc in ["utf-8", "gbk"] {
        if let Ok(s) = decode_to_string(bytes, enc) { return s; }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
fn decode_to_string(bytes: &[u8], enc: &str) -> Result<String, ()> {
    use encoding_rs::Encoding;
    if let Some(e) = Encoding::for_label(enc.as_bytes()) {
        let (s, _, had) = e.decode(bytes);
        if had { return Err(()); }
        return Ok(s.into_owned());
    }
    Err(())
}

#[cfg(not(windows))]
fn decode_to_string(bytes: &[u8], enc: &str) -> Result<String, ()> {
    String::from_utf8(bytes.to_vec()).map_err(|_| ())
}

fn has_jstat(dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    std::path::Path::new(&format!("{}/jstat.exe", dir)).exists()
        || std::path::Path::new(&format!("{}/jstat", dir)).exists()
}

/// JDK 安装根目录候选，覆盖各发行版与常见安装位置
fn jdk_roots() -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    if let Ok(jh) = std::env::var("JAVA_HOME") {
        roots.push(jh.clone());
        if let Some(parent) = std::path::Path::new(&jh).parent() {
            roots.push(parent.to_string_lossy().into_owned());
        }
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Ok(pf) = std::env::var(var) {
            for sub in [
                "Java",
                "Eclipse Adoptium",
                "Microsoft",
                "Amazon Corretto",
                "Zulu",
                "BellSoft",
                "Semeru",
                "GraalVM",
                "Azul",
                "JetBrains",
                "OpenJDK",
                "jdk",
            ] {
                roots.push(format!("{}/{}", pf, sub));
            }
        }
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        roots.push(format!("{}/.jdks", up));
        roots.push(format!("{}/.gradle/jdks", up));
        roots.push(format!("{}/scoop/apps", up));
        roots.push(format!("{}/.sdkman/candidates/java", up));
    }
    roots
}

/// 找一个可用的 JDK bin 目录（内含 jstat）。
/// 顺序：JAVA_HOME -> PATH -> 各发行版安装目录（含一层子目录）
pub fn find_jdk_bin() -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(jh) = std::env::var("JAVA_HOME") {
        candidates.push(format!("{}/bin", jh));
    }
    if let Ok(path) = std::env::var("PATH") {
        for p in std::env::split_paths(&path) {
            candidates.push(p.to_string_lossy().into_owned());
        }
    }
    for c in candidates {
        if has_jstat(&c) {
            return Some(c);
        }
    }
    for root in jdk_roots() {
        if has_jstat(&root) {
            return Some(root);
        }
        let entries = match std::fs::read_dir(&root) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for e in entries.flatten() {
            let dir = e.path();
            if !dir.is_dir() {
                continue;
            }
            let bin_s = dir.join("bin").to_string_lossy().into_owned();
            if has_jstat(&bin_s) {
                return Some(bin_s);
            }
            // JetBrains Runtime: <root>/<IDE>/jbr/bin
            let jbr_s = dir.join("jbr").join("bin").to_string_lossy().into_owned();
            if has_jstat(&jbr_s) {
                return Some(jbr_s);
            }
        }
    }
    None
}

fn exe(bin: &str, name: &str) -> String {
    #[cfg(windows)]
    { format!("{}/{}.exe", bin, name) }
    #[cfg(not(windows))]
    { format!("{}/{}", bin, name) }
}

fn arg_value(args: &str, key: &str) -> Option<String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    for i in 0..parts.len() {
        if parts[i] == key && i + 1 < parts.len() {
            return Some(parts[i + 1].to_string());
        }
    }
    None
}

pub fn is_minecraft(name: &str, args: &str) -> bool {
    let n = name.to_lowercase();
    for c in ["net.minecraft.", "cpw.mods.modlauncher", "net.fabricmc.",
              "net.minecraftforge.", "net.neoforged.", "com.mojang.",
              "net.minecraftlauncher"] {
        if n.contains(c) { return true; }
    }
    let a = args.to_lowercase();
    if a.contains("--gamedir") || a.contains("--assetsdir") || a.contains("minecraft.client.jar") {
        return true;
    }
    if a.contains(".minecraft") && (a.contains("versions") || a.contains("natives") || a.contains("libraries")) {
        return true;
    }
    false
}

fn mc_display(name: &str, args: &str) -> String {
    let loader = if name.contains("fabric") { "Fabric" }
        else if name.contains("neoforged") || name.contains("neoforge") { "NeoForge" }
        else if name.contains("forge") || name.contains("modlauncher") { "Forge" }
        else { "客户端" };
    let ver = arg_value(args, "--version")
        .or_else(|| arg_value(args, "--fml.minecraftVersion"));
    match ver {
        Some(v) => format!("MC {} {}", v, loader),
        None => format!("MC {}", loader),
    }
}

fn tokenize_cmd(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() { i += 1; }
        if i >= chars.len() { break; }
        let mut tok = String::new();
        let quote = if chars[i] == '"' { i += 1; Some('"') }
                    else if chars[i] == '\'' { i += 1; Some('\'') } else { None };
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote { if c == q { i += 1; break; } }
            else if c.is_whitespace() { break; }
            tok.push(c);
            i += 1;
        }
        if !tok.is_empty() { out.push(tok); }
    }
    out
}

fn main_class_from_cmdline(cmd: &str) -> (String, String) {
    let toks = tokenize_cmd(cmd);
    let value_flags = ["-cp", "-classpath", "-p", "--module-path", "--add-opens",
                       "--add-exports", "--add-modules", "--patch-module", "--add-reads",
                       "-javaagent", "--limit-modules", "-jar"];
    let mut i = 1;
    while i < toks.len() {
        let t = toks[i].as_str();
        if value_flags.contains(&t) {
            if t == "-jar" && i + 1 < toks.len() {
                let jar = toks[i + 1].clone();
                let short = jar.replace('\\', "/").rsplit('/').next().unwrap_or(&jar).to_string();
                return (short, cmd.to_string());
            }
            i += 2;
            continue;
        }
        if t.starts_with('-') { i += 1; continue; }
        return (toks[i].clone(), cmd.to_string());
    }
    (String::new(), cmd.to_string())
}

pub fn list_processes_ps() -> Vec<Proc> {
    #[cfg(windows)]
    {
        let script = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-CimInstance Win32_Process -Filter \"name='java.exe' or name='javaw.exe'\" | ForEach-Object { \"$($_.ProcessId)`t$($_.CommandLine)\" }";
        let out = run(&["powershell", "-NoProfile", "-NonInteractive", "-Command", script]);
        let mut v = Vec::new();
        for line in out.lines() {
            let line = line.trim_end_matches('\r');
            let (pid, cmd) = match line.split_once('\t') {
                Some((p, c)) => (p.trim().to_string(), c.trim().to_string()),
                None => continue,
            };
            if !pid.chars().all(|c| c.is_ascii_digit()) || cmd.is_empty() { continue; }
            let lower = cmd.to_lowercase();
            let is_mc = lower.contains(".minecraft") || lower.contains("minecraftforge")
                || lower.contains("fabric") || lower.contains("modlauncher")
                || lower.contains("bootstraplauncher") || lower.contains("--gameDir".to_lowercase().as_str());
            let is_jar = lower.contains("-jar ");
            if !is_mc && !is_jar { continue; }
            let (name, args) = main_class_from_cmdline(&cmd);
            if name.is_empty() { continue; }
            let mut xmx = String::new();
            for a in cmd.split_whitespace() {
                if let Some(rest) = a.strip_prefix("-Xmx") {
                    if let Some((num, unit)) = parse_size_token(rest) {
                        xmx = format!("{}M", (num * unit / 1024.0 / 1024.0) as u64);
                    }
                }
            }
            let display = if is_mc && !name.to_lowercase().ends_with(".jar") {
                mc_display(&name, &args)
            } else { name.clone() };
            v.push(Proc { pid, name: display, xmx, args });
        }
        return v;
    }
    #[cfg(not(windows))]
    { let _ = main_class_from_cmdline; Vec::new() }
}

pub fn list_processes(bin: &str) -> Vec<Proc> {
    let ps = list_processes_ps();
    if !ps.is_empty() { return ps; }
    let out = run(&[&exe(bin, "jps"), "-l", "-v"]);
    let mut v = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() || !parts[0].chars().all(|c| c.is_ascii_digit()) { continue; }
        let pid = parts[0].to_string();
        let rest = &parts[1..];
        let (name, args) = if rest.first().map_or(false, |x| x.starts_with('-')) {
            ("<无主类>".to_string(), rest.join(" "))
        } else {
            (rest.first().unwrap_or(&"<未知>").to_string(), rest.iter().skip(1).copied().collect::<Vec<_>>().join(" "))
        };
        let is_jar = name.to_lowercase().ends_with(".jar");
        let is_mc = is_minecraft(&name, &args);
        if !is_jar && !is_mc { continue; }
        let mut xmx = String::new();
        let args_vec: Vec<&str> = args.split_whitespace().collect();
        for a in &args_vec {
            if let Some(rest) = a.strip_prefix("-Xmx") {
                if let Some((num, unit)) = parse_size_token(rest) {
                    xmx = format!("{}M", (num * unit / 1024.0 / 1024.0) as u64);
                }
            }
        }
        let short = if is_mc && !is_jar {
            mc_display(&name, &args)
        } else {
            name.replace('\\', "/").rsplit('/').next().unwrap_or(&name).to_string()
        };
        v.push(Proc { pid, name: short, xmx, args });
    }
    v
}

fn parse_size_token(s: &str) -> Option<(f64, f64)> {
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: f64 = num.parse().ok()?;
    let mult = match unit.to_lowercase().as_str() {
        "k" => 1024.0, "m" => 1024.0 * 1024.0, "g" => 1024.0 * 1024.0 * 1024.0, _ => return None,
    };
    Some((n, mult))
}

fn parse_jstat(text: &str) -> HashMap<String, f64> {
    let lines: Vec<Vec<&str>> = text.lines().filter(|l| !l.trim().is_empty()).map(|l| l.split_whitespace().collect()).collect();
    let mut m = HashMap::new();
    if lines.len() < 2 { return m; }
    let header = &lines[0];
    let data = &lines[lines.len() - 1];
    for (i, k) in header.iter().enumerate() {
        let raw = data.get(i).copied().unwrap_or("-");
        let val: f64 = if raw == "-" { 0.0 } else { raw.parse().unwrap_or(0.0) };
        m.insert((*k).to_string(), val);
    }
    m
}

fn g(bin: &str, pid: &str, extra: &str) -> HashMap<String, f64> {
    parse_jstat(&run(&[&exe(bin, "jstat"), extra, pid]))
}

pub fn sample(bin: &str, pid: &str) -> Result<Sample, String> {
    let u = g(bin, pid, "-gcutil");
    let c = g(bin, pid, "-gccapacity");
    if u.is_empty() { return Err("jstat 无数据，进程可能已退出".into()); }
    let gb = |m: &HashMap<String, f64>, k: &str| *m.get(k).unwrap_or(&0.0);
    let eden_p = gb(&u, "E"); let old_p = gb(&u, "O"); let meta_p = gb(&u, "M");
    let eden_cap = gb(&c, "EC"); let old_cap = gb(&c, "OC"); let meta_cap = gb(&c, "MC");
    Ok(Sample {
        heap_used: (eden_cap * eden_p + old_cap * old_p) / 100.0 / 1024.0,
        heap_cap: (eden_cap + old_cap) / 1024.0,
        old_used: old_cap * old_p / 100.0 / 1024.0,
        old_cap: old_cap / 1024.0,
        meta_used: meta_cap * meta_p / 100.0 / 1024.0,
        meta_cap: meta_cap / 1024.0,
        ygc: gb(&u, "YGC") as u64, fgc: gb(&u, "FGC") as u64,
        ygct: gb(&u, "YGCT"), fgct: gb(&u, "FGCT"), gct: gb(&u, "GCT"),
    })
}

pub fn jcmd(bin: &str, pid: &str, cmd: &str, arg: Option<&str>) -> String {
    let mut a = vec![exe(bin, "jcmd"), pid.to_string(), cmd.to_string()];
    if let Some(x) = arg { a.push(x.to_string()); }
    let refs: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
    run(&refs)
}

#[derive(Clone)]
pub struct ClassRow { pub instances: u64, pub bytes: u64, pub name: String }

pub fn class_histogram(bin: &str, pid: &str) -> Vec<ClassRow> {
    let out = jcmd(bin, pid, "GC.class_histogram", None);
    let mut v = Vec::new();
    for line in out.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 4 || !p[0].ends_with(':') { continue; }
        if let (Ok(inst), Ok(bytes)) = (p[1].parse(), p[2].parse()) {
            v.push(ClassRow { instances: inst, bytes, name: p[3..].join(" ") });
        }
    }
    v
}

#[derive(Clone)]
pub struct Hot { pub name: String, pub bytes: f64, pub count: u64 }

fn parse_size(s: &str) -> f64 {
    let s = s.trim();
    let num_part: String = s.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let unit: String = s[num_part.len()..].trim().chars().take(2).collect();
    let n: f64 = num_part.parse().unwrap_or(0.0);
    match unit.to_lowercase().as_str() {
        "gb" => n * 1024.0 * 1024.0 * 1024.0,
        "mb" => n * 1024.0 * 1024.0,
        "kb" => n * 1024.0,
        _ => n,
    }
}

pub fn alloc_hotspots(bin: &str, path: &str) -> Vec<Hot> {
    let out = run(&[&exe(bin, "jfr"), "print", "--events", "ObjectAllocationSample", "--stack-depth", "12", path]);
    let mut map: HashMap<String, Hot> = HashMap::new();
    let mut cur: Option<(String, f64)> = None;
    let mut in_stack = false;
    for line in out.lines() {
        if line.contains("jdk.ObjectAllocationSample {") {
            if let Some((n, b)) = cur.take() { add_hot(&mut map, n, b); }
            cur = Some((String::new(), 0.0));
            in_stack = false;
            continue;
        }
        if let Some((ref mut name, ref mut bytes)) = cur {
            if line.contains("weight") && *bytes == 0.0 {
                *bytes = parse_size(line.split_once('=').map(|x| x.1).unwrap_or("0"));
            }
            if line.contains("stackTrace") { in_stack = true; }
            if in_stack && name.is_empty() {
                let t = line.trim();
                if t.contains("stackTrace") { continue; }
                if t.starts_with(']') { in_stack = false; continue; }
                if !t.is_empty() {
                    *name = t.trim_end_matches(',').to_string();
                }
            }
        }
        if line.trim() == "}" {
            if let Some((n, b)) = cur.take() { add_hot(&mut map, n, b); }
            in_stack = false;
        }
    }
    if let Some((n, b)) = cur { add_hot(&mut map, n, b); }
    let mut v: Vec<Hot> = map.into_values().collect();
    v.sort_by(|a, b| b.bytes.partial_cmp(&a.bytes).unwrap_or(std::cmp::Ordering::Equal));
    v
}

fn add_hot(map: &mut HashMap<String, Hot>, name: String, bytes: f64) {
    if name.is_empty() { return; }
    let e = map.entry(name.clone()).or_insert(Hot { name, bytes: 0.0, count: 0 });
    e.bytes += bytes; e.count += 1;
}

pub fn start_jfr(bin: &str, pid: &str, secs: u32, path: &str) -> String {
    let arg = format!("name=jvmmon settings=profile duration={}s filename={}", secs, path);
    jcmd(bin, pid, "JFR.start", Some(&arg))
}

pub fn stop_jfr(bin: &str, pid: &str) {
    jcmd(bin, pid, "JFR.stop", Some("name=jvmmon"));
}

pub fn thread_dump(bin: &str, pid: &str) -> (Vec<ThreadInfo>, String, String) {
    let raw = jcmd(bin, pid, "Thread.print", None);
    let mut v = Vec::new();
    let mut cur: Option<ThreadInfo> = None;
    let mut deadlock = String::new();
    for line in raw.lines() {
        if (line.starts_with("Found ") && line.to_lowercase().contains("deadlock"))
            || line.starts_with("Found one Java-level deadlock") {
            if let Some(pos) = raw.find(line) { deadlock = raw[pos..].to_string(); }
            break;
        }
        if line.starts_with('"') {
            if let Some(end) = line[1..].find('"') {
                let name = line[1..1 + end].to_string();
                let cpu = line.find("cpu=").and_then(|i| {
                    line[i + 4..].split_whitespace().next().unwrap_or("")
                        .trim_end_matches("ms").parse::<f64>().ok()
                }).unwrap_or(0.0);
                let nid = line.find("nid=").and_then(|i| line[i + 4..].split_whitespace().next())
                    .unwrap_or("").to_string();
                cur = Some(ThreadInfo { name, state: String::new(), cpu_ms: cpu, top: String::new(), nid });
                v.push(cur.as_ref().unwrap().clone());
            }
        } else if cur.is_some() {
            if let Some(pos) = line.find("java.lang.Thread.State:") {
                if let Some(last) = v.last_mut() {
                    last.state = line[pos + "java.lang.Thread.State:".len()..].split_whitespace().next().unwrap_or("").to_string();
                }
            } else if line.trim_start().starts_with("at ") && v.last().map_or(false, |t| t.top.is_empty()) {
                if let Some(last) = v.last_mut() {
                    last.top = line.trim_start()[3..].trim().to_string();
                }
            }
        }
    }
    (v, deadlock, raw)
}
