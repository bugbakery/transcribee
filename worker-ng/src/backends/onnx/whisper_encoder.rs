use std::path::Path;

use super::{ORT_RUNTIME, ensure_with_cpu};
use crate::whisper::encoder::WhisperEncoderBackend;
use anyhow::{Result, format_err};
use ndarray::{Array2, Axis};
use ort::{
    device::Device,
    session::{Session, builder::GraphOptimizationLevel},
    value::Value,
};
use tracing::{Level, instrument};

#[derive(Debug)]
pub struct WhisperEncoderOrt {
    model: Session,
}
impl WhisperEncoderOrt {
    pub fn new(device: Device<'_>, model_path: &str) -> Result<Self> {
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
            .with_devices(ensure_with_cpu(&device), Some(&options))
            .map_err(|e| format_err!("{}", e.message()))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format_err!("{}", e.message()))?
            .with_config_entry(
                "session.model_external_initializers_file_folder_path",
                Path::new(model_path).parent().unwrap().to_str().unwrap(),
            )
            .map_err(|e| format_err!("{}", e.message()))?
            .with_config_entry(
                "session.model_external_initializers_file_folder_path",
                Path::new(model_path).parent().unwrap().to_str().unwrap(),
            )
            .map_err(|e| format_err!("{}", e.message()))?
            .commit_from_memory(include_bytes!(
                "./models/whisper_large_v3_turbo_encoder.onnx"
            ))?;

        Ok(Self { model })
    }
}
impl WhisperEncoderBackend for WhisperEncoderOrt {
    #[instrument(level = Level::TRACE, skip(mel))]
    fn encode(&mut self, mel: Array2<f32>) -> Result<Array2<f32>> {
        let outputs: ort::session::SessionOutputs<'_> = self
            .model
            .run([Value::from_array(mel.insert_axis(Axis(0)))?.into()])?;
        let (_, output) = outputs["last_hidden_state"].try_extract_tensor::<f32>()?;
        let output_arr = Array2::from_shape_vec((1500, 1280), output.to_vec()).unwrap();
        Ok(output_arr)
    }
}
