#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(feature = "snapshot")]
mod hdsnap;
mod hprof;
mod etw;
mod gcstat;
mod jvm;
mod netstat;
mod procstat;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ModelRc, SharedString, Timer, TimerMode, VecModel};

use jvm::{ClassRow, Hot, Proc, Sample, ThreadInfo};

slint::include_modules!();

const HISTORY_LEN: usize = 120;

struct GcPageResult {
    pid: String,
    summary: String,
    detail: String,
    status: String,
    sampled: bool,
}

enum Msg {
    Sample(Sample),
    Class(Vec<ClassRow>),
    Alloc(Vec<Hot>),
    Thread((Vec<ThreadInfo>, String, String)),
    JfrDone(String),
    Arrays((Vec<hprof::ArrayObj>, String, String)),
    /// 线程 CPU 定时刷新（不打扰状态栏）
    ThreadTick(Vec<ThreadInfo>, String),
    /// CPU 时间线增量（session 用于丢弃停止/切换进程后的残留数据）
    CpuTimelineAppend(u64, Vec<CpuRawPoint>),
    /// CPU 时间线刷新结束
    CpuTimelineDone(u64),
    /// GC 线程诊断信息
    GcDetail(String),
    GcPage(GcPageResult),
    Err(String),
}

struct App {
    bin: String,
    procs: Vec<Proc>,
    pid: String,
    interval_ms: u64,
    history: VecDeque<Sample>,
    net: netstat::NetStat,
    net_hist: VecDeque<NetSample>,
    /// 进程级流量采集器（ETW，需要管理员权限；None 表示回退到整机计数）
    procnet: Option<etw::SharedNet>,
    net_down_bps: f64,
    net_up_bps: f64,
    /// 当前显示的是否为进程级数据
    net_is_proc: bool,
    /// 进程累计 (上行, 下行)
    net_proc_total: (u64, u64),
    /// 上一次采样到的进程累计值，用于算速率
    net_last: (u64, u64),
    net_pid: String,
    net_time: Instant,
    /// 每个线程当前的 CPU 占比（%）
    thread_pct: HashMap<String, f64>,
    /// 计算线程 CPU 占比的基线：(累计 CPU 毫秒, 采样时刻)
    thread_base: HashMap<String, (u64, Instant)>,
    /// 被监控 JVM 的 CPU 占用（占整机百分比）
    jvm_cpu: procstat::ProcCpu,
    jvm_cpu_pct: f64,
    /// 线程抓取是否正在进行，避免重复 attach
    thread_busy: bool,
    /// GC 线程的诊断信息（堆状态 + GC 统计）
    gc_detail: String,
    gc_view_summary: String,
    gc_view_detail: String,
    gc_view_time: String,
    gc_view_busy: bool,
    /// CPU 利用率时间线
    cpu_line: Vec<CpuPoint>,
    /// 选中的时间点下标
    cpu_sel: usize,
    cpu_recording: bool,
    /// 停止刷新的开关
    cpu_stop: Arc<AtomicBool>,
    /// 时间线会话号：切换进程/重新开始后旧数据自动作废
    cpu_seq: u64,
    class_rows: Vec<ClassRow>,
    class_sort_mem: bool,
    array_rows: Vec<hprof::ArrayObj>,
    array_label: String,
    array_busy: bool,
    alloc_rows: Vec<Hot>,
    threads: Vec<ThreadInfo>,
    runnable_only: bool,
    deadlock: String,
    thread_raw: String,
    selected_thread: String,
    jfr_sec: u32,
    jfr_busy: bool,
    status: String,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    out_dir: String,
    dirty: bool,
}

fn writable(dir: &str) -> bool {
    let p = std::path::Path::new(dir).join(".jeye_write_test");
    match std::fs::File::create(&p) {
        Ok(_) => {
            let _ = std::fs::remove_file(&p);
            true
        }
        Err(_) => false,
    }
}

/// 致命错误提示：用弹窗代替静默退出，不写任何文件
#[cfg(windows)]
fn show_fatal(msg: &str) {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            ty: u32,
        ) -> i32;
    }

    let caption: Vec<u16> = std::ffi::OsStr::new("JEye - 运行失败")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let text: Vec<u16> = std::ffi::OsStr::new(msg)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10);
    }
}

#[cfg(not(windows))]
fn show_fatal(msg: &str) {
    eprintln!("{}", msg);
}

struct NetSample {
    down: f64, // B/s
    up: f64,
}

/// CPU 时间线上的一个时间点（1 秒）
struct CpuPoint {
    total: f64, // 进程总 CPU%
    threads: Vec<CpuRow>,
    heap_used: f64, // 堆已用 (MB)
    heap_cap: f64,  // 堆上限 (MB)
}

/// 后台线程送来的原始数据：系统线程 ID -> 整机 CPU%
struct CpuRawPoint {
    total: f64,
    threads: Vec<(u32, f64)>,
    heap_used: f64,
    heap_cap: f64,
}

/// 时间线最多保留的点数（1 点/秒，约 30 分钟滚动窗口）
const CPU_LINE_MAX: usize = 1800;

struct CpuRow {
    name: String,
    pct: f64,
    state: String,
    top: String,
}

/// 线程转储里的 nid（十六进制系统线程 ID）转成整数
/// jcmd Thread.print 里的 nid 是十进制的 Windows 线程 ID（tid=0x... 才是十六进制），
/// 而时间线采样的 ID 来自系统 API，两者必须按同一进制解析才能对上。
fn nid_to_tid(nid: &str) -> Option<u32> {
    let s = nid.trim();
    if let Some(hex) = s.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).ok();
    }
    s.parse::<u32>().ok()
}

const APP_TITLE: &str = "JEye";

/// 标题栏文本：程序名 + 本进程自身的 CPU / 内存占用
/// CPU 按整机核数归一化（100% = 整机跑满），内存为工作集
fn title_with_stats(cpu: f64, mem_bytes: u64) -> String {
    format!(
        "{} · CPU {:.1}% · 内存 {:.1} MB",
        APP_TITLE,
        cpu,
        mem_bytes as f64 / 1048576.0
    )
}

fn now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let h = (secs / 3600 + 8) % 24;
    format!("{:02}:{:02}:{:02}", h, (secs / 60) % 60, secs % 60)
}

fn fmt_mem(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.2} G", mb / 1024.0)
    } else {
        format!("{:.0} MB", mb)
    }
}

fn fmt_pair(used: f64, cap: f64) -> String {
    if used >= 1024.0 || cap >= 1024.0 {
        format!("{:.2} / {:.2} G", used / 1024.0, cap / 1024.0)
    } else {
        format!("{:.0} / {:.0} MB", used, cap)
    }
}

fn pretty_class(s: &str) -> String {
    let base = s.split(" (").next().unwrap_or(s);
    let prim = [
        ("[B", "byte[]"),
        ("[I", "int[]"),
        ("[J", "long[]"),
        ("[C", "char[]"),
        ("[Z", "boolean[]"),
        ("[F", "float[]"),
        ("[D", "double[]"),
        ("[S", "short[]"),
        ("[L", "L[]"),
    ];
    for (a, b) in prim {
        if base == a {
            return b.into();
        }
    }
    if base.starts_with("[L") && base.ends_with(';') {
        return format!("{}[]", &base[2..base.len() - 1].replace('/', "."));
    }
    base.replace('/', ".")
}

/// 取指定线程的完整调用栈（不做长度截断），用于复制到剪贴板
fn thread_stack(raw: &str, name: &str) -> String {
    let marker = format!("\"{}\"", name);
    if let Some(idx) = raw.find(&marker) {
        let rest = &raw[idx..];
        let end = rest[1..]
            .find("\n\"")
            .map(|x| x + 1)
            .unwrap_or(rest.len());
        rest[..end].to_string()
    } else {
        String::new()
    }
}

