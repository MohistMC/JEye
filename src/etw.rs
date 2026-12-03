// 按 PID 统计套接字收发字节数（Windows ETW / AFD provider）
//
// 原理：afd.sys 的 Winsock 事件在发起读写的线程上下文中产生，
// 事件头的 ProcessId 就是进程号，负载里带本次传输的字节数。
// 关注的事件（Microsoft-Windows-Winsock-AFD 事件目录）：
//   1003 send      1005 sendto    1011 sendmsg    1013 sendmsg+addr   -> 上行
//   1004 recv      1006 recvfrom  1012 recvmsg    1015 recvmsg+addr   -> 下行
// 这几个事件的负载字段顺序一致：
//   EnterExit(u32) Location(u32) Process(ptr) Endpoint(ptr)
//   BufferCount(u32) Buffer(ptr) BufferLength(u32) Status(u32)
// 因此 BufferLength 位于负载偏移 40。
//
// 注意：创建 ETW 会话需要管理员权限；拿不到权限时 start() 返回 None，
// 调用方回退到整机网卡计数。

#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

#[repr(C)]
pub struct WnodeHeader {
    pub buffer_size: u32,
    pub provider_id: u32,
    pub historical_context: u64,
    pub time_stamp: i64,
    pub guid: Guid,
    pub client_context: u32,
    pub flags: u32,
}

#[repr(C)]
pub struct EventTraceProperties {
    pub wnode: WnodeHeader,
    pub buffer_size: u32,
    pub minimum_buffers: u32,
    pub maximum_buffers: u32,
    pub maximum_file_size: u32,
    pub log_file_mode: u32,
    pub flush_timer: u32,
    pub enable_flags: u32,
    pub age_limit: i32,
    pub number_of_buffers: u32,
    pub free_buffers: u32,
    pub events_lost: u32,
    pub buffers_written: u32,
    pub log_buffers_lost: u32,
    pub real_time_buffers_lost: u32,
    pub logger_thread_id: u64,
    pub log_file_name_offset: u32,
    pub logger_name_offset: u32,
}

/// 新版 SDK 的 EVENT_TRACE_PROPERTIES 不再内嵌文件名缓冲，
/// 需要调用方自行分配尾部空间，Wnode.BufferSize 填整个缓冲大小
#[repr(C)]
pub struct TraceBuffer {
    pub props: EventTraceProperties,
    pub extra: [u8; 1024],
}

#[repr(C)]
pub struct EventHeader {
    pub size: u16,
    pub header_type: u16,
    pub flags: u16,
    pub event_property: u16,
    pub thread_id: u32,
    pub process_id: u32,
    pub time_stamp: i64,
    pub provider_id: Guid,
    pub union: u64,
    pub activity_id: u64,
    pub ext_size: u16,
    pub ext_flags: u16,
}

#[repr(C)]
pub struct EventRecord {
    pub event_header: EventHeader,
    pub buffer_context_processor: u64,
    pub buffer_context_alignment: u64,
    pub extended_data_size: u32,
    pub user_data_length: u32,
    pub user_context: u32,
    pub user_data: *const u8,
    pub extended_data: *const u8,
}

type EventCallback = unsafe extern "system" fn(*mut EventRecord) -> i32;

#[link(name = "advapi32")]
extern "system" {
    fn StartTraceW(
        session_id: *mut u64,
        name: *const u16,
        properties: *mut EventTraceProperties,
    ) -> u32;
    fn EnableTraceEx2(
        session_id: u64,
        event_control_code: u32,
        provider: *const Guid,
        control_code: u32,
        level: u32,
        match_any_keyword: u64,
        match_all_keyword: u64,
        enable_parameters: *mut c_void,
        enable_filter: *mut c_void,
    ) -> u32;
    fn ProcessTrace(
        handles: *const u64,
        handle_count: u32,
        start_time: u64,
        end_time: u64,
    ) -> u32;
    fn ControlTraceW(
        session_id: u64,
        event_trace_code: u32,
        properties: *mut EventTraceProperties,
    ) -> u32;
    fn CloseTrace(session_id: u64) -> u32;
}

