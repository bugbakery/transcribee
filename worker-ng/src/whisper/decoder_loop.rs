//! This file contains the "outer" logic of whisper decoding.
//! I.e. everything that is not backend (the number crunching part) specific.
//! It does stuff like coordinate beamsearch, initiate the word level timestamp reconstruction
//! and feeding audio chunks to the backend. The interface between it and the backend is the
//! WhisperDecoderBackend trait.
//!
//! One of the important techniques employed here is [beam search](https://en.wikipedia.org/wiki/File:Beam_search.gif)
//! Here we call the set of all explored canidates a "beam". And each option in a beam a "canidate".

use super::decoder::DynWhisperDecoderBackend;
use super::decoder::{AudioChunkHandle, SequenceHandle};
use super::encoder::{DynWhisperEncoderBackend, compute_mel};
use super::math::softmax;
use super::tokenizer::Tokenizer;
use crate::audio_reader::AudioReader;
use crate::vad::chunking::get_chunks;
use crate::vad::earshot::EarshotVadModel;
use crate::whisper::timing::{calculate_alignment, preprocess_alignment_data};
use crate::whisper::tokenizer::{LANGUAGES, NUM_TOKENS};
use crate::whisper::tree_list::TreeList;
use anyhow::{Ok, Result, bail};
use ndarray::{Array1, Array2, Array3, Axis, s, stack};
use sentencex::segment;
use std::char;
use std::collections::HashMap;
use std::fmt::Debug;
use std::ops::Range;
use std::time::{Duration, Instant};
use tracing::{Level, event, instrument};

pub struct WhisperModel {
    encoder: DynWhisperEncoderBackend,
    decoder: DynWhisperDecoderBackend,
    tokenizer: Tokenizer,

    beam_width: usize,
    reset_after_x_bars: usize,
    overlap_s: f32,
    max_parallel_chunks: usize,

    beamsearch_early_prune_min_token_conf: f32,
    beamsearch_early_prune_max_decision_postpone: usize,
    max_tokens_without_timing_progress: usize,

    startofprev_sequence: Vec<i64>,
    punct_chars: Vec<char>,
    punct_tokens: Vec<i64>,
    nudge_towards_punct_delay: usize,
    nudge_towards_punct_rate: f32,

    enable_sentence_combiner: bool,
}
impl WhisperModel {
    const MAX_DECODER_TOKENS: usize = 448;
    const MAX_CONTEXT_LEN: usize = 50;

    pub fn new(
        encoder: DynWhisperEncoderBackend,
        decoder: DynWhisperDecoderBackend,
        tokenizer: Tokenizer,
        max_parallel_chunks: usize,
    ) -> Result<Self> {
        let mut startofprev_sequence = vec![tokenizer.startofprev()];
        startofprev_sequence.extend_from_slice(&tokenizer.encode("").unwrap());

        let punct_chars: Vec<char> = "?!.,¿¡;".chars().collect();
        let punct_tokens = (0..NUM_TOKENS as i64)
            .filter(|t| {
                punct_chars
                    .iter()
                    .any(|p| tokenizer.decode_single(*t).unwrap().contains(*p))
            })
            .collect();

        Ok(Self {
            encoder,
            decoder,
            tokenizer,

            beam_width: 5,
            reset_after_x_bars: 5,
            overlap_s: 1.0,
            max_parallel_chunks,

            beamsearch_early_prune_min_token_conf: 0.1,
            beamsearch_early_prune_max_decision_postpone: 10,
            max_tokens_without_timing_progress: 20,

            startofprev_sequence,
            punct_chars,
            punct_tokens,
            nudge_towards_punct_delay: 20,
            nudge_towards_punct_rate: 0.01,

            enable_sentence_combiner: true,
        })
    }

    pub fn new_session(
        &mut self,
        audio_reader: AudioReader,
        language: Option<String>,
    ) -> WhisperTranscriptionSession<'_> {
        let audio_len_s = audio_reader.len() as f32 / audio_reader.sample_rate();
        let timing_helper = TimingHelper::new(audio_len_s);

        WhisperTranscriptionSession {
            whisper: self,
            on_new_bar: Box::new(|_| {}),
            on_progress: Box::new(|_| true),
            audio_reader,

            vad_samples: vec![],
            vad_sample_rate: f32::NAN,

            chunks: vec![],
            encoded_chunks: vec![],
            language,
            atoms_left_from_last_bar: vec![],

            timing_helper,
        }
    }
}
impl Debug for WhisperModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Whisper")
            .field("beam_width", &self.beam_width)
            .field("reset_after_x_bars", &self.reset_after_x_bars)
            .field("overlap_s", &self.overlap_s)
            .field("max_parallel_chunks", &self.max_parallel_chunks)
            .field("startofprev_sequence", &self.startofprev_sequence)
            .finish_non_exhaustive()
    }
}


struct TranscribeChunkWithContextInput {
    chunk_idx: usize,
    audio: AudioChunkHandle,
    previous_chunk_beam: Vec<SequenceData>,
    previous_chunk_duration_without_overlap: f32,
}

struct TranscribeChunkInput {
    chunk_idx: usize,
    audio: AudioChunkHandle,
    chunk_beam: Vec<SequenceData>,
}

pub struct WhisperTranscriptionSession<'w> {
    whisper: &'w mut WhisperModel,
    on_new_bar: Box<dyn FnMut(WhisperBar)>,
    on_progress: Box<dyn FnMut(f32) -> bool>,
    audio_reader: AudioReader,

    vad_samples: Vec<f32>,
    vad_sample_rate: f32,
    chunks: Vec<Range<f32>>,
    encoded_chunks: Vec<Option<Array2<f32>>>,
    language: Option<String>,
    atoms_left_from_last_bar: Vec<Atom>,

    timing_helper: TimingHelper,
}
impl<'w> WhisperTranscriptionSession<'w> {
    pub fn with_new_bar_listener(mut self, on_new_bar: impl FnMut(WhisperBar) + 'static) -> Self {
        self.on_new_bar = Box::new(on_new_bar);
        self
    }
    pub fn with_progress_listener(
        mut self,
        on_progress: impl FnMut(f32) -> bool + 'static,
    ) -> Self {
        self.on_progress = Box::new(on_progress);
        self
    }

    pub fn transcribe(&mut self) -> Result<()> {
        // step 1: split audio into chunks according to vad data
        let vad = EarshotVadModel::new(&self.audio_reader)?;
        self.vad_samples = vad.get(0..vad.len())?;
        self.vad_sample_rate = vad.sample_rate();

        self.chunks = get_chunks(
            &self.vad_samples,
            self.vad_sample_rate,
            30.0,
            self.whisper.overlap_s,
        );
        self.encoded_chunks.resize(self.chunks.len(), None);
        self.timing_helper.num_chunks = self.chunks.len();

        // step 2: detect language (if unknown)
        if self.language.is_none() {
            event!(Level::INFO, "language is not given, detecting language...");
            // we take a non-silence segment from the middle of the text to detect the language
            let encoded = self.get_encoded_chunk(self.chunks.len() / 2)?;
            let registered = self
                .whisper
                .decoder
                .register_encoded_audio_chunks(&[encoded])?;
            let probs = self.detect_language(&registered)?.remove(0);
            self.language = Some(probs[0].0.to_string());
        };
        event!(
            Level::INFO,
            "language is {}",
            self.language.as_ref().unwrap()
        );
        if !(self.on_progress)(self.timing_helper.get_progress()) {
            event!(Level::INFO, "transcription job aborted");
            bail!("transcription job aborted");
        }

        self.longform_transcribe()?;
        self.outbox_sentence_whisper_bars(&[], true)?;

        self.timing_helper.report_stats();
        Ok(())
    }

