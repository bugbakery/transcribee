//! This file contains an ONNX backed implementation of the decoder backend defined in `../decoder.HEAD`

use super::{ORT_RUNTIME, ensure_with_cpu};
use crate::whisper::{
    decoder::{
        AlignmentData, AudioChunkHandle, SequenceHandle, TokenLogits, WhisperDecoderBackend,
    },
    handle::Handle,
};
use anyhow::{Context, Result, bail, format_err};
use half::f16;
use ndarray::{Array1, Array2, Array3, Array4, s};
use ort::{
    device::Device,
    memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType},
    session::{IoBinding, Session, builder::GraphOptimizationLevel},
    value::{DynValueTypeMarker, Tensor, Value},
};
use std::{collections::HashMap, fmt::Debug, path::Path};
use tracing::{Level, event, instrument};

pub type OrtAudioChunkHandle = Handle;
#[derive(Clone)]
pub struct OrtSequenceHandle {
    tokens: Vec<i64>,
    handle: Handle,
    last_handle: Option<Handle>,
}

pub struct WhisperDecoderOrt {
    cross_kv: CrossKV,
    kv_cache: KvCache,
    // this needs to be last, otherwise the process segfaults on drop because ort tries to drop
    // the tensors of the already freed context:
    model: Session,
    mem_info_on_device: MemoryInfo<'static>,
}
impl WhisperDecoderOrt {
    fn memory_info_on_device(device: &Device<'_>) -> Result<MemoryInfo<'static>> {
        Ok(match device.ep()? {
            "WebGpuExecutionProvider" => MemoryInfo::new(
                AllocationDevice::WEBGPU_BUFFER,
                0,
                AllocatorType::Device,
                MemoryType::Default,
            )?,
            _ => MemoryInfo::default(), /*MemoryInfo::new(
                                            self.model.allocator().memory_info().allocation_device(),
                                            self.model.allocator().memory_info().device_id(),
                                            self.model.allocator().memory_info().allocator_type(),
                                            self.model.allocator().memory_info().memory_type(),
                                        )*/
        })
    }
}

impl WhisperDecoderOrt {
    pub fn new(device: Device<'_>, model_path: &str) -> Result<Self> {
        let mem_info_on_device = Self::memory_info_on_device(&device)?;
        let options = vec![
            (
                "WebGpuExecutionProvider.adapterIndex".to_string(),
                "0".to_string(),
            ),
            (
                "WebGpuExecutionProvider.storageBufferCacheMode".to_string(),
                "disabled".to_string(),
            ),
            (
                "WebGpuExecutionProvider.uniformBufferCacheMode".to_string(),
                "disabled".to_string(),
            ),
        ];

        let model = Session::builder(&ORT_RUNTIME)?
            .with_config_entry("session.execution_order", "memory_efficient")
            .map_err(|e| format_err!("{}", e.message()))?
            .with_config_entry("session.execution_mode", "sequential")
            .map_err(|e| format_err!("{}", e.message()))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format_err!("{}", e.message()))?
            .with_devices(ensure_with_cpu(&device), Some(&options))
            .map_err(|e| format_err!("{}", e.message()))?
            // .with_execution_providers([backend.clone()])
            // .map_err(|e| format_err!("{}", e.message()))?
            .with_config_entry(
                "session.model_external_initializers_file_folder_path",
                Path::new(model_path).parent().unwrap().to_str().unwrap(),
            )
            .map_err(|e| format_err!("{}", e.message()))?
            .commit_from_memory(include_bytes!(
                "./models/whisper_large_v3_turbo_decoder.onnx"
            ))?;

        let base_path = &model_path
            .trim_end_matches("_decoder.onnx")
            .trim_end_matches("_decoder_onnx_attn.onnx")
            .trim_end_matches("_decoder_ms_attn.onnx");
        Ok(Self {
            model,
            cross_kv: CrossKV::new(
                device,
                &format!("{base_path}_decoder_cross_kv_prefill.onnx"),
            )?,
            kv_cache: KvCache::default(),
            mem_info_on_device,
        })
    }
}

