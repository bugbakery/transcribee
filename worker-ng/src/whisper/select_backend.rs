use super::{decoder, encoder};
use crate::whisper::{decoder_loop::WhisperModel, models::WhisperModelFiles, tokenizer::Tokenizer};
use anyhow::Result;
use tracing::{Level, event};

pub fn select_backend(model: &WhisperModelFiles) -> Result<WhisperModel> {
    // todo: store benchmark somewhere and pick the fastest
    let encoder = 'backend_search: {
        for (name, factory) in encoder::get_backends(&model.weights.assume_downloaded()) {
            match factory() {
                Result::Ok(backend) => {
                    event!(Level::INFO, "selected encoder backend {name}");
                    break 'backend_search backend;
                }
                Err(e) => {
                    event!(
                        Level::WARN,
                        "could not construct encoder backend {name}: {e:?}"
                    );
                }
            }
        }
        panic!("did not find a working encoder backend")
    };
    let decoder = 'backend_search: {
        for (name, factory) in decoder::get_backends(&model.weights.assume_downloaded()) {
            match factory() {
                Result::Ok(backend) => {
                    event!(Level::INFO, "selected decoder backend {name}");
                    break 'backend_search backend;
                }
                Err(e) => {
                    event!(
                        Level::WARN,
                        "could not construct decoder backend {name}: {e:?}"
                    );
                }
            }
        }
        panic!("did not find a working decoder backend")
    };

    let tokenizer = Tokenizer::new(&model.tokenizer.assume_downloaded())?;
    let whisper = WhisperModel::new(encoder, decoder, tokenizer, 10)?;

    Ok(whisper)
}
