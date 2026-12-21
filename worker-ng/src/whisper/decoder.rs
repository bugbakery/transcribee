//! This file contains the Interface description of whisper decoder backends.
//! A backend handles all the number crunching, kv-cache management but none of the actual decoding
//! logic. This makes it possible to (potentially) write different backends for the performance)
//! sensitive part while keeping complexity in check.

use anyhow::Result;
use ndarray::{Array2, Array4};
use std::{any::Any, sync::Arc};

#[cfg(feature = "backend-onnxruntime")]
use crate::backends::onnx::ORT_RUNTIME;

pub type TokenLogits = Array2<f32>; // [batch, tokens]
pub type AlignmentData = Array4<f32>; // [batch, heads, tokens, encoder_frames]
pub type DynWhisperDecoderBackend = Box<dyn WhisperDecoderBackend + Send>;
pub type WhisperDecoderBackendFactory = Box<dyn Fn() -> Result<DynWhisperDecoderBackend>>;

pub fn get_backends(model_path: &str) -> Vec<(String, WhisperDecoderBackendFactory)> {
    #[allow(unused)]
    macro_rules! b {
        ($name:expr, $init:expr) => {{
            let model_path = model_path.to_string();
            (
                $name.to_string(),
                Box::new(move || $init(&model_path).map(|b| Box::new(b) as _)),
            )
        }};
    }

    #[allow(unused_mut)]
    let mut backends: Vec<(String, WhisperDecoderBackendFactory)> = vec![
        #[cfg(feature = "backend-mlx")]
        b!("MLX GPU", |model_path| {
            crate::backends::mlx::whisper_decoder::WhisperDecoderMlx::new(
                mlx_rs::DeviceType::Gpu,
                model_path,
            )
        }),
        #[cfg(feature = "backend-mlx")]
        b!("MLX CPU", |model_path| {
            crate::backends::mlx::whisper_decoder::WhisperDecoderMlx::new(
                mlx_rs::DeviceType::Cpu,
                model_path,
            )
        }),
    ];

    #[cfg(feature = "backend-onnxruntime")]
    for device in ORT_RUNTIME.devices() {
        use ort::AsPointer;

        let hardware_device = device.hardware_device();
        // TODO: this is broken for now
        if hardware_device.ty() == ort::memory::DeviceType::NPU {
            continue;
        }
        // TODO: whats the preference for these vs others?
        if device.ep().unwrap() == "OpenVINOExecutionProvider.AUTO" {
            continue;
        }
        // TODO: whats the preference for these vs others?
        if device.ep().unwrap() == "CPUExecutionProvider" {
            continue;
        }
        let name = format!(
            "ONNX: {ep}: {ty:?}", // 0x{vendor_id:x}",
            ty = hardware_device.ty(),
            ep = device.ep().unwrap() //            vendor_id = hardware_device.vendor_id()
        );
        // println!("{} vendor: {}, vendor id: 0x{:x}, id: {}", name, hardware_device.vendor().unwrap(), hardware_device.vendor_id(), hardware_device.id());

        let device_ptr = device.ptr();
        backends.push(b!(name, |model_path: &str| {
            let device = ORT_RUNTIME
                .devices()
                .find(|d| d.ptr() == device_ptr)
                .unwrap();
            crate::backends::onnx::whisper_decoder::WhisperDecoderOrt::new(device, model_path)
        }));
    }

    backends
}

#[derive(Debug, Clone)]
pub struct AudioChunkHandle(pub Arc<dyn Any>);
#[allow(unused)]
impl AudioChunkHandle {
    pub fn downcast<T: 'static>(x: T) -> Self {
        Self(Arc::new(x))
    }
    pub fn upcast<T: 'static>(&self) -> &T {
        self.0.downcast_ref().as_ref().unwrap()
    }
}

#[derive(Debug, Clone)]
pub struct SequenceHandle(pub Arc<dyn Any>);
#[allow(unused)]
impl SequenceHandle {
    pub fn downcast<T: 'static>(x: T) -> Self {
        Self(Arc::new(x))
    }
    pub fn upcast<T: 'static>(&self) -> &T {
        self.0.downcast_ref().as_ref().unwrap()
    }
}

pub trait WhisperDecoderBackend {
    /// Registers audio chunks with the backend. This method is here to potentially do gpu upload.
    /// The `AudioChunkHandle` is backend specific and holds the gpu buffer as well as the cross attention KV cache.
    /// The Handles handed out here are only valid until register_encoded_audio_chunks() is called for the next time.
    /// chunks usually have the shape [1500,1280]
    fn register_encoded_audio_chunks(
        &mut self,
        chunks: &[Array2<f32>],
    ) -> Result<Vec<AudioChunkHandle>>;