    fn longform_transcribe(&mut self) -> Result<()> {
        #[derive(Debug)]
        enum ChunkStates {
            // example state transition (A = CanProcessWithoutContext, others first letter):
            // AWAW
            // NCWC
            // DNCD
            // DDND
            CanProcessWithoutContext, // the initial state of the context restart points and the first chunk
            WaitingForPrevious,       // initial state of all the other chunks
            CanProcess,               // all dependencies are fulfilled and it can be decoded
            NeedsNextToDecide, // has been decoded but the next chunk will decide which beam is taken (not relevant for last chunk)
            Done,              // has been given to the caller
        }
        impl ChunkStates {
            fn can_process(&self) -> bool {
                matches!(
                    self,
                    ChunkStates::CanProcessWithoutContext | ChunkStates::CanProcess
                )
            }
        }

        // step 3: transcribe chunks
        let mut decoded_chunks: Vec<Vec<SequenceData>> = vec![vec![]; self.chunks.len()];
        let mut decoded_chunks_again: Vec<Option<Vec<SequenceData>>> =
            vec![None; self.chunks.len()];
        let mut chunk_states: Vec<ChunkStates> = (0..self.chunks.len())
            .map(|i| {
                if i % self.whisper.reset_after_x_bars == 0 {
                    ChunkStates::CanProcessWithoutContext
                } else {
                    ChunkStates::WaitingForPrevious
                }
            })
            .collect(); // chunks that have a true here are ready to be processed
        self.timing_helper.num_decodes = chunk_states
            .iter()
            .map(|state| match state {
                ChunkStates::CanProcessWithoutContext => 2,
                ChunkStates::WaitingForPrevious => 1,
                _ => 0,
            })
            .sum::<usize>()
            - 1;
        let mut outboxed_idx = 0; // how many bars (from the start have we already outboxed?)
        for i in 0usize.. {
            event!(
                Level::DEBUG,
                "chunk states before processing: {:?}",
                chunk_states
            );
            let to_process: Vec<_> = chunk_states
                .iter()
                .enumerate()
                .filter(|(_, x)| x.can_process())
                // slowly ramp up paralellism to get the first bars with less latency and later full throughput
                .take(
                    self.whisper
                        .max_parallel_chunks
                        // .min(i.saturating_sub(1).max(1)),
                )
                .map(|(i, _)| i)
                .collect();
            if to_process.is_empty() {
                break;
            }
            let mut audio_encoded = vec![];
            for &i in &to_process {
                let encoded = self.get_encoded_chunk(i)?;
                audio_encoded.push(encoded);
                if !(self.on_progress)(self.timing_helper.get_progress()) {
                    event!(Level::INFO, "transcription job aborted");
                    bail!("aborted");
                }
            }
            let audio_handles = self
                .whisper
                .decoder
                .register_encoded_audio_chunks(&audio_encoded)?;
            let no_context = vec![SequenceData::default()];
            let inputs: Vec<_> = audio_handles
                .into_iter()
                .zip(&to_process)
                .map(|(audio_handle, &chunk_idx)| {
                    let previous = match &chunk_states[chunk_idx] {
                        ChunkStates::CanProcess => &decoded_chunks[chunk_idx - 1],
                        ChunkStates::CanProcessWithoutContext => &no_context,
                        _ => unreachable!(),
                    };
                    let last_chunk_duration = if chunk_idx > 0 {
                        let last_chunk = &self.chunks[chunk_idx - 1];
                        last_chunk.end - last_chunk.start - self.whisper.overlap_s
                    } else {
                        0.0
                    };
                    (chunk_idx, audio_handle, previous, last_chunk_duration)
                })
                .collect();

            let outputs = self.transcribe_chunks_with_context(&inputs)?;

            self.timing_helper.chunks_decoded += outputs.len();
            if !(self.on_progress)(self.timing_helper.get_progress()) {
                event!(Level::INFO, "transcription job aborted");
                bail!("aborted");
            }

            for (&chunk_idx, decoded_chunk) in to_process.iter().zip(outputs) {
                if decoded_chunks[chunk_idx].is_empty() {
                    decoded_chunks[chunk_idx] = decoded_chunk;
                } else {
                    decoded_chunks_again[chunk_idx] = Some(decoded_chunk)
                }
                match chunk_states[chunk_idx] {
                    ChunkStates::CanProcessWithoutContext => {
                        if chunk_idx != self.chunks.len() - 1
                            && matches!(
                                chunk_states[chunk_idx + 1],
                                ChunkStates::WaitingForPrevious
                            )
                        {
                            chunk_states[chunk_idx + 1] = ChunkStates::CanProcess;
                        }
                        if chunk_idx == 0 {
                            if chunk_idx == self.chunks.len() - 1 {
                                chunk_states[chunk_idx] = ChunkStates::Done;
                            } else {
                                chunk_states[chunk_idx] = ChunkStates::NeedsNextToDecide;
                            }
                        } else if let ChunkStates::NeedsNextToDecide = chunk_states[chunk_idx - 1] {
                            chunk_states[chunk_idx] = ChunkStates::CanProcess;
                        } else {
                            chunk_states[chunk_idx] = ChunkStates::WaitingForPrevious;
                        }
                    }
                    ChunkStates::CanProcess => {
                        if let ChunkStates::NeedsNextToDecide = chunk_states[chunk_idx - 1] {
                            chunk_states[chunk_idx - 1] = ChunkStates::Done;
                        }

                        if chunk_idx == self.chunks.len() - 1 {
                            chunk_states[chunk_idx] = ChunkStates::Done;
                        } else if let ChunkStates::Done | ChunkStates::NeedsNextToDecide =
                            chunk_states[chunk_idx + 1]
                        {
                            chunk_states[chunk_idx] = ChunkStates::Done;
                        } else {
                            chunk_states[chunk_idx] = ChunkStates::NeedsNextToDecide;
                        }

                        if chunk_idx != self.chunks.len() - 1
                            && matches!(
                                chunk_states[chunk_idx + 1],
                                ChunkStates::WaitingForPrevious
                            )
                        {
                            chunk_states[chunk_idx + 1] = ChunkStates::CanProcess;
                        }
                    }
                    _ => unreachable!(),
                }
            }

            while outboxed_idx < chunk_states.len()
                && matches!(chunk_states[outboxed_idx], ChunkStates::Done)
            {
                let bar = self.select_transcribed_chunk(
                    outboxed_idx,
                    decoded_chunks_again[outboxed_idx]
                        .as_ref()
                        .unwrap_or(&decoded_chunks[outboxed_idx]),
                    decoded_chunks_again[outboxed_idx]
                        .as_ref()
                        .map(|_| &decoded_chunks[outboxed_idx]),
                    if outboxed_idx < self.chunks.len() - 1 {
                        decoded_chunks_again[outboxed_idx + 1]
                            .as_ref()
                            .or(decoded_chunks.get(outboxed_idx + 1))
                    } else {
                        None
                    },
                )?;
                let to_atoms = self.sequence_data_to_atoms(outboxed_idx, &bar)?;
                self.outbox_sentence_whisper_bars(&to_atoms, false)?;
                self.encoded_chunks[outboxed_idx] = None;
                decoded_chunks[outboxed_idx] = vec![];
                decoded_chunks_again[outboxed_idx] = None;
                outboxed_idx += 1;
            }
        }
        Ok(())
    }

