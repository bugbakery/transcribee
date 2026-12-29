//! This file contains the "outer" logic of whisper decoding.
//! I.e. everything that is not backend (the number crunching part) specific.
//! It does stuff like coordinate beamsearch, initiate the word level timestamp reconstruction
//! and feeding audio chunks to the backend. The interface between it and the backend is the
//! WhisperDecoderBackend trait.
//!
//! One of the important techniques employed here is [beam search](https://en.wikipedia.org/wiki/File:Beam_search.gif)
//! Here we call the set of all explored candidates a "beam". And each option in a beam a "candidate".
//!
//! Furthermore, this uses the concept of a transcription restart chunk. Every nth chunk is a transcription restart chunk.
//! All chunks transcribed after this one use the transcription result of this nth chunk when transcribed without any context itself as their context.
//! Finally, this chunk gets transcribed a second time, where the context from chunk before is included and the result
//! of both of these transcriptions is combined into (hopefully) a coherent transcript.
use super::decoder::DynWhisperDecoderBackend;
use super::decoder::{AudioChunkHandle, SequenceHandle};
use super::encoder::{DynWhisperEncoderBackend, compute_mel};
use super::math::softmax;
use super::tokenizer::Tokenizer;
use super::util;
use crate::audio_reader::AudioReader;
use crate::vad::chunking::get_chunks;
use crate::vad::earshot::EarshotVadModel;
use crate::whisper::sequence_data::SequenceData;
use crate::whisper::timing::{calculate_alignment, preprocess_alignment_data};
use crate::whisper::tokenizer::{LANGUAGES, NUM_TOKENS};
use anyhow::{Ok, Result, bail};
use itertools::Itertools;
use ndarray::{Array1, Array2, Axis, s};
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
    pub tokenizer: Tokenizer,

    beam_width: usize,
    reset_after_x_bars: usize,
    overlap_s: f32,
    max_parallel_chunks: usize,

    beamsearch_early_prune_min_token_conf: f32,
    beamsearch_early_prune_max_decision_postpone: usize,
    max_tokens_without_timing_progress: usize,

    pub primer: Vec<i64>,
    punct_chars: Vec<char>,
    pub punct_tokens: Vec<i64>,
    nudge_towards_punct_delay: usize,
    nudge_towards_punct_rate: f32,

    enable_sentence_combiner: bool,
}
impl WhisperModel {
    const MAX_DECODER_TOKENS: usize = 448;
    pub const MAX_CONTEXT_LEN: usize = 50;

