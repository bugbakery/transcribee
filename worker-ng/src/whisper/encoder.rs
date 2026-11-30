use anyhow::Result;
use ndarray::{Array2, Axis};
use stft_rs::{
    BatchStftF32, StftConfigF32,
    mel::{BatchMelSpectrogramF32, MelConfigF32},
};

const SAMPLE_RATE: usize = 16_000;
const CHUNK_LEN_S: usize = 30;

pub type DynWhisperEncoderBackend = Box<dyn WhisperEncoderBackend + Send>;
pub type WhisperEncoderBackendFactory = Box<dyn Fn() -> Result<DynWhisperEncoderBackend>>;

pub fn get_backends(model_path: &str) -> Vec<(String, WhisperEncoderBackendFactory)> {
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

    #[rustfmt::skip]
    let backends: Vec<(String, WhisperEncoderBackendFactory)> = vec![
        #[cfg(feature = "backend-mlx")]
        b!("MLX GPU", |model_path: &str| crate::backends::mlx::whisper_encoder::WhisperEncoderMlx::new(mlx_rs::DeviceType::Gpu, model_path)),
        #[cfg(feature = "backend-onnxruntime")]
        b!("ONNX Runtime OpenVINO GPU", |model_path: &str| crate::backends::onnx::whisper_encoder::WhisperEncoderOrt::new(ort::ep::OpenVINO::default().with_device_type("GPU").build().error_on_failure(), model_path)),
        #[cfg(feature = "backend-burn")]
        b!("Burn WebGPU", |model_path: &str| crate::backends::burn::whisper_encoder::WhisperEncoderBurn::new(burn_tensor::Device::wgpu(Default::default()), model_path)),
        #[cfg(feature = "backend-onnxruntime")]
        b!("ONNX Runtime WebGPU diy attn", |model_path: &str| crate::backends::onnx::whisper_encoder::WhisperEncoderOrt::new(ort::ep::WebGPU::default().build().error_on_failure(), model_path)),

        #[cfg(feature = "backend-mlx")]
        b!("MLX CPU", |model_path: &str| crate::backends::mlx::whisper_encoder::WhisperEncoderMlx::new(mlx_rs::DeviceType::Cpu, model_path)),
        #[cfg(feature = "backend-onnxruntime")]
        b!("ONNX Runtime OpenVINO CPU", |model_path: &str| crate::backends::onnx::whisper_encoder::WhisperEncoderOrt::new(ort::ep::OpenVINO::default().with_device_type("CPU").build().error_on_failure(), model_path)),
        #[cfg(feature = "backend-burn")]
        b!("Burn flex (CPU)", |model_path: &str| crate::backends::burn::whisper_encoder::WhisperEncoderBurn::new(burn_tensor::Device::flex(), model_path)),
        #[cfg(feature = "backend-onnxruntime")]
        b!("ONNX Runtime CPU diy attn", |model_path: &str| crate::backends::onnx::whisper_encoder::WhisperEncoderOrt::new(ort::ep::CPU::default().build(), model_path)),
    ];
    backends
}

pub trait WhisperEncoderBackend {
    fn encode(&mut self, mel: Array2<f32>) -> Result<Array2<f32>>;
}

pub fn compute_mel(mut samples: Vec<f32>) -> Result<Array2<f32>> {
    let chunk_len = SAMPLE_RATE * CHUNK_LEN_S; // TODO: can we save compute when we process shorter chunks?
    assert!(samples.len() <= chunk_len);
    samples.resize(chunk_len, 0.0);

    let stft_config = StftConfigF32::builder()
        .fft_size(400)
        .hop_size(160)
        .window(stft_rs::WindowType::Hann)
        .reconstruction_mode(stft_rs::ReconstructionMode::Wola)
        .build()
        .unwrap();
    let stft = BatchStftF32::new(stft_config);

    let mel_config = MelConfigF32 {
        n_mels: 128,
        fmin: 0.0,
        fmax: None,
        mel_scale: stft_rs::mel::MelScale::Slaney,
        norm: stft_rs::mel::MelNorm::Slaney,
        use_power: true,
    };
    let mel_proc = BatchMelSpectrogramF32::new(16_000.0, 400, &mel_config);

    let spectrum = stft.process(&samples);
    let mel_spec = mel_proc.process(&spectrum);

    let mut result = Array2::<f32>::default((128, 3000));
    for (bin, mut row) in result.axis_iter_mut(Axis(1)).enumerate() {
        for (frame, col) in row.iter_mut().enumerate() {
            if frame < mel_spec.num_frames {
                *col = mel_spec.get(bin, frame).max(1e-10).log10();
            }
        }
    }

    let max_log = *result.iter().max_by(|a, b| a.total_cmp(b)).unwrap();
    result.map_inplace(|x| *x = (x.max(max_log - 8.0) + 4.0) / 4.0);

    Ok(result)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{audio_reader::AudioReader, whisper::reference::is_similiar_to_reference};
    use ndarray::s;

    #[tokio::test]
    async fn test_mel() {
        let ar = AudioReader::new("../worker/tests/data/sample.mp3").unwrap();
        let mel = compute_mel(ar.get(0..ar.len()).unwrap().to_vec()).unwrap();
        assert!(is_similiar_to_reference(
            "mel.npy",
            s![.., ..],
            "ours",
            mel.into_dyn(),
            0.01
        ));
    }

    #[cfg(feature = "slow-tests")]
    #[tokio::test]
    async fn test_backends() {
        use crate::whisper::reference::get_reference_data;
        let model = crate::WHISPER_LARGE_V3_TURBO
            .weights
            .ensure_downloaded(|_, _| {})
            .await
            .unwrap();
        let mel = get_reference_data("mel.npy").unwrap();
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
            let encoded = backend
                .encode(mel.clone().into_dimensionality().unwrap())
                .unwrap();
            let is_similiar = is_similiar_to_reference(
                "encoded.npy",
                s![.., ..],
                &name,
                encoded.clone().into_dyn(),
                0.05,
            );
            if is_similiar {
                println!("-> PASS: backend {name} is similiar to encoder reference\n");
            } else {
                println!("-> FAIL: backend {name} is not similiar to encoder reference\n");
                fail = true;
            }
        }
        assert!(!fail);
    }
}
