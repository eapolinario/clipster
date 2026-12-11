//! Local CLIP image/text embeddings for semantic image search.
//!
//! Uses `candle` (pure Rust) with the OpenAI CLIP ViT-B/32 model, so a copied
//! image and a text query can be embedded into the same vector space and
//! compared by cosine similarity. Everything runs on-device.

use std::path::Path;
use std::sync::Arc;

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::clip;
use tokenizers::Tokenizer;

use crate::db::normalize;

/// Identifier stored alongside each embedding (also the model cache subdir).
pub const MODEL_ID: &str = "clip-vit-base-patch32";

/// CLIP's text context window; longer inputs are truncated.
const MAX_TOKENS: usize = 77;

/// CLIP was trained to match images against templated captions like
/// "a photo of a {label}", so a bare search term ("traffic") embeds in a weaker
/// region of the text space than the model expects. Wrapping a query in this
/// template nudges it toward that training distribution, lifting genuine matches
/// by a few hundredths of cosine — often the difference between clearing the
/// relevance floor and being dropped.
const QUERY_TEMPLATE: &str = "a photo of ";

/// A loaded CLIP model ready to embed images and text. Cheap to share behind an
/// `Arc`; all inference methods take `&self`.
pub struct Embedder {
    model: clip::ClipModel,
    tokenizer: Tokenizer,
    device: Device,
    image_size: usize,
}

impl Embedder {
    /// Load the model weights (safetensors) and tokenizer from disk.
    pub fn load(model_path: &Path, tokenizer_path: &Path) -> Result<Arc<Self>, String> {
        let device = Device::Cpu;
        let config = clip::ClipConfig::vit_base_patch32();
        let image_size = config.image_size;
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(&[model_path.to_path_buf()], DType::F32, &device)
                .map_err(|e| format!("load weights: {e}"))?
        };
        let model = clip::ClipModel::new(vb, &config).map_err(|e| format!("build model: {e}"))?;
        let tokenizer =
            Tokenizer::from_file(tokenizer_path).map_err(|e| format!("load tokenizer: {e}"))?;
        Ok(Arc::new(Self {
            model,
            tokenizer,
            device,
            image_size,
        }))
    }

    /// Embed an encoded PNG image into an L2-normalized vector.
    pub fn embed_image_png(&self, png: &[u8]) -> Result<Vec<f32>, String> {
        let img = image::load_from_memory(png).map_err(|e| format!("decode image: {e}"))?;
        let size = self.image_size as u32;
        let rgb = img
            .resize_to_fill(size, size, image::imageops::FilterType::Triangle)
            .to_rgb8()
            .into_raw();
        // (H, W, C) -> (C, H, W), scale [0,255] -> [-1,1] (matches candle CLIP).
        let pixels = Tensor::from_vec(rgb, (self.image_size, self.image_size, 3), &self.device)
            .and_then(|t| t.permute((2, 0, 1)))
            .and_then(|t| t.to_dtype(DType::F32))
            .and_then(|t| t.affine(2.0 / 255.0, -1.0))
            .and_then(|t| t.unsqueeze(0))
            .map_err(|e| format!("preprocess: {e}"))?;
        let feats = self
            .model
            .get_image_features(&pixels)
            .map_err(|e| format!("image features: {e}"))?;
        self.to_normalized_vec(feats)
    }

    /// Embed a text query into an L2-normalized vector (same space as images).
    pub fn embed_text(&self, text: &str) -> Result<Vec<f32>, String> {
        let encoding = self
            .tokenizer
            .encode(text, true)
            .map_err(|e| format!("tokenize: {e}"))?;
        let mut ids: Vec<u32> = encoding.get_ids().to_vec();
        ids.truncate(MAX_TOKENS);
        let len = ids.len();
        let input_ids =
            Tensor::from_vec(ids, (1, len), &self.device).map_err(|e| format!("ids: {e}"))?;
        let feats = self
            .model
            .get_text_features(&input_ids)
            .map_err(|e| format!("text features: {e}"))?;
        self.to_normalized_vec(feats)
    }

    /// Embed a free-text *search query*, applying CLIP's prompt template so the
    /// query embeds comparably to how the model was trained. Use this (not
    /// `embed_text`) for the query side of semantic image search.
    pub fn embed_query(&self, query: &str) -> Result<Vec<f32>, String> {
        self.embed_text(&format!("{QUERY_TEMPLATE}{}", query.trim()))
    }

    fn to_normalized_vec(&self, feats: Tensor) -> Result<Vec<f32>, String> {
        let mut v = feats
            .flatten_all()
            .and_then(|t| t.to_vec1::<f32>())
            .map_err(|e| format!("to vec: {e}"))?;
        normalize(&mut v);
        Ok(v)
    }
}
