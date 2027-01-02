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

fn default_kind() -> String {
    "embedding".into()
}

/// The one `manifest.json` contract for every runtime. Missing fields take their defaults so ONNX manifests, llama.cpp manifests
/// and sparse metadata all parse; each consumer then checks what it needs (`validate_onnx`, `validate_llama`, `validate_reranker`,
/// `dimension_in_range`, `file_hash`), so an empty manifest never passes with width 0 or without file hashes. Malformed JSON is still an error.
#[derive(Deserialize)]
#[serde(default)]
pub struct ModelManifest {
    #[serde(default = "default_kind")]
    pub kind: String,
    pub files: HashMap<String, FileEntry>,
    pub pooling: String,
    pub query_prefix: String,
    pub passage_prefix: String,
    pub max_length: usize,
    pub dimension: usize,
    pub pad_token: Option<String>,
    pub runtime: String,
    pub rerank_weight: Option<f64>,
    /// The recipe label written at install; [`Self::batch_order_invariant`] reads it.
    pub quantization: Option<String>,
    #[serde(flatten)]
    pub hints: ModelManifestHints,
}

impl Default for ModelManifest {
    fn default() -> Self {
        Self {
            kind: default_kind(),
            files: HashMap::new(),
            pooling: String::new(),
            query_prefix: String::new(),
            passage_prefix: String::new(),
            max_length: 0,
            dimension: 0,
            pad_token: None,
            runtime: "onnx".into(),
            rerank_weight: None,
            quantization: None,
            hints: ModelManifestHints::default(),
        }
    }
}

/// `quantization` labels of recipes whose vector for a text does not depend on the other texts in its batch.
const BATCH_ORDER_INVARIANT: [&str; 4] = [
    "none (fp32)",
    "none (fp16)",
    "onnx-static-int8",
    "onnx-weight-only",
];

/// Pooling recipe supported by the ONNX embedding encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnnxPooling {
    /// Mean over non-padding tokens weighted by `attention_mask`, then L2-normalize (`"attention-mask-mean-l2"`).
    AttentionMaskMeanL2,
    /// First token (`CLS` / BOS at index 0), then L2-normalize (`"cls-l2"` or `"cls"`).
    ClsL2,
}

impl OnnxPooling {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "attention-mask-mean-l2" => Some(Self::AttentionMaskMeanL2),
            "cls-l2" | "cls" => Some(Self::ClsL2),
            _ => None,
        }
    }
}

/// Widest embedding a manifest may declare.
pub const MAX_DIMENSION: usize = 4096;

