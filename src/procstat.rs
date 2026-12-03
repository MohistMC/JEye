// 本进程自身的 CPU / 内存占用，供标题栏显示
//
// CPU 取 GetProcessTimes 的内核态+用户态累计时间，按两次采样之间的增量算；
// 百分比按整机逻辑核数归一化（100% = 整机跑满），与任务管理器口径一致。
// 内存取工作集（WorkingSetSize），与任务管理器"内存"列口径一致。

use std::collections::HashMap;
use std::time::Instant;

/// 逻辑核数，用来把 CPU 时间折算成"整机百分比"（上限 100%）
fn cpu_cores() -> f64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0)
}

pub struct SelfStat {
    last_cpu: u64,
    last_time: Instant,
    pub cpu_percent: f64,
    pub mem_bytes: u64,
}

impl SelfStat {
    pub fn new() -> Self {
        SelfStat {
            last_cpu: imp::cpu_time(),
            last_time: Instant::now(),
            cpu_percent: 0.0,
            mem_bytes: 0,
        }
    }

    /// 采样一次，返回 (占单核的 CPU 百分比, 工作集内存字节数)
    pub fn sample(&mut self) -> (f64, u64) {
        let cpu = imp::cpu_time();
        let now = Instant::now();
        let dt_cpu = cpu.saturating_sub(self.last_cpu) as f64 / 1e7; // 100ns 单位 -> 秒
        let dt_wall = now.duration_since(self.last_time).as_secs_f64();
        self.last_cpu = cpu;
        self.last_time = now;
        if dt_wall >= 0.05 {
            self.cpu_percent = (dt_cpu / dt_wall * 100.0 / cpu_cores()).clamp(0.0, 100.0);
        }
        self.mem_bytes = imp::mem_used();
        (self.cpu_percent, self.mem_bytes)
    }
}

// 任意进程的 CPU 占用采样器（占单核百分比，100% = 吃满一个核心）
pub struct ProcCpu {
    last: u64,
    last_time: Instant,
}

impl ProcCpu {
    pub fn new() -> Self {
        Self {
            last: 0,
            last_time: Instant::now(),
        }
    }

    /// 采样指定进程的 CPU 占用（%）
    pub fn sample(&mut self, pid: u32) -> f64 {
        let now = Instant::now();
        let Some(cur) = imp::process_cpu_time(pid) else {
            return 0.0;
        };
        if self.last == 0 {
            self.last = cur;
            self.last_time = now;
            return 0.0;
        }
        let dt = now.duration_since(self.last_time).as_secs_f64();
        let d = cur.saturating_sub(self.last);
        self.last = cur;
        self.last_time = now;
        if dt < 0.2 {
            return 0.0;
        }
        // d 的单位是 100ns
        (d as f64 / 1e7) / dt * 100.0 / cpu_cores()
    }
}

// 任意进程的逐线程 CPU 采样器：直接读系统线程的累计 CPU 时间做差，
// 比 JFR 采样精确（不受 JVM 采样周期与 native 阻塞影响）
pub struct ThreadCpu {
    last_proc: u64,
    last_threads: HashMap<u32, u64>,
    last_time: Instant,
}

impl ThreadCpu {
    pub fn new() -> Self {
        ThreadCpu {
            last_proc: 0,
            last_threads: HashMap::new(),
            last_time: Instant::now(),
        }
    }

