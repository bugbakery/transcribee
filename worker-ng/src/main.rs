use crate::audio_reader::AudioReader;
use crate::benchmark::{benchmark_whisper, get_system_string};
use crate::transcribee_api_client::TaskType;
use crate::transcribee_worker::run_worker;
use crate::whisper::models::{WHISPER_LARGE_V3_TURBO, WhisperModelFiles};
use crate::whisper::select_backend::select_backend;
use anyhow::{Ok, Result};
use clap::{Arg, Command};
use indicatif::ProgressBar;
use itertools::Itertools;
use tracing::{Level, event};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod audio_reader;
mod backends;
mod benchmark;
mod model_downloader;
mod reencode;
mod safetensors_reader;
mod transcribee_api_client;
mod transcribee_worker;
mod vad;
mod whisper;

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(feature = "debug-logging")]
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .or_else(|_| tracing_subscriber::EnvFilter::try_new("warn,worker_ng=trace"))
                .unwrap(),
        )
        .with(venator::Venator::default())
        // to view in perfetto: SELECT EXTRACT_ARG(arg_set_id, 'debug.message') as msg, EXTRACT_ARG(arg_set_id, 'debug.chunk_idx') as chunk_idx FROM INSTANT
        .with(
            tracing_perfetto::PerfettoLayer::new(std::sync::Mutex::new(
                std::fs::File::create("target/trace.pftrace").unwrap(),
            ))
            .with_debug_annotations(true),
        )
        .init();

    #[cfg(not(feature = "debug-logging"))]
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .or_else(|_| tracing_subscriber::EnvFilter::try_new("warn,worker_ng=info"))
                .unwrap(),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let m = Command::new("transcribee-worker")
        .subcommand(Command::new("sysinfo"))
        .subcommand(
            Command::new("benchmark").about("benchmark the available backends on this system"),
        )
        .subcommand(
            Command::new("work")
                .about("work as a transcribee worker")
                .arg(Arg::new("coordinator").long("coordinator").required(true))
                .arg(Arg::new("token").long("token").required(true))
                .arg(
                    Arg::new("task_types")
                        .long("task-types")
                        .value_delimiter(',')
                        .value_parser(["reencode", "transcribe"])
                        .default_values(["reencode", "transcribe"])
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("transcribe")
                .about("transcribe an audio file")
                .arg(Arg::new("in_file").required(true)),
        )
        .get_matches();

    if m.subcommand_matches("sysinfo").is_some() {
        println!("{}", get_system_string());
    } else if m.subcommand_matches("benchmark").is_some() {
        // TODO: this does not actually need the correct model weights: conceive of a mechanism that fakes a safetensors file
        let model = download_model_if_needed(WHISPER_LARGE_V3_TURBO).await?;
        benchmark_whisper(&model).await?
    } else if let Some(matches) = m.subcommand_matches("work") {
        let base_url = matches.get_one::<String>("coordinator").unwrap();
        let token = matches.get_one::<String>("token").unwrap();
        let task_types = matches
            .get_many::<String>("task_types")
            .unwrap()
            .map(|ty| match ty.as_str() {
                "reencode" => TaskType::Reencode,
                "transcribe" => TaskType::Transcribe,
                _ => unimplemented!(),
            })
            .collect_vec();
        event!(
            Level::DEBUG,
            "starting worker for task types {task_types:?}"
        );
        run_worker(base_url, token, &task_types).await?;
    } else if let Some(matches) = m.subcommand_matches("transcribe") {
        let model = download_model_if_needed(WHISPER_LARGE_V3_TURBO).await?;
        let mut whisper = select_backend(&model)?;

        let f = matches.get_one::<String>("in_file").unwrap();
        let ar = AudioReader::new(f)?;

        whisper
            .new_session(ar, None)
            .with_new_bar_listener(move |bar| {
                println!("{}", bar.as_string());
            })
            .transcribe()?;
    }
    Ok(())
}

async fn download_model_if_needed(model: WhisperModelFiles) -> Result<WhisperModelFiles> {
    if model.tokenizer.is_downloaded() && model.weights.is_downloaded() {
        return Ok(model);
    }

    event!(Level::INFO, "downloading model...");
    let pb = ProgressBar::new(0).with_message("downloading whisper model");
    model
        .weights
        .ensure_downloaded(|done, total| {
            pb.set_position(done);
            pb.set_length(total)
        })
        .await?;
    model
        .tokenizer
        .ensure_downloaded(|_done, _total| {})
        .await?;
    event!(Level::INFO, "downloading model done");
    Ok(model)
}
