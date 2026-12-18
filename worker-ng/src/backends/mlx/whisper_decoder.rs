use crate::{
    backends::mlx::layers::WeightlessMLXModel,
    safetensors_reader::SafetensorsFile,
    whisper::{decoder::WhisperDecoderBackend, handle::Handle},
};
use anyhow::{Context, Result};
use half::f16;
use itertools::Itertools;
use mlx_rs::{
    Array, ArrayElement, DeviceType, Dtype::Float16, fast, memory::set_cache_limit, ops::{
        indexing::{IndexMutOp, IndexOp, gather_single},
        stack,
    },
};
use ndarray::ArrayD;
use std::sync::Mutex;

const ALIGNMENT_HEADS_WHISPER_LARGE_V3_TURBO: &[&[(usize, usize)]] = &[
    &[],
    &[],
    &[(0, 4), (1, 11)],
    &[(2, 3), (3, 6), (4, 11), (5, 14)],
];

pub struct WhisperDecoderMlx {
    model: WeightlessMLXModel,
    device: DeviceType,
}
impl WhisperDecoderMlx {
    pub fn new(device: DeviceType, safetensors_path: &str) -> Result<Self> {
        set_cache_limit(1000 * 1000 * 1000).unwrap();  // avoid consuming all system memory
        mlx_rs::Array::from_slice(&[1.0], &[1])
            .as_dtype(Float16)
            .context("mlx is not working :(")?;
        let safetensors_file = SafetensorsFile::new(safetensors_path)?;
        let model = WeightlessMLXModel::new(safetensors_file);

        Ok(Self { model, device })
    }
}

struct AudioChunkHandle {
    id: Handle,
    cross_kv: KvCache,
}
impl PartialEq for AudioChunkHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

struct SequenceHandle {
    tokens: Vec<i64>,
    kv_cache: Mutex<KvCache>,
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

            let name = "model.decoder";
            let heads: Vec<Kv> = (0..4)
                .map(|i| {
                    let key = self
                        .model
                        .linear(
                            &format!("{name}.layers.{i}.encoder_attn.k_proj"),
                            chunk.clone(),
                        )
                        .reshape(&[1, 1500, 20 as i32, -1])
                        .unwrap()
                        .transpose_axes(&[0, 2, 1, 3])
                        .unwrap();
                    let value = self
                        .model
                        .linear(
                            &format!("{name}.layers.{i}.encoder_attn.v_proj"),
                            chunk.clone(),
                        )
                        .reshape(&[1, 1500, 20 as i32, -1])
                        .unwrap()
                        .transpose_axes(&[0, 2, 1, 3])
                        .unwrap();
                    Kv {
                        key,
                        value,
                        num_cached_tokens: 1500,
                    }
                })
                .collect();

