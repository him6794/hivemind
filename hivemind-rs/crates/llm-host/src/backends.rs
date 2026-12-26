//! Choosing the backend a Worker downloads and loads, from what the catalog offers and what the host has.
//!
//! A backend can run on a device class it lists. The host can run it when the platform matches, its
//! memory requirements are met, and, for an accelerator class, the operator allowed accelerators and the
//! host has such a device with enough memory. A backend that lists the CPU can always run on the CPU.

use crate::config::{BackendChoice, GpuMode};
use crate::hardware::HardwareInventory;
use hivemind_model_catalog::{BackendEntry, Catalog, DeviceClass};

/// Why no backend (or the named one) can be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendSelectError {
    #[error("the catalog offers no backend named `{0}`")]
    UnknownBackend(String),
    #[error("backend `{0}` cannot run on this computer: {1}")]
    NotUsable(String, String),
    #[error("the catalog offers no backend this computer can run")]
    NoneUsable,
}

/// The reason a backend cannot run on this host, or `None` when it can.
#[must_use]
pub fn unusable_reason(
    backend: &BackendEntry,
    inventory: &HardwareInventory,
    gpu_mode: GpuMode,
) -> Option<String> {
    if inventory.platform.is_empty() {
        return Some("the computer's platform is unknown".to_owned());
    }
    if backend.platform != inventory.platform {
        return Some(format!(
            "it is built for {}, and this computer is {}",
            backend.platform, inventory.platform
        ));
    }
    let needed_ram = backend.requires.min_ram_bytes;
    if needed_ram > 0 && inventory.ram_available_bytes < needed_ram {
        return Some(format!(
            "it needs {} MiB of free RAM, and {} MiB is free",
            needed_ram / (1024 * 1024),
            inventory.ram_available_bytes / (1024 * 1024)
        ));
    }
    if backend.accelerators.contains(&DeviceClass::Cpu) {
        return None;
    }
    if gpu_mode != GpuMode::Auto {
        return Some(
            "it needs an accelerator, and accelerators are off (LLM_HOST_GPU=cpu)".to_owned(),
        );
    }
    match accelerator_for(backend, inventory) {
        Some(_) => None,
        None => Some("no matching accelerator with enough free memory was found".to_owned()),
    }
}

/// The accelerator class the backend will run on, when the operator allows accelerators and the host has
/// one of the backend's classes with enough free memory. The first listed class wins.
#[must_use]
pub fn accelerator_for(
    backend: &BackendEntry,
    inventory: &HardwareInventory,
) -> Option<DeviceClass> {
    backend
        .accelerators
        .iter()
        .filter(|class| **class != DeviceClass::Cpu)
        .find(|class| {
            inventory.accelerator(**class).is_some_and(|accelerator| {
                accelerator.memory_free_bytes >= backend.requires.min_accelerator_bytes
            })
        })
        .copied()
}

/// The device class a usable backend runs on: its accelerator when accelerators are allowed and one fits,
/// otherwise the CPU.
#[must_use]
pub fn device_for(
    backend: &BackendEntry,
    inventory: &HardwareInventory,
    gpu_mode: GpuMode,
) -> DeviceClass {
    if gpu_mode == GpuMode::Auto {
        if let Some(class) = accelerator_for(backend, inventory) {
            return class;
        }
    }
    DeviceClass::Cpu
}