    /// Registers a new text sequence with the backend. All tokens passed to this function are assumed to have a confidence of 1.0.
    /// The `SequenceHandle` is backend specific and holds the buffer of the sequence as well as a reference to
    /// the self attention KV cache of this sequence.
    /// The KV cache is only guaranteed to be usable after forward() has been called and will
    /// be overwritten by the next call to forward()
    fn register_sequence(&mut self, tokens: &[i64]) -> SequenceHandle;

    /// Appends a token to the given sequence and returns the new sequence.
    /// This function should be called exactly once per sequence between each call to forward().
    fn append_token_to_sequence(
        &mut self,
        seq: &SequenceHandle,
        token: i64,
    ) -> Result<SequenceHandle>;

    /// Run a single forward pass of the decoder.
    /// Returns the probabilities for the next token with shape [batch_size, 51866]
    /// and the alignment data with shape [batch, heads, new_tokens, encoder_frames]
    fn forward(
        &mut self,
        inputs: &[(AudioChunkHandle, SequenceHandle)],
    ) -> Result<(TokenLogits, AlignmentData)>;
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::whisper::{
        math::softmax,
        reference::{get_reference_data, is_similiar_to_reference},
    };
    use ndarray::{Axis, NewAxis, concatenate, s};

    fn prefill_works(name: &str, backend: &mut DynWhisperDecoderBackend) -> bool {
        let encoded: Array2<f32> = get_reference_data("encoded.npy")
            .unwrap()
            .into_dimensionality()
            .unwrap();
        let audio_chunk = backend
            .register_encoded_audio_chunks(&[encoded.clone()])
            .unwrap()
            .remove(0);
        let tokens: Vec<i64> = get_reference_data("tokens.npy")
            .unwrap()
            .into_iter()
            .take(32)
            .map(|t| t as i64)
            .collect();
        let sequence = backend.register_sequence(&tokens);
        let (logits, alignment_data) = backend
            .forward(&[(audio_chunk.clone(), sequence.clone())])
            .unwrap();
        let logits = logits.into_dyn().into_owned();

        let mut is_similiar = true;

        is_similiar &= is_similiar_to_reference(
            "logits.npy",
            s![31.., ..],
            &format!("prefill_{name}"),
            softmax(logits, Axis(1)),
            0.1,
        );

        is_similiar &= is_similiar_to_reference(
            "alignment_weights.npy",
            s![.., ..32, ..],
            &format!("prefill_{name}"),
            softmax(
                alignment_data.slice_move(s![0, .., .., ..]).into_dyn(),
                Axis(2),
            ),
            0.05,
        );

        is_similiar
    }

