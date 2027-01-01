use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;

#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
#[cfg(windows)]
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub exe_path: String,
    pub start_time_unix: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct TcpListener {
    pub bind: String,
    pub pid: u32,
}

#[cfg(windows)]
pub fn list_processes() -> Vec<ProcEntry> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                let pid = entry.th32ProcessID;
                let (exe_path, start_time_unix) = query_proc_details(pid);
                out.push(ProcEntry {
                    pid,
                    parent_pid: entry.th32ParentProcessID,
                    name,
                    exe_path,
                    start_time_unix,
                });
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

#[cfg(not(windows))]
pub fn list_processes() -> Vec<ProcEntry> {
    Vec::new()
}

#[cfg(windows)]
fn query_proc_details(pid: u32) -> (String, Option<i64>) {
    if pid == 0 {
        return (String::new(), None);
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return (String::new(), None);
        }
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let exe_path = if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0 {
            String::from_utf16_lossy(&buf[..size as usize])
        } else {
            String::new()
        };
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let start = if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0
        {
            Some(filetime_to_unix_secs(&creation))
        } else {
            None
        };
        CloseHandle(handle);
        (exe_path, start)
    }
}

#[cfg(windows)]
fn filetime_to_unix_secs(ft: &FILETIME) -> i64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    const EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    (ticks / 10_000_000) as i64 - EPOCH_DIFF_SECS
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let alive =
            windows_sys::Win32::System::Threading::GetExitCodeProcess(handle, &mut code) != 0
                && code == 259; // STILL_ACTIVE
        CloseHandle(handle);
        alive
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn process_start_time_unix(pid: u32) -> Option<i64> {
    #[cfg(windows)]
    {
        query_proc_details(pid).1
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn process_exe_path(pid: u32) -> String {
    #[cfg(windows)]
    {
        query_proc_details(pid).0
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

/// 收集某 PID 的所有后代 PID（后序排列，便于自底向上终止整个进程树）。
pub fn descendant_pids(root_pid: u32, procs: &[ProcEntry]) -> Vec<u32> {
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in procs {
        children_map.entry(p.parent_pid).or_default().push(p.pid);
    }
    let mut visited = HashSet::new();
    let mut result = Vec::new();
    fn dfs(
        pid: u32,
        map: &HashMap<u32, Vec<u32>>,
        visited: &mut HashSet<u32>,
        out: &mut Vec<u32>,
    ) {
        if !visited.insert(pid) {
            return;
        }
        if let Some(children) = map.get(&pid) {
            for &c in children {
                dfs(c, map, visited, out);
            }
        }
        out.push(pid);
    }
    dfs(root_pid, &children_map, &mut visited, &mut result);
    result
}

/// 终止指定 PID 及其全部子进程树（原生 Win32，杜绝 npx / cmd / dsh-cua-windows 孤儿残留）。
pub fn kill_tree(root_pid: u32) -> usize {
    if root_pid == 0 {
        return 0;
    }
    let procs = list_processes();
    let targets = descendant_pids(root_pid, &procs);
    let mut killed = 0;
    for pid in targets {
        if kill_single(pid) {
            killed += 1;
        }
    }
    killed
}

pub fn kill_single(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let ok = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        ok
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 清理父进程已死且可执行名匹配的孤儿进程（如逃逸的 `dsh-cua-windows.exe`）。
pub fn kill_orphans_by_name(target_names: &[&str]) -> Vec<String> {
    let procs = list_processes();
    let alive: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
    let mut cleaned = Vec::new();
    for p in &procs {
        let matched = target_names
            .iter()
            .any(|name| p.name.eq_ignore_ascii_case(name));
        if matched && !alive.contains(&p.parent_pid) {
            if kill_tree(p.pid) > 0 {
                cleaned.push(format!("{} (PID {})", p.name, p.pid));
            }
        }
    }
    cleaned
}

/// 使用原生 GetExtendedTcpTable 查询指定端口的监听者（零外部 netstat 进程开销）。
#[cfg(windows)]
pub fn listeners_on_port(port: u16) -> Vec<TcpListener> {
    let mut out = Vec::new();
    // IPv4
    unsafe {
        let mut size: u32 = 0;
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if size > 0 {
            let mut buf = vec![0u8; size as usize];
            if GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut _,
                &mut size,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            ) == 0
            {
                let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
                let count = table.dwNumEntries as usize;
                let rows = std::slice::from_raw_parts(table.table.as_ptr(), count);
                for row in rows {
                    let row_port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
                    if row_port == port {
                        let ip = std::net::Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
                        out.push(TcpListener {
                            bind: ip.to_string(),
                            pid: row.dwOwningPid,
                        });
                    }
                }
            }
        }
    }
    // IPv6
    unsafe {
        let mut size: u32 = 0;
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET6 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if size > 0 {
            let mut buf = vec![0u8; size as usize];
            if GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut _,
                &mut size,
                0,
                AF_INET6 as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            ) == 0
            {
                let table = &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
                let count = table.dwNumEntries as usize;
                let rows = std::slice::from_raw_parts(table.table.as_ptr(), count);
                for row in rows {
                    let row_port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
                    if row_port == port {
                        let ip = std::net::Ipv6Addr::from(row.ucLocalAddr);
                        out.push(TcpListener {
                            bind: ip.to_string(),
                            pid: row.dwOwningPid,
                        });
                    }
                }
            }
        }
    }
    out
}

#[cfg(not(windows))]
pub fn listeners_on_port(_port: u16) -> Vec<TcpListener> {
    Vec::new()
}

/// 优先选择已登记的 backend PID，其次 loopback，最后其他监听者。
pub fn select_listener(port: u16, owned_pid: u32) -> Option<TcpListener> {
    let list = listeners_on_port(port);
    select_listener_from(&list, owned_pid)
}

pub fn select_listener_from(list: &[TcpListener], owned_pid: u32) -> Option<TcpListener> {
    if owned_pid > 0 {
        if let Some(hit) = list.iter().find(|l| l.pid == owned_pid) {
            return Some(hit.clone());
        }
    }
    if let Some(loopback) = list.iter().find(|l| {
        l.bind
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
    }) {
        return Some(loopback.clone());
    }
    list.first().cloned()
}

/// 通过 PowerShell 查询单个 PID 的命令行（仅在需要识别外部 DSH 宿主时调用）。
pub fn process_command_line(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &format!("(Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}').CommandLine"),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn paths_equal_ci(a: &str, b: &Path) -> bool {
    if a.trim().is_empty() {
        return false;
    }
    let pa = a.replace('/', "\\").to_lowercase();
    let pb = b.to_string_lossy().replace('/', "\\").to_lowercase();
    pa.trim_end_matches('\\') == pb.trim_end_matches('\\')
}

pub fn find_processes_by_exe(target_exe: &Path) -> Vec<ProcEntry> {
    list_processes()
        .into_iter()
        .filter(|p| paths_equal_ci(&p.exe_path, target_exe))
        .collect()
}

/// 枚举当前主机上所有处于 UP 状态且非 loopback / 非 link-local 的 IPv4 地址。
pub fn available_ipv4_addresses() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(list) = local_ip_address::list_afinet_netifas() {
        for (_name, ip) in list {
            if let std::net::IpAddr::V4(v4) = ip {
                let s = v4.to_string();
                if !v4.is_loopback() && !s.starts_with("169.254.") && !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out
}

pub fn detect_lan_ip() -> Option<String> {
    if let Ok(std::net::IpAddr::V4(v4)) = local_ip_address::local_ip() {
        let s = v4.to_string();
        if !v4.is_loopback() && !s.starts_with("169.254.") {
            return Some(s);
        }
    }
    available_ipv4_addresses().into_iter().next()
}

/// 应用 Windows 11 原生亚克力毛玻璃与深浅色标题栏。
#[cfg(windows)]
pub fn apply_window_material(hwnd: isize, dark: bool, liquid_glass: bool) -> String {
    use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::Controls::MARGINS;
    if hwnd == 0 {
        return "等待窗口".to_string();
    }
    unsafe {
        let dark_val: i32 = if dark { 1 } else { 0 };
        DwmSetWindowAttribute(
            hwnd as _,
            20, // DWMWA_USE_IMMERSIVE_DARK_MODE
            &dark_val as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let backdrop: i32 = if liquid_glass { 3 } else { 1 }; // 3 = DWMSBT_TRANSIENTWINDOW (Acrylic)
        let hr = DwmSetWindowAttribute(
            hwnd as _,
            38, // DWMWA_SYSTEMBACKDROP_TYPE
            &backdrop as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let native = liquid_glass && hr == 0;
        let margins = if native {
            MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            }
        } else {
            MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 0,
                cyBottomHeight: 0,
            }
        };
        DwmExtendFrameIntoClientArea(hwnd as _, &margins);
        if native {
            "Windows 原生亚克力".to_string()
        } else if liquid_glass {
            "半透明材质".to_string()
        } else {
            "实色材质".to_string()
        }
    }
}

#[cfg(not(windows))]
pub fn apply_window_material(_hwnd: isize, _dark: bool, liquid_glass: bool) -> String {
    if liquid_glass {
        "半透明材质".to_string()
    } else {
        "实色材质".to_string()
    }
}