impl WhisperDecoderBackend for WhisperDecoderOrt {
    #[instrument(level = Level::TRACE, skip_all)]
    fn register_encoded_audio_chunks(
        &mut self,
        chunks: &[Array2<f32>],
    ) -> Result<Vec<AudioChunkHandle>> {
        Ok(self
            .cross_kv
            .register_encoded_audio_chunks(chunks, &self.mem_info_on_device)?
            .into_iter()
            .map(AudioChunkHandle::downcast)
            .collect())
    }

    #[instrument(level = Level::TRACE, skip_all)]
    fn register_sequence(&mut self, tokens: &[i64]) -> SequenceHandle {
        SequenceHandle::downcast(OrtSequenceHandle {
            tokens: tokens.to_vec(),
            handle: Handle::new(),
            last_handle: None,
        })
    }

    #[instrument(level = Level::TRACE, skip_all)]
    fn append_token_to_sequence(
        &mut self,
        seq: &SequenceHandle,
        token: i64,
    ) -> Result<SequenceHandle> {
        let seq = seq.upcast::<OrtSequenceHandle>();
        if self
            .kv_cache
            .get_entry_len(&seq.handle)
            .context("handle is not known and thus not in a state where we can append a token")?
            != seq.tokens.len()
        {
            bail!(
                "append_token_to_sequence() must be called exactly once between calling forward()"
            )
        }
        let mut tokens = seq.tokens.clone();
        tokens.push(token);
        Ok(SequenceHandle::downcast(OrtSequenceHandle {
            tokens,
            handle: Handle::new(),
            last_handle: Some(seq.handle.clone()),
        }))
    }