    #[instrument(level = Level::TRACE, skip_all)]
    fn get_encoded_chunk(&mut self, chunk_idx: usize) -> Result<Array2<f32>> {
        if self.encoded_chunks[chunk_idx].is_none() {
            let chunk = &self.chunks[chunk_idx];
            let samples = self.audio_reader.get(
                (chunk.start * self.audio_reader.sample_rate()) as usize
                    ..(chunk.end * self.audio_reader.sample_rate()) as usize,
            )?;
            let start = Instant::now();
            let mel = compute_mel(samples.to_vec())?;
            let encoded = self.whisper.encoder.encode(mel)?;
            self.timing_helper.encode.push(start.elapsed());

            // mask away the parts that are not enceded (tryout of just running the encoder on smaller chunks)
            // this sometimes breaks the encoder generating eot tokens (baad)
            // let mask_start = ((chunk.end - chunk.start) / 30. * 1500.) as usize;
            // *encoded.slice_mut(s![mask_start..1500, ..]) *= 0.0;

            self.encoded_chunks[chunk_idx] = Some(encoded);
        }
        Ok(self.encoded_chunks[chunk_idx].as_ref().unwrap().clone())
    }

    #[instrument(level = Level::TRACE, skip_all)]
    fn select_transcribed_chunk(
        &mut self,
        chunk_idx: usize,
        chunk: &Vec<SequenceData>,
        chunk_without_context: Option<&Vec<SequenceData>>,
        next_chunk: Option<&Vec<SequenceData>>,
    ) -> Result<SequenceData> {
        let sequence_data = if let Some(next_chunk) = next_chunk {
            let next_prompts: Vec<_> = next_chunk
                .iter()
                .map(|seq| {
                    let prompt = &seq.tokens[..seq.tokens.len() - seq.new_tokens];
                    let prompt = if prompt.starts_with(&self.whisper.startofprev_sequence) {
                        &prompt[self.whisper.startofprev_sequence.len()..]
                    } else {
                        prompt
                    };
                    let prompt_without_special: Vec<i64> = prompt
                        .iter()
                        .cloned()
                        .filter(|t| {
                            !self
                                .whisper
                                .tokenizer
                                .decode_single(*t)
                                .unwrap()
                                .contains("<|")
                        })
                        .collect();
                    prompt_without_special
                })
                .collect();

            // that all prompts are the same (we enforce this at the end of a bar)
            assert!(next_prompts.iter().all(|prompt| prompt == &next_prompts[0]));

            let next_prompt = &next_prompts[0];

            event!(
                Level::DEBUG,
                chunk_idx,
                "next_prompt: {}",
                self.whisper.tokenizer.decode(next_prompt)?
            );

            event!(Level::DEBUG, chunk_idx, "options:");
            for seq in chunk {
                event!(
                    Level::DEBUG,
                    chunk_idx,
                    "\t{}",
                    self.whisper.tokenizer.decode(&seq.tokens)?
                );
            }

            let exact_match = chunk.iter().find(|seq| seq.tokens.ends_with(next_prompt));
            if let Some(exact_match) = exact_match {
                exact_match.clone()
            } else {
                event!(Level::DEBUG, chunk_idx, "options without context:");
                for seq in chunk_without_context.unwrap() {
                    event!(
                        Level::DEBUG,
                        chunk_idx,
                        "\t{}",
                        self.whisper.tokenizer.decode(&seq.tokens)?
                    );
                }

                event!(
                    Level::WARN,
                    chunk_idx,
                    "The transcription with context did not fit the next bar. Frankensteining together a new bar that fits..."
                );
                let match_without_context: &SequenceData = chunk_without_context
                    .unwrap()
                    .iter()
                    .find(|seq| seq.tokens.ends_with(next_prompt))
                    .unwrap();
                let with_context = chunk[0].only_new_tokens();
                struct PossibleJoinPoint {
                    offset_in_with_context: usize,
                    prompt_offset: usize,
                    overlap_len: usize,
                }
                let mut possible_join_points: Vec<PossibleJoinPoint> = vec![];
                for end_peel in 0..next_prompt.len().div_ceil(2) {
                    let next_prompt = &next_prompt[..next_prompt.len() - end_peel];
                    for prompt_offset in 0..next_prompt.len() {
                        let try_prompt = &next_prompt[prompt_offset..];
                        if let Some(offset_in_with_context) = with_context
                            .tokens
                            .windows(try_prompt.len())
                            .position(|window| window == try_prompt)
                        {
                            if with_context.tokens.len() > offset_in_with_context
                                && with_context.tokens[offset_in_with_context + 1..]
                                    .windows(try_prompt.len())
                                    .position(|window| window == try_prompt)
                                    .is_some()
                            {
                                // the match is not unique, dont strip any further
                                break;
                            }

                            possible_join_points.push(PossibleJoinPoint {
                                offset_in_with_context,
                                prompt_offset,
                                overlap_len: try_prompt.len(),
                            });
                        }
                    }
                }
                possible_join_points.sort_by_key(|x| x.overlap_len);
                let join_point = if let Some(p) = possible_join_points.last() {
                    p
                } else {
                    event!(
                        Level::ERROR,
                        chunk_idx,
                        "could not fit bars together. this _will_ cause an artifact (taking bar with context)",
                    );
                    &PossibleJoinPoint {
                        offset_in_with_context: with_context.tokens.len(),
                        prompt_offset: next_prompt.len(),
                        overlap_len: 0,
                    }
                };

                if join_point.overlap_len < 5 {
                    event!(
                        Level::WARN,
                        chunk_idx,
                        "overlap in gluing bars together is very small {} tokens. the result might be wrong",
                        join_point.overlap_len
                    );
                }
                event!(
                    Level::INFO,
                    chunk_idx,
                    "offset_in_with_context={}, prompt_offset={}, overlap_len={}",
                    join_point.offset_in_with_context,
                    join_point.prompt_offset,
                    join_point.overlap_len
                );

                event!(
                    Level::DEBUG,
                    chunk_idx,
                    "from with context: {}",
                    self.whisper
                        .tokenizer
                        .decode(&with_context.tokens[..join_point.offset_in_with_context])
                        .unwrap()
                );
                let without_context_start =
                    match_without_context.len() + join_point.prompt_offset - next_prompt.len();
                event!(
                    Level::DEBUG,
                    chunk_idx,
                    "overlap: {}",
                    self.whisper
                        .tokenizer
                        .decode(
                            &match_without_context.tokens[without_context_start
                                ..without_context_start + join_point.overlap_len]
                        )
                        .unwrap()
                );
                event!(
                    Level::DEBUG,
                    chunk_idx,
                    "from without context: {}",
                    self.whisper
                        .tokenizer
                        .decode(&match_without_context.tokens[without_context_start..])
                        .unwrap()
                );

                let len_before = with_context.len() as i64;
                let mut frankensteined_bar = with_context.with_x_tokens_removed_from_end(
                    with_context.len() - join_point.offset_in_with_context,
                    false,
                );
                frankensteined_bar
                    .tokens
                    .extend_from_slice(&match_without_context.tokens[without_context_start..]);
                frankensteined_bar
                    .logprobs
                    .extend_from_slice(&match_without_context.logprobs[without_context_start..]);
                for x in &match_without_context
                    .alignment_data
                    .to_vec(without_context_start)
                {
                    frankensteined_bar.alignment_data =
                        frankensteined_bar.alignment_data.with_element(x.clone());
                }
                frankensteined_bar.new_tokens = (frankensteined_bar.new_tokens as i64
                    + (frankensteined_bar.len() as i64 - len_before))
                    as usize;
                assert_eq!(
                    frankensteined_bar.alignment_data.len(),
                    frankensteined_bar.len()
                );

                frankensteined_bar
            }
        } else {
            chunk[0].clone()
        };

        Ok(sequence_data)
    }

