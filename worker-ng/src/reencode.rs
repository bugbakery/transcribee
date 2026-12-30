use crate::transcribee_api_client::{
    Document, ReencodeTaskParameters, TaskProgress, TranscribeeWorkerApiClient,
};
use anyhow::{Context, Result};
use ez_ffmpeg::{
    FfmpegContext, FfmpegScheduler, Output,
    container_info::get_duration_us,
    stream_info::{StreamInfo, find_audio_stream_info, find_video_stream_info},
};
use itertools::Itertools;
use std::{
    env::temp_dir,
    fs::File,
    io::Write,
    mem,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Instant,
};
use tracing::{Level, event};

const REENCODE_PROFILES: &[(&str, OutputProfile)] = &[
    (
        "mp3",
        OutputProfile {
            container: "mp3",
            audio: AudioOptions {
                codec: "mp3",
                channels: 1,
                bitrate: "128k",
            },
            video: None,
        },
    ),
    (
        "m4a",
        OutputProfile {
            container: "mp4",
            audio: AudioOptions {
                codec: "aac",
                channels: 1,
                bitrate: "128k",
            },
            video: None,
        },
    ),
    (
        "video:mp4",
        OutputProfile {
            container: "mp4",
            audio: AudioOptions {
                codec: "aac",
                channels: 1,
                bitrate: "128k",
            },
            video: Some(VideoOptions {
                codec: "libx264",
                crf: "26",
                preset: "faster",
                width: 854,
                height: 480,
            }),
        },
    ),
];
const WAVEFORM_SAMPLE_RATE: i32 = 16_000;
const WAVEFORM_CHUNK_SIZE: i32 = 128;

#[derive(Debug)]
struct AudioOptions {
    codec: &'static str,
    channels: i32,
    bitrate: &'static str,
}

#[derive(Debug)]
struct VideoOptions {
    codec: &'static str,
    crf: &'static str,
    preset: &'static str,
    width: u32,
    height: u32,
}

#[derive(Debug)]
struct OutputProfile {
    container: &'static str,
    audio: AudioOptions,
    video: Option<VideoOptions>,
}

fn calculate_new_dimensions(prev: (u32, u32), target: (u32, u32)) -> (u32, u32) {
    let (w, h) = prev;
    let (wt, ht) = target;
    let factor = ((wt * ht) as f32 / (w * h) as f32).sqrt();
    (
        ((w as f32 * factor).round() as u32).next_multiple_of(2),
        ((h as f32 * factor).round() as u32).next_multiple_of(2),
    )
}