    #[instrument(level = Level::TRACE, skip_all)]
    fn forward(
        &mut self,
        inputs: &[(AudioChunkHandle, SequenceHandle)],
    ) -> Result<(TokenLogits, AlignmentData)> {
        let inputs: Vec<(OrtAudioChunkHandle, OrtSequenceHandle)> = inputs
            .iter()
            .map(|(a, s)| {
                (
                    a.upcast::<OrtAudioChunkHandle>().clone(),
                    s.upcast::<OrtSequenceHandle>().clone(),
                )
            })
            .collect();

        let batch_size = inputs.len();

        let mut binding = self.model.create_binding()?;
        self.cross_kv
            .add_self_to_binding(&mut binding, inputs.iter().map(|(a, _)| a))?;

        let is_prefill = inputs.iter().any(|(_, seq)| {
            seq.last_handle
                .as_ref()
                .and_then(|last_handle| self.kv_cache.get_entry_len(last_handle))
                .is_none()
        });
        if is_prefill {
            KvCache::add_prefill_to_ort_bindings(
                &mut binding,
                batch_size,
                self.mem_info_on_device.clone(),
            )?;

            let max_sequence_len = inputs
                .iter()
                .map(|(_, seq)| seq.tokens.len())
                .max()
                .unwrap();
            let mut input_ids = Array2::zeros((batch_size, max_sequence_len));
            for (b, (_, seq)) in inputs.iter().enumerate() {
                for (i, &token) in seq.tokens.iter().enumerate() {
                    *input_ids.get_mut((b, i)).unwrap() = token;
                }
            }
            binding.bind_input("input_ids", &Tensor::from_array(input_ids)?)?;
            binding.bind_input(
                "output_idx",
                &Tensor::from_array(Array1::from_iter(
                    inputs.iter().map(|(_, seq)| seq.tokens.len() as i64 - 1),
                ))?,
            )?;

            // the self_attn mask is added (not multiplied) onto the raw logits before the softmax
            // thus negative infinity means masked and 0 is the noop
            let mut self_attn_mask =
                Array4::<f32>::zeros((batch_size, 1, max_sequence_len, max_sequence_len));
            for b in 0..batch_size {
                for i in 0..max_sequence_len {
                    for j in 0..max_sequence_len {
                        *self_attn_mask.get_mut((b, 0, i, j)).unwrap() =
                            if i >= j { 0. } else { f32::NEG_INFINITY };
                    }
                }
            }
            binding.bind_input("self_attn_mask", &Tensor::from_array(self_attn_mask)?)?;
        } else {
            let mut input_ids: Vec<i64> = vec![];
            for (_, seq) in &inputs {
                if self.kv_cache.get_entry_len(seq.last_handle.as_ref().unwrap()).context("seq is not known to the kv cache so it cannot participate in a non-prefill batch")? != seq.tokens.len() - 1 {
                    bail!("seq would need more than one token added. this is unsupported in non-prefill batches");
                }
                let &token = seq.tokens.last().unwrap();
                input_ids.push(token);
            }
            binding.bind_input(
                "input_ids",
                &Tensor::from_array(([batch_size, 1], input_ids))?,
            )?;

            self.kv_cache.add_self_to_ort_binding(
                &mut binding,
                &self.mem_info_on_device,
                inputs.iter().map(|(_, s)| s.last_handle.as_ref().unwrap()),
            )?;

            let max_sequence_len = self.kv_cache.max_sequence_length() + 1;
            let mut self_attn_mask = Array4::<f32>::zeros((batch_size, 1, 1, max_sequence_len));
            #[allow(clippy::needless_range_loop)]
            for b in 0..batch_size {
                let seq = &inputs[b].1;
                let seq_valid_mask = self
                    .kv_cache
                    .get_entry_validity(seq.last_handle.as_ref().unwrap())
                    .unwrap();
                for j in 0..max_sequence_len {
                    *self_attn_mask.get_mut((b, 0, 0, j)).unwrap() =
                        if *seq_valid_mask.get(j).unwrap_or(&true) {
                            0.
                        } else {
                            f32::NEG_INFINITY
                        };
                }
            }
            binding.bind_input(
                "output_idx",
                &Tensor::from_array(Array1::from_vec(vec![0i64; batch_size]))?,
            )?;
            binding.bind_input("self_attn_mask", &Tensor::from_array(self_attn_mask)?)?;
        }

        let output_mem_info = self.model.allocator().memory_info();
        binding.bind_output_to_device("logits", output_mem_info)?;
        binding.bind_output_to_device("alignment_heads", output_mem_info)?;

        let mut outputs: ort::session::SessionOutputs<'_> = self
            .model
            .run_binding(&binding)
            .context("running the decoder onnx model failed")?;

        let logits = outputs["logits"].try_extract_array::<f32>()?; // [batch_size, seq_len, 51866]
        let logits: Array2<f32> = logits.into_dimensionality().unwrap().into_owned();
        let alignment_heads = outputs["alignment_heads"].try_extract_array::<f32>()?; // [batch_size, 6, seq_len, 1280]
        let alignment_heads = alignment_heads.into_dimensionality().unwrap().into_owned();

        let mut new_kv_meta = Vec::new();
        for (_, seq) in inputs.iter() {
            let seq_len = if is_prefill { seq.tokens.len() } else { 1 };

            let entry_validity = if is_prefill {
                let max_sequence_len = inputs
                    .iter()
                    .map(|(_, seq)| seq.tokens.len())
                    .max()
                    .unwrap();
                (0..max_sequence_len)
                    .map(|i| i < seq_len)
                    .collect::<Vec<bool>>()
            } else {
                let mut last = self
                    .kv_cache
                    .get_entry_validity(seq.last_handle.as_ref().unwrap())
                    .unwrap();
                last.push(true);
                last
            };
            new_kv_meta.push((seq.handle.clone(), entry_validity));
        }

        self.kv_cache
            .update_from_session_outputs(&mut outputs, new_kv_meta);

        Ok((logits, alignment_heads))
    }
}

