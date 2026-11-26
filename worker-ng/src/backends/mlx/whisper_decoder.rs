use crate::{
    backends::mlx::layers::WeightlessMLXModel, safetensors_reader::SafetensorsFile,
    whisper::decoder::WhisperDecoderBackend,
};
use anyhow::{Context, Result};
use mlx_rs::{Array, DeviceType, Dtype::Float16};

pub struct WhisperDecoderMlx {
    model: WeightlessMLXModel,
    device: DeviceType,
}
impl WhisperDecoderMlx {
    pub fn new(device: DeviceType, safetensors_path: &str) -> Result<Self> {
        mlx_rs::Array::from_slice(&[1.0], &[1])
            .as_dtype(Float16)
            .context("mlx is not working :(")?;
        let safetensors_file = SafetensorsFile::new(safetensors_path)?;
        let model = WeightlessMLXModel::new(safetensors_file);

        Ok(Self { model, device })
    }
    fn forward_cross_kv(
        &mut self,
        name: &str,
        encoded: Array, // [1280, 1500]
    ) -> Vec<Kv> {
        (0..4)
            .map(|i| {
                let key = self
                    .model
                    .linear(&format!("{name}.layers.{i}.key"), encoded.clone());
                let value = self
                    .model
                    .linear(&format!("{name}.layers.{i}.value"), encoded.clone());
                Kv { key, value }
            })
            .collect()
    }
}

struct Kv {
    key: Array,
    value: Array,
}
struct AudioChunkHandle {
    cross_kv: Vec<Kv>,
}
struct SequenceHandle {
    kv_cache: Array,
}

impl WhisperDecoderBackend for WhisperDecoderMlx {
    fn register_encoded_audio_chunks(
        &mut self,
        chunks: &[ndarray::prelude::Array2<f32>],
    ) -> Result<Vec<crate::whisper::decoder::AudioChunkHandle>> {
        let mut to_return = vec![];
        for chunk in chunks {
            let mut shape: Vec<i32> = chunk.shape().iter().map(|x| *x as i32).collect();
            let (vec, offset) = chunk.to_owned().into_raw_vec_and_offset();
            assert_eq!(offset, Some(0));
            shape.insert(0, 1);
            let chunk = mlx_rs::Array::from_slice(&vec, &shape);
            let chunk = match self.device {
                DeviceType::Gpu => chunk.as_dtype(Float16).unwrap(),
                DeviceType::Cpu => chunk,
            };

            let handle = self.forward_cross_kv("model.decoder", chunk);
            to_return.push(crate::whisper::decoder::AudioChunkHandle::downcast(handle));
        }

        Ok(to_return)
    }

    fn register_sequence(&mut self, tokens: &[i64]) -> crate::whisper::decoder::SequenceHandle {
        todo!()
    }

    fn append_token_to_sequence(
        &mut self,
        seq: &crate::whisper::decoder::SequenceHandle,
        token: i64,
    ) -> Result<crate::whisper::decoder::SequenceHandle> {
        todo!()
    }

    fn forward(
        &mut self,
        inputs: &[(
            crate::whisper::decoder::AudioChunkHandle,
            crate::whisper::decoder::SequenceHandle,
        )],
    ) -> Result<(
        crate::whisper::decoder::TokenLogits,
        crate::whisper::decoder::AlignmentData,
    )> {
        todo!()
    }
}
