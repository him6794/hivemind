//! Device classes a backend module can serve, and that a Worker reports for its hardware.
//!
//! The names are the vocabulary of the signed catalog: a backend lists the classes it can
//! run on, and a Worker downloads only a backend whose class it actually has. Adding a class
//! is a catalog-schema change, so new hardware is added here deliberately rather than
//! matched as free text.

use serde::{Deserialize, Serialize};

/// A class of compute device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClass {
    /// The host CPU. Every Worker has one, so a CPU backend is the fallback.
    Cpu,
    /// An NVIDIA GPU (CUDA).
    NvidiaGpu,
    /// An AMD GPU (ROCm, HIP, or Vulkan).
    AmdGpu,
    /// An Intel GPU (Arc, Iris Xe, or Xe integrated; SYCL, OpenVINO, or Vulkan).
    IntelGpu,
    /// An Apple GPU (Metal).
    AppleGpu,
    /// The Apple Neural Engine.
    AppleNeuralEngine,
    /// An Intel NPU.
    IntelNpu,
    /// An AMD NPU.
    AmdNpu,
    /// A Qualcomm Hexagon NPU.
    QualcommNpu,
    /// A Rockchip NPU.
    RockchipNpu,
    /// A Huawei Ascend NPU.
    AscendNpu,
    /// Any other ASIC or accelerator that has its own backend module.
    OtherAsic,
}

impl DeviceClass {
    /// The catalog spelling of the class.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::NvidiaGpu => "nvidia_gpu",
            Self::AmdGpu => "amd_gpu",
            Self::IntelGpu => "intel_gpu",
            Self::AppleGpu => "apple_gpu",
            Self::AppleNeuralEngine => "apple_neural_engine",
            Self::IntelNpu => "intel_npu",
            Self::AmdNpu => "amd_npu",
            Self::QualcommNpu => "qualcomm_npu",
            Self::RockchipNpu => "rockchip_npu",
            Self::AscendNpu => "ascend_npu",
            Self::OtherAsic => "other_asic",
        }
    }

    /// Whether the class is a GPU, whose memory is VRAM rather than host RAM.
    #[must_use]
    pub const fn is_gpu(self) -> bool {
        matches!(
            self,
            Self::NvidiaGpu | Self::AmdGpu | Self::IntelGpu | Self::AppleGpu
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_spelling_matches_the_serde_name() {
        for class in [
            DeviceClass::Cpu,
            DeviceClass::NvidiaGpu,
            DeviceClass::AmdGpu,
            DeviceClass::IntelGpu,
            DeviceClass::IntelNpu,
            DeviceClass::OtherAsic,
        ] {
            let json = serde_json::to_string(&class).expect("serialize");
            assert_eq!(json, format!("\"{}\"", class.as_str()));
        }
    }

    #[test]
    fn only_gpu_classes_use_vram() {
        assert!(DeviceClass::NvidiaGpu.is_gpu());
        assert!(DeviceClass::IntelGpu.is_gpu());
        assert!(!DeviceClass::Cpu.is_gpu());
        assert!(!DeviceClass::IntelNpu.is_gpu());
    }
}