pub struct CrossKV {
    tensors: HashMap<String, Value<DynValueTypeMarker>>,
    registered_audio_chunks: Vec<OrtAudioChunkHandle>,
    // this needs to be last, otherwise the process segfaults on drop because ort tries to drop
    // the tensors of the already freed context:
    model: Session,
}
impl CrossKV {
    pub fn new<'a>(device: Device<'a>, model_path: &str) -> Result<Self> {
        let model = Session::builder(&ORT_RUNTIME)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .unwrap()
            .with_devices(ensure_with_cpu(&device), None)
            .unwrap()
            .with_config_entry(
                "session.model_external_initializers_file_folder_path",
                Path::new(model_path).parent().unwrap().to_str().unwrap(),
            )
            .unwrap()
            .commit_from_memory(include_bytes!(
                "./models/whisper_large_v3_turbo_decoder_cross_kv_prefill.onnx"
            ))?;

        let tensors = HashMap::new();
        let registered_audio_chunks = Vec::new();

        Ok(Self {
            model,
            tensors,
            registered_audio_chunks,
        })
    }

    fn register_encoded_audio_chunks(
        &mut self,
        chunks: &[Array2<f32>],
        memory_info: &MemoryInfo,
    ) -> Result<Vec<OrtAudioChunkHandle>> {
        let batch_size = self.registered_audio_chunks.len() + chunks.len();
        let mut encoder_hidden_states = Array3::zeros((batch_size, 1500, 1280));
        self.registered_audio_chunks = Vec::new();
        for (i, data) in chunks.iter().enumerate() {
            encoder_hidden_states.slice_mut(s![i, .., ..]).assign(data);
            let handle = OrtAudioChunkHandle::new();
            self.registered_audio_chunks.push(handle);
        }

        let mut binding = self.model.create_binding()?;
        binding.bind_input(
            "encoder_hidden_states",
            &Tensor::from_array(encoder_hidden_states)?,
        )?;
        let output_names: Vec<String> = self
            .model
            .outputs()
            .iter()
            .map(|o| o.name().to_string())
            .collect();
        for output in &output_names {
            binding.bind_output_to_device(output, memory_info)?;
        }

        let mut outputs = self
            .model
            .run_binding(&binding)
            .context("running the cross_kv_prefill_model onnx model failed")?;

        self.tensors = output_names
            .iter()
            .map(|output| (output.clone(), outputs.remove(output).unwrap()))
            .collect();

        Ok(self.registered_audio_chunks.clone())
    }

    fn add_self_to_binding<'a>(
        &self,
        binding: &mut IoBinding,
        audio_chunks: impl ExactSizeIterator<Item = &'a OrtAudioChunkHandle>,
    ) -> Result<()> {
        for (name, value) in &self.tensors {
            binding.bind_input(name, value)?;
        }

        event!(
            Level::TRACE,
            "cross kv Mb: {:02}",
            self.tensors
                .values()
                .map(|t| t.data_type().byte_size(t.shape().num_elements()).unwrap())
                .sum::<usize>() as f32
                / 1000.
                / 1000.
        );

        let mut cross_kv_cache_indices = Array1::<i64>::zeros(audio_chunks.len());
        for (i, chunk) in audio_chunks.enumerate() {
            let idx = self
                .registered_audio_chunks
                .iter()
                .position(|candidate| candidate == chunk)
                .context(
                    "Could not find requested audio chunk in active set. Please register it first!",
                )?;
            cross_kv_cache_indices[i] = idx as i64;
        }
        binding.bind_input(
            "cross_kv_cache_indices",
            &Tensor::from_array(cross_kv_cache_indices)?,
        )?;

        Ok(())
    }
}
impl Debug for CrossKV {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrossKV").finish_non_exhaustive()
    }
}

/// Our KV caching mechanism. Our model can do a gather on the first axis (batches) for the KV cache
/// to efficiently support beam search (sharing audio and duplicating/moving past self KV cache entries).
#[derive(Default)]
pub struct KvCache {
    /// the tensors that make up this kv cache. Dims [batch, ... (dont care)]
    tensors: HashMap<String, ort::value::Value<DynValueTypeMarker>>,