    /// 采样一次，返回 (进程总 CPU%, 各系统线程的 CPU%)；第一次调用只建立基线
    pub fn sample(&mut self, pid: u32) -> (f64, Vec<(u32, f64)>) {
        let now = Instant::now();
        let cur_proc = imp::process_cpu_time(pid).unwrap_or(0);
        let cur_threads = imp::thread_cpu_times(pid);
        let dt = now.duration_since(self.last_time).as_secs_f64();
        let baseline = self.last_proc == 0 && self.last_threads.is_empty();
        let cores = cpu_cores();
        let mut total = 0.0;
        let mut rows: Vec<(u32, f64)> = Vec::new();
        if !baseline && dt >= 0.2 {
            total = (cur_proc.saturating_sub(self.last_proc) as f64 / 1e7 / dt * 100.0 / cores)
                .clamp(0.0, 100.0);
            for (tid, cur) in &cur_threads {
                let prev = self.last_threads.get(tid).copied().unwrap_or(*cur);
                let pct = (cur.saturating_sub(prev) as f64 / 1e7 / dt * 100.0 / cores)
                    .clamp(0.0, 100.0);
                if pct >= 0.05 {
                    rows.push((*tid, pct));
                }
            }
        }
        self.last_proc = cur_proc;
        self.last_threads = cur_threads;
        self.last_time = now;
        rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        (total, rows)
    }
}

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        peak_paged_pool_usage: usize,
        paged_pool_usage: usize,
        peak_non_paged_pool_usage: usize,
        non_paged_pool_usage: usize,
        peak_pagefile_usage: usize,
        pagefile_usage: usize,
        peak_virtual_size: usize,
        virtual_size: usize,
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry32 {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_pid: u32,
        base_pri: i32,
        delta_pri: i32,
        flags: u32,
    }

    const TH32CS_SNAPTHREAD: u32 = 0x00000004;
    const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x0800;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn OpenProcess(access: u32, inherit: u32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetProcessTimes(
            process: *mut c_void,
            creation_time: *mut i64,
            exit_time: *mut i64,
            kernel_time: *mut i64,
            user_time: *mut i64,
        ) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry32) -> i32;
        fn OpenThread(access: u32, inherit: i32, tid: u32) -> *mut c_void;
        fn GetThreadTimes(
            thread: *mut c_void,
            creation_time: *mut i64,
            exit_time: *mut i64,
            kernel_time: *mut i64,
            user_time: *mut i64,
        ) -> i32;
    }

    #[link(name = "psapi")]
    extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    /// 累计 CPU 时间（内核态 + 用户态），单位 100ns
    pub fn cpu_time() -> u64 {
        let mut creation: i64 = 0;
        let mut exit: i64 = 0;
        let mut kernel: i64 = 0;
        let mut user: i64 = 0;
        unsafe {
            if GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            ) != 0
            {
                (kernel.max(0) as u64).saturating_add(user.max(0) as u64)
            } else {
                0
            }
        }
    }

    /// 指定进程的累计 CPU 时间（内核态 + 用户态），单位 100ns
    pub fn process_cpu_time(pid: u32) -> Option<u64> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut creation: i64 = 0;
            let mut exit: i64 = 0;
            let mut kernel: i64 = 0;
            let mut user: i64 = 0;
            let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
            CloseHandle(h);
            if ok == 0 {
                return None;
            }
            Some((kernel.max(0) as u64).saturating_add(user.max(0) as u64))
        }
    }

    /// 指定进程所有线程的累计 CPU 时间（内核态 + 用户态），单位 100ns
    pub fn thread_cpu_times(pid: u32) -> HashMap<u32, u64> {
        let mut m = HashMap::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap.is_null() || snap as isize == -1 {
                return m;
            }
            let mut e = ThreadEntry32 {
                size: std::mem::size_of::<ThreadEntry32>() as u32,
                ..Default::default()
            };
            let mut ok = Thread32First(snap, &mut e);
            while ok != 0 {
                if e.owner_pid == pid {
                    let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, e.thread_id);
                    if !h.is_null() {
                        let mut creation: i64 = 0;
                        let mut exit: i64 = 0;
                        let mut kernel: i64 = 0;
                        let mut user: i64 = 0;
                        if GetThreadTimes(h, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                            m.insert(
                                e.thread_id,
                                (kernel.max(0) as u64).saturating_add(user.max(0) as u64),
                            );
                        }
                        CloseHandle(h);
                    }
                }
                ok = Thread32Next(snap, &mut e);
            }
            CloseHandle(snap);
        }
        m
    }

    /// 工作集（物理内存占用）字节数
    pub fn mem_used() -> u64 {
        let mut c = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ..Default::default()
        };
        unsafe {
            if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
                c.working_set_size as u64
            } else {
                0
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::collections::HashMap;

    /// 指定进程的累计 CPU 时间，单位 100ns
    pub fn process_cpu_time(pid: u32) -> Option<u64> {
        let text = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        let tail = match text.rfind(')') {
            Some(i) => &text[i + 1..],
            None => &text[..],
        };
        let f: Vec<&str> = tail.split_whitespace().collect();
        let utime = f.get(11)?.parse::<u64>().ok()?;
        let stime = f.get(12)?.parse::<u64>().ok()?;
        // 常见 clock tick 为 100Hz，1 tick = 10ms = 100000 个 100ns
        Some((utime + stime).saturating_mul(100_000))
    }

    /// 指定进程所有线程的累计 CPU 时间，单位 100ns（key = 系统线程 ID）
    pub fn thread_cpu_times(pid: u32) -> HashMap<u32, u64> {
        let mut m = HashMap::new();
        let dir = format!("/proc/{}/task", pid);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return m;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(tid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(format!("{}/{}/stat", dir, name)) else {
                continue;
            };
            let tail = match text.rfind(')') {
                Some(i) => &text[i + 1..],
                None => &text[..],
            };
            let f: Vec<&str> = tail.split_whitespace().collect();
            let utime = f.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let stime = f.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            m.insert(tid, (utime + stime).saturating_mul(100_000));
        }
        m
    }

    /// 累计 CPU 时间（用户态 + 内核态），单位 100ns
    pub fn cpu_time() -> u64 {
        let stat = match std::fs::read_to_string("/proc/self/stat") {
            Ok(s) => s,
            Err(_) => return 0,
        };
        // comm 字段可能含空格，取最后一个 ')' 之后的字段
        let tail = match stat.rfind(')') {
            Some(i) => &stat[i + 1..],
            None => &stat[..],
        };
        let fields: Vec<&str> = tail.split_whitespace().collect();
        // stat 中 utime 是第 14 个字段，去掉前导的 '(' 字段后下标为 11
        let utime = fields.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let stime = fields.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        // 常见 clock tick 为 100Hz，1 tick = 10ms = 100_000 个 100ns
        (utime + stime).saturating_mul(100_000)
    }

    /// 驻留内存字节数
    pub fn mem_used() -> u64 {
        let statm = match std::fs::read_to_string("/proc/self/statm") {
            Ok(s) => s,
            Err(_) => return 0,
        };
        let resident = statm
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        resident * 4096
    }
}