pub async fn process_reencode(
    document: &Document,
    task_parameters: &ReencodeTaskParameters,
    should_continue: Arc<AtomicBool>,
    progress: Arc<Mutex<TaskProgress>>,
    client: Arc<tokio::sync::Mutex<TranscribeeWorkerApiClient>>,
) -> Result<()> {
    let source_media = document
        .media_files
        .first()
        .context("document has no media file")?;
    let source_media = client.lock().await.get_media(source_media).await?;

    let duration_us = get_duration_us(&source_media.path)?;
    let duration_s = duration_us as f32 / 1_000_000.;
    client
        .lock()
        .await
        .set_duration(&document.id, duration_s)
        .await?;

    let video_info = find_video_stream_info(&source_media.path)?;
    let audio_info = find_audio_stream_info(&source_media.path)?;

    let output_dir = if client.lock().await.is_desktop() {
        PathBuf::from_str(
            task_parameters
                .output_dir
                .as_ref()
                .context("desktop reencode must set output_dir")?,
        )
        .unwrap()
    } else {
        temp_dir()
    };

    type Tags = Vec<String>;
    let mut to_upload: Vec<(Tags, PathBuf)> = vec![];
    let mut outputs = task_parameters
        .profiles
        .iter()
        .filter_map(|profile_name| {
            let profile = REENCODE_PROFILES.iter().find_map(|(candidate_name, p)| {
                if candidate_name == profile_name {
                    Some(p)
                } else {
                    None
                }
            });
            let Some(profile) = profile else {
                event!(
                    Level::ERROR,
                    "requested unknown profile {profile_name} for reencoding"
                );
                return None;
            };
            if profile.video.is_none() && video_info.is_some() && !task_parameters.audio_for_video {
                // only create audio from video files when requested
                return None;
            };
            if profile.video.is_none() && audio_info.is_none() {
                // if the source has no audio, also dont try to create a target with only audio.
                // it would be empty and crash the job
                return None;
            }
            if profile.video.is_some() && video_info.is_none() {
                // never reencode audio to video
                return None;
            }
            // TODO: this does not work, it breaks vp9 and av1 voc products, but it used to be used to skip thumbnail only videos
            // if profile.video.is_some() &&  matches!(video_info, Some(StreamInfo::Video { nb_frames: 0, .. })) {
            //     return None;
            // }

            let mut tags = vec![format!("profile:{profile_name}")];
            if profile.video.is_some() {
                tags.push("video".to_string());
            }

            let output_path = output_dir.join(format!(
                "{}_reencode_{}",
                document.id,
                profile_name.replace(':', "_")
            ));
            let output = Output::new(output_path.to_str().unwrap())
                .set_format(profile.container)
                .set_audio_channels(profile.audio.channels)
                .set_audio_bitrate(profile.audio.bitrate)
                .set_audio_codec(profile.audio.codec);
            let output = if let Some(video_options) = &profile.video {
                let Some(StreamInfo::Video {
                    width,
                    height,
                    sample_aspect_ratio,
                    ..
                }) = video_info
                else {
                    unreachable!()
                };
                let new_height = if (sample_aspect_ratio.den == 0) || (sample_aspect_ratio.num == 0) {
                    height
                } else {
                    height * sample_aspect_ratio.den / sample_aspect_ratio.num
                };
                let (w, h) = calculate_new_dimensions(
                    (
                        width as u32,
                        new_height as u32,
                    ),
                    (video_options.width, video_options.height),
                );
                output
                    .set_video_codec(video_options.codec)
                    .set_video_codec_opts(vec![
                        ("crf", video_options.crf),
                        ("preset", video_options.preset),
                    ])
                    .set_video_filter(format!("scale={w}:{h}"))
            } else {
                output.disable_video()
            };

            to_upload.push((tags, output_path));
            Some(output)
        })
        .collect_vec();

    let raw_audio_for_waveform =
        if let (Some(true), Some(_)) = (task_parameters.generate_waveform, audio_info) {
            let raw_audio = Arc::new(Mutex::new(vec![]));
            let output = {
                let raw_audio = raw_audio.clone();
                Output::new_by_write_callback(move |data| {
                    raw_audio.lock().unwrap().extend(
                        data.as_chunks::<4>().0.iter().map(|x| {
                            f32::from_le_bytes(x.iter().cloned().collect_array().unwrap())
                        }),
                    );
                    data.len() as i32
                })
                .set_format("f32le")
                .set_audio_sample_rate(WAVEFORM_SAMPLE_RATE)
                .set_audio_channels(1)
                .set_audio_codec("pcm_f32le")
            };
            outputs.push(output);
            Some(raw_audio)
        } else {
            None
        };

    let start = Instant::now();
    let context = FfmpegContext::builder()
        .input(&source_media.path as &str)
        .outputs(outputs)
        .build()?;

    let scheduler = FfmpegScheduler::new(context).start()?;
    let progress_handle = scheduler.progress_handle();

    loop {
        if !should_continue.load(Relaxed) {
            event!(Level::WARN, "aborting reencode job...");
            return Ok(());
        } else if scheduler.is_ended() {
            scheduler.wait()?;
            break;
        } else {
            let snapshot = progress_handle.snapshot();
            let sum: f64 = snapshot
                .outputs()
                .iter()
                .filter_map(|o| o.percent_of(duration_us))
                .sum();
            let mean = sum / snapshot.outputs().len() as f64;
            progress.lock().unwrap().progress = Some(mean as f32);
        }
    }

    if let Some(raw_audio) = raw_audio_for_waveform {
        // this means that we want to generate a waveform
        let raw_audio = mem::take(&mut *raw_audio.lock().unwrap());

        let mut waveform_data = WaveformData::new(WAVEFORM_SAMPLE_RATE, WAVEFORM_CHUNK_SIZE);
        for chunk in raw_audio.as_chunks::<{ WAVEFORM_CHUNK_SIZE as usize }>().0 {
            waveform_data
                .min
                .push(*chunk.iter().min_by(|a, b| a.total_cmp(b)).unwrap());
            waveform_data
                .max
                .push(*chunk.iter().max_by(|a, b| a.total_cmp(b)).unwrap());
        }

        let output_path = output_dir.join(format!("{}_waveform", document.id));
        waveform_data.write_to_file(&output_path)?;
        to_upload.push((vec!["waveform".to_string()], output_path));
    }

    let reencode_duration = start.elapsed().as_secs_f32();
    event!(
        Level::INFO,
        "re encoding {}s took {}s ({}x realtime)",
        duration_s,
        reencode_duration,
        duration_s / reencode_duration
    );

    for (tags, path) in to_upload {
        let start = Instant::now();
        client
            .lock()
            .await
            .add_document_media_file(document.id, path.clone().into_string().unwrap(), tags)
            .await?;
        let elapsed_s = start.elapsed().as_secs_f32();
        let mb = path
            .metadata()
            .map(|meta| meta.size() as f32 / 1024. / 1024.)
            .unwrap_or(f32::NAN);
        event!(
            Level::INFO,
            "upload of {mb} MB took {elapsed_s}s ({} MB/s)",
            mb / elapsed_s
        );
    }

    progress.lock().unwrap().progress = Some(1.0);

    Ok(())
}

/// we implement BBC's audiowaveform data file format.
/// see: https://codeberg.org/chrisn/audiowaveform/src/commit/c043aed7bd78224543e238e37c38fd833fc50815/doc/DataFormat.md
/// currently only single channel data is supported
#[derive(Debug)]
pub struct WaveformData {
    sample_rate: i32,
    chunk_size: i32,
    min: Vec<f32>,
    max: Vec<f32>,
}
impl WaveformData {
    fn new(sample_rate: i32, chunk_size: i32) -> Self {
        WaveformData {
            sample_rate,
            chunk_size,
            min: vec![],
            max: vec![],
        }
    }

    fn write_to_file(&self, path: &PathBuf) -> Result<()> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;

        // write header
        file.write_all(&2i32.to_le_bytes())?; // version
        file.write_all(&0u32.to_le_bytes())?; // flags (16-bit resolution)
        file.write_all(&self.sample_rate.to_le_bytes())?;
        file.write_all(&self.chunk_size.to_le_bytes())?;
        file.write_all(&(self.min.len() as u32).to_le_bytes())?; // length
        file.write_all(&1i32.to_le_bytes())?; // channels

        // normalize & write data
        let total_max = self
            .max
            .iter()
            .max_by(|a, b| a.total_cmp(b))
            .unwrap_or(&1.0);
        let rescale = |v: &f32| (v / total_max * i16::MAX as f32) as i16;

        for (min, max) in self.min.iter().zip(&self.max) {
            file.write_all(&rescale(min).to_le_bytes())?;
            file.write_all(&rescale(max).to_le_bytes())?;
        }

        Ok(())
    }
}