    /// map of index in the first (batch) dimension to handle
    /// the second part of the tuple is a vec of bool wether a certain position in the cache is valid or garbage
    handles: Vec<(Handle, Vec<bool>)>,
}
impl KvCache {
    pub fn max_sequence_length(&self) -> usize {
        let tensor = self.tensors.values().next().unwrap();
        tensor.shape()[1] as usize
    }
    fn get_row(&self, handle: &Handle) -> Option<&(Handle, Vec<bool>)> {
        self.handles.iter().find(|x| &x.0 == handle)
    }
    pub fn get_entry_validity(&self, handle: &Handle) -> Option<Vec<bool>> {
        self.get_row(handle).map(|row| row.1.clone())
    }
    pub fn get_entry_len(&self, handle: &Handle) -> Option<usize> {
        self.get_entry_validity(handle)
            .map(|v| v.iter().map(|&x| x as usize).sum())
    }

    fn get_input_map<'a>(
        &self,
        last_handles: impl Iterator<Item = &'a Handle>,
    ) -> impl Iterator<Item = i64> {
        last_handles.map(|handle| {
            self.handles
                .iter()
                .position(|row| &row.0 == handle)
                .unwrap() as i64
        })
    }

    pub fn add_prefill_to_ort_bindings(
        binding: &mut IoBinding,
        batch_size: usize,
        memory_info_on_device: MemoryInfo<'static>,
    ) -> Result<()> {
        for i in 0..4 {
            for name in [
                format!("block.{i}.attn.key"),
                format!("block.{i}.attn.value"),
            ] {
                binding.bind_input(
                    format!("past.{name}"),
                    &Tensor::<f16>::new(&Allocator::default(), [1usize, 0, 1280])?,
                )?;
                binding.bind_output_to_device(format!("present.{name}"), &memory_info_on_device)?;
            }
        }
        binding.bind_input(
            "self_kv_cache_lengths",
            &Tensor::from_array(Array1::from_vec(vec![0i64; batch_size]))?,
        )?;
        binding.bind_input(
            "self_kv_cache_indices",
            &Tensor::from_array(Array1::from_vec(vec![0i64; batch_size]))?,
        )?;

        Ok(())
    }

    pub fn add_self_to_ort_binding<'a>(
        &self,
        binding: &mut IoBinding,
        memory_info: &MemoryInfo,
        last_handles: impl Iterator<Item = &'a Handle>,
    ) -> Result<()> {
        event!(
            Level::TRACE,
            "kv cache Mb: {:02}",
            self.tensors
                .values()
                .map(|t| t.data_type().byte_size(t.shape().num_elements()).unwrap())
                .sum::<usize>() as f32
                / 1000.
                / 1000.
        );

        for (k, v) in self.tensors.iter() {
            binding.bind_input(format!("past.{k}"), v)?;
            binding.bind_output_to_device(format!("present.{k}"), memory_info)?;
        }
        let input_map = Array1::from_iter(self.get_input_map(last_handles));
        binding.bind_input("self_kv_cache_indices", &Tensor::from_array(input_map)?)?;

        let cache_lengths = Array1::from_iter(
            self.handles
                .iter()
                .map(|(handle, _)| self.get_entry_len(handle).unwrap() as i64),
        );
        binding.bind_input("self_kv_cache_lengths", &Tensor::from_array(cache_lengths)?)?;

        Ok(())
    }

    pub fn update_from_session_outputs(
        &mut self,
        outputs: &mut ort::session::SessionOutputs<'_>,
        new: Vec<(Handle, Vec<bool>)>,
    ) {
        let names: Vec<&str> = outputs.keys().collect();
        for name in names {
            if let Some(stripped) = name.strip_prefix("present.") {
                self.tensors
                    .insert(stripped.to_string(), outputs.remove(name).unwrap());
            }
        }
        self.handles = new;
    }
}
impl Debug for KvCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvCache").finish_non_exhaustive()
    }
}