            to_return.push(crate::whisper::decoder::AudioChunkHandle::downcast(
                AudioChunkHandle {
                    id: Handle::new(),
                    cross_kv: KvCache { heads },
                },
            ));
        }

        Ok(to_return)
    }

    fn register_sequence(&mut self, tokens: &[i64]) -> crate::whisper::decoder::SequenceHandle {
        let handle = SequenceHandle {
            tokens: tokens.to_vec(),
            kv_cache: Mutex::new(KvCache {
                heads: (0..4)
                    .map(|_| Kv {
                        key: Array::zeros::<f16>(&[20, 448, 64]).unwrap(),
                        value: Array::zeros::<f16>(&[20, 448, 64]).unwrap(),
                        num_cached_tokens: 0,
                    })
                    .collect_vec(),
            }),
        };
        crate::whisper::decoder::SequenceHandle::downcast(handle)
    }

    fn append_token_to_sequence(
        &mut self,
        seq: &crate::whisper::decoder::SequenceHandle,
        token: i64,
    ) -> Result<crate::whisper::decoder::SequenceHandle> {
        let handle: &SequenceHandle = seq.upcast();
        let mut tokens = handle.tokens.clone();
        tokens.push(token);
        let kv_cache = Mutex::new(handle.kv_cache.lock().unwrap().clone());
        let handle = SequenceHandle { tokens, kv_cache };
        Ok(crate::whisper::decoder::SequenceHandle::downcast(handle))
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
        let mut inputs = inputs
            .iter()
            .map(|(audio, sequence)| {
                let sequence = sequence.upcast::<SequenceHandle>();
                let kv_cache = sequence.kv_cache.lock().unwrap();
                let new_tokens = sequence.tokens.len() - kv_cache.heads[0].num_cached_tokens;
                (
                    audio.upcast::<AudioChunkHandle>(),
                    kv_cache,
                    &sequence.tokens,
                    new_tokens,
                )
            })
            .collect_vec();

        let b = inputs.len() as i32;
        let max_new_seq_len = inputs
            .iter()
            .map(|(_, _, _, new_tokens)| *new_tokens)
            .max()
            .unwrap() as i32;

        let max_seq_len = inputs
            .iter()
            .map(|(_, _, tokens, _)| tokens.len())
            .max()
            .unwrap() as i32;

        let name = "model.decoder";
        let input_ids = Array::from_iter(
            inputs.iter().flat_map(|(_, kv_cache, seq, _)| {
                let unpadded = seq
                    .iter()
                    .skip(kv_cache.heads[0].num_cached_tokens)
                    .map(|t| *t as i32);
                let unpadded_len = unpadded.len();
                unpadded.chain(vec![0; max_new_seq_len as usize - unpadded_len].into_iter())
            }),
            &[b, max_new_seq_len],
        );
        let token_embedding = self
            .model
            .initializer(&format!("{name}.embed_tokens.weight")); // [token_cnt, 1280]
        let hidden_size = token_embedding.shape()[1];
        let x = gather_single(token_embedding.clone(), input_ids, 0, &[1, hidden_size])
            .unwrap() // [b, max_new_seq_len, 1, 1280]
            .squeeze_axes(&[2])
            .unwrap(); // [b, max_new_seq_len, 1280]

        let previous_seq_lens = Array::from_iter(
            inputs
                .iter()
                .map(|(_, kv_cache, _, _)| kv_cache.heads[0].num_cached_tokens as i32),
            &[inputs.len() as i32],
        ); // [b]
        let positional_embedding = self
            .model
            .initializer(&format!("{name}.embed_positions.weight")); // [448, 1280]

        let positional_embedding = gather_single(
            positional_embedding,
            previous_seq_lens,
            0,
            &[max_new_seq_len, hidden_size],
        )
        .unwrap(); // [b, max_seq_len, 1280]

        let x = x + positional_embedding; // [b, max_seq_len, 1280]

        let mut alignment_weights = Array::zeros::<f16>(&[b, 6, max_new_seq_len, 1500]).unwrap();
        let mut x = x;
        let n_head = 20;
        for block in 0..4 {
            // this is a residual attention block
            let name = format!("{name}.layers.{block}");

            let ln = self
                .model
                .layer_norm(&format!("{name}.self_attn_layer_norm"), x.clone());
            // self attention
            let q = self
                .model
                .linear(&format!("{name}.self_attn.q_proj"), ln.clone())
                .reshape(&[b, max_new_seq_len, n_head as i32, -1])
                .unwrap()
                .transpose_axes(&[0, 2, 1, 3])
                .unwrap();

            let k_new = self
                .model
                .linear(&format!("{name}.self_attn.k_proj"), ln.clone()) // [b, seq_len, 1280]
                .reshape(&[b, max_new_seq_len, n_head as i32, -1])
                .unwrap()
                .transpose_axes(&[0, 2, 1, 3])
                .unwrap(); // [b, 20, seq_len, 64]
            let v_new = self
                .model
                .linear(&format!("{name}.self_attn.v_proj"), ln.clone()) // [b, seq_len, 1280]
                .reshape(&[b, max_new_seq_len, n_head as i32, -1])
                .unwrap()
                .transpose_axes(&[0, 2, 1, 3])
                .unwrap();

            // update the kv cache
            for (ib, (_, kv_cache, _, num_new_tokens)) in inputs.iter_mut().enumerate() {
                let head = &mut kv_cache.heads[block];
                head.key.index_mut(
                    (
                        ..,
                        head.num_cached_tokens as i32
                            ..head.num_cached_tokens as i32 + *num_new_tokens as i32,
                    ),
                    k_new.index((ib as i32, .., 0..*num_new_tokens as i32)),
                );
                head.value.index_mut(
                    (
                        ..,
                        head.num_cached_tokens as i32
                            ..head.num_cached_tokens as i32 + *num_new_tokens as i32,
                    ),
                    v_new.index((ib as i32, .., 0..*num_new_tokens as i32)),
                );
                head.num_cached_tokens += *num_new_tokens;
            }
            let k = stack(
                &inputs
                    .iter()
                    .map(|(_, kv_cache, _, _)| {
                        kv_cache.heads[block].key.clone().index((.., ..max_seq_len))
                    })
                    .collect_vec(),
                0,
            )
            .unwrap();

            let v = stack(
                &inputs
                    .iter()
                    .map(|(_, kv_cache, _, _)| {
                        kv_cache.heads[block]
                            .value
                            .clone()
                            .index((.., ..max_seq_len))
                    })
                    .collect_vec(),
                0,
            )
            .unwrap();

            let mask = Array::from_iter(
                inputs.iter().flat_map(|(_, _, seq, new_len)| {
                    (0..20).flat_map(move |_head| {
                        (0..max_new_seq_len as usize).flat_map(move |x| {
                            (0..max_seq_len as usize).map(move |y| x + seq.len() - new_len >= y)
                        })
                    })
                }),
                &[b, 20, max_new_seq_len, max_seq_len],
            );

            let head_dim = q.shape()[3];
            let scale = 1.0 / (head_dim as f32).sqrt();
            let attn_output =
                fast::scaled_dot_product_attention(q.clone(), k.clone(), v, scale, &mask, None)
                    .unwrap()
                    .transpose_axes(&[0, 2, 1, 3])
                    .unwrap()
                    .reshape(&[x.shape()[0], x.shape()[1], -1])
                    .unwrap();

            let attn_output = self
                .model
                .linear(&format!("{name}.self_attn.out_proj"), attn_output);
            x = x + attn_output;

            let ln = self
                .model
                .layer_norm(&format!("{name}.encoder_attn_layer_norm"), x.clone());
            // cross attention
            let q = self
                .model
                .linear(&format!("{name}.encoder_attn.q_proj"), ln.clone())
                .reshape(&[b, max_new_seq_len, n_head as i32, -1])
                .unwrap()
                .transpose_axes(&[0, 2, 1, 3])
                .unwrap();

            let head_dim = q.shape()[3];
            let scale = 1.0 / (head_dim as f32).sqrt();
            let mut attn_output = Array::zeros::<f16>(&[b, max_new_seq_len, 1280]).unwrap();
            for (ib, (audio, _, _, _)) in inputs.iter().enumerate() {
                let k = audio.cross_kv.heads[block].key.clone();
                let v = audio.cross_kv.heads[block].value.clone();
                let q = q.index(ib as i32..ib as i32 + 1);

                let res =
                    fast::scaled_dot_product_attention(q.clone(), k.clone(), v, scale, None, None)
                        .unwrap();
                let res = res
                    .transpose_axes(&[0, 2, 1, 3])
                    .unwrap()
                    .reshape(&[1, max_new_seq_len, 1280])
                    .unwrap();
                attn_output.index_mut(ib as i32..ib as i32 + 1, res);

                for (i, head) in ALIGNMENT_HEADS_WHISPER_LARGE_V3_TURBO[block] {
                    let w = (q.index((.., *head as i32)) * scale)
                        .matmul(
                            k.index((.., *head as i32))
                                .transpose_axes(&[0, 2, 1])
                                .unwrap(),
                        )
                        .unwrap();
                    alignment_weights.index_mut((ib as i32..ib as i32 + 1, *i as i32), w);
                }
            }

            let attn_output = self
                .model
                .linear(&format!("{name}.encoder_attn.out_proj"), attn_output);
            x = x + attn_output;

            let mlp = self
                .model
                .layer_norm(&format!("{name}.final_layer_norm"), x.clone());
            let mlp = self.model.linear(&format!("{name}.fc1"), mlp);
            let mlp = WeightlessMLXModel::gelu(mlp);
            let mlp = self.model.linear(&format!("{name}.fc2"), mlp);

            x = x + mlp;
        }

        let x = self.model.layer_norm(&format!("{name}.layer_norm"), x); // [b, max_seq_len, 1280]

        // extract the token probs only for the last token
        let indices = Array::from_iter(
            inputs
                .iter()
                .enumerate()
                .flat_map(|(ib, (_, _, _, num_new_tokens))| {
                    (0..hidden_size).map(move |ih| {
                        ib as i32 * max_new_seq_len * hidden_size
                            + (*num_new_tokens as i32 - 1) * hidden_size
                            + ih
                    })
                }),
            &[b, hidden_size],
        );
        let x = x.take(indices).unwrap(); // [b, hidden_size]

        let x = x.matmul(token_embedding.t()).unwrap();

        let token_logits = mlx_array_to_ndarray(x);

        Ok((
            token_logits.into_dimensionality().unwrap(),
            mlx_array_to_ndarray(alignment_weights)
                .into_dimensionality()
                .unwrap(),
        ))
    }
}

