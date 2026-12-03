// 网卡流量统计：读取各网卡的字节计数器，按采样间隔算上下行速率
//
// Windows: GetIfTable2 (iphlpapi.dll)，结构体布局照抄 Windows SDK 的 netioapi.h
//          排除回环网卡和隧道网卡，避免重复计数
// Linux:   /proc/net/dev
//
// 速率以 B/s 为内部单位，显示时再换算 KB/s、MB/s。

use std::time::Instant;

pub struct NetStat {
    last_in: u64,
    last_out: u64,
    last_time: Instant,
    /// 下行速率（字节/秒）
    pub down_bps: f64,
    /// 上行速率（字节/秒）
    pub up_bps: f64,
    /// 自程序启动起的累计流量
    pub total_down: u64,
    pub total_up: u64,
}

impl NetStat {
    pub fn new() -> Self {
        let (rx, tx) = imp::counters();
        Self {
            last_in: rx,
            last_out: tx,
            last_time: Instant::now(),
            down_bps: 0.0,
            up_bps: 0.0,
            total_down: 0,
            total_up: 0,
        }
    }

    /// 采样一次，返回 (下行 B/s, 上行 B/s)
    pub fn sample(&mut self) -> (f64, f64) {
        let (rx, tx) = imp::counters();
        let now = Instant::now();
        let dt = now.duration_since(self.last_time).as_secs_f64();
        let d_in = rx.saturating_sub(self.last_in);
        let d_out = tx.saturating_sub(self.last_out);
        self.last_in = rx;
        self.last_out = tx;
        self.last_time = now;
        if dt >= 0.2 {
            self.down_bps = d_in as f64 / dt;
            self.up_bps = d_out as f64 / dt;
        }
        self.total_down = self.total_down.saturating_add(d_in);
        self.total_up = self.total_up.saturating_add(d_out);
        (self.down_bps, self.up_bps)
    }
}

#[cfg(windows)]
pub mod imp {
    use std::ffi::c_void;

    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;
    const IF_OPER_STATUS_UP: u32 = 1;

    #[repr(C)]
    pub struct Guid {
        pub d1: u32,
        pub d2: u16,
        pub d3: u16,
        pub d4: [u8; 8],
    }

    /// 对应 Windows SDK 的 MIB_IF_ROW2，字段顺序与对齐必须与 SDK 完全一致
    #[repr(C)]
    pub struct MibIfRow2 {
        pub interface_luid: u64,
        pub interface_index: u32,
        pub interface_guid: Guid,
        pub alias: [u16; 257],
        pub description: [u16; 257],
        pub physical_address_length: u32,
        pub physical_address: [u8; 32],
        pub permanent_physical_address: [u8; 32],
        pub mtu: u32,
        pub if_type: u32,
        pub tunnel_type: u32,
        pub media_type: u32,
        pub physical_medium_type: u32,
        pub access_type: u32,
        pub direction_type: u32,
        pub interface_and_oper_status_flags: u8,
        pub oper_status: u32,
        pub admin_status: u32,
        pub media_connect_state: u32,
        pub network_guid: Guid,
        pub connection_type: u32,
        pub transmit_link_speed: u64,
        pub receive_link_speed: u64,
        pub in_octets: u64,
        pub in_ucast_pkts: u64,
        pub in_nucast_pkts: u64,
        pub in_discards: u64,
        pub in_errors: u64,
        pub in_unknown_protos: u64,
        pub in_ucast_octets: u64,
        pub in_multicast_octets: u64,
        pub in_broadcast_octets: u64,
        pub out_octets: u64,
        pub out_ucast_pkts: u64,
        pub out_nucast_pkts: u64,
        pub out_discards: u64,
        pub out_errors: u64,
        pub out_ucast_octets: u64,
        pub out_multicast_octets: u64,
        pub out_broadcast_octets: u64,
        pub out_q_len: u64,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        pub fn GetIfTable2(table: *mut *mut c_void) -> u32;
        pub fn FreeMibTable(memory: *mut c_void);
    }

    /// 汇总有效网卡（排除回环与隧道）的接收 / 发送字节数
    pub fn counters() -> (u64, u64) {
        unsafe {
            let mut table: *mut c_void = std::ptr::null_mut();
            if GetIfTable2(&mut table) != 0 || table.is_null() {
                return (0, 0);
            }
            let num = *(table as *const u32) as usize;
            // MIB_IF_TABLE2 = { ULONG NumEntries; MIB_IF_ROW2 Table[]; }
            // 行数组按 8 字节对齐，起点在表头之后 8 字节
            let rows = (table as *const u8).add(8) as *const MibIfRow2;
            let mut rx: u64 = 0;
            let mut tx: u64 = 0;
            for i in 0..num {
                // 注意：类型化指针的 add 已按元素大小缩放，这里只能按元素递增
                let row = &*rows.add(i);
                if row.if_type == IF_TYPE_SOFTWARE_LOOPBACK || row.if_type == IF_TYPE_TUNNEL {
                    continue;
                }
                if row.oper_status != IF_OPER_STATUS_UP {
                    continue;
                }
                rx = rx.saturating_add(row.in_octets);
                tx = tx.saturating_add(row.out_octets);
            }
            FreeMibTable(table);
            (rx, tx)
        }
    }
}

#[cfg(not(windows))]
pub mod imp {
    /// 解析 /proc/net/dev，汇总除 lo 外的接收 / 发送字节数
    pub fn counters() -> (u64, u64) {
        let mut rx: u64 = 0;
        let mut tx: u64 = 0;
        let text = match std::fs::read_to_string("/proc/net/dev") {
            Ok(t) => t,
            Err(_) => return (0, 0),
        };
        for line in text.lines().skip(2) {
            let Some((name, rest)) = line.split_once(':') else {
                continue;
            };
            if name.trim() == "lo" {
                continue;
            }
            let fields: Vec<&str> = rest.split_whitespace().collect();
            if fields.len() < 9 {
                continue;
            }
            rx = rx.saturating_add(fields[0].parse::<u64>().unwrap_or(0));
            tx = tx.saturating_add(fields[8].parse::<u64>().unwrap_or(0));
        }
        (rx, tx)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn read_counters() {
        let (rx, tx) = super::imp::counters();
        println!("rx = {} bytes, tx = {} bytes", rx, tx);
        #[cfg(windows)]
        {
            // MIB_IF_ROW2 的实际尺寸（SDK: IF_MAX_PHYS_ADDRESS_LENGTH = 32）
            assert_eq!(std::mem::size_of::<super::imp::MibIfRow2>(), 1352);
        }
    }
}
