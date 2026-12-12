//! What this computer has, as the Worker reads it before hosting starts.
//!
//! The Worker fills in the inventory from the operating system, and the host matches it against the
//! backends in the signed catalog. Only the matching is here; reading the hardware is done by the Worker
//! binary, which already talks to the operating system.

use hivemind_model_catalog::DeviceClass;

/// The host's platform, cores, memory, and accelerators.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareInventory {
    /// `win-x64` or `linux-x64`. Empty when unknown, which matches no backend.
    pub platform: String,
    pub cpu_cores: u32,
    pub ram_total_bytes: u64,
    pub ram_available_bytes: u64,
    pub accelerators: Vec<Accelerator>,
}

/// One accelerator the host can use: a GPU, NPU, or other device with its own memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accelerator {
    pub device_class: DeviceClass,
    pub name: String,
    pub memory_total_bytes: u64,
    pub memory_free_bytes: u64,
}

impl HardwareInventory {
    /// A host with a CPU and no accelerator.
    #[must_use]
    pub fn cpu_only(
        platform: &str,
        cpu_cores: u32,
        ram_total_bytes: u64,
        ram_available_bytes: u64,
    ) -> Self {
        Self {
            platform: platform.to_owned(),
            cpu_cores,
            ram_total_bytes,
            ram_available_bytes,
            accelerators: Vec::new(),
        }
    }

    /// The platform spelling the catalog uses for this build.
    #[must_use]
    pub fn current_platform() -> &'static str {
        if cfg!(windows) {
            "win-x64"
        } else {
            "linux-x64"
        }
    }

    /// The first accelerator of `class`, if the host has one.
    #[must_use]
    pub fn accelerator(&self, class: DeviceClass) -> Option<&Accelerator> {
        self.accelerators
            .iter()
            .find(|accelerator| accelerator.device_class == class)
    }

    /// Whether the host has a device of `class`. Every host has a CPU.
    #[must_use]
    pub fn has(&self, class: DeviceClass) -> bool {
        class == DeviceClass::Cpu || self.accelerator(class).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_host_has_a_cpu_and_no_accelerator_unless_one_is_listed() {
        let inventory = HardwareInventory::cpu_only("win-x64", 8, 16 << 30, 8 << 30);
        assert!(inventory.has(DeviceClass::Cpu));
        assert!(!inventory.has(DeviceClass::NvidiaGpu));
        assert!(inventory.accelerator(DeviceClass::NvidiaGpu).is_none());
    }

    #[test]
    fn a_listed_accelerator_is_found_by_its_class() {
        let inventory = HardwareInventory {
            accelerators: vec![Accelerator {
                device_class: DeviceClass::NvidiaGpu,
                name: "test gpu".to_owned(),
                memory_total_bytes: 8 << 30,
                memory_free_bytes: 7 << 30,
            }],
            ..HardwareInventory::cpu_only("linux-x64", 4, 8 << 30, 4 << 30)
        };
        assert!(inventory.has(DeviceClass::NvidiaGpu));
        assert!(!inventory.has(DeviceClass::AmdGpu));
    }
}