#[derive(Clone)]
struct Kv {
    key: Array,
    value: Array,
    num_cached_tokens: usize,
}

#[derive(Clone)]
struct KvCache {
    heads: Vec<Kv>,
}

fn mlx_array_to_ndarray<T: ArrayElement + Clone>(x: Array) -> ArrayD<T> {
    let shape = x.shape();
    let data = x.contiguous().unwrap().to_vec_cast::<T>().unwrap();
    ArrayD::from_shape_vec(shape.iter().map(|x| *x as usize).collect_vec(), data).unwrap()
}

#[cfg(test)]
pub mod test {
    use crate::backends::mlx::whisper_decoder::mlx_array_to_ndarray;
    use mlx_rs::{array, ops::indexing::gather_single};

    #[test]
    fn test_understanding_of_gather_single() {
        let test_arr = array!([[1, 2, 3], [4, 5, 6], [7, 8, 9]]);

        let idx = array!([[1, 2], [2, 0]]);
        let result = gather_single(test_arr, idx, 0, &[1, 2])
            .unwrap()
            .squeeze_axes(&[2])
            .unwrap();
        assert_eq!(
            mlx_array_to_ndarray::<i32>(result),
            ndarray::array![[[4, 5], [7, 8]], [[7, 8], [1, 2]]].into_dyn()
        )
    }

    #[test]
    fn test_understanding_of_take() {
        let test_arr = array!([
            [[1, 2, 3, 3], [4, 5, 6, 6], [7, 8, 9, 9]],
            [[2, 3, 4, 4], [5, 6, 7, 7], [8, 9, 0, 0]]
        ]);

        dbg!(test_arr.shape());

        let idx = array!([[4, 5, 6, 7], [20, 21, 22, 23]]);
        let result = test_arr.take(idx).unwrap();
        dbg!(result.shape());
        assert_eq!(
            mlx_array_to_ndarray::<i32>(result),
            ndarray::array![[4, 5, 6, 6], [8, 9, 0, 0]].into_dyn()
        )
    }
}