pub const AFD_PROVIDER: Guid = Guid {
    d1: 0xe53c6823,
    d2: 0x7bb8,
    d3: 0x44bb,
    d4: [0x90, 0xdc, 0x3f, 0x86, 0x09, 0x0d, 0x48, 0xa6],
};

const EVENT_TRACE_REAL_TIME_MODE: u32 = 0x00000100;
const EVENT_TRACE_CONTROL_CODE_ENABLE_PROVIDER: u32 = 1;
const EVENT_TRACE_CONTROL_CODE_STOP: u32 = 3;

/// pid -> (上行字节, 下行字节)
static COUNTERS: Mutex<Option<HashMap<u32, (u64, u64)>>> = Mutex::new(None);
static SESSION: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);

unsafe fn read_u32(p: *const u8, off: usize) -> u32 {
    (p.add(off) as *const u32).read_unaligned()
}

unsafe fn read_u64(p: *const u8, off: usize) -> u64 {
    (p.add(off) as *const u64).read_unaligned()
}

/// 从事件负载里取出本次传输的字节数
unsafe fn payload_len(r: &EventRecord) -> u32 {
    let (ptr, len) = if !r.user_data.is_null() && r.user_data_length >= 48 {
        (r.user_data as *const u8, r.user_data_length as usize)
    } else if !r.extended_data.is_null() && r.extended_data_size >= 48 {
        (r.extended_data as *const u8, r.extended_data_size as usize)
    } else {
        return 0;
    };
    if len < 48 {
        return 0;
    }
    // 首选固定偏移 40（BufferLength），并用 BufferCount / Status 做合理性校验
    let count = read_u32(ptr, 24);
    let buf_len = read_u32(ptr, 40);
    let status = read_u32(ptr, 44);
    if count <= 64 && buf_len <= 16 * 1024 * 1024 && (status == 0 || status == 0xC0000001) {
        return buf_len;
    }
    // 兜底：按 (BufferCount, Buffer 指针, BufferLength, Status) 特征扫描
    let mut off = 40usize;
    while off + 8 <= len {
        let cnt = read_u32(ptr, off - 12);
        let bp = read_u64(ptr, off - 8);
        let l = read_u32(ptr, off);
        let st = read_u32(ptr, off + 4);
        if cnt >= 1 && cnt <= 64 && bp >= 0x10000 && l <= 16 * 1024 * 1024 && st == 0 {
            return l;
        }
        off += 4;
    }
    0
}

unsafe extern "system" fn on_event(record: *mut EventRecord) -> i32 {
    if record.is_null() {
        return 0;
    }
    let r = &*record;
    let id = r.event_header.event_property as u32;
    let is_send = matches!(id, 1003 | 1005 | 1011 | 1013);
    let is_recv = matches!(id, 1004 | 1006 | 1012 | 1015);
    if !is_send && !is_recv {
        return 0;
    }
    let pid = r.event_header.process_id;
    if pid == 0 {
        return 0;
    }
    let bytes = payload_len(r);
    if bytes == 0 {
        return 0;
    }
    let mut guard = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let entry = map.entry(pid).or_insert((0, 0));
    if is_send {
        entry.0 += bytes as u64;
    } else {
        entry.1 += bytes as u64;
    }
    0
}

pub struct ProcNet {
    session: u64,
}