impl ModelManifest {
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(json)?)
    }

    /// True when the manifest declares a cross-encoder reranker rather than an embedding model.
    pub fn is_reranker(&self) -> bool {
        self.kind == "reranker"
    }

    /// True only for a declared order-invariant recipe. Dynamic activation quantization (`onnx-dynamic-int8`) takes its
    /// scales from the whole batch, so it, an unknown label and a missing one all say false: the texts keep their order.
    pub fn batch_order_invariant(&self) -> bool {
        self.quantization
            .as_deref()
            .is_some_and(|q| BATCH_ORDER_INVARIANT.contains(&q))
    }

    /// Parsed ONNX embedding pooling mode, if `self.pooling` names one.
    pub fn onnx_pooling(&self) -> Option<OnnxPooling> {
        OnnxPooling::parse(&self.pooling)
    }

    /// Validate the recipe required by the ONNX encoder.
    pub fn validate_onnx(&self) -> anyhow::Result<()> {
        if self.is_reranker() {
            anyhow::bail!("reranker model cannot be used as an embedding model");
        }
        if self.onnx_pooling().is_none()
            || !(1..=512).contains(&self.max_length)
            || self.dimension_in_range().is_none()
        {
            anyhow::bail!("unsupported embedding recipe");
        }
        Ok(())
    }

    /// Fields a llama.cpp encoder needs before it loads the weights; `llama::Gguf::load` then checks the pooling name, the
    /// length bound and that the model's own width matches `dimension`.
    pub fn validate_llama(&self) -> anyhow::Result<()> {
        if self.is_reranker() {
            anyhow::bail!("reranker model cannot be used as an embedding model");
        }
        if self.pooling.is_empty() || self.dimension == 0 {
            anyhow::bail!("unsupported embedding recipe");
        }
        Ok(())
    }

    /// Validate a cross-encoder reranker manifest (`kind == "reranker"`, `pooling == "rank"`).
    pub fn validate_reranker(&self) -> anyhow::Result<()> {
        if !self.is_reranker() {
            anyhow::bail!("embedding model cannot be used as a reranker");
        }
        if self.pooling != "rank"
            || !(1..=1024).contains(&self.max_length)
            || !matches!(self.runtime.as_str(), "onnx" | "llama.cpp")
        {
            anyhow::bail!("unsupported reranker recipe");
        }
        if let Some(w) = self.rerank_weight
            && (!w.is_finite() || w <= 0.0 || w > 10.0)
        {
            anyhow::bail!("invalid rerank_weight: expected finite value in (0.0, 10.0]");
        }
        Ok(())
    }

    /// The declared width when it is within `1..=MAX_DIMENSION`.
    pub fn dimension_in_range(&self) -> Option<usize> {
        Some(self.dimension).filter(|d| (1..=MAX_DIMENSION).contains(d))
    }

    /// The SHA-256 the manifest lists for `name`, if any (an empty hash counts as none).
    pub fn file_hash(&self, name: &str) -> Option<&str> {
        self.files
            .get(name)
            .map(|file| file.sha256.as_str())
            .filter(|hash| !hash.is_empty())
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
    fn only_declared_order_invariant_recipes_may_be_reordered() {
        let mut manifest = onnx_manifest();
        for (label, expected) in [
            (None, false),
            (Some(""), false),
            (Some("onnx-dynamic-int8"), false),
            (Some("int8"), false),
            (Some("Q8_0"), false),
            (Some("none (fp32)"), true),
            (Some("none (fp16)"), true),
            (Some("onnx-static-int8"), true),
            (Some("onnx-weight-only"), true),
        ] {
            manifest.quantization = label.map(str::to_string);
            assert_eq!(manifest.batch_order_invariant(), expected, "{label:?}");
        }
        let null = ModelManifest::parse(r#"{"quantization":null}"#).unwrap();
        assert!(!null.batch_order_invariant());
    }

    #[test]
    fn onnx_recipe_rejects_values_outside_its_fixed_requirements() {
        let mut manifest = onnx_manifest();
        for (dim, expected_ok) in [
            (0, false),
            (384, true),
            (768, true),
            (MAX_DIMENSION, true),
            (MAX_DIMENSION + 1, false),
        ] {
            manifest.dimension = dim;
            assert_eq!(
                manifest.validate_onnx().is_ok(),
                expected_ok,
                "dimension={dim}"
            );
        }
        manifest.dimension = crate::encoder::DIM;
        manifest.max_length = 0;
        assert!(manifest.validate_onnx().is_err());
        manifest.max_length = 513;
        assert!(manifest.validate_onnx().is_err());
        manifest.max_length = 512;
        for bad in ["", "mean", "last", "rank", "CLS", "cls-mean"] {
            manifest.pooling = bad.into();
            assert_eq!(manifest.onnx_pooling(), None, "{bad:?}");
            assert!(manifest.validate_onnx().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn onnx_cls_pooling_manifest_validates_and_keeps_rerankers_rejected() {
        for (pooling, expected) in [
            ("attention-mask-mean-l2", OnnxPooling::AttentionMaskMeanL2),
            ("cls-l2", OnnxPooling::ClsL2),
            ("cls", OnnxPooling::ClsL2),
        ] {
            let mut manifest = onnx_manifest();
            manifest.pooling = pooling.into();
            assert_eq!(manifest.onnx_pooling(), Some(expected), "{pooling}");
            assert!(manifest.validate_onnx().is_ok(), "{pooling}");
        }

        let mut cls_fp32 = onnx_manifest();
        cls_fp32.pooling = "cls-l2".into();
        cls_fp32.quantization = Some("none (fp32)".into());
        assert!(cls_fp32.batch_order_invariant());

        cls_fp32.quantization = Some("onnx-dynamic-int8".into());
        assert!(!cls_fp32.batch_order_invariant());

        let mut cls_reranker = onnx_manifest();
        cls_reranker.kind = "reranker".into();
        cls_reranker.pooling = "cls".into();
        assert!(cls_reranker.validate_onnx().is_err());
        assert!(cls_reranker.validate_reranker().is_err());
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
    fn onnx_manifest_reads_through_the_one_contract() {
        let manifest = ModelManifest::parse(
            r#"{"files":{"model.onnx":{"sha256":"abc"},"tokenizer.json":{"sha256":"def"}},"pooling":"attention-mask-mean-l2","query_prefix":"","passage_prefix":"","max_length":512,"dimension":384}"#,
        )
        .unwrap();
        assert_eq!(manifest.runtime, "onnx");
        assert_eq!(manifest.dimension_in_range(), Some(384));
        assert_eq!(manifest.file_hash("model.onnx"), Some("abc"));
        assert!(manifest.validate_onnx().is_ok());
    }

    #[test]
    fn llama_manifest_without_pooling_still_parses() {
        let manifest = ModelManifest::parse(
            r#"{"runtime":"llama.cpp","files":{"model.gguf":{"sha256":"def"}},"dimension":768}"#,
        )
        .unwrap();
        assert_eq!(manifest.runtime, "llama.cpp");
        assert_eq!(manifest.dimension_in_range(), Some(768));
        assert_eq!(manifest.file_hash("model.gguf"), Some("def"));
        // The encoder still needs a pooling before it loads the weights.
        assert!(manifest.validate_llama().is_err());
    }

    #[test]
    fn malformed_or_empty_manifests_do_not_pass() {
        assert!(ModelManifest::parse("{").is_err());
        assert!(ModelManifest::parse(r#"{"dimension":"wide"}"#).is_err());
        let empty = ModelManifest::parse("{}").unwrap();
        assert_eq!(empty.runtime, "onnx");
        assert_eq!(empty.dimension_in_range(), None);
        assert_eq!(empty.file_hash("model.onnx"), None);
        assert!(empty.validate_onnx().is_err());
        assert!(empty.validate_llama().is_err());
        let wide = ModelManifest::parse(r#"{"dimension":4097}"#).unwrap();
        assert_eq!(wide.dimension_in_range(), None);
        let blank = ModelManifest::parse(r#"{"files":{"model.onnx":{"sha256":""}}}"#).unwrap();
        assert_eq!(blank.file_hash("model.onnx"), None);
    }

    #[test]
    fn sparse_language_hints_remain_typed() {
        let manifest = ModelManifest::parse(r#"{"repository":"Xenova/gte-small"}"#).unwrap();
        assert!(manifest.hints.is_english_only());

        let manifest = ModelManifest::parse(r#"{"languages":["en","EN"]}"#).unwrap();
        assert!(manifest.hints.is_english_only());

        let manifest = ModelManifest::parse(r#"{"languages":["en","fr"]}"#).unwrap();
        assert!(!manifest.hints.is_english_only());
    }

    #[test]
    fn reranker_manifest_validates_and_refuses_cross_kind_use() {
        let reranker = ModelManifest::parse(
            r#"{"kind":"reranker","runtime":"llama.cpp","pooling":"rank","max_length":512,"dimension":1,"rerank_weight":1.0,"files":{"model.gguf":{"sha256":"abc"}}}"#,
        )
        .unwrap();
        assert!(reranker.is_reranker());
        assert!(reranker.validate_reranker().is_ok());
        assert!(reranker.validate_onnx().is_err());
        assert!(reranker.validate_llama().is_err());

        let onnx_reranker = ModelManifest::parse(
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":384,"dimension":1,"rerank_weight":0.5,"files":{"model.onnx":{"sha256":"abc"},"tokenizer.json":{"sha256":"def"}}}"#,
        )
        .unwrap();
        assert!(onnx_reranker.validate_reranker().is_ok());
        assert!(onnx_reranker.validate_onnx().is_err());

        let emb = onnx_manifest();
        assert!(!emb.is_reranker());
        assert!(emb.validate_reranker().is_err());

        for bad in [
            r#"{"kind":"reranker","runtime":"onnx","pooling":"cls","max_length":384}"#,
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":0}"#,
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":1025}"#,
            r#"{"kind":"reranker","runtime":"other","pooling":"rank","max_length":384}"#,
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":384,"rerank_weight":0.0}"#,
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":384,"rerank_weight":10.1}"#,
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":384,"rerank_weight":-1.0}"#,
        ] {
            let m = ModelManifest::parse(bad).unwrap();
            assert!(m.validate_reranker().is_err(), "expected err for {bad}");
        }
    }
}
