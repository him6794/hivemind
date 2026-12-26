//! Formats a model artifact can be stored in.
//!
//! A catalog model names one format. Only GGUF can be hosted by this build; the other
//! formats are named so a catalog can say what a model is before a backend exists for it,
//! and the Worker refuses to host any format it has no backend for.

use serde::{Deserialize, Serialize};

/// The file format of a model artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactFormat {
    /// llama.cpp's GGUF container.
    Gguf,
    Onnx,
    CoreMlPackage,
    QnnContextBinary,
    LiteRt,
    OpenVinoIr,
    Rknn,
}

impl ArtifactFormat {
    /// The catalog spelling of the format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gguf => "gguf",
            Self::Onnx => "onnx",
            Self::CoreMlPackage => "core_ml_package",
            Self::QnnContextBinary => "qnn_context_binary",
            Self::LiteRt => "lite_rt",
            Self::OpenVinoIr => "open_vino_ir",
            Self::Rknn => "rknn",
        }
    }

    /// Whether a backend in this build can host the format.
    #[must_use]
    pub const fn is_hostable_now(self) -> bool {
        matches!(self, Self::Gguf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_gguf_is_hostable_in_this_build() {
        assert!(ArtifactFormat::Gguf.is_hostable_now());
        assert!(!ArtifactFormat::Onnx.is_hostable_now());
        assert!(!ArtifactFormat::Rknn.is_hostable_now());
    }

    #[test]
    fn the_catalog_spelling_matches_the_serde_name() {
        let json = serde_json::to_string(&ArtifactFormat::CoreMlPackage).expect("serialize");
        assert_eq!(json, "\"core_ml_package\"");
        assert_eq!(ArtifactFormat::CoreMlPackage.as_str(), "core_ml_package");
    }
}
