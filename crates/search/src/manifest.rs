//! Shared metadata for installed embedding models.
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
pub struct FileEntry {
    #[serde(default)]
    pub sha256: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ModelManifestHints {
    pub languages: Vec<String>,
    pub language: Option<String>,
    pub repository: Option<String>,
}

impl ModelManifestHints {
    pub fn is_english_only(&self) -> bool {
        (!self.languages.is_empty()
            && self
                .languages
                .iter()
                .all(|language| language.eq_ignore_ascii_case("en")))
            || self
                .language
                .as_deref()
                .is_some_and(|language| language.eq_ignore_ascii_case("en"))
            || self.repository.as_deref().is_some_and(|repository| {
                repository.eq_ignore_ascii_case("Xenova/gte-small")
                    || repository
                        .rsplit_once('/')
                        .is_some_and(|(_, name)| name.eq_ignore_ascii_case("gte-small"))
            })
    }
}

#[derive(Default, Deserialize)]
pub struct ModelManifestMetadata {
    #[serde(default)]
    pub files: HashMap<String, FileEntry>,
    pub dimension: Option<u64>,
    #[serde(default = "default_runtime")]
    pub runtime: String,
    #[serde(flatten, default)]
    pub hints: ModelManifestHints,
}

#[derive(Deserialize)]
pub struct ModelManifest {
    pub files: HashMap<String, FileEntry>,
    pub pooling: String,
    pub query_prefix: String,
    pub passage_prefix: String,
    pub max_length: usize,
    pub dimension: usize,
    pub pad_token: Option<String>,
    #[serde(default = "default_runtime")]
    pub runtime: String,
    #[serde(flatten, default)]
    pub hints: ModelManifestHints,
}

fn default_runtime() -> String {
    "onnx".into()
}

impl ModelManifest {
    /// Validate the fixed recipe required by the ONNX encoder.
    pub fn validate_onnx(&self) -> anyhow::Result<()> {
        if self.pooling != "attention-mask-mean-l2"
            || !(1..=512).contains(&self.max_length)
            || self.dimension != crate::encoder::DIM
        {
            anyhow::bail!("unsupported embedding recipe");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn onnx_manifest() -> ModelManifest {
        serde_json::from_value(serde_json::json!({
            "files": {},
            "pooling": "attention-mask-mean-l2",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "dimension": crate::encoder::DIM
        }))
        .unwrap()
    }

    #[test]
    fn onnx_defaults_and_fixed_recipe_are_preserved() {
        let manifest = onnx_manifest();
        assert_eq!(manifest.runtime, "onnx");
        assert_eq!(manifest.pad_token, None);
        assert!(manifest.validate_onnx().is_ok());
    }

    #[test]
    fn onnx_recipe_rejects_values_outside_its_fixed_requirements() {
        let mut manifest = onnx_manifest();
        manifest.dimension += 1;
        assert!(manifest.validate_onnx().is_err());
        manifest.dimension = crate::encoder::DIM;
        manifest.max_length = 0;
        assert!(manifest.validate_onnx().is_err());
    }

    #[test]
    fn legacy_gguf_metadata_remains_optional_and_unrestricted_here() {
        let manifest: ModelManifest = serde_json::from_value(serde_json::json!({
            "files": { "model.gguf": { "sha256": "abc" } },
            "pooling": "cls",
            "query_prefix": "query: ",
            "passage_prefix": "",
            "max_length": 2048,
            "dimension": 768,
            "runtime": "llama.cpp"
        }))
        .unwrap();

        assert_eq!(manifest.runtime, "llama.cpp");
        assert_eq!(manifest.pooling, "cls");
        assert_eq!(manifest.files["model.gguf"].sha256, "abc");
        assert_eq!(manifest.pad_token, None);
    }

    #[test]
    fn sparse_language_hints_remain_typed() {
        let manifest: ModelManifestMetadata =
            serde_json::from_str(r#"{"repository":"Xenova/gte-small"}"#).unwrap();
        assert!(manifest.hints.is_english_only());

        let manifest: ModelManifestMetadata =
            serde_json::from_str(r#"{"languages":["en","EN"]}"#).unwrap();
        assert!(manifest.hints.is_english_only());

        let manifest: ModelManifestMetadata =
            serde_json::from_str(r#"{"languages":["en","fr"]}"#).unwrap();
        assert!(!manifest.hints.is_english_only());
    }
}