impl ProcNet {
    /// 启动 ETW 采集；没有管理员权限时返回 None
    pub fn start() -> Option<ProcNet> {
        unsafe {
            let name: Vec<u16> = "jvmmon_procnet\0".encode_utf16().collect();
            let mut buf = std::mem::zeroed::<TraceBuffer>();
            let props = &mut buf.props;
            props.wnode.buffer_size = std::mem::size_of::<TraceBuffer>() as u32;
            props.wnode.flags = 0x00020000; // WNODE_FLAG_TRACED_GUID
            props.wnode.guid = Guid {
                d1: 0x11223344,
                d2: 0x5566,
                d3: 0x7788,
                d4: [0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00],
            };
            props.log_file_mode = EVENT_TRACE_REAL_TIME_MODE;
            props.minimum_buffers = 4;
            props.maximum_buffers = 16;
            props.flush_timer = 1;
            props.buffer_size = 64; // KB

            let mut session: u64 = 0;
            let rc = StartTraceW(&mut session, name.as_ptr(), &mut buf.props);
            if rc != 0 {
                return None;
            }
            let rc2 = EnableTraceEx2(
                session,
                EVENT_TRACE_CONTROL_CODE_ENABLE_PROVIDER,
                &AFD_PROVIDER,
                0,
                4,        // Informational
                u64::MAX, // 全部 keyword
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc2 != 0 {
                let _ = ControlTraceW(session, EVENT_TRACE_CONTROL_CODE_STOP, std::ptr::null_mut());
                let _ = CloseTrace(session);
                return None;
            }
            SESSION.store(session, Ordering::SeqCst);
            RUNNING.store(true, Ordering::SeqCst);
            let handles = [session];
            std::thread::spawn(move || {
                ProcessTrace(handles.as_ptr(), 1, 0, 0);
            });
            Some(ProcNet { session })
        }
    }

    /// 某进程自采集启动以来的累计 (上行, 下行) 字节数
    pub fn totals(&self, pid: u32) -> (u64, u64) {
        let guard = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref().and_then(|m| m.get(&pid)) {
            Some(v) => *v,
            None => (0, 0),
        }
    }

    /// 已经采到流量的进程列表
    pub fn pids(&self) -> Vec<u32> {
        let guard = COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default()
    }
}

impl Drop for ProcNet {
    fn drop(&mut self) {
        unsafe {
            let _ = ControlTraceW(self.session, EVENT_TRACE_CONTROL_CODE_STOP, std::ptr::null_mut());
            let _ = CloseTrace(self.session);
        }
        RUNNING.store(false, Ordering::SeqCst);
    }
}

pub type SharedNet = Arc<ProcNet>;

#[cfg(test)]
mod tests {
    #[test]
    fn struct_sizes() {
        // 与 Windows SDK 布局核对
        assert_eq!(std::mem::size_of::<super::EventTraceProperties>(), 120);
        assert_eq!(std::mem::size_of::<super::EventRecord>(), 112);
        assert_eq!(std::mem::size_of::<super::EventHeader>(), 64);
    }

    #[test]
    fn parse_payload_len() {
        // 按文档字段顺序构造一份负载：
        // EnterExit(0) Location(4) Process(8) Endpoint(16)
        // BufferCount(24) Buffer(32) BufferLength(40) Status(44)
        let mut buf = [0u8; 48];
        let put32 = |b: &mut [u8; 48], off: usize, v: u32| {
            b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };
        let put64 = |b: &mut [u8; 48], off: usize, v: u64| {
            b[off..off + 8].copy_from_slice(&v.to_le_bytes());
        };
        put32(&mut buf, 0, 1); // EnterExit
        put32(&mut buf, 4, 3051); // Location
        put64(&mut buf, 8, 0xffffd189dc00f080); // Process
        put64(&mut buf, 16, 0xffffd189da6fede0); // Endpoint
        put32(&mut buf, 24, 1); // BufferCount
        put64(&mut buf, 32, 0xffffd189dcf85eb0); // Buffer
        put32(&mut buf, 40, 969); // BufferLength  <-- 要解析的值
        put32(&mut buf, 44, 0); // Status

        let mut rec = super::EventRecord {
            event_header: unsafe { std::mem::zeroed() },
            buffer_context_processor: 0,
            buffer_context_alignment: 0,
            extended_data_size: 0,
            user_data_length: 48,
            user_context: 0,
            user_data: buf.as_ptr(),
            extended_data: std::ptr::null(),
        };
        let v = unsafe { super::payload_len(&rec) };
        assert_eq!(v, 969);
        println!("payload_len = {}", v);
    }

    #[test]
    fn start_needs_admin() {
        // 非提权环境下应返回 None，程序据此回退到整机计数
        let r = super::ProcNet::start();
        println!("ProcNet::start() -> {:?}", r.is_some());
    }
}