    #[instrument(level = Level::TRACE, skip_all)]
    pub fn sequence_data_to_atoms(
        &mut self,
        chunk_idx: usize,
        sequence_data: &SequenceData,
    ) -> Result<Vec<Atom>> {
        let chunk = &self.chunks[chunk_idx];
        let preprocessed = preprocess_alignment_data(
            sequence_data.alignment_data_for_decoded(),
            ((chunk.end - chunk.start) * 1500. / 30.) as usize,
        );
        let alignment = calculate_alignment(preprocessed.clone())?;

        self.timing_helper.output_tokens += sequence_data.decoded_token_data().len();

        let mut atoms = vec![];
        for (token_data, (start, end)) in sequence_data.decoded_token_data().zip(
            alignment.iter().tuple_windows(2)
        ) {
            let text = self.whisper.tokenizer.decode_single(*token_data).unwrap();
            let start = start as f32 / 1500. * 30. + chunk_range.start;
            let end = end as f32 / 1500. * 30. + chunk_range.start;
            let conf = toke_data.logprob.exp();
            if let Some(word) = text.strip_prefix(char::is_whitespace) {
                // for tokens beginning with whitespace, we strip of the whtespace into a seperate
                // untimed token and use vad data to shrik the time of the rest on the left side
                atoms.push(Atom {
                    text: text[..text.len() - word.len()].to_string(),
                    conf,
                    timing: None,
                });

                let vad_samples = &self.vad_samples[(start * self.vad_sample_rate) as usize
                    ..(end * self.vad_sample_rate) as usize];
                let mut seen_speech = false;
                let split_time = vad_samples
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, s)| {
                        if seen_speech && **s < 0.5 {
                            return true;
                        }
                        if **s > 0.5 {
                            seen_speech = true;
                        }
                        false
                    })
                    .map(|(i, _)| i as f32 / 1500. * 30.);

                atoms.push(Atom {
                    conf,
                    text: word.to_string(),
                    timing: Some(AtomTiming {
                        start: start + split_time.unwrap_or(0.0),
                        end,
                        conf_ts: 1.0,
                    }),
                });
            } else if let Some(Atom {
                timing: Some(AtomTiming { end: last_end, .. }),
                ..
            }) = atoms.last_mut()
                && text.chars().all(|c| self.whisper.punct_chars.contains(&c))
            {
                // for punctuation chars, we generate a new untimed atom for the punctuation and add the the time attributed to speech
                // at the beginning to the previous atom

                let vad_samples = &self.vad_samples[(start * self.vad_sample_rate) as usize
                    ..(end * self.vad_sample_rate) as usize];
                let mut seen_speech = false;
                let split_time = vad_samples
                    .iter()
                    .enumerate()
                    .find(|(_, s)| {
                        if seen_speech && **s < 0.5 {
                            return true;
                        }
                        if **s > 0.5 {
                            seen_speech = true;
                        }
                        false
                    })
                    .map(|(i, _)| i as f32 / 1500. * 30.);
                *last_end += split_time.unwrap_or(0.0);

                atoms.push(Atom {
                    text,
                    conf,
                    timing: None,
                });
            } else {
                atoms.push(Atom {
                    conf,
                    text,
                    timing: Some(AtomTiming {
                        conf_ts: 1.0,
                        start,
                        end,
                    }),
                });
            };
        }

        Ok(atoms)
    }

    pub fn outbox_sentence_whisper_bars(&mut self, new_atoms: &[Atom], flush: bool) -> Result<()> {
        if !self.whisper.enable_sentence_combiner {
            (self.on_new_bar)(WhisperBar {
                language: self.language.as_ref().unwrap().clone(),
                atoms: new_atoms.to_vec(),
            });
            return Ok(());
        }

        for atom in new_atoms {
            // at this point atoms with speech should be timed and whitespace and punctuation
            // should be untimed.
            if let Some(last_atom) = self.atoms_left_from_last_bar.last_mut()
                && atom.timing.is_some()
                && last_atom.timing.is_some()
            {
                last_atom.append_atom(atom);
            } else {
                self.atoms_left_from_last_bar.push(atom.clone());
            }
        }

        // we dont split after the last token in our current working set because the context after it can make
        // a difference when determening breaks.
        let text = self
            .atoms_left_from_last_bar
            .iter()
            .map(|a| a.text.clone())
            .collect::<String>();
        let split = segment(self.language.as_ref().unwrap(), &text);

        for sentence in &split[..split.len() - 1] {
            let mut len_so_far = 0;
            let num_atoms = self
                .atoms_left_from_last_bar
                .iter()
                .take_while(|a| {
                    len_so_far += a.text.len();
                    len_so_far <= sentence.len()
                })
                .count();
            let rest = self.atoms_left_from_last_bar.split_off(num_atoms);
            let current_bar = std::mem::replace(&mut self.atoms_left_from_last_bar, rest);

            let normalized_bar = self.normalize_atoms_to_all_have_timestamps(&WhisperBar {
                language: self.language.as_ref().unwrap().clone(),
                atoms: current_bar,
            });
            (self.on_new_bar)(normalized_bar);
        }

        if flush {
            let bar = WhisperBar {
                language: self.language.as_ref().unwrap().clone(),
                atoms: std::mem::take(&mut self.atoms_left_from_last_bar),
            };
            let normalized_bar = self.normalize_atoms_to_all_have_timestamps(&bar);
            (self.on_new_bar)(normalized_bar)
        }
        Ok(())
    }

    fn normalize_atoms_to_all_have_timestamps(&self, bar: &WhisperBar) -> WhisperBar {
        let mut no_consequtive_untimed: Vec<Atom> = vec![];
        // merge all consecutive non-timed atoms
        for atom in &bar.atoms {
            if let Some(last) = no_consequtive_untimed.last_mut()
                && last.timing.is_none()
                && atom.timing.is_none()
            {
                last.append_atom(atom);
            } else {
                no_consequtive_untimed.push(atom.clone());
            }
        }

        // time all non-timed atoms (this removes the first and last atom)
        let mut all_timed: Vec<Atom> = no_consequtive_untimed
            .windows(3)
            .map(|elems| {
                let prev = &elems[0];
                let curr = &elems[1];
                let next = &elems[2];
                match (prev.timing, curr.timing, next.timing) {
                    (
                        Some(AtomTiming {
                            end,
                            conf_ts: conf_ts_1,
                            ..
                        }),
                        None,
                        Some(AtomTiming {
                            start,
                            conf_ts: conf_ts_2,
                            ..
                        }),
                    ) => Atom {
                        text: curr.text.clone(),
                        conf: curr.conf,
                        timing: Some(AtomTiming {
                            start: end,
                            end: start,
                            conf_ts: merge_conf(conf_ts_1, conf_ts_2),
                        }),
                    },
                    (_, Some(_), _) => curr.clone(),
                    (_, None, _) => unreachable!(),
                }
            })
            .collect();

        // add back first and last atom
        // untimed atoms at beginning and end get hardcoded length
        const HARDCODED_LEN: f32 = 0.1; // s
        match (no_consequtive_untimed.first(), all_timed.first().cloned()) {
            (
                Some(Atom {
                    text,
                    conf,
                    timing: None,
                }),
                Some(Atom {
                    timing: Some(AtomTiming { start, .. }),
                    ..
                }),
            ) => {
                all_timed.insert(
                    0,
                    Atom {
                        text: text.clone(),
                        conf: *conf,
                        timing: Some(AtomTiming {
                            start: start - HARDCODED_LEN,
                            end: start,
                            conf_ts: 0.0,
                        }),
                    },
                );
            }
            (
                Some(
                    with_timing @ Atom {
                        timing: Some(_), ..
                    },
                ),
                _,
            ) => {
                all_timed.insert(0, with_timing.clone());
            }
            _ => {
                event!(
                    Level::WARN,
                    "encountered bar with only untimed tokens. filtering them out... {}",
                    no_consequtive_untimed
                        .iter()
                        .map(|t| t.text.clone())
                        .collect::<String>(),
                )
            }
        }
        match (all_timed.last().cloned(), no_consequtive_untimed.last()) {
            (
                Some(Atom {
                    timing: Some(AtomTiming { end, .. }),
                    ..
                }),
                Some(Atom {
                    text,
                    conf,
                    timing: None,
                }),
            ) => {
                all_timed.push(Atom {
                    text: text.clone(),
                    conf: *conf,
                    timing: Some(AtomTiming {
                        start: end,
                        end: end + HARDCODED_LEN,
                        conf_ts: 0.0,
                    }),
                });
            }
            (
                _,
                Some(
                    with_timing @ Atom {
                        timing: Some(_), ..
                    },
                ),
            ) => {
                all_timed.push(with_timing.clone());
            }
            _ => {
                event!(
                    Level::WARN,
                    "encountered bar with only untimed tokens. filtering them out... {}",
                    no_consequtive_untimed
                        .iter()
                        .map(|t| t.text.clone())
                        .collect::<String>(),
                )
            }
        }

        // if an untimend atom would have 0 duration, merge with left
        let mut zero_duration_merged: Vec<Atom> = vec![];
        for atom in all_timed {
            if let Some(last) = zero_duration_merged.last_mut()
                && atom.timing.unwrap().duration() < 0.001
            {
                last.append_atom(&atom);
            } else {
                zero_duration_merged.push(atom);
            }
        }

        WhisperBar {
            language: bar.language.clone(),
            atoms: zero_duration_merged,
        }
    }

    /// This function transcribes chunks and prepares the optionally given context for good results
    /// it is basically a wrapper around transcribe_chunks() that does some pre- and postprocessing.
    ///
    /// the resulting beams might be wider than indicated by beam_width, because the most likely
    /// beam copied with tokens stripped from the end to handle audio being cut in the word.
    ///
    /// `x` contains AudioChunks, a vec of possible context sequences that are the starting point
    /// for beam search, and the duration of the context bar
    #[instrument(level = Level::TRACE, skip_all)]
    fn transcribe_chunks_with_context(
        &mut self,
        inputs: &[TranscribeChunkWithContextInput],
    ) -> Result<Vec<Vec<SequenceData>>> {
        let mut transcribe_chunk_inputs: Vec<TranscribeChunkInput> = vec![];
        for input in inputs {
            let mut chunk_beam = input.iter().map(|input| {
                input.previous_chunk_beam.into_prompt_for_next(input.previous_chunk_duration_without_overlap)
            }).collect::<Vec<_>>();

            event!(Level::DEBUG, chunk_idx, "prompts:");
            for prompt in &prompts {
                event!(
                    Level::DEBUG,
                    chunk_idx,
                    "\t{}",
                    self.whisper.tokenizer.decode(&prompt.tokens).unwrap()
                )
            }
            transcribe_chunk_inputs.push(TranscribeChunkInput  {
                chunk_idx: input.chunk_idx,
                audio_chunk_handle: input.audio_chunk_handle.clone(),
                chunk_beam
            });
        }

        // TODO: detect common prefixes and only prefill once. this might save a lot of compute
        let transcribed = self.transcribe_chunks(&transcribe_chunk_inputs)?;

        let mut outputs = vec![];
        for (input, mut beam) in inputs.zip(transcribed.into_iter()) {
            beam.sort_by(|a, b| {
                b.logprob_sum_normalized_overlap_and_decoded()
                    .total_cmp(&a.logprob_sum_normalized_overlap_and_decoded())
            });

            let mut canidates = vec![];
            for (i, canidate) in beam.iter().enumerate() {
                let mut add_canidate = |peel: usize, last_token_penalty: f32| {
                    let mut new_seq = seq.with_decoded_peeled(peel);
                    todo!()

                    /*
                    let new_seq_len = new_seq.len();
                    if new_seq_len > 0 {
                        // TODO: this produces an artifact in the token probabilites.
                        // Instead of applying this to an arbitrary token, add a
                        // penalty to SequenceData
                        new_seq.logprobs[new_seq_len - 1] += last_token_penalty.ln();
                    }
                    event!(
                        Level::DEBUG,
                        input_idx = x[input_idx].0,
                        "\t {} {}",
                        self.whisper
                            .tokenizer
                            .decode(&seq.tokens[..seq.len() - peel])
                            .unwrap(),
                        new_seq.logprob_sum_normalized()
                    );
                    */
                    canidates.push(new_seq);
                };

                // add canidate as is to output
                add_canidate(0, 1.0);


                // the most likely sequence gets special treatment:
                // We generate an extra canidate if it ends on punctuation
                // and an extra canidate with the last word removed
                if i == 0 {
                    // peel off one token of the most likely canidate if it is punctuation
                    if let Some(last_token) = canidate.decoded_tokens().last() {
                        if self.whisper.punct_tokens.contains(last_token) {
                            add_canidate(1, 0.9);
                        }
                    }

                    // peel of one word of the most likely sequence
                    // (because the last word is sometimes bullshit when it is cut off in the middle)
                    let to_peel = canidate.decoded_tokens().rev().position(|token| {
                        self
                            .whisper
                            .tokenizer
                            .decode_single(seq.tokens[seq.tokens.len() - peel])
                            .unwrap()
                            .starts_with(" ")
                    });

                    if let Some(to_peel) = to_peel {
                        add_canidate(to_peel, 0.5 / to_peel as f32);
                    }
                }
            }

            // force convergence to one prompt (this is needed so that we have to buffer at most one bar)
            let best_prompt_handle = canidates[0].parent_handle().unwrap();
            outputs.retain(|seq| {
                let keep = seq.parent_handle.unwrap() == best_prompt_handle;
                if !keep {
                    event!(
                        Level::DEBUG,
                        input_idx = x[input_idx].0,
                        "{} -> prune (force convergence to one prompt at the end of bar)",
                        self.whisper.tokenizer.decode(&seq.all_tokens()).unwrap(),
                    );
                }
                ret
            });

            outputs.push(canidates);
        }
        Ok(outputs)
    }

    /// This function transcribes one chunk of audio with beam search and decides on one concrete
    /// beam. It does not yet do timing reconstruction but only returns the data for that.
    ///
    /// `x` contains AudioChunks and Prompts. Multiple prompts represent multiple beams in beam search.
    /// returns the multiple possible sequences per beam
    #[instrument(level = Level::TRACE, skip_all)]
    fn transcribe_chunks(
        &mut self,
        inputs: &[TranscribeChunkInput],
    ) -> Result<Vec<Vec<SequenceData>>> {
        struct Chunk {
            chunk_idx: usize,
            audio: AudioChunkHandle,
            beam: Vec<(SequenceHandle, SequenceData)>
        };
        let mut chunks = inputs.into_iter().map(|input| {
            Chunk {
                chunk_idx: input.chunk_idx,
                audio: input.audio.clone(),
                beam: input.chunk_beam.into_iter().map(|canidate| {
                    (
                        self.whisper
                            .decoder
                            .register_sequence(&canidate.all_tokens()),
                        canidate,
                    )
                }).collect()
            }
        }).collect::<Vec<_>>();

        let mut finished: Vec<Vec<SequenceData>> = vec![vec![]; inputs.len()];
        for i in 0.. {
            let decoder_input: Vec<_> = chunks.zip(finished)
                // Stop beam search for this beam, if we found #beam_width finished
                // canidates
                .filter(|(_chunk, finished)| finished.len() < self.whisper.beam_width)
                .flat_map(|(chunk, finished)| {
                    if !beam.is_empty() {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "beam width: {}; finished: {}",
                            chunk.beam.len(),
                            finished.len()
                        );
                        self.timing_helper.beam_widths.push(chunk.beam.len());
                    }

                    chunk.beam.iter().map(|(seq, _)| (audio.clone(), seq.clone()))
                })
                .collect();
            if decoder_input.is_empty() {
                break;
            }

            let start = Instant::now();
            let alignment_data = self.whisper.decoder.forward(&decoder_input)?;
            if alignment_data.shape()[2] > 1 {
                self.timing_helper
                    .prefill
                    .push((start.elapsed(), alignment_data.shape()[0]));
            } else {
                self.timing_helper
                    .decode
                    .push((start.elapsed(), alignment_data.shape()[0]));
            }

            let nospeech = &[self.whisper.tokenizer.nospeech()];
            let nospeech_and_endoftext = &[
                self.whisper.tokenizer.endoftext(),
                self.whisper.tokenizer.nospeech(),
            ];
            let mask = self.whisper.tokenizer.special_tokens_mask(if i == 0 {
                nospeech
            } else {
                nospeech_and_endoftext
            }) + self.whisper.tokenizer.non_speech_tokens_mask();

            let mut next_chunks = chunks.clone();
            let mut result_idx = 0;
            chunks = chunks.into_iter().zip(finished).map(|(chunk, finished)| {
                if finished.len() >= self.whisper.beam_width {
                    continue;
                }
                // inside this for loop happens beam search
                struct TopNEntry {
                    canidate_idx: usize,
                    token: i64,
                    token_prob: f32,
                    eot_prob: f32 // TODO: this technically could live outside of the top n vec, if we store it sideband
                };

                let mut best: TopNVec<TopNEntry> =
                    TopNVec::new(self.whisper.beam_width);

                let result_base = result_idx;
                for (canidate_idx, (_, sequence_data)) in  chunk.beam.iter().enumerate() {
                    let last_token_idx = if i == 0 { sequence_data.len() - 1 } else { 0 };

                    let mut result_slice = self
                        .whisper
                        .decoder
                        .get_token_probs(result_idx, last_token_idx)
                        + &mask;
                    if sequence_data.tokens_since_last_punct
                        > self.whisper.nudge_towards_punct_delay
                    {
                        let nudge_factor = (sequence_data.tokens_since_last_punct
                            - self.whisper.nudge_towards_punct_delay)
                            as f32
                            * self.whisper.nudge_towards_punct_rate;
                        for t in &self.whisper.punct_tokens {
                            result_slice[*t as usize] *= 1.0 + nudge_factor;
                        }
                    }

                    let token_probs: Array1<f32> =
                        softmax(result_slice.into_dyn(), Axis(0)).into_dimensionality()?;

                    let eot_prob = token_probs[self.whisper.tokenizer.endoftext() as usize];
                    let seq_base_logprob = sequence_data.logprob_sum();
                    let seq_len = (&sequence_data.len() + 1) as f32;
                    for (token, &token_prob) in token_probs.iter().enumerate() {
                        let total_logprob = (seq_base_logprob + token_prob.ln()) / seq_len;
                        best.insert(
                            total_logprob,
                            TopNEntry { canidate_idx, token: token as i64, token_prob, eot_prob },
                        );
                    }

                    result_idx += 1;
                };

                let best_finished_score = best.max.max(
                    finished
                        .iter()
                        .map(|seq| seq.logprob_sum_normalized())
                        .max_by(|a, b| a.total_cmp(b))
                        .unwrap_or(f32::NEG_INFINITY),
                );
                let best_token_prob = best
                    .data
                    .iter()
                    .map(|(score, entry)| entry.token_prob)
                    .max_by(|a, b| a.total_cmp(b))
                    .unwrap_or(0.0);

                let mut next_beam = Vec::new();
                for (score, TopNEntry {canidate_idx, token, token_prob, eot_prob}) in best.data {
                    let (sequence_handle, last_sequence_data) = chunk.beam[canidate_idx];
                    let mut next_sequence_data = last_sequence_data.clone()

                    let alignment_slice = alignment_data.slice(s![result_base + canidate_idx, .., i, ..]);
                    next_sequence_data.prefill_alignment(alignment_slice);

                    next_sequence_data = next_sequence_data.with_tokens_appended(
                        TokenData {
                            token,
                            token_prob,
                            eot_prob,
                        }
                    );

                    let next_seq = self.whisper.decoder.append_token_to_sequence(seq, token)?;
                    let naive_token_time = next_sequence_data.decoded_naive_last_time();

                    if token == self.whisper.tokenizer.endoftext() {
                        if token_prob > self.whisper.beamsearch_early_prune_min_token_conf
                            || next_sequence_data.logprob_sum_normalized() > best_finished_score
                        {
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> finished",
                                self.whisper.tokenizer.decode(&next_sequence_data.tokens)?,
                            );
                            finished.push(next_sequence_data);
                        } else {
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (too low token prob)",
                                self.whisper.tokenizer.decode(&next_sequence_data.tokens)?,
                            );
                        }
                    } else if next_sequence_data.len() >= WhisperModel::MAX_DECODER_TOKENS
                        && finished.is_empty()
                    {
                        event!(
                            Level::ERROR,
                            chunk_idx = chunk.chunk_idx,
                            "Reached max tokens for decoder. Maybe there was too much text in the bar or maybe the decoder looped. This will cause an artifact eitherway.",
                        );
                        event!(
                            Level::INFO,
                            chunk_idx = chunk.chunk_idx,
                            "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> finished",
                            self.whisper.tokenizer.decode(&next_sequence_data.tokens)?,
                        );
                        finished.push(next_sequence_data);
                    } else if finished.is_empty() {
                        // we cannot prune all

                        if next_sequence_data.no_timing_progress_since()
                            > self.whisper.max_tokens_without_timing_progress
                        {
                            // no timing progress since 20 tokens: probably we are stuck in a loop but we did not generate
                            // an eot token yet. Now we cut the sequence at the position that is most likely to be the end
                            let eot_probs: &[f32] =
                                next_sequence_data.eot_prob_decoded().rev().take(self.whisper.max_tokens_without_timing_progress).rev();
                            let mut argmax = 0;
                            let mut max = 0.0;
                            for (i, &x) in eot_probs.iter().enumerate() {
                                if x > max {
                                    max = x;
                                    argmax = i
                                }
                            }
                            let cut_sequence = next_sequence_data
                                .with_decoded_peeled(eot_probs.len() - argmax, false);
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> finished (cut {} tokens off the end because no progress)",
                                self.whisper.tokenizer.decode(&next_sequence_data.tokens)?,
                                score,
                                eot_probs.len() - argmax,
                            );
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "cut tokens of end eot probs: {:?}",
                                eot_probs
                            );
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "before eot probs: {:?}",
                                &next_sequence_data.eot_prob[..next_sequence_data.eot_prob.len()
                                    - self.whisper.max_tokens_without_timing_progress]
                            );
                            finished.push(cut_sequence);
                            break;
                        }

                        if best_token_prob < self.whisper.beamsearch_early_prune_min_token_conf {
                            // all options are shit, we cannot decide now, thus we keep all beams
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> continue (because all are shit)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens())?,
                            );
                            next_beam.push((next_seq, next_sequence_data));
                        } else if token_prob > self.whisper.beamsearch_early_prune_min_token_conf
                            || next_sequence_data.logprob_sum_normalized() > best_finished_score
                        {
                            next_beam.push((next_seq, next_sequence_data));
                        } else {
                            // we prune the beam
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (too low token prob)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens())?,
                            );
                            self.timing_helper.pruned += 1;
                        }
                    } else {
                        // we could prune all

                        if next_sequence_data.no_timing_progress_since()
                            > self.whisper.max_tokens_without_timing_progress
                        {
                            // we prune the beam because of no timing progress
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (no timing progress since {} tokens)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens())?,
                                score,
                                self.whisper.max_tokens_without_timing_progress
                            );
                            self.timing_helper.pruned += 1;
                        }
                        if token_prob > self.whisper.beamsearch_early_prune_min_token_conf
                            || next_sequence_data.logprob_sum_normalized() > best_finished_score
                        {
                            next_beam.push((next_seq, next_sequence_data));
                        } else {
                            // we prune the beam
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (too low token prob)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens())?,
                            );
                            self.timing_helper.pruned += 1;
                        }
                    }
                }
                let next_beam_clone = next_beam.clone();

                // This would like to figure out if a split for a "simple" decision (like place a comma or not)
                // is a long time ago, so that generating more tokens now will not lead to resolving wether which
                // branch of this split to take.
                //
                // TODO: this is actually not fit for purpose atm:
                // It generates the canidates it compares to consider pruning them,
                // by looking at every beam that has 10 equal tokens at the end.
                // This is however not really what the goal of this is.
                next_beam.retain(|(_, sequence_data)| {
                    if sequence_data.decoded_tokens().len()
                        < self.whisper.beamsearch_early_prune_max_decision_postpone
                    {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "{tokens} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> continue",
                            tokens = self.whisper.tokenizer.decode(&sequence_data.tokens).unwrap(),
                            score = sequence_data.logprob_sum_normalized(),
                            token_prob = sequence_data.logprobs.last().unwrap().exp(),
                            naive_token_time = sequence_data.naive_token_times.last().unwrap()
                        );
                        self.timing_helper.not_pruned += 1;
                        return true;
                    };
                    let sibling_tokens = &sequence_data.all_tokens()
                        .rev().take(self.whisper.beamsearch_early_prune_max_decision_postpone).collect::<Vec<>();
                    let siblings = next_beam_clone
                        .iter()
                        .map(|(_, sequence_data)| sequence_data)
                        .filter(|candidate| {
                            let sibling_tokens = &sequence_data.all_tokens()
                                .rev().take(self.whisper.beamsearch_early_prune_max_decision_postpone).collect::<Vec<>();
                            candidate_sibling_tokens == sibling_tokens
                        });
                    let best_sibling = siblings
                        .max_by(|a, b| {
                            a.logprob_sum_normalized()
                                .total_cmp(&b.logprob_sum_normalized())
                        })
                        .unwrap();
                    let keep = (best_sibling.handle() == sequence_data.handle()) || (sibling_tokens.len() == 0);
                    if keep {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "{tokens} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> continue",
                            tokens = self.whisper.tokenizer.decode(&sequence_data.tokens).unwrap(),
                            score = sequence_data.logprob_sum_normalized(),
                            token_prob = sequence_data.logprobs.last().unwrap().exp(),
                            naive_token_time = sequence_data.naive_token_times.last().unwrap()
                        );
                        self.timing_helper.not_pruned += 1;
                        true
                    } else {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "{tokens} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (max decision time exceeded)",
                            tokens = self.whisper.tokenizer.decode(&sequence_data.tokens).unwrap(),
                            score = sequence_data.logprob_sum_normalized(),
                            token_prob = sequence_data.logprobs.last().unwrap().exp(),
                            naive_token_time = sequence_data.naive_token_times.last().unwrap()
                        );
                        self.timing_helper.pruned += 1;
                        false
                    }
                });

                chunk.beam = next_beam
            }).collect();
        }

        Ok(finished.into_iter().collect())
    }

    /// This function detects the lanuage of the given audio chunks and returns a probability
    /// distribution of (lang, probability) for each chunk
    #[instrument(level = Level::TRACE, skip_all)]
    fn detect_language(
        &mut self,
        chunks: &[AudioChunkHandle],
    ) -> Result<Vec<Vec<(&'static str, f32)>>> {
        let len = chunks.len();
        let prompt = self
            .whisper
            .decoder
            .register_sequence(&[self.whisper.tokenizer.startoftranscript()]);
        let decoder_input: Vec<_> = chunks
            .iter()
            .map(|chunk| (chunk.clone(), prompt.clone()))
            .collect();
        let _alignment_data = self.whisper.decoder.forward(&decoder_input)?;

        let language_tokens = LANGUAGES
            .iter()
            .map(|(code, _)| {
                Ok((
                    self.whisper
                        .tokenizer
                        .encode_single(&format!("<|{code}|>"))?,
                    *code,
                ))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        let mask = self
            .whisper
            .tokenizer
            .generate_mask(|t| language_tokens.contains_key(&t));

        Ok((0..len)
            .map(|b| {
                let distribution = softmax(
                    self.whisper.decoder.get_token_probs(b, 0) + mask.view().into_dyn(),
                    Axis(0),
                );
                let mut with_prob: Vec<(&str, f32)> = language_tokens
                    .iter()
                    .map(|(token, code)| (*code, distribution[*token as usize]))
                    .collect();
                with_prob.sort_by(|(_, a), (_, b)| b.total_cmp(a));
                with_prob
            })
            .collect())
    }
}

/// A datastructure that only stores the top N entries
#[derive(Debug)]
pub struct TopNVec<T> {
    pub n: usize,
    pub min: f32,
    pub max: f32,
    pub data: Vec<(f32, T)>,
}
impl<T> TopNVec<T> {
    fn new(n: usize) -> Self {
        Self {
            n,
            min: f32::INFINITY,
            max: f32::NEG_INFINITY,
            data: Vec::new(),
        }
    }

    fn insert(&mut self, score: f32, value: T) {
        if self.data.len() < self.n {
            self.data.push((score, value));
            self.min = self.min.min(score);
        } else if score > self.min {
            let current_min_idx = self
                .data
                .iter()
                .enumerate()
                .min_by(|(_, (a, _)), (_, (b, _))| a.total_cmp(b))
                .unwrap()
                .0;
            self.data[current_min_idx] = (score, value);
            self.min = *self
                .data
                .iter()
                .map(|(score, _)| score)
                .min_by(|a, b| a.total_cmp(b))
                .unwrap();
            if score > self.max {
                self.max = score;
            }
        }
    }
}

#[derive(Clone, Default)]
pub struct SequenceData {
    tokens: Vec<i64>,
    logprobs: Vec<f32>,
    naive_token_times: Vec<f32>, // tend to be too low, used to check if transcription is stuck in a loop
    eot_prob: Vec<f32>,
    alignment_data: TreeList<Array2<f32>>, // [heads, audio_len],
    new_tokens: usize,
    tokens_since_last_punct: usize,
}
impl SequenceData {
    pub fn len(&self) -> usize {
        assert_eq!(self.tokens.len(), self.logprobs.len());
        self.tokens.len()
    }

    pub fn logprob_sum(&self) -> f32 {
        self.logprobs.iter().sum()
    }

    pub fn logprob_sum_normalized(&self) -> f32 {
        self.logprob_sum() / self.len() as f32
    }

    pub fn logprob_sum_normalized_new_tokens(&self) -> f32 {
        self.logprobs[self.logprobs.len() - self.new_tokens..]
            .iter()
            .sum::<f32>()
            / self.new_tokens as f32
    }

    pub fn alignment_data_concatenated(&self, context_tokens_skip: usize) -> Array3<f32> {
        let alignment_datas = self.alignment_data.to_vec(context_tokens_skip);

        if alignment_datas.is_empty() {
            Array3::zeros((0, 6, 1500))
        } else {
            stack(
                Axis(0),
                &alignment_datas.iter().map(|x| x.view()).collect::<Vec<_>>(),
            )
            .unwrap()
            .into_owned()
        }
    }

    fn with_x_tokens_removed_from_end(
        &self,
        x: usize,
        keep_one_more_alignment_data_entry: bool,
    ) -> Self {
        SequenceData {
            tokens: self.tokens[..self.tokens.len() - x].to_vec(),
            logprobs: self.logprobs[..self.logprobs.len() - x].to_vec(),
            naive_token_times: self.naive_token_times[..self.naive_token_times.len() - x].to_vec(),
            eot_prob: self.eot_prob[..self.eot_prob.len().saturating_sub(x)].to_vec(),
            alignment_data: self.alignment_data.with_elements_removed_from_end(
                x - if keep_one_more_alignment_data_entry {
                    1
                } else {
                    0
                },
            ),
            new_tokens: self.new_tokens.saturating_sub(x),
            tokens_since_last_punct: self.tokens_since_last_punct.saturating_sub(x),
        }
    }

    fn only_new_tokens(
        &self
    ) -> Self {
        let cut = self.tokens.len() - self.new_tokens;
        SequenceData {
            tokens: self.tokens[cut..].to_vec(),
            logprobs: self.logprobs[cut..].to_vec(),
            naive_token_times: self.naive_token_times[self.naive_token_times.len().saturating_sub(self.new_tokens)..].to_vec(),
            eot_prob: self.eot_prob[self.eot_prob.len().saturating_sub(self.new_tokens)..].to_vec(),
            alignment_data: self.alignment_data.with_elements_removed_from_start(self.alignment_data.len().saturating_sub(self.new_tokens)),
            new_tokens: self.new_tokens,
            tokens_since_last_punct: self.tokens_since_last_punct,
        }
    }
}
impl Debug for SequenceData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SequenceData")
            .field("tokens", &self.tokens)
            .field("logprobs", &self.logprobs)
            .field("new_tokens", &self.new_tokens)
            .finish_non_exhaustive()
    }
}