    pub fn new(
        encoder: DynWhisperEncoderBackend,
        decoder: DynWhisperDecoderBackend,
        tokenizer: Tokenizer,
        max_parallel_chunks: usize,
    ) -> Result<Self> {
        let primer = vec![];

        let punct_chars: Vec<char> = "?!.,¿¡;".chars().collect();
        let punct_tokens = (0..NUM_TOKENS as i64)
            .filter(|t| {
                punct_chars
                    .iter()
                    .any(|p| tokenizer.decode_single(*t).contains(*p))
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

            primer,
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
            .field("primer", &self.primer)
            .finish_non_exhaustive()
    }
}

struct TranscribeChunkWithContextInput {
    chunk_idx: usize,
    audio: AudioChunkHandle,
    /// Beam of the previous chunk,
    /// or None if this is the first chunk itself
    /// or NOne if this is a transcription restart chunk
    previous_chunk_beam: Option<Vec<SequenceData>>,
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
        #[derive(Debug, Eq, PartialEq)]
        enum ChunkStates {
            // example state transition (A = CanProcessWithoutContext, others first letter):
            // 1. A W A W
            // 2. N C W C
            // 3. D N C D
            // 4. D D N D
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
                        .min(i.saturating_sub(1).max(1)),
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
            let inputs: Vec<_> = audio_handles
                .into_iter()
                .zip(&to_process)
                .map(|(audio, &chunk_idx)| {
                    let previous_chunk_beam = match &chunk_states[chunk_idx] {
                        ChunkStates::CanProcess => Some(decoded_chunks[chunk_idx - 1].clone()),
                        ChunkStates::CanProcessWithoutContext => None,
                        _ => unreachable!(),
                    };
                    let previous_chunk_duration_without_overlap = if chunk_idx > 0 {
                        let last_chunk = &self.chunks[chunk_idx - 1];
                        last_chunk.end - last_chunk.start - self.whisper.overlap_s
                    } else {
                        0.0
                    };
                    TranscribeChunkWithContextInput {
                        chunk_idx,
                        audio,
                        previous_chunk_beam,
                        previous_chunk_duration_without_overlap,
                    }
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
                && chunk_states[outboxed_idx] == ChunkStates::Done
            {
                let (with_context, without_context) = {
                    let decoded = std::mem::take(&mut decoded_chunks[outboxed_idx]);
                    let decoded_again = std::mem::take(&mut decoded_chunks_again[outboxed_idx]);
                    if decoded_again.is_some() {
                        // this is a "normal" double transcribed chunk
                        (decoded_again, Some(decoded))
                    } else {
                        if outboxed_idx == 0 {
                            // This is the first chunk. In this case, there
                            // is only on decode, and it is without context
                            (None, Some(decoded))
                        } else {
                            // This is a normal transcribed chunk,
                            // this only has a with context variant
                            (Some(decoded), None)
                        }
                    }
                };

                let next_beam = decoded_chunks_again
                    .get(outboxed_idx + 1)
                    .and_then(Option::as_ref)
                    .or(decoded_chunks.get(outboxed_idx + 1))
                    .cloned();

                let selected = self.select_transcribed_chunk(
                    outboxed_idx,
                    with_context,
                    without_context,
                    next_beam,
                );
                let to_atoms = self.sequence_data_to_atoms(outboxed_idx, &selected)?;
                self.outbox_sentence_whisper_bars(&to_atoms, false)?;
                self.encoded_chunks[outboxed_idx] = None;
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
                    ..((chunk.end * self.audio_reader.sample_rate()) as usize).min(self.audio_reader.len()),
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

    /// This function selects which candidate of the current beam,
    /// based on the information of how transcription proceeded in the next chunk.
    /// If we are in a chunk that is transcribed twice
    /// (once with context and once without, which is done for "transcription restart chunks")
    /// We first try to find a candidate among the chunks with context, that has equal ending to the
    /// chunk without context, that got used for the next chunk.
    /// If there is no such candidate, we try to combine the best candidate of the chunk with context
    /// and the chunk without context, in a way that maximizes the overlap (longest common substring)
    /// among the decoded tokens of them.
    ///
    /// This function expects all candidates in the next beam to have the same prompt / predecessor chunk.
    #[instrument(level = Level::TRACE, skip_all)]
    fn select_transcribed_chunk(
        &mut self,
        chunk_idx: usize,
        mut beam_with_context: Option<Vec<SequenceData>>,
        mut beam_without_context: Option<Vec<SequenceData>>,
        mut next_beam: Option<Vec<SequenceData>>,
    ) -> SequenceData {
        // First point of action:
        // we sort the beams here,
        // so that greedily picking the first result from
        // a .find(...) or just the first index always gives the candidate with highest logprob_sum_normalized()
        for beam in [
            &mut beam_with_context,
            &mut beam_without_context,
            &mut next_beam,
        ]
        .into_iter()
        .flatten()
        {
            beam.sort_by(|a, b| {
                b.logprob_sum_normalized()
                    .total_cmp(&a.logprob_sum_normalized())
            });
        }

        let next_beam_parent = next_beam.map(|next_beam| {
            next_beam[0]
                .parent_handle()
                .expect("next beam always has an parent handle")
        });

        match (beam_with_context, beam_without_context, next_beam_parent) {
            (None, Some(beam_without_context), Some(next_beam_parent)) => {
                // this is the first chunk of the whole transcript, so we select the best beam without context, that ends with the prompt used for next_beam
                beam_without_context
                    .into_iter()
                    .find(|canidate| canidate.handle() == next_beam_parent)
                    .unwrap()
            }
            (Some(beam_with_context), None, Some(next_beam_parent)) => {
                // this is a "normal" chunk
                beam_with_context
                    .into_iter()
                    .find(|canidate| canidate.handle() == next_beam_parent)
                    .unwrap()
            }
            (Some(beam_with_context), Some(beam_without_context), Some(next_beam_parent)) => {
                // this is a double transcribed chunk (a transcription reset chunk)
                // so we frankenstein it
                let used_canidate_without_context = beam_without_context
                    .into_iter()
                    .find(|canidate| canidate.handle() == next_beam_parent)
                    .unwrap();
                let selected_canidate_with_context = beam_with_context[0].clone();
                self.frankenstein_bar(
                    chunk_idx,
                    selected_canidate_with_context,
                    used_canidate_without_context,
                )
            }
            (Some(beam_with_context), _, None) => {
                // this is a  at the end of the document
                beam_with_context[0].clone()
            }
            _ => unreachable!(),
        }
    }

    #[instrument(level = Level::TRACE, skip_all)]
    pub fn frankenstein_bar(
        &self,
        chunk_idx: usize,
        with_context: SequenceData,
        without_context: SequenceData,
    ) -> SequenceData {
        event!(Level::DEBUG, chunk_idx, "frankensteining bar");
        event!(Level::DEBUG, chunk_idx, "with context:");
        event!(
            Level::DEBUG,
            chunk_idx,
            "{}",
            self.whisper.tokenizer.decode(with_context.all_tokens())
        );
        event!(Level::DEBUG, chunk_idx, "without context:");
        event!(
            Level::DEBUG,
            chunk_idx,
            "{}",
            self.whisper.tokenizer.decode(without_context.all_tokens())
        );

        let (offset_in_with_context, offset_in_without_context, overlap_len) =
            util::longest_common_substring(
                &with_context.decoded_tokens().collect_vec(),
                &without_context.decoded_tokens().collect_vec(),
            );

        let overlap_str = self.whisper.tokenizer.decode(
            with_context
                .decoded_tokens()
                .skip(offset_in_with_context)
                .take(overlap_len),
        );

        event!(
            Level::INFO,
            chunk_idx,
            "Found overlap with len {overlap_len}: {overlap_str}",
        );

        // this is a magic fudge factor to determine if the overlap is kind of shit
        // If this is the case, we just take the full bar with context
        if overlap_str.len() < 4 {
            event!(
                Level::ERROR,
                chunk_idx,
                "could not fit bars together (overlap decoded is smaller than 4 characters). this _will_ cause an artifact (taking bar with context)",
            );

            with_context
        } else {
            if overlap_len < 5 {
                event!(
                    Level::WARN,
                    chunk_idx,
                    "overlap in gluing bars together is very small overlap of {}. the result might be wrong",
                    overlap_len
                );
            }

            let full_overlap = without_context.len() == (offset_in_without_context + overlap_len);
            if !full_overlap {
                event!(
                    Level::WARN,
                    chunk_idx,
                    "The transcription with context did not match the next bar. Frankensteining together a new bar that matches... in some way..."
                );
            } else {
                event!(
                    Level::INFO,
                    chunk_idx,
                    "Found exact match :), The result might not be shit"
                );
            }

            event!(
                Level::INFO,
                chunk_idx,
                "offset_in_with_context={}, offset_in_without_context={}, overlap_len={}",
                offset_in_with_context,
                offset_in_without_context,
                overlap_len
            );

            // this assumes that combine decoded takes as much as possible from with_context
            let result = with_context.combine_decoded(
                &without_context,
                offset_in_with_context + overlap_len - 1,
                offset_in_without_context + overlap_len - 1,
            );
            event!(Level::DEBUG, chunk_idx, "result:");
            event!(
                Level::DEBUG,
                chunk_idx,
                "{}",
                self.whisper.tokenizer.decode(result.all_tokens())
            );
            result
        }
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
        let preprocessed_as_prob_dist =
            preprocessed.clone() - *preprocessed.iter().min_by(|a, b| a.total_cmp(b)).unwrap();
        let preprocessed_as_prob_dist = preprocessed_as_prob_dist.clone()
            / preprocessed_as_prob_dist
                .sum_axis(Axis(1))
                .insert_axis(Axis(1));

        self.timing_helper.output_tokens += sequence_data.decoded_tokens().len();

        let mut atoms = vec![];
        for ((token_data, (start, end)), preprocessed_prob_dist) in sequence_data
            .decoded_token_data()
            .zip(alignment.iter().skip(1).tuple_windows())
            .zip(preprocessed_as_prob_dist.outer_iter().skip(1))
        {
            let text = self.whisper.tokenizer.decode_single(token_data.token);
            let start = *start as f32 / 1500. * 30. + chunk.start;
            let end = *end as f32 / 1500. * 30. + chunk.start;

            let make_atom_timing = |start: f32, end: f32| {
                let start_sample = ((start - chunk.start) / 30. * 1500.) as usize;
                let end_sample = ((end - chunk.start) / 30. * 1500.) as usize;
                let conf_ts = preprocessed_prob_dist
                    .slice(s![start_sample..end_sample])
                    .sum();
                AtomTiming {
                    conf_ts,
                    start,
                    end,
                }
            };

            let conf = token_data.logprob.exp();
            if let Some(word) = text.strip_prefix(char::is_whitespace) {
                // for tokens beginning with whitespace, we strip off the whitespace into a seperate
                // untimed token and use vad data to shrink the time of the rest on the left side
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
                    .map(|(i, _)| i as f32 / self.vad_sample_rate);

                atoms.push(Atom {
                    conf,
                    text: word.to_string(),
                    timing: Some(make_atom_timing(start + split_time.unwrap_or(0.0), end)),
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
                    .map(|(i, _)| i as f32 / self.vad_sample_rate);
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
                    timing: Some(make_atom_timing(start, end)),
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
            } else if self.atoms_left_from_last_bar.last().is_some() {
                self.atoms_left_from_last_bar.push(atom.clone());
            } else {
                // we are the first atom and strip the whitespace in the front
                let mut atom = atom.clone();
                atom.text = atom.text.trim_start().to_string();
                self.atoms_left_from_last_bar.push(atom);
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

            self.outbox_whisper_bar_if_not_hallucination(WhisperBar {
                language: self.language.as_ref().unwrap().clone(),
                atoms: current_bar,
            })
        }

        if flush {
            let bar = WhisperBar {
                language: self.language.as_ref().unwrap().clone(),
                atoms: std::mem::take(&mut self.atoms_left_from_last_bar),
            };
            self.outbox_whisper_bar_if_not_hallucination(bar);
        }
        Ok(())
    }

    pub fn outbox_whisper_bar_if_not_hallucination(&mut self, bar: WhisperBar) {
        let mut vad_sum = 0.0;
        let mut vad_count = 0;
        let mut conf_ts_sum = 0.0;
        let mut conf_ts_count = 0;
        for atom in &bar.atoms {
            if let Some(timing) = atom.timing {
                let samples = &self.vad_samples[(timing.start * self.vad_sample_rate) as usize
                    ..(timing.end * self.vad_sample_rate) as usize];
                vad_sum += samples.iter().sum::<f32>();
                vad_count += samples.len();
                conf_ts_sum += timing.conf_ts;
                conf_ts_count += 1;
            }
        }
        let vad_mean = vad_sum / vad_count as f32;
        let _conf_ts_mean = conf_ts_sum / conf_ts_count as f32;
        if vad_mean < 0.5 {
            event!(
                Level::WARN,
                "not emitting bar because it might be a hallucination. Its mean vad value is too low ({vad_mean}): '{}' ",
                bar.as_string()
            );
            return;
        }

        let normalized_bar = self.normalize_atoms_to_all_have_timestamps(bar);
        (self.on_new_bar)(normalized_bar);
    }

    fn normalize_atoms_to_all_have_timestamps(&self, bar: WhisperBar) -> WhisperBar {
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
            let chunk_idx = input.chunk_idx;
            let chunk_beam = match &input.previous_chunk_beam {
                Some(previous_chunk_beam) => previous_chunk_beam
                    .iter()
                    .map(|candidate| {
                        candidate.as_prompt_for_next(
                            self.whisper,
                            self.language.as_ref().unwrap(),
                            input.previous_chunk_duration_without_overlap,
                        )
                    })
                    .collect_vec(),
                None => {
                    // this chunks has no context, so create a sequence data with empty context
                    vec![SequenceData::empty_context(
                        &self.whisper.tokenizer,
                        &self.whisper.primer,
                        self.language.as_ref().unwrap(),
                    )]
                }
            };

            event!(Level::DEBUG, chunk_idx, "prompts:");
            for prompt in &chunk_beam {
                event!(
                    Level::DEBUG,
                    chunk_idx,
                    "\t{}",
                    self.whisper.tokenizer.decode(prompt.all_tokens())
                )
            }
            transcribe_chunk_inputs.push(TranscribeChunkInput {
                chunk_idx: input.chunk_idx,
                audio: input.audio.clone(),
                chunk_beam,
            });
        }

        // TODO: detect common prefixes and only prefill once. this might save a lot of compute
        let transcribed = self.transcribe_chunks(&transcribe_chunk_inputs)?;

        let mut outputs: Vec<Vec<SequenceData>> = vec![];
        for (input, mut beam) in inputs.iter().zip(transcribed.into_iter()) {
            let chunk_idx = input.chunk_idx;
            beam.sort_by(|a, b| {
                b.logprob_sum_normalized_overlap_and_decoded()
                    .total_cmp(&a.logprob_sum_normalized_overlap_and_decoded())
            });

            let mut candidates = vec![];
            for (i, candidate) in beam.iter().enumerate() {
                let mut add_candidate = |peel: usize, last_token_penalty: f32| {
                    let new_seq = candidate.with_decoded_peeled(peel, last_token_penalty);
                    event!(
                        Level::DEBUG,
                        chunk_idx,
                        "\t {} {}",
                        self.whisper.tokenizer.decode(new_seq.all_tokens()),
                        new_seq.logprob_sum_normalized()
                    );
                    candidates.push(new_seq);
                };

                // add candidate as is to output
                add_candidate(0, 1.0);

                // the most likely sequence gets special treatment:
                // We generate an extra candidate if it ends on punctuation
                // and an extra candidate with the last word removed
                if i == 0 {
                    // peel off one token of the most likely candidate if it is punctuation
                    if let Some(last_token) = candidate.decoded_tokens().last()
                        && self.whisper.punct_tokens.contains(&last_token)
                    {
                        add_candidate(1, 0.9);
                    }

                    // peel of one word of the most likely sequence
                    // (because the last word is sometimes bullshit when it is cut off in the middle)
                    let to_peel = candidate.decoded_tokens().rev().position(|token| {
                        self.whisper.tokenizer.decode_single(token).starts_with(" ")
                    });

                    if let Some(to_peel) = to_peel {
                        add_candidate(to_peel, 0.5 / to_peel as f32);
                    }
                }
            }

            // force convergence to one prompt (this is needed so that we have to buffer at most one bar)
            let best_prompt_handle = candidates[0].parent_handle();
            candidates.retain(|seq| {
                let keep = seq.parent_handle() == best_prompt_handle;
                if !keep {
                    event!(
                        Level::DEBUG,
                        chunk_idx,
                        "{} -> prune (force convergence to one prompt at the end of bar)",
                        self.whisper.tokenizer.decode(seq.all_tokens()),
                    );
                }
                keep
            });

            outputs.push(candidates);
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
        #[derive(Clone)]
        struct Chunk {
            chunk_idx: usize,
            audio: AudioChunkHandle,
            beam: Vec<(SequenceHandle, SequenceData)>,
        }

        let mut chunks = inputs
            .iter()
            .map(|input| Chunk {
                chunk_idx: input.chunk_idx,
                audio: input.audio.clone(),
                beam: input
                    .chunk_beam
                    .iter()
                    .map(|candidate| {
                        (
                            self.whisper
                                .decoder
                                .register_sequence(&candidate.all_tokens().collect_vec()),
                            candidate.clone(),
                        )
                    })
                    .collect_vec(),
            })
            .collect_vec();

        let mut finished: Vec<Vec<SequenceData>> = vec![vec![]; inputs.len()];
        for i in 0.. {
            let decoder_input: Vec<_> = chunks
                .iter()
                .zip(&mut finished.iter_mut())
                // Stop beam search for this beam, if we found #beam_width finished
                // candidates
                .filter(|(_chunk, finished)| finished.len() < self.whisper.beam_width)
                .flat_map(|(chunk, finished)| {
                    if !chunk.beam.is_empty() {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "beam width: {}; finished: {}",
                            chunk.beam.len(),
                            finished.len()
                        );
                        self.timing_helper.beam_widths.push(chunk.beam.len());
                    }

                    chunk
                        .beam
                        .iter()
                        .map(|(seq, _)| (chunk.audio.clone(), seq.clone()))
                })
                .collect();
            if decoder_input.is_empty() {
                break;
            }

            let start = Instant::now();
            let (token_logits, alignment_data) = self.whisper.decoder.forward(&decoder_input)?;
            let max_seq_len = alignment_data.shape()[2];
            if max_seq_len > 1 {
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

            let mut result_idx = 0;
            chunks = chunks.into_iter().zip(finished.iter_mut()).map(|(mut chunk, finished)| {
                if finished.len() >= self.whisper.beam_width {
                    return chunk
                }
                // inside this for loop happens beam search
                struct TopNEntry {
                    candidate_idx: usize,
                    token: i64,
                    token_prob: f32,
                    eot_prob: f32 // TODO: this technically could live outside of the top n vec, if we store it sideband
                }

                let mut best: TopNVec<TopNEntry> =
                    TopNVec::new(self.whisper.beam_width);

                let result_base = result_idx;
                for (candidate_idx, (_, sequence_data)) in  chunk.beam.iter().enumerate() {
                    let mut result_slice =
                        token_logits.slice(s![result_idx, ..]).to_owned();
                    result_slice = result_slice + mask.view();

                    if sequence_data.tokens_since_last_punct()
                        > self.whisper.nudge_towards_punct_delay
                    {
                        let nudge_factor = (sequence_data.tokens_since_last_punct()
                            - self.whisper.nudge_towards_punct_delay)
                            as f32
                            * self.whisper.nudge_towards_punct_rate;
                        for t in &self.whisper.punct_tokens {
                            result_slice[*t as usize] *= 1.0 + nudge_factor;
                        }
                    }

                    let token_probs: Array1<f32> =
                        softmax(result_slice.into_dyn(), Axis(0)).into_dimensionality().unwrap();

                    let eot_prob = token_probs[self.whisper.tokenizer.endoftext() as usize];
                    let logprob_sum = sequence_data.logprob_sum_normalized();
                    for (token, &token_prob) in token_probs.iter().enumerate() {
                        let total_logprob = (logprob_sum + token_prob.ln()) / (sequence_data.len() + 1) as f32;
                        best.insert(
                            total_logprob,
                            TopNEntry { candidate_idx, token: token as i64, token_prob, eot_prob },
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
                    .map(|(_score, entry)| entry.token_prob)
                    .max_by(|a, b| a.total_cmp(b))
                    .unwrap_or(0.0);

                let mut next_beam = Vec::new();
                for (score, TopNEntry {candidate_idx, token, token_prob, eot_prob}) in best.data {
                    let result_idx = result_base + candidate_idx;

                    let (sequence_handle, last_sequence_data) = chunk.beam[candidate_idx].clone();

                    let next_sequence_data;

                    let next_token_alignment_data = if i == 0 {
                        let prefill_alignment_data = alignment_data.slice(s![result_idx, .., ..last_sequence_data.len() - 1, ..]);
                        next_sequence_data = last_sequence_data.with_prefill_alignment_filled(prefill_alignment_data);
                        alignment_data.slice(s![result_idx, .., last_sequence_data.len() - 1, ..])
                    } else {
                        next_sequence_data = last_sequence_data;
                        alignment_data.slice(s![result_idx, .., 0, ..])
                    };

                    let next_sequence_data = next_sequence_data.with_decoded_token_appended(
                        token,
                        token_prob.ln(),
                        eot_prob,
                        next_token_alignment_data.to_owned(),
                        self.whisper
                    );

                    let next_seq = self.whisper.decoder.append_token_to_sequence(&sequence_handle, token).unwrap();
                    let naive_token_time = next_sequence_data.decoded_last_naive_time();

                    if token == self.whisper.tokenizer.endoftext() {
                        if token_prob > self.whisper.beamsearch_early_prune_min_token_conf
                            || next_sequence_data.logprob_sum_normalized() > best_finished_score
                        {
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> finished",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
                            );
                            finished.push(next_sequence_data);
                        } else {
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (too low token prob)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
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
                            self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
                        );
                        // peel one token, so it bekomes the eot token. We
                        // need one for outboxing, and we did not generate one, so we have no
                        // choice but to take the last generated token.
                        let next_sequence_data = next_sequence_data.with_decoded_peeled(1, 0.0);
                        finished.push(next_sequence_data);
                    } else if finished.is_empty() {
                        // we cannot prune all

                        if next_sequence_data.no_timing_progress_in_decoded_since()
                            > self.whisper.max_tokens_without_timing_progress
                        {
                            // no timing progress since 20 tokens: probably we are stuck in a loop but we did not generate
                            // an eot token yet. Now we cut the sequence at the position that is most likely to be the end
                            let eot_probs =
                                next_sequence_data.decoded_eot_prob().rev().take(self.whisper.max_tokens_without_timing_progress).rev();
                            let argmax = util::argmax(eot_probs).unwrap();
                            let cut_sequence = next_sequence_data.with_decoded_split_off(argmax + 1, 0.0);
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> finished (cut all tokens after {} because no progress)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
                                score,
                                argmax,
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
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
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
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
                            );
                            self.timing_helper.pruned += 1;
                        }
                    } else {
                        // we could prune all

                        if next_sequence_data.len() >= WhisperModel::MAX_DECODER_TOKENS {
                            // we prune the beam because we reached the max sequence length
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (reached max sequence length)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
                                score,
                            );
                            self.timing_helper.pruned += 1;
                        } else if next_sequence_data.no_timing_progress_in_decoded_since()
                            > self.whisper.max_tokens_without_timing_progress
                        {
                            // we prune the beam because of no timing progress
                            event!(
                                Level::TRACE,
                                chunk_idx = chunk.chunk_idx,
                                "{} (score: {}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (no timing progress since {} tokens)",
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
                                score,
                                self.whisper.max_tokens_without_timing_progress
                            );
                            self.timing_helper.pruned += 1;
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
                                self.whisper.tokenizer.decode(next_sequence_data.all_tokens()),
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
                // It generates the candidates it compares to consider pruning them,
                // by looking at every beam that has 10 equal tokens at the end.
                // This is however not really what the goal of this is.
                next_beam.retain(|(_, prospective_candidate)| {
                    if prospective_candidate.tokens_without_special().count()
                        < self.whisper.beamsearch_early_prune_max_decision_postpone
                    {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "{tokens} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> continue",
                            tokens = self.whisper.tokenizer.decode(prospective_candidate.all_tokens()),
                            score = prospective_candidate.logprob_sum_normalized(),
                            token_prob = prospective_candidate.decoded_last_logprob().exp(),
                            naive_token_time = prospective_candidate.decoded_last_naive_time()
                        );
                        self.timing_helper.not_pruned += 1;
                        return true;
                    };
                    let sibling_tokens = prospective_candidate.tokens_without_special()
                        .rev().take(self.whisper.beamsearch_early_prune_max_decision_postpone).collect_vec();

                    let mut siblings = vec![];
                    for (_, candidate) in &next_beam_clone {
                        for strip_cnt in 0..5 {
                            let candidate_sibling_tokens = candidate.tokens_without_special()
                                .rev().skip(strip_cnt).take(self.whisper.beamsearch_early_prune_max_decision_postpone);
                            if sibling_tokens.iter().zip(candidate_sibling_tokens).all(|(a, b)| *a == b) {
                                siblings.push(candidate);
                                break;
                            }
                        }
                    }
                    let best_sibling = siblings
                        .iter()
                        .max_by(|a, b| {
                            a.logprob_sum_normalized()
                                .total_cmp(&b.logprob_sum_normalized())
                        })
                        .unwrap();
                    let keep = (best_sibling.handle() == prospective_candidate.handle()) || (sibling_tokens.is_empty());
                    if keep {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "{tokens} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> continue",
                            tokens = self.whisper.tokenizer.decode(prospective_candidate.all_tokens()),
                            score = prospective_candidate.logprob_sum_normalized(),
                            token_prob = prospective_candidate.decoded_last_logprob().exp(),
                            naive_token_time = prospective_candidate.decoded_last_naive_time()
                        );
                        self.timing_helper.not_pruned += 1;
                        true
                    } else {
                        event!(
                            Level::TRACE,
                            chunk_idx = chunk.chunk_idx,
                            "{tokens} (score: {score}; token_prob: {token_prob}; naive_token_time: {naive_token_time}) -> prune (max decision time exceeded)",
                            tokens = self.whisper.tokenizer.decode(prospective_candidate.all_tokens()),
                            score =prospective_candidate.logprob_sum_normalized(),
                            token_prob =prospective_candidate.decoded_last_logprob().exp(),
                            naive_token_time =prospective_candidate.decoded_last_naive_time()
                        );
                        self.timing_helper.pruned += 1;
                        false
                    }
                });

                chunk.beam = next_beam;
                chunk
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

        let (token_logits, _alignment_data) = self.whisper.decoder.forward(&decoder_input)?;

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
                    token_logits.slice(s![b, ..]).to_owned() + mask.clone().into_dyn(),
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
            (None, t @ Some(..)) => *t,
            (t @ Some(..), None) => *t,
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