fn thread_segment(raw: &str, name: &str) -> String {
    let marker = format!("\"{}\"", name);
    if let Some(idx) = raw.find(&marker) {
        let rest = &raw[idx..];
        let end = rest[1..]
            .find("\n\"")
            .map(|x| x + 1)
            .unwrap_or(rest.len().min(1500));
        rest[..end].chars().take(2500).collect()
    } else {
        String::new()
    }
}

#[cfg(windows)]
fn copy_text(s: &str) {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(h: *mut core::ffi::c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(fmt: u32, mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn CloseClipboard() -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut core::ffi::c_void;
        fn GlobalLock(h: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(h: *mut core::ffi::c_void) -> i32;
    }

    let mut wide: Vec<u16> = std::ffi::OsStr::new(s).encode_wide().collect();
    wide.push(0);
    let bytes = wide.len() * 2;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return;
        }
        EmptyClipboard();
        let h = GlobalAlloc(0x0002, bytes);
        if !h.is_null() {
            let p = GlobalLock(h);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p as *mut u8, bytes);
                GlobalUnlock(h);
                SetClipboardData(13, h);
            }
        }
        CloseClipboard();
    }
}

#[cfg(not(windows))]
fn copy_text(_s: &str) {}

impl App {
    fn new() -> Self {
        let bin = jvm::find_jdk_bin().unwrap_or_default();
        // 堆转储 / 线程转储 / CSV 的落地目录：exe 同目录不可写时用临时目录
        let out_dir = match std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|x| x.to_string_lossy().into_owned()))
        {
            Some(d) if writable(&d) => d,
            _ => std::env::temp_dir().to_string_lossy().into_owned(),
        };
        let (tx, rx) = mpsc::channel();
        App {
            bin,
            procs: vec![],
            pid: String::new(),
            interval_ms: 1000,
            history: VecDeque::with_capacity(HISTORY_LEN),
            net: netstat::NetStat::new(),
            net_hist: VecDeque::with_capacity(HISTORY_LEN),
            procnet: None,
            net_down_bps: 0.0,
            net_up_bps: 0.0,
            net_is_proc: false,
            net_proc_total: (0, 0),
            net_last: (0, 0),
            net_pid: String::new(),
            net_time: Instant::now(),
            thread_pct: HashMap::new(),
            thread_base: HashMap::new(),
            jvm_cpu: procstat::ProcCpu::new(),
            jvm_cpu_pct: 0.0,
            thread_busy: false,
            gc_detail: String::new(),
            gc_view_summary: "选择进程后自动读取堆状态".into(),
            gc_view_detail: "点击「采样 GC 活动」可统计最近 2 秒的 GC 次数、暂停时间和触发原因。".into(),
            gc_view_time: String::new(),
            gc_view_busy: false,
            cpu_line: Vec::new(),
            cpu_sel: 0,
            cpu_recording: false,
            cpu_stop: Arc::new(AtomicBool::new(false)),
            cpu_seq: 0,
            class_rows: vec![],
            class_sort_mem: true,
            array_rows: vec![],
            array_label: String::new(),
            array_busy: false,
            alloc_rows: vec![],
            threads: vec![],
            runnable_only: false,
            deadlock: String::new(),
            thread_raw: String::new(),
            selected_thread: String::new(),
            jfr_sec: 10,
            jfr_busy: false,
            status: "就绪".into(),
            tx,
            rx,
            stop: Arc::new(AtomicBool::new(false)),
            out_dir,
            dirty: true,
        }
    }

    /// 采样网络流量：优先进程级（ETW），没有权限时用整机网卡计数
    /// 返回 (下行 B/s, 上行 B/s)
    fn sample_net(&mut self) -> (f64, f64) {
        if let Some(pn) = &self.procnet {
            if let Ok(p) = self.pid.parse::<u32>() {
                if p != 0 {
                    let (up, down) = pn.totals(p);
                    if self.net_pid != self.pid {
                        // 切换了进程，重新建立基线
                        self.net_pid = self.pid.clone();
                        self.net_last = (up, down);
                        self.net_proc_total = (up, down);
                        self.net_time = Instant::now();
                        self.net_is_proc = true;
                        return (0.0, 0.0);
                    }
                    let (lu, ld) = self.net_last;
                    let dt = self.net_time.elapsed().as_secs_f64();
                    self.net_last = (up, down);
                    self.net_proc_total = (up, down);
                    self.net_time = Instant::now();
                    self.net_is_proc = true;
                    if dt >= 0.2 {
                        let down_rate = down.saturating_sub(ld) as f64 / dt;
                        let up_rate = up.saturating_sub(lu) as f64 / dt;
                        return (down_rate, up_rate);
                    }
                    return (0.0, 0.0);
                }
            }
        }
        self.net_is_proc = false;
        self.net.sample()
    }

    /// 开始持续刷新 CPU 利用率时间线（手动点「关闭」停止）
    fn start_cpu_record(&mut self) {
        if self.pid.is_empty() {
            self.status = "请先选择一个进程".into();
            return;
        }
        if self.cpu_recording {
            return;
        }
        self.cpu_recording = true;
        self.cpu_line.clear();
        self.cpu_sel = 0;
        self.cpu_seq += 1;
        let seq = self.cpu_seq;
        self.cpu_stop = Arc::new(AtomicBool::new(false));
        self.status = "正在刷新 CPU 时间线...".into();
        let (pid, tx, stop, bin) = (
            self.pid.clone(),
            self.tx.clone(),
            self.cpu_stop.clone(),
            self.bin.clone(),
        );
        std::thread::spawn(move || {
            let p = pid.parse::<u32>().unwrap_or(0);
            let mut cpu = procstat::ThreadCpu::new();
            let _ = cpu.sample(p); // 建立基线
            let mut batch: Vec<CpuRawPoint> = Vec::new();
            let mut secs = 0u32;
            let mut heap_used = 0.0f64;
            let mut heap_cap = 0.0f64;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let (total, threads) = cpu.sample(p);
                // 堆信息每 5 秒取一次（jcmd 走 attach，跨用户也能读）
                if secs % 5 == 0 {
                    if let Some((u, c, _)) = gcstat::heap_snapshot(&bin, &pid) {
                        heap_used = u;
                        heap_cap = c;
                    }
                }
                batch.push(CpuRawPoint {
                    total,
                    threads,
                    heap_used,
                    heap_cap,
                });
                secs += 1;
                // 每两秒往界面上推一次，避免每秒重绘
                if secs % 2 == 0 {
                    if tx.send(Msg::CpuTimelineAppend(seq, std::mem::take(&mut batch))).is_err() {
                        return;
                    }
                }
            }
            if !batch.is_empty() {
                let _ = tx.send(Msg::CpuTimelineAppend(seq, batch));
            }
            let _ = tx.send(Msg::CpuTimelineDone(seq));
        });
    }

    /// 停止刷新（后台线程最多一秒后退出，收尾数据由 Done 消息确认）
    fn stop_cpu_record(&mut self) {
        if !self.cpu_recording {
            return;
        }
        self.cpu_stop.store(true, Ordering::Relaxed);
        self.status = "正在停止 CPU 时间线刷新...".into();
    }

    fn refresh_procs(&mut self) {
        self.procs = jvm::list_processes(&self.bin);
        let n = self.procs.len();
        self.status = if n == 0 {
            "未发现 jar 进程".to_string()
        } else {
            format!("已发现 {} 个 jar 进程", n)
        };
        if self.bin.trim().is_empty() {
            self.status
                .push_str("；未找到 JDK（jstat/jcmd），请在顶部填写 JDK bin 目录");
        }
    }

    fn select_proc(&mut self, idx: usize) {
        let Some(p) = self.procs.get(idx) else { return };
        self.stop.store(true, Ordering::Relaxed);
        // 换进程后旧的 CPU 时间线作废，并停掉正在刷新的后台线程
        self.cpu_stop.store(true, Ordering::Relaxed);
        self.cpu_seq += 1;
        self.cpu_recording = false;
        self.cpu_line.clear();
        self.cpu_sel = 0;
        self.pid = p.pid.clone();
        // 换了进程，线程 CPU 基线重置
        self.thread_pct.clear();
        self.thread_base.clear();
        self.thread_busy = false;
        self.history.clear();
        self.class_rows.clear();
        self.array_rows.clear();
        self.array_label.clear();
        self.alloc_rows.clear();
        self.threads.clear();
        self.thread_raw.clear();
        self.deadlock.clear();
        self.selected_thread.clear();
        self.gc_view_summary = "选择进程后自动读取堆状态".into();
        self.gc_view_detail = "点击「采样 GC 活动」可统计最近 2 秒的 GC 次数、暂停时间和触发原因。".into();
        self.gc_view_time.clear();
        self.gc_view_busy = false;
        self.stop = Arc::new(AtomicBool::new(false));

        let (bin, pid, interval) = (self.bin.clone(), self.pid.clone(), self.interval_ms);
        let stop = self.stop.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match jvm::sample(&bin, &pid) {
                Ok(s) => {
                    if tx.send(Msg::Sample(s)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Msg::Err(e));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(interval));
        });
        self.status = "已连接，正在采样".into();
    }

    fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            self.dirty = true;
            match m {
                Msg::Sample(s) => {
                    self.history.push_back(s);
                    if self.history.len() > HISTORY_LEN {
                        self.history.pop_front();
                    }
                }
                Msg::Class(v) => {
                    self.class_rows = v;
                    self.status = format!("类占用统计完成：{} 个类", self.class_rows.len());
                }
                Msg::Alloc(v) => self.alloc_rows = v,
                Msg::Thread((t, d, raw)) => {
                    self.threads = t;
                    self.deadlock = d;
                    self.thread_raw = raw;
                    self.status = format!("线程抓取完成：{} 个线程", self.threads.len());
                }
                Msg::ThreadTick(t, raw) => {
                    self.thread_busy = false;
                    if !t.is_empty() {
                        self.threads = t;
                        if !raw.is_empty() {
                            self.thread_raw = raw;
                        }
                        // 用两次抓取之间的 CPU 时间增量算每个线程的占比
                        let now = Instant::now();
                        let base = std::mem::take(&mut self.thread_base);
                        let mut new_base: HashMap<String, (u64, Instant)> =
                            HashMap::with_capacity(self.threads.len());
                        let mut pct: HashMap<String, f64> = HashMap::new();
                        for th in &self.threads {
                            let cur = th.cpu_ms as u64;
                            if let Some((b, when)) = base.get(&th.name).copied() {
                                let dt = now.duration_since(when).as_secs_f64();
                                if dt > 0.1 {
                                    let secs = cur.saturating_sub(b) as f64 / 1000.0;
                                    pct.insert(
                                        th.name.clone(),
                                        (secs / dt * 100.0).clamp(0.0, 999.0),
                                    );
                                }
                            }
                            new_base.insert(th.name.clone(), (cur, now));
                        }
                        self.thread_base = new_base;
                        self.thread_pct = pct;
                    }
                    self.dirty = true;
                }
                Msg::JfrDone(s) => {
                    self.jfr_busy = false;
                    self.status = s;
                }
                Msg::Arrays((rows, label, status)) => {
                    self.array_rows = rows;
                    self.array_label = label;
                    self.array_busy = false;
                    self.status = status;
                }
                Msg::CpuTimelineAppend(seq, raw) => {
                    if seq != self.cpu_seq {
                        continue;
                    }
                    // 线程名/状态取自最近的线程抓取（每 5 秒刷新一次）
                    let mut names: HashMap<u32, (String, String, String)> = HashMap::new();
                    for t in &self.threads {
                        if let Some(tid) = nid_to_tid(&t.nid) {
                            names.insert(tid, (t.name.clone(), t.state.clone(), t.top.clone()));
                        }
                    }
                    let follow = self.cpu_sel + 1 >= self.cpu_line.len();
                    for p in raw {
                        let threads: Vec<CpuRow> = p
                            .threads
                            .into_iter()
                            .map(|(tid, pct)| {
                                let (name, state, top) = names.get(&tid).cloned().unwrap_or_else(|| {
                                    (format!("Thread 0x{:x}", tid), String::new(), String::new())
                                });
                                CpuRow { name, pct, state, top }
                            })
                            .collect();
                        self.cpu_line.push(CpuPoint {
                            total: p.total,
                            threads,
                            heap_used: p.heap_used,
                            heap_cap: p.heap_cap,
                        });
                    }
                    if self.cpu_line.len() > CPU_LINE_MAX {
                        let extra = self.cpu_line.len() - CPU_LINE_MAX;
                        self.cpu_line.drain(0..extra);
                        self.cpu_sel = self.cpu_sel.saturating_sub(extra);
                    }
                    if follow {
                        self.cpu_sel = self.cpu_line.len().saturating_sub(1);
                    }
                    self.dirty = true;
                }
                Msg::CpuTimelineDone(seq) => {
                    if seq != self.cpu_seq {
                        continue;
                    }
                    self.cpu_recording = false;
                    self.status = format!("CPU 时间线已停止：共 {} 秒", self.cpu_line.len());
                    self.dirty = true;
                }
                Msg::GcDetail(text) => {
                    self.gc_detail = text;
                    self.dirty = true;
                }
                Msg::GcPage(result) => {
                    if result.pid != self.pid {
                        continue;
                    }
                    if result.sampled {
                        self.gc_view_busy = false;
                    }
                    self.gc_view_summary = result.summary;
                    self.gc_view_detail = result.detail;
                    self.gc_view_time = format!("更新于 {}", now());
                    self.status = result.status;
                }
                Msg::Err(e) => {
                    self.status = format!("错误：{}", e);
                }
            }
        }
    }

    fn refresh_class(&mut self) {
        if self.pid.is_empty() {
            self.status = "请先选择一个进程".into();
            return;
        }
        let (bin, pid, tx) = (self.bin.clone(), self.pid.clone(), self.tx.clone());
        std::thread::spawn(move || {
            match std::panic::catch_unwind(|| jvm::class_histogram(&bin, &pid)) {
                Ok(v) => {
                    let _ = tx.send(Msg::Class(v));
                }
                Err(_) => {
                    let _ = tx.send(Msg::Err("类占用统计失败".into()));
                }
            }
        });
        self.status = "正在统计类占用...".into();
    }

    fn refresh_thread(&mut self) {
        if self.pid.is_empty() {
            self.status = "请先选择一个进程".into();
            return;
        }
        let (bin, pid, tx) = (self.bin.clone(), self.pid.clone(), self.tx.clone());
        std::thread::spawn(move || {
            match std::panic::catch_unwind(|| jvm::thread_dump(&bin, &pid)) {
                Ok(v) => {
                    let _ = tx.send(Msg::Thread(v));
                }
                Err(_) => {
                    let _ = tx.send(Msg::Err("线程抓取失败".into()));
                }
            }
        });
        self.status = "正在抓取线程快照...".into();
    }

    fn refresh_gc_view(&mut self, sampled: bool) {
        if self.pid.is_empty() {
            self.status = "请先选择一个进程".into();
            self.dirty = true;
            return;
        }
        if self.gc_view_busy {
            return;
        }
        self.gc_view_busy = sampled;
        self.status = if sampled {
            "正在采样 GC 活动（2 秒）并解析结果...".into()
        } else {
            "正在读取 GC 堆状态...".into()
        };
        self.dirty = true;
        let (bin, pid, tx) = (self.bin.clone(), self.pid.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let info = gcstat::heap_info(&bin, &pid);
            let (summary, mut detail, status) = if info.is_empty() {
                (
                    "无法读取堆状态".to_string(),
                    "请确认目标 JVM 仍在运行，并检查 JDK bin 目录和进程访问权限。".to_string(),
                    "GC 状态读取失败".to_string(),
                )
            } else {
                let summary = gcstat::heap_summary(&gcstat::parse_heap(&info));
                let status = if sampled {
                    "GC 活动采样完成".to_string()
                } else {
                    "GC 状态已刷新".to_string()
                };
                (summary, format!("【堆详情】\n{}", info), status)
            };
            if sampled && !info.is_empty() {
                detail.push_str("\n\n【最近 2 秒 GC 活动】\n");
                detail.push_str(&gcstat::gc_activity(&bin, &pid, ""));
            }
            let _ = tx.send(Msg::GcPage(GcPageResult {
                pid,
                summary,
                detail,
                status,
                sampled,
            }));
        });
    }

    fn start_jfr_sample(&mut self) {
        if self.pid.is_empty() || self.jfr_busy {
            return;
        }
        self.jfr_busy = true;
        let (bin, pid, tx, out) = (
            self.bin.clone(),
            self.pid.clone(),
            self.tx.clone(),
            self.out_dir.clone(),
        );
        let secs = self.jfr_sec;
        std::thread::spawn(move || {
            let tmp = format!("{}/alloc_{}.jfr", out, pid);
            jvm::stop_jfr(&bin, &pid);
            let r = jvm::start_jfr(&bin, &pid, secs, &tmp);
            if !r.contains("Started recording") {
                let _ = tx.send(Msg::JfrDone(format!(
                    "JFR 启动失败：{}",
                    r.trim().chars().take(120).collect::<String>()
                )));
                return;
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(secs as u64 + 4);
            while std::time::Instant::now() < deadline {
                if std::fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            std::thread::sleep(Duration::from_secs(2));
            let hot = jvm::alloc_hotspots(&bin, &tmp);
            let n = hot.len();
            let _ = tx.send(Msg::Alloc(hot));
            let _ = std::fs::remove_file(&tmp);
            let _ = tx.send(Msg::JfrDone(format!("分配采样完成：{} 个来源", n)));
        });
        self.status = format!("正在采样分配热点，{} 秒后出结果...", secs);
    }

    fn query_array(&mut self, class_name: &str) {
        if self.pid.is_empty() || self.array_busy {
            return;
        }
        let Some(code) = hprof::type_code(class_name) else {
            self.status = "只支持基本类型数组（int[]/byte[] 等）".into();
            return;
        };
        self.array_busy = true;
        let label = class_name.to_string();
        let (bin, pid, tx, out) = (
            self.bin.clone(),
            self.pid.clone(),
            self.tx.clone(),
            self.out_dir.clone(),
        );
        self.status = format!("正在生成堆转储以读取 {} ...（目标会短暂停顿）", label);
        std::thread::spawn(move || {
            let ts = now().replace(':', "");
            let path = format!("{}/array_{}_{}.hprof", out, pid, ts);
            let r = jvm::jcmd(&bin, &pid, "GC.heap_dump", Some(&path));
            let failed =
                r.contains("Exception") || r.contains("Error") || !std::path::Path::new(&path).exists();
            if failed {
                let _ = std::fs::remove_file(&path);
                let msg = if r.contains("Unable to open") || r.contains("not attach") {
                    "堆转储失败：jcmd 无法连接该进程".to_string()
                } else {
                    format!("堆转储失败：{}", r.trim().chars().take(120).collect::<String>())
                };
                let _ = tx.send(Msg::Arrays((vec![], label, msg)));
                return;
            }
            let rows = hprof::scan_primitive_arrays(&path, code, 200, 24).unwrap_or_default();
            let n = rows.len();
            let tname = hprof::type_label(code);
            let _ = std::fs::remove_file(&path);
            let _ = tx.send(Msg::Arrays((
                rows,
                label,
                format!("读取 {} 个 {} 数组（已删除临时 dump）", n, tname),
            )));
        });
    }
}

/// 速率显示：B/s、KB/s、MB/s
fn fmt_rate(bps: f64) -> String {
    if bps >= 1048576.0 {
        format!("{:.2} MB/s", bps / 1048576.0)
    } else if bps >= 1024.0 {
        format!("{:.1} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps)
    }
}

/// 流量显示：B、KB、MB、GB
fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1073741824.0 {
        format!("{:.2} GB", b / 1073741824.0)
    } else if b >= 1048576.0 {
        format!("{:.1} MB", b / 1048576.0)
    } else if b >= 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else {
        format!("{:.0} B", b)
    }
}

fn net_chart_paths(hist: &VecDeque<NetSample>) -> (String, String, String, Vec<LabelItem>, String) {
    let top = hist
        .iter()
        .map(|s| s.down.max(s.up))
        .fold(64.0f64, |a, b| a.max(b))
        * 1.15;
    let in_mb = top >= 1048576.0;
    let div = if in_mb { 1048576.0 } else { 1024.0 };
    let unit = if in_mb { "MB/s" } else { "KB/s" };

    let mut grid = String::new();
    for i in 0..=4 {
        let y = 1000.0 * (i as f64) / 4.0;
        grid.push_str(&format!("M 0 {:.1} L 1000 {:.1} ", y, y));
    }

    let build = |pick: fn(&NetSample) -> f64| -> String {
        if hist.len() < 2 {
            return String::new();
        }
        let n = hist.len();
        let mut s = String::new();
        for (i, sample) in hist.iter().enumerate() {
            let x = 1000.0 * (HISTORY_LEN - n + i) as f64 / (HISTORY_LEN - 1) as f64;
            let v = pick(sample).min(top);
            let y = 1000.0 - (v / top) * 1000.0;
            if i == 0 {
                s.push_str(&format!("M {:.1} {:.1} ", x, y));
            } else {
                s.push_str(&format!("L {:.1} {:.1} ", x, y));
            }
        }
        s
    };

    let down = build(|s| s.down);
    let up = build(|s| s.up);

    let mut labels = Vec::new();
    for i in 0..=4 {
        let v = top * (1.0 - i as f64 / 4.0) / div;
        let text = if in_mb {
            format!("{:.1}", v)
        } else {
            format!("{:.0}", v)
        };
        labels.push(LabelItem {
            text: text.into(),
            frac: i as f32 / 4.0,
        });
    }

    (grid, down, up, labels, unit.to_string())
}

/// CPU 时间线的图表数据：CPU 曲线（左轴）+ 堆曲线（右轴）
struct CpuChart {
    line: String,
    fill: String,
    labels: Vec<LabelItem>,
    top: f64,
    heap_line: String,
    heap_labels: Vec<LabelItem>,
    heap_unit: String,
}

fn cpu_curve(points: &[CpuPoint]) -> CpuChart {
    // 数值是整机百分比，低负载时用 5% 步长让小曲线也看得清
    let peak = points.iter().map(|p| p.total).fold(0.0f64, f64::max);
    let top = if peak <= 25.0 {
        ((peak / 5.0).ceil() * 5.0).max(5.0)
    } else {
        ((peak / 25.0).ceil() * 25.0).min(100.0)
    };
    let n = points.len();
    let mut line = String::new();
    let mut fill = String::new();
    let x_of = |i: usize| -> f64 {
        if n > 1 {
            1000.0 * i as f64 / (n - 1) as f64
        } else {
            500.0
        }
    };
    if n > 0 {
        let y_of = |v: f64| -> f64 { 1000.0 - v.min(top) / top * 1000.0 };
        for i in 0..n {
            line.push_str(&format!(
                "{} {:.1} {:.1} ",
                if i == 0 { "M" } else { "L" },
                x_of(i),
                y_of(points[i].total)
            ));
        }
        fill.push_str(&line);
        fill.push_str(&format!(
            "L {:.1} 1000 L {:.1} 1000 Z ",
            x_of(n - 1),
            x_of(0)
        ));
    }
    let mut labels = Vec::new();
    for i in 0..=4 {
        let v = top * (1.0 - i as f64 / 4.0);
        labels.push(LabelItem {
            text: format!("{:.0}", v).into(),
            frac: i as f32 / 4.0,
        });
    }

    // 堆曲线（右侧独立刻度，避免和 CPU 百分比混用同一个量纲）
    let heap_top = points.iter().map(|p| p.heap_cap).fold(0.0f64, f64::max);
    let heap_unit = if heap_top >= 1024.0 { "G" } else { "M" };
    let heap_div = if heap_top >= 1024.0 { 1024.0 } else { 1.0 };
    let mut heap_line = String::new();
    if heap_top > 0.0 && n > 0 {
        let y_of = |v: f64| -> f64 { 1000.0 - (v / heap_top).min(1.0) * 1000.0 };
        for i in 0..n {
            heap_line.push_str(&format!(
                "{} {:.1} {:.1} ",
                if i == 0 { "M" } else { "L" },
                x_of(i),
                y_of(points[i].heap_used)
            ));
        }
    }
    let mut heap_labels = Vec::new();
    for i in 0..=4 {
        let v = heap_top * (1.0 - i as f64 / 4.0) / heap_div;
        heap_labels.push(LabelItem {
            text: format!("{:.1}", v).into(),
            frac: i as f32 / 4.0,
        });
    }

    CpuChart {
        line,
        fill,
        labels,
        top,
        heap_line,
        heap_labels,
        heap_unit: heap_unit.to_string(),
    }
}

fn chart_paths(hist: &VecDeque<Sample>) -> (String, String, String, String, Vec<LabelItem>, String) {
    let top = hist
        .iter()
        .map(|s| s.heap_used.max(s.old_used).max(s.meta_used))
        .fold(100.0f64, |a, b| a.max(b))
        * 1.15;
    let in_g = top >= 1024.0;
    let div = if in_g { 1024.0 } else { 1.0 };
    let unit = if in_g { "G" } else { "MB" };

    let mut grid = String::new();
    for i in 0..=4 {
        let y = 1000.0 * (i as f64) / 4.0;
        grid.push_str(&format!("M 0 {:.1} L 1000 {:.1} ", y, y));
    }

    let build = |pick: fn(&Sample) -> f64| -> String {
        if hist.len() < 2 {
            return String::new();
        }
        let n = hist.len();
        let mut s = String::new();
        for (i, sample) in hist.iter().enumerate() {
            let x = 1000.0 * (HISTORY_LEN - n + i) as f64 / (HISTORY_LEN - 1) as f64;
            let v = pick(sample).min(top);
            let y = 1000.0 - (v / top) * 1000.0;
            if i == 0 {
                s.push_str(&format!("M {:.1} {:.1} ", x, y));
            } else {
                s.push_str(&format!("L {:.1} {:.1} ", x, y));
            }
        }
        s
    };

    let heap = build(|s| s.heap_used);
    let old = build(|s| s.old_used);
    let meta = build(|s| s.meta_used);

    let mut labels = Vec::new();
    for i in 0..=4 {
        let v = top * (1.0 - i as f64 / 4.0) / div;
        let text = if in_g {
            format!("{:.1}", v)
        } else {
            format!("{:.0}", v)
        };
        labels.push(LabelItem {
            text: text.into(),
            frac: i as f32 / 4.0,
        });
    }

    (grid, heap, old, meta, labels, unit.to_string())
}

fn refresh_ui(ui: &MainWindow, app: &mut App) {
    // 回填自动探测到的 JDK 目录：界面 -> Rust 的方向本来就有（bin-changed），
    // 这里补上 Rust -> 界面，否则输入框一直是空的
    ui.set_jdk_bin(app.bin.clone().into());
    let proc_items: Vec<ProcItem> = app
        .procs
        .iter()
        .map(|p| ProcItem {
            pid: p.pid.clone().into(),
            label: format!("{}  {}  [{}]", p.pid, p.name, p.xmx).into(),
        })
        .collect();
    ui.set_procs(ModelRc::new(VecModel::from(proc_items)));

    let idx = app
        .procs
        .iter()
        .position(|p| p.pid == app.pid)
        .map(|i| i as i32)
        .unwrap_or(-1);
    ui.set_proc_index(idx);
    ui.set_proc_label(if idx >= 0 {
        let p = &app.procs[idx as usize];
        format!("{}  {}  [{}]", p.pid, p.name, p.xmx).into()
    } else {
        SharedString::from("(无)")
    });

    let args = if idx >= 0 {
        app.procs.get(idx as usize).map(|p| p.args.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    ui.set_jvm_args_len(args.chars().count() as i32);
    ui.set_jvm_args(args.clone().into());
    ui.set_pid_text(if app.pid.is_empty() {
        "-".into()
    } else {
        app.pid.clone().into()
    });

    // 监控
    ui.set_gc_ygc_text("-".into());
    ui.set_gc_fgc_text("-".into());
    if let Some(s) = app.history.back() {
        ui.set_heap_text(fmt_pair(s.heap_used, s.heap_cap).into());
        ui.set_old_text(fmt_pair(s.old_used, s.old_cap).into());
        ui.set_meta_text(fmt_pair(s.meta_used, s.meta_cap).into());
        ui.set_fgc_text(s.fgc.to_string().into());
        ui.set_ygc_line(format!("YGC {}   {:.2}s", s.ygc, s.ygct).into());
        ui.set_fgc_line(format!("FGC {}   {:.2}s", s.fgc, s.fgct).into());
        ui.set_gct_line(format!("GC 总耗时 {:.2}s", s.gct).into());
        ui.set_gc_ygc_text(format!("{} 次 · {:.2}s", s.ygc, s.ygct).into());
        ui.set_gc_fgc_text(format!("{} 次 · {:.2}s", s.fgc, s.fgct).into());
    }
    ui.set_gc_view_summary(app.gc_view_summary.clone().into());
    ui.set_gc_view_detail(app.gc_view_detail.clone().into());
    ui.set_gc_view_time(app.gc_view_time.clone().into());
    ui.set_gc_view_busy(app.gc_view_busy);
    let (grid, heap, old, meta, labels, unit) = chart_paths(&app.history);
    ui.set_chart_grid(grid.into());
    ui.set_chart_heap(heap.into());
    ui.set_chart_old(old.into());
    ui.set_chart_meta(meta.into());
    ui.set_chart_unit(unit.into());
    ui.set_chart_labels(ModelRc::new(VecModel::from(labels)));

    // 类占用
    let mut rows = app.class_rows.clone();
    if app.class_sort_mem {
        rows.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    } else {
        rows.sort_by(|a, b| b.instances.cmp(&a.instances));
    }
    let class_items: Vec<ClassRowItem> = rows
        .iter()
        .take(400)
        .map(|r| {
            let nm = pretty_class(&r.name);
            ClassRowItem {
                instances: r.instances.to_string().into(),
                mem: fmt_mem(r.bytes as f64 / 1048576.0).into(),
                clickable: hprof::type_code(&nm).is_some(),
                name: nm.into(),
            }
        })
        .collect();
    ui.set_class_rows(ModelRc::new(VecModel::from(class_items)));
    ui.set_sort_label(if app.class_sort_mem {
        "按内存".into()
    } else {
        "按实例数".into()
    });
    ui.set_array_visible((!app.array_label.is_empty() || !app.array_rows.is_empty()) as bool);
    ui.set_array_label(app.array_label.clone().into());
    ui.set_array_busy(app.array_busy);
    let array_items: Vec<ArrayRowItem> = app
        .array_rows
        .iter()
        .map(|a| ArrayRowItem {
            id: format!("{:x}", a.id).into(),
            len: a.len.to_string().into(),
            values: a.values.join(", ").into(),
        })
        .collect();
    ui.set_array_rows(ModelRc::new(VecModel::from(array_items)));

    // 分配
    let alloc_items: Vec<AllocRowItem> = app
        .alloc_rows
        .iter()
        .take(200)
        .enumerate()
        .map(|(i, h)| AllocRowItem {
            idx: (i + 1).to_string().into(),
            mem: fmt_mem(h.bytes / 1048576.0).into(),
            name: h.name.clone().into(),
        })
        .collect();
    ui.set_alloc_rows(ModelRc::new(VecModel::from(alloc_items)));
    ui.set_jfr_sec(app.jfr_sec as i32);
    ui.set_jfr_busy(app.jfr_busy);

    // 线程
    let order = |s: &str| match s {
        "BLOCKED" => 0,
        "RUNNABLE" => 1,
        "WAITING" => 2,
        "TIMED_WAITING" => 3,
        _ => 9,
    };
    let mut ts = app.threads.clone();
    if app.runnable_only {
        ts.retain(|t| t.state == "RUNNABLE");
    }
    ts.sort_by(|a, b| {
        // CPU 占比高的排前面，方便一眼看出谁在吃 CPU
        let pa = app.thread_pct.get(&a.name).copied().unwrap_or(0.0);
        let pb = app.thread_pct.get(&b.name).copied().unwrap_or(0.0);
        pb.partial_cmp(&pa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(order(&a.state).cmp(&order(&b.state)))
            .then(b.cpu_ms.partial_cmp(&a.cpu_ms).unwrap_or(std::cmp::Ordering::Equal))
    });
    let thread_items: Vec<ThreadRowItem> = ts
        .iter()
        .map(|t| ThreadRowItem {
            state: t.state.clone().into(),
            cpu: format!("{:.1}", t.cpu_ms).into(),
            cpu_percent: {
                let p = app.thread_pct.get(&t.name).copied().unwrap_or(0.0);
                if p >= 0.05 {
                    format!("{:.1}", p).into()
                } else {
                    "-".into()
                }
            },
            name: t.name.clone().into(),
            state_color: match t.state.as_str() {
                "BLOCKED" => slint::Color::from_rgb_u8(242, 97, 97),
                "RUNNABLE" => slint::Color::from_rgb_u8(79, 209, 139),
                _ => slint::Color::from_rgb_u8(215, 221, 232),
            },
            selected: t.name == app.selected_thread,
        })
        .collect();
    let thread_summary = if app.threads.is_empty() {
        String::new()
    } else if app.runnable_only {
        format!("运行线程 {} / 全部 {}", thread_items.len(), app.threads.len())
    } else {
        format!("共 {} 个线程", app.threads.len())
    };
    ui.set_thread_time(thread_summary.into());
    ui.set_thread_runnable_only(app.runnable_only);
    ui.set_threads(ModelRc::new(VecModel::from(thread_items)));
    ui.set_has_deadlock(!app.deadlock.is_empty());
    let dl = if app.deadlock.is_empty() {
        String::new()
    } else {
        format!(
            "检测到死锁！\n{}",
            app.deadlock
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(4)
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    ui.set_deadlock_text(dl.into());
    let detail_title: SharedString = if app.selected_thread.is_empty() {
        "点击上方线程查看调用栈".into()
    } else {
        app.selected_thread.clone().into()
    };
    ui.set_thread_detail_title(detail_title);
    ui.set_gc_detail(app.gc_detail.clone().into());
    if app.selected_thread.is_empty() {
        ui.set_thread_detail("".into());
    } else {
        ui.set_thread_detail(thread_segment(&app.thread_raw, &app.selected_thread).into());
    }

    // 网络
    ui.set_net_down_text(fmt_rate(app.net_down_bps).into());
    ui.set_net_up_text(fmt_rate(app.net_up_bps).into());
    if app.net_is_proc {
        ui.set_net_total_text(
            format!(
                "本进程累计 ↓ {} ↑ {}   ·   整机 ↓ {} ↑ {}",
                fmt_bytes(app.net_proc_total.0),
                fmt_bytes(app.net_proc_total.1),
                fmt_bytes(app.net.total_down),
                fmt_bytes(app.net.total_up)
            )
            .into(),
        );
        ui.set_net_source_text(format!("进程级 · PID {}", app.pid).into());
    } else {
        ui.set_net_total_text(
            format!(
                "整机累计 ↓ {}   ↑ {}",
                fmt_bytes(app.net.total_down),
                fmt_bytes(app.net.total_up)
            )
            .into(),
        );
        ui.set_net_source_text("整机网卡".into());
    }
    let (ngrid, ndown, nup, nlabels, nunit) = net_chart_paths(&app.net_hist);
    ui.set_net_chart_grid(ngrid.into());
    ui.set_net_chart_down(ndown.into());
    ui.set_net_chart_up(nup.into());
    ui.set_net_chart_labels(ModelRc::new(VecModel::from(nlabels)));
    ui.set_net_chart_unit(nunit.into());

    // CPU 时间线
    {
        let mut cpu_grid = String::new();
        for i in 0..=4 {
            let y = 1000.0 * (i as f64) / 4.0;
            cpu_grid.push_str(&format!("M 0 {:.1} L 1000 {:.1} ", y, y));
        }
        ui.set_cpu_grid(cpu_grid.into());
        let ch = cpu_curve(&app.cpu_line);
        ui.set_cpu_line(ch.line.into());
        ui.set_cpu_fill(ch.fill.into());
        ui.set_cpu_labels(ModelRc::new(VecModel::from(ch.labels)));
        ui.set_cpu_heap_line(ch.heap_line.into());
        ui.set_cpu_heap_labels(ModelRc::new(VecModel::from(ch.heap_labels)));
        ui.set_cpu_heap_unit(ch.heap_unit.into());
        ui.set_cpu_count(app.cpu_line.len() as i32);
        // 选中时刻的小圆点（坐标归一化到绘图区）
        match app.cpu_line.get(app.cpu_sel) {
            Some(p) if !app.cpu_line.is_empty() => {
                let n = app.cpu_line.len();
                ui.set_cpu_sel_x(if n > 1 {
                    app.cpu_sel as f32 / (n - 1) as f32
                } else {
                    0.5
                });
                ui.set_cpu_sel_y((1.0 - (p.total / ch.top).min(1.0)) as f32);
                ui.set_cpu_sel_visible(true);
            }
            _ => ui.set_cpu_sel_visible(false),
        }
        let rows: Vec<CpuThreadRow> = app
            .cpu_line
            .get(app.cpu_sel)
            .map(|p| {
                p.threads
                    .iter()
                    .map(|r| CpuThreadRow {
                        name: r.name.clone().into(),
                        pct: format!("{:.1}", r.pct).into(),
                        state: r.state.clone().into(),
                        top: r.top.clone().into(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        ui.set_cpu_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_cpu_recording(app.cpu_recording);
        let info = if app.cpu_line.is_empty() {
            "点「开始记录」持续刷新 CPU 利用率，点「关闭」停止".to_string()
        } else {
            let p = &app.cpu_line[app.cpu_sel.min(app.cpu_line.len() - 1)];
            let heap_txt = if p.heap_cap > 0.0 {
                format!(
                    " · 堆 {:.2}/{:.2} GB ({:.0}%)",
                    p.heap_used / 1024.0,
                    p.heap_cap / 1024.0,
                    p.heap_used / p.heap_cap * 100.0
                )
            } else {
                String::new()
            };
            format!(
                "第 {} 秒 / 共 {} 秒 · 进程总 CPU {:.1}%{} · {} 个线程在跑",
                app.cpu_sel + 1,
                app.cpu_line.len(),
                p.total,
                heap_txt,
                p.threads.len()
            )
        };
        ui.set_cpu_info(info.into());
    }

    ui.set_jvm_cpu_text(
        if app.jvm_cpu_pct >= 0.05 {
            format!("{:.1}%", app.jvm_cpu_pct).into()
        } else {
            "-".into()
        },
    );

    ui.set_status(app.status.clone().into());
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(feature = "snapshot")]
    let headless = if std::env::var("JEYE_SNAPSHOT").is_ok() {
        Some(hdsnap::install()?)
    } else {
        None
    };
    let ui = match MainWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            show_fatal(&format!("创建窗口失败：{}", e));
            return Err(e);
        }
    };
    let app = Rc::new(RefCell::new(App::new()));
    // 进程级流量采集：需要管理员权限，拿不到就自动回退到整机网卡计数
    {
        let mut a = app.borrow_mut();
        a.procnet = etw::ProcNet::start().map(std::sync::Arc::new);
    }

    // 标题栏先填上本进程自身的占用，之后每秒刷新
    {
        let mut st = procstat::SelfStat::new();
        let (_, mem) = st.sample();
        ui.set_win_title(title_with_stats(0.0, mem).into());
    }

    {
        let mut a = app.borrow_mut();
        a.refresh_procs();
        if !a.procs.is_empty() {
            a.select_proc(0);
        }
    }

    let ui_weak = ui.as_weak();
    let app_refresh = app.clone();
    ui.on_refresh_procs(move || {
        let mut a = app_refresh.borrow_mut();
        a.refresh_procs();
        if !a.pid.is_empty() {
            if let Some(i) = a.procs.iter().position(|p| p.pid == a.pid) {
                a.select_proc(i);
            }
        } else if !a.procs.is_empty() {
            a.select_proc(0);
        }
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_sel = app.clone();
    ui.on_select_proc(move |i| {
        let mut a = app_sel.borrow_mut();
        if i >= 0 {
            a.select_proc(i as usize);
        }
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_tab = app.clone();
    ui.on_tab_changed(move |tab| {
        let mut a = app_tab.borrow_mut();
        if tab == 5 && a.gc_view_time.is_empty() {
            a.refresh_gc_view(false);
        }
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let app_bin = app.clone();
    ui.on_bin_changed(move |s| {
        app_bin.borrow_mut().bin = s.to_string();
    });

    let ui_weak = ui.as_weak();
    let app_iv = app.clone();
    ui.on_interval_step(move |d| {
        let mut a = app_iv.borrow_mut();
        let v = (a.interval_ms as i64 + d as i64).clamp(200, 10000) as u64;
        a.interval_ms = v;
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_interval_ms(v as i32);
        }
    });

    let ui_weak = ui.as_weak();
    let app_copy = app.clone();
    ui.on_copy_args(move || {
        let mut a = app_copy.borrow_mut();
        let idx = a.procs.iter().position(|p| p.pid == a.pid);
        if let Some(i) = idx {
            copy_text(&a.procs[i].args);
            a.status = "JVM 参数已复制".into();
        } else {
            a.status = "没有可复制的参数".into();
        }
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
    });

    let ui_weak = ui.as_weak();
    let app_copy_thread = app.clone();
    ui.on_copy_thread(move || {
        let mut a = app_copy_thread.borrow_mut();
        let text = if a.selected_thread.is_empty() {
            a.thread_raw.clone()
        } else {
            thread_stack(&a.thread_raw, &a.selected_thread)
        };
        if text.trim().is_empty() {
            a.status = "没有可复制的调用栈".into();
        } else {
            copy_text(&text);
            a.status = format!("调用栈已复制：{} 字符", text.len());
        }
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
    });

    let ui_weak = ui.as_weak();
    let app_c = app.clone();
    ui.on_refresh_class(move || {
        let mut a = app_c.borrow_mut();
        a.refresh_class();
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
    });

    let app_sort = app.clone();
    ui.on_toggle_sort(move || {
        let mut a = app_sort.borrow_mut();
        a.class_sort_mem = !a.class_sort_mem;
    });

    let ui_weak = ui.as_weak();
    let app_pick = app.clone();
    ui.on_pick_class(move |name| {
        let mut a = app_pick.borrow_mut();
        a.query_array(&name);
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_jfr = app.clone();
    ui.on_start_jfr(move || {
        let mut a = app_jfr.borrow_mut();
        a.start_jfr_sample();
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_jfr_busy(a.jfr_busy);
            ui.set_status(a.status.clone().into());
        }
    });

    let ui_weak = ui.as_weak();
    let app_js = app.clone();
    ui.on_jfr_step(move |d| {
        let mut a = app_js.borrow_mut();
        a.jfr_sec = (a.jfr_sec as i64 + d as i64).clamp(3, 120) as u32;
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_jfr_sec(a.jfr_sec as i32);
        }
    });

    let ui_weak = ui.as_weak();
    let app_t = app.clone();
    ui.on_refresh_thread(move || {
        let mut a = app_t.borrow_mut();
        a.refresh_thread();
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
    });

    let ui_weak = ui.as_weak();
    let app_gc_refresh = app.clone();
    ui.on_refresh_gc(move || {
        let mut a = app_gc_refresh.borrow_mut();
        a.refresh_gc_view(false);
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_gc_sample = app.clone();
    ui.on_sample_gc(move || {
        let mut a = app_gc_sample.borrow_mut();
        a.refresh_gc_view(true);
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_filter = app.clone();
    ui.on_toggle_runnable(move || {
        let mut a = app_filter.borrow_mut();
        a.runnable_only = !a.runnable_only;
        if a.runnable_only
            && a.threads.iter().any(|t| {
                t.name == a.selected_thread && t.state != "RUNNABLE"
            })
        {
            a.selected_thread.clear();
            a.gc_detail.clear();
        }
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_cpuline = app.clone();
    ui.on_cpu_record(move || {
        let mut a = app_cpuline.borrow_mut();
        a.start_cpu_record();
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_cpuline = app.clone();
    ui.on_cpu_select(move |x| {
        let mut a = app_cpuline.borrow_mut();
        if a.cpu_line.is_empty() {
            return;
        }
        let n = a.cpu_line.len() as f32;
        let idx = (x.clamp(0.0, 1.0) * (n - 1.0)).round() as usize;
        a.cpu_sel = idx.min(a.cpu_line.len() - 1);
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_cpuline = app.clone();
    ui.on_cpu_stop(move || {
        let mut a = app_cpuline.borrow_mut();
        a.stop_cpu_record();
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_pt = app.clone();
    ui.on_pick_thread(move |name| {
        let mut a = app_pt.borrow_mut();
        a.selected_thread = name.to_string();
        a.gc_detail.clear();
        // GC 线程是 JVM 原生线程，没有 Java 栈，改用 GC 诊断信息
        if gcstat::is_gc_thread(name.as_str()) {
            let (bin, pid, tx, out) = (
                a.bin.clone(),
                a.pid.clone(),
                a.tx.clone(),
                a.out_dir.clone(),
            );
            std::thread::spawn(move || {
                // 先把堆状态秒回，GC 活动需要一次短 JFR 采样，稍后再补上
                let heap = gcstat::heap_info(&bin, &pid);
                let mut text = String::new();
                if !heap.is_empty() {
                    text.push_str("【堆状态】");
                    let summary = gcstat::heap_summary(&gcstat::parse_heap(&heap));
                    if !summary.is_empty() {
                        text.push(' ');
                        text.push_str(&summary);
                    }
                    text.push('\n');
                    text.push_str(&heap);
                    text.push_str("\n\n");
                }
                let _ = tx.send(Msg::GcDetail(text.clone()));
                // GC 活动需要一次短 JFR 采样，稍后补上
                let act = gcstat::gc_activity(&bin, &pid, &out);
                if !act.is_empty() {
                    text.push_str("【GC 活动】\n");
                    text.push_str(&act);
                }
                let _ = tx.send(Msg::GcDetail(text));
            });
        }
        if let Some(ui) = ui_weak.upgrade() {
            refresh_ui(&ui, &mut a);
        }
    });

    let ui_weak = ui.as_weak();
    let app_gc = app.clone();
    ui.on_full_gc(move || {
        let mut a = app_gc.borrow_mut();
        if a.pid.is_empty() {
            a.status = "请先选择一个进程".into();
            a.dirty = true;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status(a.status.clone().into());
            }
            return;
        }
        let (bin, pid, tx) = (a.bin.clone(), a.pid.clone(), a.tx.clone());
        a.status = "已请求 Full GC".into();
        a.dirty = true;
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
        std::thread::spawn(move || {
            let r = jvm::jcmd(&bin, &pid, "GC.run", None);
            let msg = if r.trim().is_empty() { "Full GC 已执行".to_string() } else { r.trim().to_string() };
            let _ = tx.send(Msg::JfrDone(msg));
        });
    });

    let ui_weak = ui.as_weak();
    let app_hd = app.clone();
    ui.on_heap_dump(move || {
        let mut a = app_hd.borrow_mut();
        if a.pid.is_empty() {
            a.status = "请先选择一个进程".into();
            a.dirty = true;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status(a.status.clone().into());
            }
            return;
        }
        let (bin, pid, tx) = (a.bin.clone(), a.pid.clone(), a.tx.clone());
        let path = format!("{}/heap_{}_{}.hprof", a.out_dir, a.pid, now().replace(':', ""));
        a.status = format!("正在生成堆转储：{}", path);
        a.dirty = true;
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
        std::thread::spawn(move || {
            let r = jvm::jcmd(&bin, &pid, "GC.heap_dump", Some(&path));
            let msg = if r.trim().is_empty() || r.contains("Dumping") {
                format!("堆转储完成：{}", path)
            } else {
                format!("堆转储：{}", r.trim())
            };
            let _ = tx.send(Msg::JfrDone(msg));
        });
    });

    let ui_weak = ui.as_weak();
    let app_td = app.clone();
    ui.on_thread_dump(move || {
        let mut a = app_td.borrow_mut();
        if a.pid.is_empty() {
            a.status = "请先选择一个进程".into();
            a.dirty = true;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status(a.status.clone().into());
            }
            return;
        }
        let (bin, pid, out, tx) = (a.bin.clone(), a.pid.clone(), a.out_dir.clone(), a.tx.clone());
        let path = format!("{}/thread_{}_{}.txt", out, pid, now().replace(':', ""));
        a.status = "正在保存线程转储...".into();
        a.dirty = true;
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
        std::thread::spawn(move || {
            let raw = jvm::jcmd(&bin, &pid, "Thread.print", None);
            let _ = std::fs::write(&path, &raw);
            let _ = tx.send(Msg::JfrDone(format!("线程转储已保存：{}", path)));
        });
    });

    let ui_weak = ui.as_weak();
    let app_csv = app.clone();
    ui.on_export_csv(move || {
        let mut a = app_csv.borrow_mut();
        let path = format!(
            "{}/jvm_samples_{}_{}.csv",
            a.out_dir,
            a.pid,
            now().replace(':', "")
        );
        let mut csv =
            String::from("堆已用MB,堆上限MB,老年代已用MB,元空间已用MB,YGC,FGC,GC总耗时秒\n");
        for s in &a.history {
            csv.push_str(&format!(
                "{:.1},{:.0},{:.1},{:.1},{},{},{:.3}\n",
                s.heap_used, s.heap_cap, s.old_used, s.meta_used, s.ygc, s.fgc, s.gct
            ));
        }
        let _ = std::fs::write(&path, csv);
        a.status = format!("已导出 {} 条采样到 {}", a.history.len(), path);
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(a.status.clone().into());
        }
    });

    {
        let mut a = app.borrow_mut();
        refresh_ui(&ui, &mut a);
    }

    let ui_weak = ui.as_weak();
    let app_tick = app.clone();
    let stat = Rc::new(RefCell::new(procstat::SelfStat::new()));
    let stat_count = Rc::new(Cell::new(0u32));
    let net_count = Rc::new(Cell::new(0u32));
    let thread_count = Rc::new(Cell::new(0u32));
    let tick = Timer::default();
    tick.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        let mut a = app_tick.borrow_mut();
        a.drain();

        // 网络流量：同样每秒采样一次
        let m = net_count.get() + 1;
        net_count.set(m);
        if m % 2 == 0 {
            let (down, up) = a.sample_net();
            a.net_down_bps = down;
            a.net_up_bps = up;
            a.net_hist.push_back(NetSample { down, up });
            while a.net_hist.len() > HISTORY_LEN {
                a.net_hist.pop_front();
            }
            a.dirty = true;
        }

        if a.dirty {
            a.dirty = false;
            refresh_ui(&ui, &mut a);
        }
        // 标题栏的 CPU / 内存占用：每 2 个 tick（1 秒）刷新一次
        let n = stat_count.get() + 1;
        stat_count.set(n);
        if n % 2 == 0 {
            let (cpu, mem) = stat.borrow_mut().sample();
            ui.set_win_title(title_with_stats(cpu, mem).into());
            // 被监控 JVM 的总 CPU
            let jpid = a.pid.clone();
            if let Ok(p) = jpid.parse::<u32>() {
                a.jvm_cpu_pct = a.jvm_cpu.sample(p);
                a.dirty = true;
            }
        }

        // 线程 CPU 明细：每 10 个 tick（5 秒）抓一次 jcmd Thread.print
        let tk = thread_count.get() + 1;
        thread_count.set(tk);
        if tk % 10 == 0 && !a.pid.is_empty() && !a.thread_busy {
            a.thread_busy = true;
            let (bin, pid, tx) = (a.bin.clone(), a.pid.clone(), a.tx.clone());
            std::thread::spawn(move || {
                let (threads, _dl, raw) = jvm::thread_dump(&bin, &pid);
                let _ = tx.send(Msg::ThreadTick(threads, raw));
            });
        }
    });

    #[cfg(feature = "snapshot")]
    {
        if let Some(h) = headless {
            let out = std::env::var("JEYE_SNAPSHOT").unwrap_or_else(|_| ".".into());
            let r = hdsnap::run(&ui, &h, &out);
            drop(tick);
            return r;
        }
    }

    let r = ui.run();
    if let Err(e) = &r {
        show_fatal(&format!("事件循环异常退出：{}", e));
    }
    drop(tick);
    r
}
