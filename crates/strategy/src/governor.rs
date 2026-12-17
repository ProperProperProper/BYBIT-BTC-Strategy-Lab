//! Apple Silicon core topology, thermal throttling monitor and Darwin background QoS cooling governor.
//! Resource and cooldown management for the BTC strategy runtime.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static QOS_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CpuTopology {
    pub chip_name: String,
    pub e_cores: usize,
    pub p_cores: usize,
    pub total_cores: usize,
    pub is_apple_silicon: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ThermalStatus {
    Nominal,
    Warm,
    Hot,
    Throttled,
}

impl ThermalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThermalStatus::Nominal => "Nominal (Cooling Active)",
            ThermalStatus::Warm => "Warm (Yield Pacing)",
            ThermalStatus::Hot => "Hot (Throttling Cooldown)",
            ThermalStatus::Throttled => "Throttled (Thermal Trip)",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GovernorState {
    pub topology: CpuTopology,
    pub thermal_status: ThermalStatus,
    pub cpu_speed_limit: Option<f64>,
    pub qos_active: bool,
    pub e_core_pinned: bool,
    pub load_1m: f64,
    pub status_text: String,
}

pub fn detect_cpu_topology() -> CpuTopology {
    #[cfg(target_os = "macos")]
    {
        let chip_name = Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Apple Silicon".to_string());

        let e_cores = Command::new("sysctl")
            .args(["-n", "hw.perflevel1.physicalcpu"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);

        let p_cores = Command::new("sysctl")
            .args(["-n", "hw.perflevel0.physicalcpu"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);

        let is_apple = chip_name.contains("Apple") || (e_cores > 0 && p_cores > 0);
        let total_cores = if e_cores + p_cores > 0 {
            e_cores + p_cores
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(8)
        };

        let resolved_e_cores = if e_cores > 0 {
            e_cores
        } else {
            total_cores.saturating_sub(4).max(2).min(total_cores)
        };
        let resolved_p_cores = if p_cores > 0 {
            p_cores
        } else {
            total_cores.saturating_sub(resolved_e_cores)
        };
        CpuTopology {
            chip_name,
            e_cores: resolved_e_cores,
            p_cores: resolved_p_cores,
            total_cores,
            is_apple_silicon: is_apple,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let total = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        CpuTopology {
            chip_name: "Generic CPU".to_string(),
            e_cores: total / 2,
            p_cores: total - (total / 2),
            total_cores: total,
            is_apple_silicon: false,
        }
    }
}

/// Number of research workers reserved for the machine's efficiency cores.
///
/// Research/backtest work is deliberately scheduled as background work so it
/// does not compete with the UI, market-data, or paper-order paths on the
/// performance cores.  The value is detected at runtime rather than persisted
/// in a config file, so it remains correct when the app is moved to another
/// Apple Silicon machine.
pub fn preferred_research_workers() -> usize {
    // Keep background research bounded so several concurrent test cases do
    // not occupy every efficiency core and trigger thermal throttling.
    detect_cpu_topology().e_cores.clamp(1, 2)
}

pub fn check_thermal_status() -> (ThermalStatus, Option<f64>) {
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = Command::new("/usr/bin/pmset")
            .args(["-g", "therm"])
            .output()
        {
            let s = String::from_utf8_lossy(&output.stdout).to_lowercase();
            let mut speed_limit: Option<f64> = None;
            for line in s.lines() {
                if let Some(pos) = line.find("cpu_speed_limit")
                    && let Some(eq) = line[pos..].find('=')
                    && let Ok(val) = line[pos + eq + 1..].trim().parse::<f64>()
                {
                    speed_limit = Some(val);
                }
            }
            if let Some(limit) = speed_limit
                && limit < 80.0
            {
                return (ThermalStatus::Throttled, Some(limit));
            }
            if s.contains("warning")
                || s.contains("thermal level: 2")
                || s.contains("thermal level = 2")
            {
                return (ThermalStatus::Hot, speed_limit);
            }
            return (ThermalStatus::Nominal, speed_limit);
        }
    }
    (ThermalStatus::Nominal, None)
}

/// Applies Darwin Background QoS to current thread, instructing macOS kernel
/// to schedule execution strictly onto Efficiency (E-cores), keeping Performance (P-cores) cold.
pub fn apply_cooling_qos() -> bool {
    let applied = {
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
            }
            // QOS_CLASS_BACKGROUND = 0x09; QOS_CLASS_UTILITY = 0x11
            const QOS_CLASS_BACKGROUND: u32 = 0x09;
            unsafe { pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0) == 0 }
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    };
    QOS_ACTIVE.store(applied, Ordering::Relaxed);
    applied
}

pub fn get_governor_state() -> GovernorState {
    let topology = detect_cpu_topology();
    let (thermal_status, speed_limit) = check_thermal_status();
    let load_1m = {
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn getloadavg(loadavg: *mut f64, nelem: i32) -> i32;
            }
            let mut loads = [0.0f64; 3];
            let ret = unsafe { getloadavg(loads.as_mut_ptr(), 3) };
            if ret > 0 { loads[0] } else { 0.0 }
        }
        #[cfg(not(target_os = "macos"))]
        {
            0.0
        }
    };

    let status_text = format!(
        "{} ({} E-cores, {} P-cores) · {} · Load: {:.2}",
        topology.chip_name,
        topology.e_cores,
        topology.p_cores,
        thermal_status.as_str(),
        load_1m
    );

    let qos_active = QOS_ACTIVE.load(Ordering::Relaxed);
    build_governor_state(
        topology,
        thermal_status,
        speed_limit,
        load_1m,
        status_text,
        qos_active,
    )
}

fn build_governor_state(
    topology: CpuTopology,
    thermal_status: ThermalStatus,
    cpu_speed_limit: Option<f64>,
    load_1m: f64,
    status_text: String,
    qos_active: bool,
) -> GovernorState {
    let e_core_pinned = qos_active && topology.e_cores > 0;
    GovernorState {
        topology,
        thermal_status,
        cpu_speed_limit,
        qos_active,
        e_core_pinned,
        load_1m,
        status_text,
    }
}

/// Yields or sleeps briefly during intensive sweeps if the machine begins heating up.
pub fn pace_for_cooling(thermal: ThermalStatus) {
    match thermal {
        ThermalStatus::Nominal => {
            // Cooperative yield
            std::thread::yield_now();
        }
        ThermalStatus::Warm => {
            std::thread::sleep(Duration::from_millis(2));
        }
        ThermalStatus::Hot | ThermalStatus::Throttled => {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_cores_are_bounded_by_total() {
        let topology = detect_cpu_topology();
        assert!(topology.total_cores >= 1);
        assert!(topology.p_cores <= topology.total_cores.saturating_sub(topology.e_cores));
    }

    #[test]
    fn governor_state_reflects_qos_activation() {
        let topology = detect_cpu_topology();
        let before = build_governor_state(
            topology.clone(),
            ThermalStatus::Nominal,
            None,
            0.0,
            "ok".into(),
            false,
        );
        assert!(!before.qos_active);
        assert!(!before.e_core_pinned);

        let after = build_governor_state(
            topology,
            ThermalStatus::Nominal,
            None,
            0.0,
            "ok".into(),
            true,
        );
        assert!(after.qos_active);
        assert_eq!(after.e_core_pinned, after.topology.e_cores > 0);
    }
}