    fn decode_works(name: &str, backend: &mut DynWhisperDecoderBackend) -> bool {
        let encoded: Array2<f32> = get_reference_data("encoded.npy")
            .unwrap()
            .into_dimensionality()
            .unwrap();
        let audio_chunk = backend
            .register_encoded_audio_chunks(&[encoded.clone()])
            .unwrap()
            .remove(0);
        let tokens: Vec<i64> = get_reference_data("tokens.npy")
            .unwrap()
            .into_iter()
            .map(|t| t as i64)
            .collect();
        let mut sequence = None;
        let mut logits_vec = Vec::new();
        let mut alignment_data_vec = Vec::new();
        for &token in &tokens {
            sequence = Some(if let Some(seq) = &sequence {
                backend.append_token_to_sequence(&seq, token).unwrap()
            } else {
                backend.register_sequence(&[token])
            });
            let (logits, alignment_data) = backend
                .forward(&[(audio_chunk.clone(), sequence.as_ref().unwrap().clone())])
                .unwrap();
            logits_vec.push(logits.slice_move(s![.., ..]));
            alignment_data_vec.push(alignment_data);
        }
        logits_vec.pop();

        let mut is_similiar = true;

        let logits = concatenate(
            Axis(1),
            &logits_vec
                .iter()
                .map(|x| x.view().insert_axis(Axis(1)))
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .slice(s![0, .., ..])
        .into_owned();
        is_similiar &= is_similiar_to_reference(
            "logits.npy",
            s![.., ..],
            &format!("decode_{name}"),
            softmax(logits.into_dyn(), Axis(1)),
            0.1,
        );

        let alignment_data = concatenate(
            Axis(2),
            &alignment_data_vec
                .iter()
                .map(|x| x.view())
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .slice(s![0, .., .., ..])
        .into_owned();

        is_similiar &= is_similiar_to_reference(
            "alignment_weights.npy",
            s![.., .., ..],
            &format!("decode_{name}"),
            softmax(alignment_data.into_dyn(), Axis(2)),
            0.05,
        );

        is_similiar
    }

    fn different_length_batches_work(name: &str, backend: &mut DynWhisperDecoderBackend) -> bool {
        let encoded: Array2<f32> = get_reference_data("encoded.npy")
            .unwrap()
            .into_dimensionality()
            .unwrap();
        let audio_chunk = backend
            .register_encoded_audio_chunks(&[encoded.clone()])
            .unwrap()
            .remove(0);
        let reference_tokens: Vec<i64> = get_reference_data("tokens.npy")
            .unwrap()
            .into_iter()
            .map(|t| t as i64)
            .collect();

        let start_lengths = vec![1usize, 5];
        let mut sequences: Vec<_> = start_lengths
            .iter()
            .map(|&len| backend.register_sequence(&reference_tokens[..len]))
            .collect();
        let mut logit_vecs = vec![vec![]; sequences.len()];
        let mut alignment_vecs = vec![vec![]; sequences.len()];
        for round in 0.. {
            let mut input_idx = vec![];
            for (s_idx, _) in sequences.iter_mut().enumerate() {
                let sequence_length = round + start_lengths[s_idx];
                if sequence_length < reference_tokens.len() {
                    input_idx.push(s_idx);
                }
            }

            if input_idx.is_empty() {
                break;
            }

            let inputs: Vec<_> = input_idx
                .iter()
                .map(|&idx| (audio_chunk.clone(), sequences[idx].clone()))
                .collect();
            let (logits, alignment_data) = backend.forward(&inputs).unwrap();

            for (i, sequence_idx) in input_idx.into_iter().enumerate() {
                logit_vecs[sequence_idx].push(logits.slice(s![i..i + 1, NewAxis, ..]).to_owned());

                if round == 0 {
                    // we are in prefill and need to check how much of the result we add for each sequence in the batch
                    alignment_vecs[sequence_idx].push(
                        alignment_data
                            .slice(s![i..i + 1, .., 0..start_lengths[sequence_idx], ..])
                            .to_owned(),
                    );
                } else {
                    // we extrude one token at a time and just unconditionally take the only token extruded
                    alignment_vecs[sequence_idx]
                        .push(alignment_data.slice(s![i..i + 1, .., 0..1, ..]).to_owned());
                }
                let sequence_length = round + start_lengths[sequence_idx];
                let token: i64 = reference_tokens[sequence_length];
                sequences[sequence_idx] = backend
                    .append_token_to_sequence(&sequences[sequence_idx], token as i64)
                    .unwrap();
            }
        }

        let mut is_similiar = true;

        for i in 0..logit_vecs.len() {
            let logits = concatenate(
                Axis(1),
                &logit_vecs[i].iter().map(|x| x.view()).collect::<Vec<_>>(),
            )
            .unwrap()
            .slice(s![0, .., ..])
            .into_owned();
            is_similiar &= is_similiar_to_reference(
                "logits.npy",
                s![32 - logits.shape()[0].., ..],
                &format!("different_lengh_batches_{i}_{name}"),
                softmax(logits.into_dyn(), Axis(1)),
                0.1,
            );

            let alignment_data = concatenate(
                Axis(2),
                &alignment_vecs[i]
                    .iter()
                    .map(|x| x.view())
                    .collect::<Vec<_>>(),
            )
            .unwrap()
            .slice(s![0, .., .., ..])
            .into_owned();
            is_similiar &= is_similiar_to_reference(
                "alignment_weights.npy",
                s![.., ..32, ..],
                &format!("different_lengh_batches_{i}_{name}"),
                softmax(alignment_data.into_dyn(), Axis(2)),
                0.05,
            );
        }

        is_similiar
    }

    #[tokio::test]
    async fn test_backends() {
        let model = crate::WHISPER_LARGE_V3_TURBO
            .weights
            .ensure_downloaded(|_, _| {})
            .await
            .unwrap();

        let mut fail = false;
        for (name, backend) in get_backends(&model.into_string().unwrap()) {
            let mut backend = match backend() {
                Ok(backend) => {
                    println!("\ntesting decode backend {name}");
                    backend
                }
                Err(e) => {
                    println!("\nskipping decode backend {name} because {e:}");
                    continue;
                }
            };
            fail |= !prefill_works(&name, &mut backend);
            fail |= !decode_works(&name, &mut backend);
            fail |= !different_length_batches_work(&name, &mut backend);
        }
        assert!(!fail);
    }
}
