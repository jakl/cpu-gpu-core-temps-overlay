use nvml_wrapper::{enum_wrappers::device::TemperatureSensor, Nvml};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use sysinfo::Components;

#[derive(Clone, Debug)]
pub struct SensorReading {
    pub label: String,
    pub temp_c: f32,
}

#[derive(Clone, Debug, Default)]
pub struct TempSnapshot {
    pub summary: Vec<SensorReading>,
    pub cpu_cores: Vec<SensorReading>,
    pub note: Option<String>,
}

pub struct SensorPoller {
    snapshot: Arc<Mutex<TempSnapshot>>,
    stop: Arc<AtomicBool>,
}

impl SensorPoller {
    pub fn start(interval: Duration, include_cores: bool) -> Self {
        let snapshot = Arc::new(Mutex::new(TempSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let snap_clone = Arc::clone(&snapshot);
        let stop_clone = Arc::clone(&stop);

        std::thread::spawn(move || {
            let mut backend = SensorBackend::new();
            while !stop_clone.load(Ordering::Relaxed) {
                let next = backend.poll(include_cores);
                if let Ok(mut guard) = snap_clone.lock() {
                    *guard = next;
                }
                std::thread::sleep(interval);
            }
        });

        Self { snapshot, stop }
    }

    pub fn snapshot(&self) -> TempSnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for SensorPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct SensorBackend {
    nvml: Option<Nvml>,
    components: Components,
    #[cfg(windows)]
    win_cpu: win_sensors::WindowsCpuBackend,
}

impl SensorBackend {
    fn new() -> Self {
        Self {
            nvml: init_nvml(),
            components: Components::new_with_refreshed_list(),
            #[cfg(windows)]
            win_cpu: win_sensors::WindowsCpuBackend::new(),
        }
    }

    fn poll(&mut self, include_cores: bool) -> TempSnapshot {
        let mut snap = TempSnapshot::default();

        // 1. CPU sensors
        #[cfg(windows)]
        {
            let cpu_res = self.win_cpu.poll(include_cores);
            if let Some(pkg) = cpu_res.package {
                snap.summary.push(pkg);
            }
            if include_cores {
                snap.cpu_cores = cpu_res.cores;
            }
            snap.note = cpu_res.note;

            // Last-resort ACPI fallback if Windows backends found nothing
            if snap.summary.is_empty() && snap.cpu_cores.is_empty() {
                self.components.refresh();
                for comp in &self.components {
                    let temp = comp.temperature();
                    if temp.is_finite() && (1.0..=125.0).contains(&temp) {
                        snap.summary.push(SensorReading {
                            label: comp.label().to_string(),
                            temp_c: temp,
                        });
                    }
                }
            }
        }

        #[cfg(not(windows))]
        {
            self.components.refresh();
            for comp in &self.components {
                let label = comp.label();
                let lower = label.to_lowercase();
                if lower.contains("core")
                    || lower.contains("cpu")
                    || lower.contains("tctl")
                    || lower.contains("tdie")
                    || lower.contains("package")
                    || lower.contains("amdgpu")
                    || lower.contains("edge")
                    || lower.contains("junction")
                {
                    let reading = SensorReading {
                        label: label.to_string(),
                        temp_c: comp.temperature(),
                    };
                    if lower.contains("core") {
                        if include_cores {
                            snap.cpu_cores.push(reading);
                        }
                    } else {
                        snap.summary.push(reading);
                    }
                }
            }
        }

        // 2. NVIDIA GPU sensors via NVML
        if self.nvml.is_none() {
            self.nvml = init_nvml();
        }
        if let Some(nvml) = &self.nvml {
            if let Ok(count) = nvml.device_count() {
                for i in 0..count {
                    if let Ok(dev) = nvml.device_by_index(i) {
                        if let Ok(temp) = dev.temperature(TemperatureSensor::Gpu) {
                            let label = if count == 1 {
                                "GPU".to_string()
                            } else {
                                format!("GPU {i}")
                            };
                            snap.summary.push(SensorReading {
                                label,
                                temp_c: temp as f32,
                            });
                        }
                    }
                }
            }
        }

        if snap.summary.is_empty() && snap.cpu_cores.is_empty() && snap.note.is_none() {
            snap.note = Some("No CPU/GPU sensors accessible".to_string());
        }

        snap
    }
}

fn init_nvml() -> Option<Nvml> {
    if let Ok(nvml) = Nvml::init() {
        return Some(nvml);
    }
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        if let Ok(nvml) = Nvml::builder()
            .lib_path(OsStr::new(r"C:\Windows\System32\nvml.dll"))
            .init()
        {
            return Some(nvml);
        }
    }
    None
}

#[cfg(windows)]
mod win_sensors {
    use super::SensorReading;
    use libloading::Library;
    use std::ffi::c_char;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use windows::core::{w, BSTR, VARIANT};
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows::Win32::Security::PSECURITY_DESCRIPTOR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
        RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
    use windows::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore, GROUP_AFFINITY,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadGroupAffinity};
    use windows::Win32::System::Wmi::{
        IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
        WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_INFINITE,
    };

    const INTEL_MSR_BIN: &[u8] = include_bytes!("../assets/IntelMSR.bin");
    const MSR_IA32_THERM_STATUS: u32 = 0x19C;
    const MSR_IA32_TEMPERATURE_TARGET: u32 = 0x1A2;
    const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;

    pub struct CpuPollResult {
        pub package: Option<SensorReading>,
        pub cores: Vec<SensorReading>,
        pub note: Option<String>,
    }

    pub struct WindowsCpuBackend {
        pawnio: Option<PawnIoIntelMsr>,
        pawnio_err: PawnIoError,
        last_retry: Instant,
        com: Option<ComGuard>,
        lhm_wmi: Option<WmiConn>,
        lenovo_wmi: Option<(WmiConn, String)>,
    }

    impl WindowsCpuBackend {
        pub fn new() -> Self {
            let com = ComGuard::init();
            let (pawnio, pawnio_err) = match PawnIoIntelMsr::try_open() {
                Ok(p) => (Some(p), PawnIoError::None),
                Err(e) => (None, e),
            };
            let lhm_wmi = if com.is_some() {
                WmiConn::connect(r"root\LibreHardwareMonitor")
                    .or_else(|| WmiConn::connect(r"root\OpenHardwareMonitor"))
            } else {
                None
            };
            let lenovo_wmi = if com.is_some() {
                init_lenovo_wmi()
            } else {
                None
            };

            Self {
                pawnio,
                pawnio_err,
                last_retry: Instant::now(),
                com,
                lhm_wmi,
                lenovo_wmi,
            }
        }

        pub fn poll(&mut self, include_cores: bool) -> CpuPollResult {
            // Periodically retry PawnIO / LHM WMI if not yet connected (e.g. installed while running)
            if self.pawnio.is_none() && self.last_retry.elapsed() >= Duration::from_secs(10) {
                self.last_retry = Instant::now();
                match PawnIoIntelMsr::try_open() {
                    Ok(p) => {
                        self.pawnio = Some(p);
                        self.pawnio_err = PawnIoError::None;
                    }
                    Err(e) => {
                        self.pawnio_err = e;
                    }
                }
                if self.lhm_wmi.is_none() && self.com.is_some() {
                    self.lhm_wmi = WmiConn::connect(r"root\LibreHardwareMonitor")
                        .or_else(|| WmiConn::connect(r"root\OpenHardwareMonitor"));
                }
            }

            // 1. Direct Intel per-core MSRs via PawnIO (best: package + all P-cores & E-cores)
            if let Some(pawnio) = &self.pawnio {
                let (pkg, cores) = pawnio.poll_temps(include_cores);
                if pkg.is_some() || !cores.is_empty() {
                    return CpuPollResult {
                        package: pkg,
                        cores,
                        note: None,
                    };
                }
            }

            // 2. LibreHardwareMonitor / OpenHardwareMonitor WMI fallback
            if let Some(wmi) = &self.lhm_wmi {
                let (pkg, cores) = poll_lhm_wmi(wmi);
                let cores = if include_cores { cores } else { Vec::new() };
                if pkg.is_some() || !cores.is_empty() {
                    return CpuPollResult {
                        package: pkg,
                        cores,
                        note: None,
                    };
                }
            }

            // 3. Lenovo Legion WMI fallback (package temp when run as Administrator)
            let mut pkg = None;
            if let Some((wmi, path)) = &self.lenovo_wmi {
                if let Some(temp) = poll_lenovo_cpu_temp(wmi, path) {
                    pkg = Some(SensorReading {
                        label: "CPU".to_string(),
                        temp_c: temp,
                    });
                }
            }

            let note = match (&pkg, include_cores, self.pawnio_err) {
                (Some(_), true, PawnIoError::NotInstalled) => {
                    Some("Per-core CPU: install PawnIO (winget install namazso.PawnIO)".to_string())
                }
                (Some(_), true, PawnIoError::AccessDenied) => {
                    Some("Per-core CPU: run as Administrator".to_string())
                }
                (None, _, PawnIoError::NotInstalled) => {
                    Some("CPU: install PawnIO (winget install namazso.PawnIO) & run as Admin".to_string())
                }
                (None, _, PawnIoError::AccessDenied) => {
                    Some("CPU: run as Administrator to read CPU temps".to_string())
                }
                (None, _, _) => Some("CPU: no MSR/WMI sensor driver available".to_string()),
                (Some(_), _, _) => None,
            };

            CpuPollResult {
                package: pkg,
                cores: Vec::new(),
                note,
            }
        }
    }

    // ── PawnIO IntelMSR Backend ──────────────────────────────────────────────

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PawnIoError {
        None,
        NotInstalled,
        AccessDenied,
        Other,
    }

    type PawnIoOpenFn = unsafe extern "system" fn(*mut HANDLE) -> i32;
    type PawnIoLoadFn = unsafe extern "system" fn(HANDLE, *const u8, usize) -> i32;
    type PawnIoExecuteFn = unsafe extern "system" fn(
        HANDLE,
        *const c_char,
        *const u64,
        usize,
        *mut u64,
        usize,
        *mut usize,
    ) -> i32;
    type PawnIoCloseFn = unsafe extern "system" fn(HANDLE) -> i32;

    struct CoreInfo {
        label: String,
        affinity: GROUP_AFFINITY,
        tj_max: f32,
        is_p_core: bool,
    }

    struct PawnIoIntelMsr {
        _lib: Library,
        handle: HANDLE,
        execute: PawnIoExecuteFn,
        close: PawnIoCloseFn,
        cores: Vec<CoreInfo>,
        pkg_tj_max: f32,
    }

    impl PawnIoIntelMsr {
        fn try_open() -> Result<Self, PawnIoError> {
            let lib = load_pawnio_dll().ok_or(PawnIoError::NotInstalled)?;

            let (open, load, execute, close) = unsafe {
                let open: PawnIoOpenFn = *lib
                    .get(b"pawnio_open\0")
                    .map_err(|_| PawnIoError::Other)?;
                let load: PawnIoLoadFn = *lib
                    .get(b"pawnio_load\0")
                    .map_err(|_| PawnIoError::Other)?;
                let execute: PawnIoExecuteFn = *lib
                    .get(b"pawnio_execute\0")
                    .map_err(|_| PawnIoError::Other)?;
                let close: PawnIoCloseFn = *lib
                    .get(b"pawnio_close\0")
                    .map_err(|_| PawnIoError::Other)?;
                (open, load, execute, close)
            };

            let mut handle = HANDLE::default();
            let hr = unsafe { open(&mut handle) };
            if hr < 0 {
                // E_ACCESSDENIED (0x80070005) or STATUS_ACCESS_DENIED
                if hr == -2147024891_i32 || hr == 0xC0000022_u32 as i32 {
                    return Err(PawnIoError::AccessDenied);
                }
                return Err(PawnIoError::Other);
            }

            let hr = unsafe { load(handle, INTEL_MSR_BIN.as_ptr(), INTEL_MSR_BIN.len()) };
            if hr < 0 {
                unsafe {
                    let _ = close(handle);
                }
                return Err(PawnIoError::Other);
            }

            let mut inst = Self {
                _lib: lib,
                handle,
                execute,
                close,
                cores: Vec::new(),
                pkg_tj_max: 100.0,
            };

            let mut cores = enumerate_physical_cores();
            for core in &mut cores {
                if let Some(val) = inst.read_msr_on_core(MSR_IA32_TEMPERATURE_TARGET, &core.affinity)
                {
                    let tj = ((val >> 16) & 0xFF) as f32;
                    if (60.0..=125.0).contains(&tj) {
                        core.tj_max = tj;
                    }
                }
            }
            if let Some(first) = cores.first() {
                inst.pkg_tj_max = first.tj_max;
            }
            inst.cores = cores;

            Ok(inst)
        }

        fn read_msr(&self, msr: u32) -> Option<u64> {
            let input = [msr as u64];
            let mut output = [0u64];
            let mut returned = 0usize;
            let hr = unsafe {
                (self.execute)(
                    self.handle,
                    c"ioctl_read_msr".as_ptr(),
                    input.as_ptr(),
                    1,
                    output.as_mut_ptr(),
                    1,
                    &mut returned,
                )
            };
            if hr >= 0 && returned >= 1 {
                Some(output[0])
            } else {
                None
            }
        }

        fn read_msr_on_core(&self, msr: u32, affinity: &GROUP_AFFINITY) -> Option<u64> {
            let thread = unsafe { GetCurrentThread() };
            let mut prev = GROUP_AFFINITY::default();
            let pinned =
                unsafe { SetThreadGroupAffinity(thread, affinity, Some(&mut prev)) }.as_bool();
            let result = self.read_msr(msr);
            if pinned {
                unsafe {
                    let _ = SetThreadGroupAffinity(thread, &prev, None);
                }
            }
            result
        }

        fn poll_temps(&self, include_cores: bool) -> (Option<SensorReading>, Vec<SensorReading>) {
            let mut package = None;
            if let Some(first) = self.cores.first() {
                if let Some(val) =
                    self.read_msr_on_core(MSR_IA32_PACKAGE_THERM_STATUS, &first.affinity)
                {
                    let eax = val as u32;
                    let delta = ((eax >> 16) & 0x7F) as f32;
                    let valid = (eax & 0x8000_0000) != 0 || (delta > 0.0 && delta < self.pkg_tj_max);
                    if valid {
                        let temp = self.pkg_tj_max - delta;
                        if (1.0..=125.0).contains(&temp) {
                            package = Some(SensorReading {
                                label: "CPU".to_string(),
                                temp_c: temp,
                            });
                        }
                    }
                }
            }

            if !include_cores {
                return (package, Vec::new());
            }

            let mut cores = Vec::with_capacity(self.cores.len());
            for core in &self.cores {
                if let Some(val) = self.read_msr_on_core(MSR_IA32_THERM_STATUS, &core.affinity) {
                    let eax = val as u32;
                    if (eax & 0x8000_0000) != 0 {
                        let delta = ((eax >> 16) & 0x7F) as f32;
                        let temp = core.tj_max - delta;
                        if (1.0..=125.0).contains(&temp) {
                            cores.push(SensorReading {
                                label: core.label.clone(),
                                temp_c: temp,
                            });
                        }
                    }
                }
            }

            (package, cores)
        }
    }

    impl Drop for PawnIoIntelMsr {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = (self.close)(self.handle);
                }
            }
        }
    }

    fn load_pawnio_dll() -> Option<Library> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("PawnIOLib.dll"));
            }
        }
        candidates.push(PathBuf::from(r"C:\Program Files\PawnIO\PawnIOLib.dll"));
        candidates.push(PathBuf::from(r"C:\Program Files (x86)\PawnIO\PawnIOLib.dll"));
        candidates.push(PathBuf::from("PawnIOLib.dll"));

        for path in candidates {
            if let Ok(lib) = unsafe { Library::new(&path) } {
                return Some(lib);
            }
        }
        None
    }

    fn enumerate_physical_cores() -> Vec<CoreInfo> {
        let mut len = 0u32;
        let _ = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len) };
        if len == 0 {
            return Vec::new();
        }

        let mut buf = vec![0u8; len as usize];
        let res = unsafe {
            GetLogicalProcessorInformationEx(
                RelationProcessorCore,
                Some(buf.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX),
                &mut len,
            )
        };
        if let Err(e) = res {
            if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                return Vec::new();
            }
        }

        let mut raw_cores: Vec<(GROUP_AFFINITY, u8)> = Vec::new();
        let mut offset = 0usize;
        while offset + 8 <= len as usize {
            let info = unsafe {
                &*(buf.as_ptr().add(offset) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX)
            };
            let rec_size = info.Size as usize;
            if rec_size < 8 || offset + rec_size > len as usize {
                break;
            }
            if info.Relationship == RelationProcessorCore {
                let proc_rel = unsafe { &info.Anonymous.Processor };
                if proc_rel.GroupCount > 0 {
                    let ga = proc_rel.GroupMask[0];
                    if ga.Mask != 0 {
                        // Isolate a single logical thread on this physical core
                        let single_bit = ga.Mask & ga.Mask.wrapping_neg();
                        raw_cores.push((
                            GROUP_AFFINITY {
                                Mask: single_bit,
                                Group: ga.Group,
                                Reserved: [0; 3],
                            },
                            proc_rel.EfficiencyClass,
                        ));
                    }
                }
            }
            offset += info.Size as usize;
        }

        let min_eff = raw_cores.iter().map(|(_, e)| *e).min().unwrap_or(0);
        let max_eff = raw_cores.iter().map(|(_, e)| *e).max().unwrap_or(0);
        let is_hybrid = max_eff > min_eff;

        let mut p_idx = 0usize;
        let mut e_idx = 0usize;
        let mut c_idx = 0usize;

        let mut cores: Vec<CoreInfo> = raw_cores
            .into_iter()
            .map(|(affinity, eff)| {
                let (label, is_p_core) = if is_hybrid {
                    if eff == max_eff {
                        let lbl = format!("P{p_idx}");
                        p_idx += 1;
                        (lbl, true)
                    } else {
                        let lbl = format!("E{e_idx}");
                        e_idx += 1;
                        (lbl, false)
                    }
                } else {
                    let lbl = format!("C{c_idx}");
                    c_idx += 1;
                    (lbl, true)
                };
                CoreInfo {
                    label,
                    affinity,
                    tj_max: 100.0,
                    is_p_core,
                }
            })
            .collect();

        // Keep P-cores grouped before E-cores while preserving core index order
        cores.sort_by_key(|c| !c.is_p_core);
        cores
    }

    // ── COM / WMI Helpers ────────────────────────────────────────────────────

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Option<Self> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // S_OK (0) or S_FALSE (1) -> we own init; RPC_E_CHANGED_MODE (0x80010106) -> already init
            let should_uninit = hr.is_ok();
            let _ = unsafe {
                CoInitializeSecurity(
                    PSECURITY_DESCRIPTOR::default(),
                    -1,
                    None,
                    None,
                    RPC_C_AUTHN_LEVEL_DEFAULT,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    None,
                    EOAC_NONE,
                    None,
                )
            };
            Some(Self { should_uninit })
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct WmiConn {
        svc: IWbemServices,
    }

    impl WmiConn {
        fn connect(namespace: &str) -> Option<Self> {
            let locator: IWbemLocator =
                unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }.ok()?;
            let ns = BSTR::from(namespace);
            let svc = unsafe {
                locator.ConnectServer(&ns, &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None)
            }
            .ok()?;

            unsafe {
                CoSetProxyBlanket(
                    &svc,
                    RPC_C_AUTHN_WINNT,
                    RPC_C_AUTHZ_NONE,
                    None,
                    RPC_C_AUTHN_LEVEL_CALL,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    None,
                    EOAC_NONE,
                )
            }
            .ok()?;

            Some(Self { svc })
        }
    }

    fn poll_lhm_wmi(wmi: &WmiConn) -> (Option<SensorReading>, Vec<SensorReading>) {
        let mut pkg = None;
        let mut cores = Vec::new();

        let enumerator = unsafe {
            wmi.svc.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT Name, Value, Parent FROM Sensor WHERE SensorType = 'Temperature'"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        };
        let Ok(enumerator) = enumerator else {
            return (None, Vec::new());
        };

        loop {
            let mut objs = [None; 1];
            let mut returned = 0u32;
            let _ = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
            if returned == 0 {
                break;
            }
            let Some(obj) = &objs[0] else { continue };
            let parent = get_wmi_string(obj, w!("Parent")).unwrap_or_default().to_lowercase();
            let name = get_wmi_string(obj, w!("Name")).unwrap_or_default();
            let lower = name.to_lowercase();
            if !parent.contains("cpu") && !lower.contains("cpu") && !lower.contains("core") {
                continue;
            }
            if lower.contains("distance") || lower.contains("average") || lower.contains("max") {
                continue;
            }
            let Some(val) = get_wmi_f32(obj, w!("Value")) else {
                continue;
            };
            if !(1.0..=125.0).contains(&val) {
                continue;
            }
            if lower.contains("package") || lower.contains("tctl") || lower.contains("tdie") {
                pkg = Some(SensorReading {
                    label: "CPU".to_string(),
                    temp_c: val,
                });
            } else if lower.contains("core") {
                let short = name
                    .replace("CPU Core ", "C")
                    .replace("Core #", "C")
                    .replace("P-Core #", "P")
                    .replace("E-Core #", "E");
                cores.push(SensorReading {
                    label: short,
                    temp_c: val,
                });
            }
        }

        (pkg, cores)
    }

    fn init_lenovo_wmi() -> Option<(WmiConn, String)> {
        let wmi = WmiConn::connect(r"root\WMI")?;
        let enumerator = unsafe {
            wmi.svc.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT * FROM LENOVO_GAMEZONE_DATA"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        }
        .ok()?;

        let mut objs = [None; 1];
        let mut returned = 0u32;
        let _ = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
        if returned == 0 {
            return None;
        }
        let obj = objs[0].as_ref()?;
        let path = get_wmi_string(obj, w!("__RELPATH"))
            .or_else(|| get_wmi_string(obj, w!("__PATH")))?;
        // Quick smoke test to ensure GetCPUTemp is callable (needs Admin on Lenovo)
        poll_lenovo_cpu_temp(&wmi, &path)?;
        Some((wmi, path))
    }

    fn poll_lenovo_cpu_temp(wmi: &WmiConn, path: &str) -> Option<f32> {
        let mut out_params: Option<IWbemClassObject> = None;
        unsafe {
            wmi.svc.ExecMethod(
                &BSTR::from(path),
                &BSTR::from("GetCPUTemp"),
                Default::default(),
                None,
                None,
                Some(&mut out_params),
                None,
            )
        }
        .ok()?;
        let out = out_params?;
        let temp = get_wmi_f32(&out, w!("Data"))?;
        if (1.0..=125.0).contains(&temp) {
            Some(temp)
        } else {
            None
        }
    }

    fn get_wmi_string(obj: &IWbemClassObject, name: windows::core::PCWSTR) -> Option<String> {
        let mut var = VARIANT::default();
        unsafe { obj.Get(name, 0, &mut var, None, None) }.ok()?;
        BSTR::try_from(&var).ok().map(|b| b.to_string())
    }

    fn get_wmi_f32(obj: &IWbemClassObject, name: windows::core::PCWSTR) -> Option<f32> {
        let mut var = VARIANT::default();
        unsafe { obj.Get(name, 0, &mut var, None, None) }.ok()?;
        f64::try_from(&var)
            .ok()
            .map(|v| v as f32)
            .or_else(|| i32::try_from(&var).ok().map(|v| v as f32))
            .or_else(|| u32::try_from(&var).ok().map(|v| v as f32))
            .or_else(|| i64::try_from(&var).ok().map(|v| v as f32))
            .or_else(|| u64::try_from(&var).ok().map(|v| v as f32))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn enumerates_physical_cores() {
            let cores = enumerate_physical_cores();
            println!(
                "Detected {} physical cores: {:?}",
                cores.len(),
                cores.iter().map(|c| &c.label).collect::<Vec<_>>()
            );
            assert!(!cores.is_empty());
        }
    }
}