pub struct WhisperBar {
    pub language: String,
    pub atoms: Vec<Atom>,
}
impl WhisperBar {
    pub fn as_string(&self) -> String {
        let mut to_return = String::new();
        for a in &self.atoms {
            to_return.push_str(&a.text);
        }
        to_return
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AtomTiming {
    pub start: f32,
    pub end: f32,
    pub conf_ts: f32,
}
impl AtomTiming {
    fn duration(&self) -> f32 {
        self.end - self.start
    }
    fn merge_timings(a: &Option<AtomTiming>, b: &Option<AtomTiming>) -> Option<AtomTiming> {
        match (a, b) {
            (None, None) => None,
            (None, t @ Some(..)) => t.clone(),
            (t @ Some(..), None) => t.clone(),
            (Some(a), Some(b)) => Some(AtomTiming {
                start: a.start,
                end: b.end,
                conf_ts: merge_conf(a.conf_ts, b.conf_ts),
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Atom {
    pub text: String,
    pub conf: f32,
    pub timing: Option<AtomTiming>,
}
impl Atom {
    fn append_atom(&mut self, other: &Atom) {
        self.text += &other.text;
        self.conf = merge_conf(self.conf, other.conf);
        self.timing = AtomTiming::merge_timings(&self.timing, &other.timing);
    }
}

fn merge_conf(a: f32, b: f32) -> f32 {
    (a.powi(2) + b.powi(2)).sqrt()
}

#[derive(Debug)]
pub struct TimingHelper {
    start_time: Instant,

    encode: Vec<Duration>,
    prefill: Vec<(Duration, usize)>,
    decode: Vec<(Duration, usize)>,
    chunks_decoded: usize,

    pruned: usize,
    not_pruned: usize,
    beam_widths: Vec<usize>, // to calculate a histogram of beam widths
    output_tokens: usize,

    // stats about the document
    duration: f32,
    num_chunks: usize,
    num_decodes: usize,
}
impl TimingHelper {
    fn new(duration: f32) -> Self {
        TimingHelper {
            start_time: Instant::now(),
            encode: vec![],
            prefill: vec![],
            decode: vec![],
            chunks_decoded: 0,
            pruned: 0,
            not_pruned: 0,
            beam_widths: vec![],
            output_tokens: 0,
            duration,
            num_chunks: 0,
            num_decodes: 0,
        }
    }

    fn get_progress(&self) -> f32 {
        self.encode.len() as f32 / self.num_chunks as f32 * 0.5
            + (self.chunks_decoded as f32 / self.num_decodes as f32) * 0.5
    }

    fn report_stats(&self) {
        let total_duration = self.start_time.elapsed().as_secs_f32();
        event!(
            Level::INFO,
            "transcription of {:.2}s took {total_duration:.2}s ({:.2}x realtime)",
            self.duration,
            self.duration / total_duration,
        );
        let generated_tokens = self.decode.iter().map(|(_, b)| b).sum::<usize>();
        event!(
            Level::INFO,
            "Early pruned {:.1}% of beams. Generated {generated_tokens} tokens, output {} tokens ({02}%)",
            self.pruned as f32 / (self.pruned + self.not_pruned) as f32 * 100.,
            self.output_tokens,
            self.output_tokens as f32 / generated_tokens as f32 * 100.,
        );
        for i in 1..*self.beam_widths.iter().max().unwrap_or(&0) {
            event!(
                Level::INFO,
                "\t beam_width {i}: {:>5.02}%",
                self.beam_widths.iter().filter(|w| **w == i).count() as f32
                    / self.beam_widths.len() as f32
                    * 100.
            );
        }

        let encode_duration: f32 = self.encode.iter().map(|d| d.as_secs_f32()).sum();
        event!(
            Level::INFO,
            "\t encode: {encode_duration:02.2}s ({:02.2}%) runs: {} (mean_duration: {:.02}ms)",
            encode_duration / total_duration * 100.,
            self.encode.len(),
            encode_duration / self.encode.len() as f32 * 1000.
        );

        Self::report_histogram_stats("prefill", &self.prefill, total_duration);
        Self::report_histogram_stats("decode", &self.decode, total_duration);
    }

    fn report_histogram_stats(name: &str, data: &[(Duration, usize)], parent_duration: f32) {
        let self_duration: f32 = data.iter().map(|(d, _)| d.as_secs_f32()).sum();
        let runs_mul_b = data.iter().map(|(_, b)| *b).sum::<usize>();
        event!(
            Level::INFO,
            "\t {name}: {self_duration:.2}s ({:.2}%) runs: {} runs*b: {}",
            self_duration / parent_duration * 100.,
            data.len(),
            runs_mul_b,
        );
        let max_batch_size = data.iter().map(|(_, b)| b).cloned().max().unwrap_or(0);
        for i in 1..max_batch_size + 1 {
            let time_spent: f32 = data
                .iter()
                .filter(|(_, b)| *b == i)
                .map(|(d, _)| d.as_secs_f32())
                .sum();
            let count: usize = data.iter().filter(|(_, b)| *b == i).count();
            if count == 0 {
                continue;
            }
            let mean_duration_per_token = time_spent / (count * i) as f32;
            event!(
                Level::INFO,
                "\t\t b: {i:>2} count: {count:>4} ({percent_calls:>5.02}% of calls; {percent_runs_mul_b:>5.02}% of calls*b) mean_duration/b: {mean_per_token:>6.02}ms time_spent: {time_spent:>6.02}ms ({percent_time:>5.02}% of time)",
                percent_calls = count as f32 / data.len() as f32 * 100.,
                percent_runs_mul_b = (count * i) as f32 / runs_mul_b as f32 * 100.,
                mean_per_token = mean_duration_per_token * 1000.,
                time_spent = time_spent * 1000.0,
                percent_time = time_spent / self_duration * 100.,
            )
        }
    }
}

#[cfg(test)]
mod test {
    use rand::RngExt;

    use crate::whisper::decoder_loop::TopNVec;

    #[test]
    fn test_top_n_vec() {
        let mut top_n_vec = TopNVec::new(5);
        let mut numbers = vec![];

        let mut rng = rand::rng();

        for _ in 0..1000 {
            let v: f32 = rng.random();
            top_n_vec.insert(v.ln() as f32, v);
            numbers.push((v.ln(), v));
        }

        numbers.sort_by(|(a, _), (b, _)| b.total_cmp(a));
        top_n_vec.data.sort_by(|(a, _), (b, _)| b.total_cmp(a));

        assert_eq!(top_n_vec.data, &numbers[..5]);
    }
}
