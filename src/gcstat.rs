// GC 线程诊断：GC 工作线程是 JVM 原生线程，没有 Java 栈可显示，
// 这里给出等价的诊断信息——堆状态 + 最近的 GC 活动（含触发原因）。
//
// 注意：jstat / PerfCounter 依赖 hsperfdata 文件，跨用户运行的进程读不到
// （报 "xxx not found"），所以这里统一走 jcmd 的 attach 机制：
//   - jcmd GC.heap_info     堆状态（跨用户可用）
//   - jcmd JFR.start         短采样统计 GC 次数、暂停时长与触发原因（跨用户可用）

use std::process::Command;
use std::time::Duration;

/// 是否 GC 工作线程
pub fn is_gc_thread(name: &str) -> bool {
    let n = name.to_lowercase();
    n.starts_with("gc thread#")
        || n.starts_with("g1 ")
        || n.starts_with("parallel gc")
        || n.starts_with("g1 young")
        || n.starts_with("g1 concurrent")
        || n.starts_with("concurrent mark")
}

/// 跑一条命令并取输出
fn run(bin: &str, prog: &str, args: &[&str]) -> String {
    let mut c = Command::new(format!("{}/{}", bin, prog));
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    match c.output() {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            if s.trim().is_empty() {
                s = String::from_utf8_lossy(&o.stderr).into_owned();
            }
            s
        }
        Err(_) => String::new(),
    }
}