/// The backends this host may try, best first. With `Auto` every usable backend is listed by priority,
/// and ties keep catalog order, so the Worker can fall back to the next one when a backend does not start.
/// A named backend is the only one listed, and it must be usable.
pub fn candidate_backends<'a>(
    catalog: &'a Catalog,
    inventory: &HardwareInventory,
    gpu_mode: GpuMode,
    choice: &BackendChoice,
) -> Result<Vec<&'a BackendEntry>, BackendSelectError> {
    match choice {
        BackendChoice::Named(id) => {
            let backend = catalog
                .backend(id)
                .map_err(|_| BackendSelectError::UnknownBackend(id.clone()))?;
            match unusable_reason(backend, inventory, gpu_mode) {
                Some(reason) => Err(BackendSelectError::NotUsable(id.clone(), reason)),
                None => Ok(vec![backend]),
            }
        }
        BackendChoice::Auto => {
            let mut usable: Vec<(usize, &BackendEntry)> = catalog
                .backends
                .iter()
                .enumerate()
                .filter(|(_, backend)| unusable_reason(backend, inventory, gpu_mode).is_none())
                .collect();
            if usable.is_empty() {
                return Err(BackendSelectError::NoneUsable);
            }
            usable.sort_by(|(index_a, a), (index_b, b)| {
                b.priority.cmp(&a.priority).then(index_a.cmp(index_b))
            });
            Ok(usable.into_iter().map(|(_, backend)| backend).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::Accelerator;
    use hivemind_model_catalog::{BackendRequirements, ModulePin, PackagePin, SwarmPin};

    const GIB: u64 = 1024 * 1024 * 1024;

    fn backend(
        id: &str,
        platform: &str,
        classes: &[DeviceClass],
        priority: u32,
        min_ram: u64,
    ) -> BackendEntry {
        BackendEntry {
            backend_id: id.to_owned(),
            display_name: id.to_owned(),
            platform: platform.to_owned(),
            accelerators: classes.to_vec(),
            priority,
            requires: BackendRequirements {
                min_ram_bytes: min_ram,
                min_accelerator_bytes: if classes.contains(&DeviceClass::Cpu) {
                    0
                } else {
                    4 * GIB
                },
            },
            module: ModulePin {
                abi_version: 1,
                engine: "llama.cpp".to_owned(),
                engine_version: "b12110".to_owned(),
                library_file: "module.dll".to_owned(),
                engine_file: "llama-server.exe".to_owned(),
            },
            package: PackagePin {
                file_name: format!("{id}.zip"),
                size_bytes: 1,
                sha256: "0".repeat(64),
                manifest_sha256: "0".repeat(64),
                swarm: SwarmPin {
                    metainfo_sha256: "0".repeat(64),
                    infohash: format!("{:0>40}", id.len()),
                    piece_length: 16 << 10,
                },
            },
        }
    }

    fn catalog(backends: Vec<BackendEntry>) -> Catalog {
        Catalog {
            schema: "hivemind-model-catalog/v2".to_owned(),
            generation: 1,
            issued_at: "2026-12-01T00:00:00Z".to_owned(),
            backends,
            models: Vec::new(),
        }
    }

    fn nvidia_host() -> HardwareInventory {
        HardwareInventory {
            accelerators: vec![Accelerator {
                device_class: DeviceClass::NvidiaGpu,
                name: "test rtx".to_owned(),
                memory_total_bytes: 8 * GIB,
                memory_free_bytes: 7 * GIB,
            }],
            ..HardwareInventory::cpu_only("win-x64", 8, 16 * GIB, 10 * GIB)
        }
    }

    fn library() -> Catalog {
        catalog(vec![
            backend("llamacpp-cpu", "win-x64", &[DeviceClass::Cpu], 10, 0),
            backend("llamacpp-cuda", "win-x64", &[DeviceClass::NvidiaGpu], 20, 0),
            backend("llamacpp-linux", "linux-x64", &[DeviceClass::Cpu], 30, 0),
        ])
    }

    fn intel_host() -> HardwareInventory {
        HardwareInventory {
            accelerators: vec![Accelerator {
                device_class: DeviceClass::IntelGpu,
                name: "Intel integrated graphics".to_owned(),
                memory_total_bytes: 16 * GIB,
                memory_free_bytes: 9 * GIB,
            }],
            ..HardwareInventory::cpu_only("linux-x64", 8, 16 * GIB, 10 * GIB)
        }
    }

    #[test]
    fn an_intel_gpu_host_lists_the_vulkan_backend_first_and_the_cpu_as_fallback() {
        let catalog = catalog(vec![
            backend("llamacpp-cpu", "linux-x64", &[DeviceClass::Cpu], 10, 0),
            backend(
                "llamacpp-vulkan",
                "linux-x64",
                &[DeviceClass::IntelGpu],
                20,
                0,
            ),
        ]);
        let picked =
            candidate_backends(&catalog, &intel_host(), GpuMode::Auto, &BackendChoice::Auto)
                .expect("usable backends");
        let ids: Vec<&str> = picked.iter().map(|b| b.backend_id.as_str()).collect();
        assert_eq!(ids, vec!["llamacpp-vulkan", "llamacpp-cpu"]);
        assert_eq!(
            device_for(picked[0], &intel_host(), GpuMode::Auto),
            DeviceClass::IntelGpu
        );
    }

    #[test]
    fn a_vulkan_backend_is_not_offered_to_a_host_without_an_intel_gpu() {
        let catalog = catalog(vec![backend(
            "llamacpp-vulkan",
            "linux-x64",
            &[DeviceClass::IntelGpu],
            20,
            0,
        )]);
        let cpu_only = HardwareInventory::cpu_only("linux-x64", 8, 16 * GIB, 10 * GIB);
        assert!(
            candidate_backends(&catalog, &cpu_only, GpuMode::Auto, &BackendChoice::Auto).is_err()
        );
    }

    #[test]
    fn a_cpu_host_gets_only_the_cpu_backend_for_its_platform() {
        let catalog = library();
        let host = HardwareInventory::cpu_only("win-x64", 8, 16 * GIB, 10 * GIB);
        let picked = candidate_backends(&catalog, &host, GpuMode::Auto, &BackendChoice::Auto)
            .expect("one usable backend");
        let ids: Vec<&str> = picked.iter().map(|b| b.backend_id.as_str()).collect();
        assert_eq!(ids, vec!["llamacpp-cpu"]);
    }

    #[test]
    fn an_nvidia_host_lists_the_gpu_backend_first_and_the_cpu_as_fallback() {
        let catalog = library();
        let picked = candidate_backends(
            &catalog,
            &nvidia_host(),
            GpuMode::Auto,
            &BackendChoice::Auto,
        )
        .expect("usable backends");
        let ids: Vec<&str> = picked.iter().map(|b| b.backend_id.as_str()).collect();
        assert_eq!(ids, vec!["llamacpp-cuda", "llamacpp-cpu"]);
        assert_eq!(
            device_for(picked[0], &nvidia_host(), GpuMode::Auto),
            DeviceClass::NvidiaGpu
        );
        assert_eq!(
            device_for(picked[1], &nvidia_host(), GpuMode::Auto),
            DeviceClass::Cpu
        );
    }

    #[test]
    fn accelerators_off_leaves_the_cpu_backend_even_on_an_nvidia_host() {
        let catalog = library();
        let picked =
            candidate_backends(&catalog, &nvidia_host(), GpuMode::Cpu, &BackendChoice::Auto)
                .expect("usable backends");
        let ids: Vec<&str> = picked.iter().map(|b| b.backend_id.as_str()).collect();
        assert_eq!(ids, vec!["llamacpp-cpu"]);
        assert_eq!(
            device_for(picked[0], &nvidia_host(), GpuMode::Cpu),
            DeviceClass::Cpu
        );
    }

    #[test]
    fn a_named_backend_must_exist_and_be_usable_on_this_host() {
        let catalog = library();
        let cuda = BackendChoice::Named("llamacpp-cuda".to_owned());
        let cpu_host = HardwareInventory::cpu_only("win-x64", 8, 16 * GIB, 10 * GIB);
        assert!(matches!(
            candidate_backends(&catalog, &cpu_host, GpuMode::Auto, &cuda),
            Err(BackendSelectError::NotUsable(id, _)) if id == "llamacpp-cuda"
        ));
        assert!(matches!(
            candidate_backends(
                &catalog,
                &cpu_host,
                GpuMode::Auto,
                &BackendChoice::Named("missing".to_owned())
            ),
            Err(BackendSelectError::UnknownBackend(_))
        ));
        let picked = candidate_backends(&catalog, &nvidia_host(), GpuMode::Auto, &cuda)
            .expect("usable on the nvidia host");
        assert_eq!(picked.len(), 1);
    }

    #[test]
    fn a_backend_for_another_platform_is_never_offered() {
        let host = HardwareInventory::cpu_only("win-x64", 8, 16 * GIB, 10 * GIB);
        let catalog = catalog(vec![backend(
            "only-linux",
            "linux-x64",
            &[DeviceClass::Cpu],
            10,
            0,
        )]);
        assert_eq!(
            candidate_backends(&catalog, &host, GpuMode::Auto, &BackendChoice::Auto),
            Err(BackendSelectError::NoneUsable)
        );
    }

    #[test]
    fn a_backend_needing_more_free_ram_than_the_host_has_is_not_offered() {
        let host = HardwareInventory::cpu_only("win-x64", 8, 16 * GIB, 2 * GIB);
        let catalog = catalog(vec![backend(
            "big",
            "win-x64",
            &[DeviceClass::Cpu],
            10,
            4 * GIB,
        )]);
        let reason = unusable_reason(&catalog.backends[0], &host, GpuMode::Auto).expect("refused");
        assert!(reason.contains("MiB"), "{reason}");
    }

    #[test]
    fn an_accelerator_with_too_little_memory_does_not_count() {
        let catalog = library();
        let mut host = nvidia_host();
        // The card is large enough, but other programs hold most of it.
        host.accelerators[0].memory_free_bytes = 2 * GIB;
        let picked = candidate_backends(&catalog, &host, GpuMode::Auto, &BackendChoice::Auto)
            .expect("usable backends");
        let ids: Vec<&str> = picked.iter().map(|b| b.backend_id.as_str()).collect();
        assert_eq!(ids, vec!["llamacpp-cpu"]);
    }
}
