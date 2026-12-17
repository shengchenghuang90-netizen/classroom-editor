use crate::util::{cmd, home, run_out};
use serde::Serialize;

#[derive(Serialize, Clone, Default)]
pub struct SysInfo {
    pub os: String,
    pub cpu: String,
    pub apple_silicon: bool,
    pub cores: usize,
    pub ram_gb: f64,
    pub gpu: String,
    pub disk_free_gb: f64,
    /// 能否直接使用 Large v3 Turbo
    pub suitable: bool,
    pub reason: String,
}

pub fn check() -> SysInfo {
    let mut s = SysInfo {
        cores: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2),
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    {
        let q = |k: &str| run_out(cmd("sysctl").args(["-n", k])).unwrap_or_default().trim().to_string();
        s.os = format!("macOS {}", run_out(cmd("sw_vers").arg("-productVersion")).unwrap_or_default().trim());
        s.cpu = q("machdep.cpu.brand_string");
        s.ram_gb = q("hw.memsize").parse::<f64>().unwrap_or(0.0) / 1073741824.0;
        s.apple_silicon = cfg!(target_arch = "aarch64");
        s.gpu = if s.apple_silicon { "Apple 內建 GPU".into() } else { "Intel 內建或獨立顯卡".into() };
        let df = run_out(cmd("df").arg("-k").arg(home())).unwrap_or_default();
        if let Some(l) = df.lines().nth(1) {
            s.disk_free_gb = l.split_whitespace().nth(3).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1048576.0;
        }
    }
    #[cfg(windows)]
    {
        let ps = "$p=(Get-CimInstance Win32_Processor | Select-Object -First 1).Name; \
                  $m=(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory; \
                  $g=((Get-CimInstance Win32_VideoController).Name -join ' / '); \
                  $d=(Get-PSDrive -Name ($env:USERPROFILE.Substring(0,1))).Free; \
                  $o=(Get-CimInstance Win32_OperatingSystem).Caption; \
                  Write-Output $p; Write-Output $m; Write-Output $g; Write-Output $d; Write-Output $o";
        let out = run_out(cmd("powershell").args(["-NoProfile", "-NonInteractive", "-Command", ps])).unwrap_or_default();
        let l: Vec<&str> = out.lines().map(|x| x.trim()).collect();
        s.cpu = l.first().unwrap_or(&"").to_string();
        s.ram_gb = l.get(1).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1073741824.0;
        s.gpu = l.get(2).unwrap_or(&"").to_string();
        s.disk_free_gb = l.get(3).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1073741824.0;
        s.os = l.get(4).unwrap_or(&"Windows").to_string();
    }
    let ram_ok = s.ram_gb >= 15.5;
    let cpu_ok = s.apple_silicon || s.cores >= 8;
    let disk_ok = s.disk_free_gb >= 6.0;
    s.suitable = ram_ok && cpu_ok && disk_ok;
    let mut why = vec![];
    if !ram_ok { why.push(format!("記憶體只有 {:.0} GB（建議 16 GB 以上）", s.ram_gb)); }
    if !cpu_ok { why.push(format!("處理器只有 {} 核心、沒有 Apple 晶片（建議 8 核心以上）", s.cores)); }
    if !disk_ok { why.push(format!("硬碟只剩 {:.0} GB（建議 6 GB 以上）", s.disk_free_gb)); }
    s.reason = if why.is_empty() { "這台電腦可以直接使用 Large v3 Turbo。".into() } else { why.join("；") };
    s
}
