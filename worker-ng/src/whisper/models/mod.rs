use crate::model_downloader::RemoteModelFile;

pub struct WhisperModelFiles {
    pub weights: RemoteModelFile,
    pub tokenizer: RemoteModelFile,
}

const WHISPER_LARGE_V3_TURBO_WEIGHTS: RemoteModelFile = RemoteModelFile {
    url: "https://huggingface.co/openai/whisper-large-v3-turbo/resolve/main/model.safetensors",
    name: "whisper_large_v3_turbo.safetensors",
    size: 1617824864,
};

const WHISPER_LARGE_V3_TOKENIZER_JSON: RemoteModelFile = RemoteModelFile {
    url: "https://huggingface.co/openai/whisper-large-v3/resolve/main/tokenizer.json",
    name: "whisper-large-v3-turbo-tokenizer.json",
    size: 2480617,
};

pub const WHISPER_LARGE_V3_TURBO: WhisperModelFiles = WhisperModelFiles {
    weights: WHISPER_LARGE_V3_TURBO_WEIGHTS,
    tokenizer: WHISPER_LARGE_V3_TOKENIZER_JSON,
};