/// GC 堆信息（jcmd GC.heap_info）
pub fn heap_info(bin: &str, pid: &str) -> String {
    let raw = run(bin, "jcmd.exe", &[pid, "GC.heap_info"]);
    let mut out = String::new();
    for l in raw.lines() {
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        // 跳过 "12345:" 这种 pid 抬头
        if t.ends_with(':') && t.chars().all(|c| c.is_ascii_digit() || c == ':') {
            continue;
        }
        out.push_str(t);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// 堆的各部分用量（KB）
#[derive(Clone, Copy, Default)]
pub struct HeapInfo {
    pub total_k: f64,
    pub used_k: f64,
    pub young_k: f64,
    pub survivor_k: f64,
    pub meta_used_k: f64,
    pub meta_committed_k: f64,
}

/// 取第 n 个 "(数值K)" 里的数值
fn paren_k(l: &str, idx: usize) -> Option<f64> {
    let mut rest = l;
    let mut count = 0usize;
    while let Some(i) = rest.find("(") {
        let after = &rest[i + 1..];
        match after.find("K)") {
            Some(j) => {
                if count == idx {
                    return after[..j].trim().parse::<f64>().ok();
                }
                count += 1;
                rest = &after[j..];
            }
            None => break,
        }
    }
    None
}

fn parse_k(v: &str) -> Option<f64> {
    v.trim_end_matches(|c: char| c == 'K' || c == ',')
        .parse::<f64>()
        .ok()
}

/// 解析堆信息
pub fn parse_heap(info: &str) -> HeapInfo {
    let mut h = HeapInfo::default();
    for l in info.lines() {
        if l.contains("total") {
            let mut toks = l.split_whitespace();
            while let Some(tok) = toks.next() {
                if tok.starts_with("total") {
                    h.total_k = toks.next().and_then(parse_k).unwrap_or(0.0);
                } else if tok.starts_with("used") {
                    h.used_k = toks.next().and_then(parse_k).unwrap_or(0.0);
                }
            }
        }
        if l.contains("young") {
            h.young_k = paren_k(l, 0).unwrap_or(0.0);
            h.survivor_k = paren_k(l, 1).unwrap_or(0.0);
        }
        if l.starts_with("Metaspace") {
            let mut toks = l.split_whitespace();
            while let Some(tok) = toks.next() {
                if tok.starts_with("used") {
                    h.meta_used_k = toks.next().and_then(parse_k).unwrap_or(0.0);
                } else if tok.starts_with("committed") {
                    h.meta_committed_k = toks.next().and_then(parse_k).unwrap_or(0.0);
                }
            }
        }
    }
    h
}

/// 堆结论：老年代占比高是 GC 线程高占用的常见根因
pub fn heap_summary(h: &HeapInfo) -> String {
    if h.total_k <= 0.0 {
        return String::new();
    }
    let gb = 1024.0 * 1024.0;
    let old = (h.used_k - h.young_k - h.survivor_k).max(0.0);
    let mut s = format!(
        "堆使用 {:.1}%（老年代 {:.2} GB / {:.0}%，年轻代 {:.2} GB，Metaspace {:.2} GB）",
        h.used_k / h.total_k * 100.0,
        old / gb,
        old / h.total_k * 100.0,
        h.young_k / gb,
        h.meta_used_k / gb
    );
    if old / h.total_k > 0.25 {
        s.push_str(
            "\n⚠ 老年代占用偏高：G1 会反复并发标记 + 混合回收，GC 线程高 CPU 多半由此而来",
        );
    }
    if h.meta_used_k > 700.0 * 1024.0 {
        s.push_str(
            "\n⚠ Metaspace 超过 700MB：整合包偏大属正常，若持续增长则是 ClassLoader 泄漏",
        );
    }
    s
}

/// 用一次 2 秒 JFR 采样统计 GC 活动（次数 / 暂停时长 / 触发原因）
pub fn gc_activity(bin: &str, pid: &str, _dir: &str) -> String {
    let name = "jvmmon_gcstat";
    // 采样文件放临时目录，用完即删，不污染 exe 所在目录
    let path = std::env::temp_dir()
        .join(format!("{}_{}.jfr", name, pid))
        .to_string_lossy()
        .into_owned();
    let start = format!(
        "name={} settings=profile duration=2s filename={}",
        name, path
    );
    let out = run(bin, "jcmd.exe", &[pid, "JFR.start", &start]);
    if !out.contains("Started recording") {
        return "（无法在该进程上启动 JFR 采样，跳过 GC 活动统计）".to_string();
    }
    std::thread::sleep(Duration::from_secs(3));
    let text = run(
        bin,
        "jfr.exe",
        &["print", "--events", "jdk.GarbageCollection", &path],
    );
    let mut young = 0u32;
    let mut old = 0u32;
    let mut pause_ms = 0.0f64;
    let mut cur_name = String::new();
    let mut cur_cause = String::new();
    let mut causes: Vec<String> = Vec::new();
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with("name = ") {
            cur_name = t[7..].trim().trim_matches('"').to_string();
        }
        if t.starts_with("cause = ") {
            cur_cause = t[8..].trim().trim_matches('"').to_string();
        }
        if t.starts_with("sumOfPauses = ") {
            if let Some(num) = t[14..]
                .trim()
                .split_whitespace()
                .next()
                .and_then(|x| x.parse::<f64>().ok())
            {
                pause_ms += num;
            }
        }
        if t == "}" {
            if cur_name.contains("Old") || cur_name.contains("Full") {
                old += 1;
                if !cur_cause.is_empty() && !causes.contains(&cur_cause) {
                    causes.push(cur_cause.clone());
                }
            } else {
                young += 1;
            }
            cur_name.clear();
            cur_cause.clear();
        }
    }
    // 清理采样文件（含 JVM 顺带生成的 .sparkprofile）。
    // JVM 可能还占着句柄，删不掉就重试几次；实在不行也只留在 %TEMP% 里。
    for p in [path.clone(), path.replace(".jfr", ".sparkprofile")] {
        for _ in 0..5 {
            match std::fs::remove_file(&p) {
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }
    if young == 0 && old == 0 {
        return "最近 2 秒没有发生 GC".to_string();
    }
    let cause_txt = if causes.is_empty() {
        String::new()
    } else {
        format!("（{}）", causes.join("、"))
    };
    format!(
        "最近 2 秒：年轻代 GC {} 次   老年代/Full GC {} 次{}   GC 暂停合计 {:.0} ms",
        young, old, cause_txt, pause_ms
    )
}

/// 取一次堆快照：(已用 MB, 上限 MB, 老年代 MB)
pub fn heap_snapshot(bin: &str, pid: &str) -> Option<(f64, f64, f64)> {
    let info = heap_info(bin, pid);
    if info.is_empty() {
        return None;
    }
    let h = parse_heap(&info);
    if h.total_k <= 0.0 {
        return None;
    }
    let old = (h.used_k - h.young_k - h.survivor_k).max(0.0);
    Some((h.used_k / 1024.0, h.total_k / 1024.0, old / 1024.0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_real_mc_server_heap() {
        // 真实 MC 服务端（白芝麻版）的堆信息样本
        let info = "garbage-first heap   total 14753792K, used 11574981K [0x0000000440000000, 0x0000000800000000)\nregion size 8192K, 117 young (958464K), 20 survivors (163840K)\nMetaspace       used 818082K, committed 825344K, reserved 1769472K\nclass space    used 163375K, committed 166848K, reserved 1048576K";
        let h = super::parse_heap(info);
        println!(
            "total={} used={} young={} surv={} meta={}",
            h.total_k, h.used_k, h.young_k, h.survivor_k, h.meta_used_k
        );
        assert_eq!(h.total_k, 14753792.0);
        assert_eq!(h.used_k, 11574981.0);
        assert_eq!(h.young_k, 958464.0);
        assert_eq!(h.survivor_k, 163840.0);
        assert_eq!(h.meta_used_k, 818082.0);
        let s = super::heap_summary(&h);
        println!("{}", s);
        assert!(s.contains("78.5%"), "堆使用率");
        assert!(s.contains("老年代"), "老年代结论");
    }
}
